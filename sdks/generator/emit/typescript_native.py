"""The generated native layer of the TypeScript SDK (src/native.ts): library lookup, ABI check and the koffi binding of every
entry point of sdks/c/include/ish.h. Nothing of it is written by hand: the search order, the one-library rule and the texts
come from the runtime description (describe/runtime.json `library`), the prototypes from the header the ABI manifest ships with."""

from __future__ import annotations

import re

from typescript_util import BANNER

FILES = {"win32": "ish_core.dll", "darwin": "libish_core.dylib"}
LINUX = "libish_core.so"


def _koffi(ctype: str, callbacks: set, result: bool = False) -> str:
    """The koffi type of a C type of ish.h: a callback typedef is a pointer to its prototype, a `void *` user pointer and a
    token pointer are integers (session and token ids), an owned `char *` result is an IshText the binding releases."""
    if ctype in callbacks:
        return f"{ctype} *"
    if ctype == "char *":
        return "IshText" if result else "void *"
    return ctype if ctype in ("void", "const char *", "uint32_t", "uint64_t", "int32_t") else "intptr_t"


def prototypes(header_text: str) -> tuple[list[str], dict[str, str]]:
    """(callback prototypes, entry point prototypes by name) of the header."""
    text = re.sub(r"/\*.*?\*/", "", header_text, flags=re.S)

    def params(raw):
        out = []
        for p in ([] if raw.strip() in ("", "void") else raw.split(",")):
            m = re.match(r"^(.*?)(\w+)$", " ".join(p.split()))
            out.append((m.group(1).strip(), m.group(2)))
        return out

    defs = list(re.finditer(r"typedef\s+(\w+\s*\**)\s*\(\*(\w+)\)\s*\((.*?)\)\s*;", text, flags=re.S))
    names = {m.group(2) for m in defs}

    def sig(ret, name, raw):
        args = ", ".join(f"{_koffi(t, names)} {n}" for t, n in params(raw))
        return f"{_koffi(' '.join(ret.split()), names, True)} {name}({args})"

    callbacks = [sig(m.group(1), m.group(2), m.group(3)) for m in defs]
    body = re.sub(r"typedef[^;]*;", "", text, flags=re.S)
    protos = {m.group(2): sig(m.group(1), m.group(2), m.group(3)) for m in
              re.finditer(r"^\s*([A-Za-z_][\w\s\*]*?)\b(ish_ffi_\w+)\s*\((.*?)\)\s*;", body, flags=re.S | re.M)}
    return callbacks, protos


def native_ts(d: dict, header_text: str) -> str:
    lib = d["runtime"]["library"]
    abi = d["abi"]
    # The texts of the description, rendered here: a change of the description that this emitter does not know fails generation.
    assert "ISH_NATIVE_LIBRARY=<path> is not a file" in " ".join(lib["lookup"]), lib["lookup"]
    assert "libish_core is already loaded from <path>; a process loads one library (asked for <path>)" in lib["one_library"]
    assert "unsupported ISH ABI version 0x%08X; this SDK needs major 4, minor >= 0" in lib["abi"] and abi["major"] == 4 and abi["minor"] == 0
    assert lib["load_failure"] == "<message>; set ISH_NATIVE_LIBRARY or pass the library path"
    assert lib["missing_symbol"] == "missing ISH native symbol '<name>'"
    callbacks, protos = prototypes(header_text)
    cb = ",\n".join(f'  "{c}"' for c in callbacks)
    pr = ",\n".join(f'  {name}: "{sig}"' for name, sig in sorted(protos.items()))
    return BANNER + f'''// Library lookup, the ABI check and the koffi binding of libish_core. The lookup is the same in every ISH SDK: the explicit
// path given to the client (loaded as given); else ISH_NATIVE_LIBRARY, which must name an existing file; else the library
// bundled with the package; else the platform file name for the system loader. One library is loaded per process: the first
// load decides, and a later explicit path naming another file fails.
import koffi from "koffi";
import {{ existsSync, statSync }} from "node:fs";
import {{ fileURLToPath }} from "node:url";
import {{ fromEnvelope }} from "./errors.js";

/** The ABI major of libish_core, and the minimum minor. */
export const ABI_MAJOR = {abi["major"]};
export const ABI_MINOR = {abi["minor"]};
const LIBRARY_ENV = "ISH_NATIVE_LIBRARY";
const FILES: {{ [platform: string]: string }} = {{ win32: "{FILES["win32"]}", darwin: "{FILES["darwin"]}" }};
const FILE = FILES[process.platform] ?? "{LINUX}";
const CALLBACKS = [
{cb}
];
const PROTOS: {{ [name: string]: string }} = {{
{pr}
}};

/** A bound entry point of ish.h; an owned `char *` result is returned as a string (null for NULL) and released. */
export type NativeFn = (...args: any[]) => any;
/** Every entry point of ish.h by name, bound on first use. */
export type Native = {{ [name: string]: NativeFn }};
interface Loaded {{ lib: ReturnType<typeof koffi.load>; native: Native; path: string }}
let loaded: Loaded | undefined;

function notFile(configured: string): never {{
  throw fromEnvelope({{ error: `${{LIBRARY_ENV}}=${{configured}} is not a file` }});
}}

function isFile(path: string): boolean {{
  try {{
    return statSync(path).isFile();
  }} catch {{
    return false;
  }}
}}

function configuredLibrary(): string | undefined {{
  const configured = process.env[LIBRARY_ENV]?.trim();
  return configured && !isFile(configured) ? notFile(configured) : configured;
}}

/** The library to load for `explicit` (empty: none); the bundled library is native/<platform>-<arch>/ of the package. */
export function locateLibrary(explicit?: string): string {{
  const given = explicit?.trim() || configuredLibrary();
  const bundled = fileURLToPath(new URL(`../native/${{process.platform}}-${{process.arch}}/${{FILE}}`, import.meta.url));
  return given || (existsSync(bundled) ? bundled : FILE);
}}

function sameFile(a: string, b: string): boolean {{
  try {{
    return a === b || (statSync(a).ino === statSync(b).ino && statSync(a).dev === statSync(b).dev);
  }} catch {{
    return false;
  }}
}}

function abiFailure(version: number): never {{
  throw fromEnvelope({{ error: `unsupported ISH ABI version 0x${{version.toString(16).toUpperCase().padStart(8, "0")}}; this SDK needs major ${{ABI_MAJOR}}, minor >= ${{ABI_MINOR}}` }});
}}

function open(path: string): ReturnType<typeof koffi.load> {{
  try {{
    return koffi.load(path);
  }} catch (error) {{
    throw fromEnvelope({{ error: `${{(error as Error).message}}; set ${{LIBRARY_ENV}} or pass the library path` }}, error);
  }}
}}

function bind(lib: ReturnType<typeof koffi.load>, name: string): NativeFn {{
  try {{
    return lib.func(PROTOS[name] as string) as NativeFn;
  }} catch {{
    throw fromEnvelope({{ error: `missing ISH native symbol '${{name}}'` }});
  }}
}}

function alreadyFailed(current: Loaded, asked: string): never {{
  throw fromEnvelope({{ error: `libish_core is already loaded from ${{current.path}}; a process loads one library (asked for ${{asked}})` }});
}}

function alreadyLoaded(current: Loaded, explicit: string | undefined): Native {{
  const asked = explicit?.trim();
  return asked && !sameFile(asked, current.path) ? alreadyFailed(current, asked) : current.native;
}}

function checkAbi(version: number): void {{
  if (version >>> 16 !== ABI_MAJOR || (version & 0xffff) < ABI_MINOR) abiFailure(version);
}}

/** The process's library, loaded and ABI-checked on first use. */
export function loadNative(explicit?: string): Native {{
  if (loaded) return alreadyLoaded(loaded, explicit);
  const path = locateLibrary(explicit);
  const lib = open(path);
  checkAbi(lib.func("uint32_t ish_ffi_abi_version()")() as number);
  koffi.disposable("IshText", "str", lib.func("void ish_ffi_free(void *p)"));
  for (const proto of CALLBACKS) koffi.proto(proto);
  const native = new Proxy({{}} as Native, {{ get: (cache, name: string) => (cache[name] ??= bind(lib, name)) }});
  loaded = {{ lib, native, path }};
  return native;
}}

/** A host function of the callback type `type` (a name of CALLBACKS) that Rust may call from any of its threads. */
export function registerCallback(type: string, fn: (...args: any[]) => unknown): unknown {{
  return koffi.register(fn, koffi.pointer(type));
}}
'''

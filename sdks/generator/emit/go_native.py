"""Go emission of the native layer: the library loader and the raw FFI binding, generated from ish.h, the ABI manifest and
the runtime description (library lookup order, ABI version). The loader is C (the cgo layer); Go only marshals strings and
integers across it. No operation name is spelled here."""

from __future__ import annotations

import re

from go_util import BANNER, pascal_words

# The ish.h functions the runtime binds (runtime.json: blocking call, completion session, cancellation tokens, one retained
# open per entry class and the persistence connector), their Go method and the way each is called.
PLAIN = {
    "ish_ffi_abi_version": "AbiVersion",
    "ish_ffi_call": "Call",
    "ish_ffi_callback_complete": "CallbackComplete",
    "ish_ffi_callback_fail": "CallbackFail",
    "ish_ffi_callback_reject_async": "CallbackRejectAsync",
    "ish_ffi_callback_chunk": "CallbackChunk",
    "ish_ffi_cancellation_token_create": "TokenCreate",
    "ish_ffi_cancellation_token_cancel_id": "TokenCancelID",
    "ish_ffi_cancellation_token_release": "TokenRelease",
    "ish_ffi_spawn_completion": "SpawnCompletion",
}


def header_functions(header_text: str, names) -> dict:
    """{name: (return C type, [(C type, parameter name)])} of the named ish.h functions."""
    text = re.sub(r"/\*.*?\*/", "", header_text, flags=re.S)
    out = {}
    for m in re.finditer(r"^\s*([A-Za-z_][\w\s\*]*?)\b(ish_ffi_\w+)\s*\((.*?)\)\s*;", text, flags=re.S | re.M):
        if m.group(2) not in names:
            continue
        params = []
        for p in ([] if m.group(3).strip() in ("", "void") else m.group(3).split(",")):
            pm = re.match(r"^(.*?)(\w+)$", " ".join(p.split()))
            params.append((" ".join(pm.group(1).replace("*", " * ").split()).replace("* ", "*").replace(" *", " *"), pm.group(2)))
        out[m.group(2)] = (" ".join(m.group(1).split()), params)
    missing = sorted(set(names) - set(out))
    if missing:
        raise SystemExit(f"ish.h no longer declares {missing}")
    return out


def retained_entries(d: dict) -> dict[str, str]:
    """{ish.h completion entry: Go method} of every object the runtime keeps a host session for."""
    entries = [c["entry"] for c in d["entry_classes"]] + [d["connector"]["entry"]]
    return {e: pascal_words(e.removeprefix("ish_ffi_").removesuffix("_completion")) for e in entries}


def native_files(d: dict, header_text: str) -> dict[str, str]:
    retained = retained_entries(d)
    funcs = header_functions(header_text, ["ish_ffi_free", *PLAIN, *retained])
    abi = d["abi"]
    c_banner = "/* " + BANNER[3:].strip() + " */\n"
    h = [c_banner, "#ifndef ISH_GO_BRIDGE_H\n#define ISH_GO_BRIDGE_H\n\n#include \"ish.h\"\n\n",
         "typedef struct IshLib IshLib;\n",
         "/* Loads the library (explicit path, ISH_NATIVE_LIBRARY, the platform file name) once per process and checks its ABI\n * version; on failure returns NULL and sets *error_out to a message the caller frees. */\n",
         "IshLib *ish_go_load(const char *explicit_path, char **error_out);\n",
         "IshLib *ish_go_loaded(void);\n",
         "void ish_go_free(IshLib *lib, char *response);\n",
         "extern void goIshCompletion(uint64_t id, char *name, char *args, void *user);\n"]
    wrappers = []
    sigs = {
        "ish_ffi_abi_version": ("uint32_t ish_go_abi_version(IshLib *lib)", "return lib->ish_ffi_abi_version();"),
        "ish_ffi_call": ("char *ish_go_call(IshLib *lib, const char *operation, const char *payload)", "return lib->ish_ffi_call(operation, payload);"),
        "ish_ffi_callback_complete": ("int32_t ish_go_callback_complete(IshLib *lib, uint64_t id, const char *result)", "return lib->ish_ffi_callback_complete(id, result);"),
        "ish_ffi_callback_fail": ("int32_t ish_go_callback_fail(IshLib *lib, uint64_t id, const char *text)", "return lib->ish_ffi_callback_fail(id, text);"),
        "ish_ffi_callback_reject_async": ("int32_t ish_go_callback_reject_async(IshLib *lib, uint64_t id)", "return lib->ish_ffi_callback_reject_async(id);"),
        "ish_ffi_callback_chunk": ("int32_t ish_go_callback_chunk(IshLib *lib, uint64_t id, const char *text)", "return lib->ish_ffi_callback_chunk(id, text);"),
        "ish_ffi_cancellation_token_create": ("uint64_t ish_go_cancellation_token_create(IshLib *lib)", "return lib->ish_ffi_cancellation_token_create();"),
        "ish_ffi_cancellation_token_cancel_id": ("int32_t ish_go_cancellation_token_cancel_id(IshLib *lib, uint64_t id)", "return lib->ish_ffi_cancellation_token_cancel_id(id);"),
        "ish_ffi_cancellation_token_release": ("int32_t ish_go_cancellation_token_release(IshLib *lib, uint64_t id)", "return lib->ish_ffi_cancellation_token_release(id);"),
        "ish_ffi_spawn_completion": ("int32_t ish_go_spawn_completion(IshLib *lib, const char *entry, const char *payload, uintptr_t user, uint64_t token_id, uint32_t timeout_ms, uint32_t handlers)",
                                     "return lib->ish_ffi_spawn_completion(entry, payload, NULL, (ish_completion_callback)goIshCompletion, (void *)user, token_id, timeout_ms, handlers);"),
    }
    for name in PLAIN:
        _ret, params = funcs[name]
        # the wrapper bodies above must agree with ish.h: the arity of every bound function is checked
        expect = {"ish_ffi_abi_version": 0, "ish_ffi_call": 2, "ish_ffi_callback_complete": 2, "ish_ffi_callback_fail": 2, "ish_ffi_callback_reject_async": 1,
                  "ish_ffi_callback_chunk": 2, "ish_ffi_cancellation_token_create": 0, "ish_ffi_cancellation_token_cancel_id": 1,
                  "ish_ffi_cancellation_token_release": 1, "ish_ffi_spawn_completion": 8}[name]
        if len(params) != expect:
            raise SystemExit(f"ish.h changed {name}: {len(params)} parameters, the Go binding expects {expect}")
    for name in retained:
        _ret, params = funcs[name]
        if [p[0] for p in params] != ["const char *", "ish_completion_callback", "void *", "uint32_t"]:
            raise SystemExit(f"ish.h changed {name}: {params}")
    for name, (sig, body) in sigs.items():
        h.append(sig + ";\n")
        wrappers.append(sig + " {\n    " + body + "\n}\n\n")
    for name, go in retained.items():
        short = name.removeprefix("ish_ffi_")
        sig = f"char *ish_go_{short}(IshLib *lib, const char *payload, uintptr_t user, uint32_t timeout_ms)"
        h.append(sig + ";\n")
        wrappers.append(sig + " {\n    return lib->" + name + "(payload, (ish_completion_callback)goIshCompletion, (void *)user, timeout_ms);\n}\n\n")
    h.append("\n#endif\n")
    used = ["ish_ffi_free", *PLAIN, *retained]
    members = "".join(f"    __typeof__(&{n}) {n};\n" for n in used)
    loads = "".join(f"    if (!(lib->{n} = (__typeof__(&{n}))load_symbol(handle, \"{n}\", error_out))) {{ ish_go_unload(lib, handle); return NULL; }}\n" for n in used)
    c = [c_banner, '''#include "bridge.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>

#ifdef _WIN32
#include <windows.h>
typedef HMODULE ish_dl_handle;
static SRWLOCK ish_lock = SRWLOCK_INIT;
#define ISH_LOCK() AcquireSRWLockExclusive(&ish_lock)
#define ISH_UNLOCK() ReleaseSRWLockExclusive(&ish_lock)
#define ISH_LIBRARY_FILE "ish_core.dll"
#else
#include <dlfcn.h>
#include <pthread.h>
typedef void *ish_dl_handle;
static pthread_mutex_t ish_lock = PTHREAD_MUTEX_INITIALIZER;
#define ISH_LOCK() pthread_mutex_lock(&ish_lock)
#define ISH_UNLOCK() pthread_mutex_unlock(&ish_lock)
#ifdef __APPLE__
#define ISH_LIBRARY_FILE "libish_core.dylib"
#else
#define ISH_LIBRARY_FILE "libish_core.so"
#endif
#endif

struct IshLib {
    ish_dl_handle handle;
''' + members + f'''}};

#define ISH_ABI_MAJOR {abi["major"]}u
#define ISH_ABI_MINOR {abi["minor"]}u

static IshLib *ish_loaded;
static char ish_loaded_path[4096];

static char *message(const char *format, const char *a, const char *b) {{
    size_t size = strlen(format) + strlen(a) + strlen(b) + 64;
    char *text = malloc(size);
    if (text) snprintf(text, size, format, a, b);
    return text;
}}

static void *load_symbol(ish_dl_handle handle, const char *name, char **error_out) {{
#ifdef _WIN32
    void *symbol = (void *)GetProcAddress(handle, name);
#else
    void *symbol = dlsym(handle, name);
#endif
    if (!symbol && !*error_out) *error_out = message("missing ISH native symbol '%s'%s", name, "");
    return symbol;
}}

static void ish_go_unload(IshLib *lib, ish_dl_handle handle) {{
    (void)handle;
    free(lib);
}}

static const char *trimmed(const char *text, char *buffer, size_t size) {{
    while (*text == ' ' || *text == '\\t' || *text == '\\r' || *text == '\\n') text++;
    strncpy(buffer, text, size - 1);
    buffer[size - 1] = 0;
    size_t length = strlen(buffer);
    while (length > 0 && (buffer[length - 1] == ' ' || buffer[length - 1] == '\\t' || buffer[length - 1] == '\\r' || buffer[length - 1] == '\\n')) buffer[--length] = 0;
    return buffer;
}}

static int same_file(const char *a, const char *b) {{
    struct stat x, y;
    if (strcmp(a, b) == 0) return 1;
    return stat(a, &x) == 0 && stat(b, &y) == 0 && x.st_dev == y.st_dev && x.st_ino == y.st_ino;
}}

/* The path to load: the explicit path, else the file ISH_NATIVE_LIBRARY names (it must exist), else the platform file name for
 * the system loader. The package bundles no library. */
static const char *locate(const char *explicit_path, char *buffer, size_t size, char **error_out) {{
    char given[4096];
    trimmed(explicit_path ? explicit_path : "", given, sizeof given);
    if (given[0]) {{
        strncpy(buffer, given, size - 1);
        return buffer;
    }}
    const char *configured = getenv("ISH_NATIVE_LIBRARY");
    trimmed(configured ? configured : "", given, sizeof given);
    struct stat info;
    if (given[0]) {{
        if (stat(given, &info) != 0 || !S_ISREG(info.st_mode)) {{
            *error_out = message("ISH_NATIVE_LIBRARY=%s is not a file%s", given, "");
            return NULL;
        }}
        strncpy(buffer, given, size - 1);
        return buffer;
    }}
    strncpy(buffer, ISH_LIBRARY_FILE, size - 1);
    return buffer;
}}

static IshLib *open_library(const char *path, char **error_out) {{
#ifdef _WIN32
    ish_dl_handle handle = LoadLibraryA(path);
#else
    ish_dl_handle handle = dlopen(path, RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE);
#endif
    if (!handle) {{
#ifdef _WIN32
        *error_out = message("could not load %s%s", path, "");
#else
        const char *reason = dlerror();
        *error_out = message("%s%s", reason ? reason : "could not load ISH native library", "");
#endif
        return NULL;
    }}
    IshLib *lib = calloc(1, sizeof(IshLib));
    lib->handle = handle;
''' + loads + f'''    return lib;
}}

static char *with_hint(char *error) {{
    char *text = message("%s; set ISH_NATIVE_LIBRARY or pass the library path%s", error, "");
    free(error);
    return text;
}}

IshLib *ish_go_load(const char *explicit_path, char **error_out) {{
    *error_out = NULL;
    ISH_LOCK();
    char given[4096];
    trimmed(explicit_path ? explicit_path : "", given, sizeof given);
    if (ish_loaded) {{
        if (given[0] && !same_file(given, ish_loaded_path)) {{
            *error_out = message("libish_core is already loaded from %s; a process loads one library (asked for %s)", ish_loaded_path, given);
            ISH_UNLOCK();
            return NULL;
        }}
        ISH_UNLOCK();
        return ish_loaded;
    }}
    char path[4096];
    const char *chosen = locate(explicit_path, path, sizeof path, error_out);
    IshLib *lib = chosen ? open_library(chosen, error_out) : NULL;
    if (!lib && chosen) *error_out = with_hint(*error_out);
    if (lib) {{
        unsigned int abi = lib->ish_ffi_abi_version();
        if ((abi >> 16) != ISH_ABI_MAJOR || (abi & 0xFFFFu) < ISH_ABI_MINOR) {{
            char hex[16];
            snprintf(hex, sizeof hex, "%08X", abi);
            *error_out = message("unsupported ISH ABI version 0x%s; this SDK needs major " "{abi["major"]}" ", minor >= " "{abi["minor"]}" "%s", hex, "");
            free(lib);
            lib = NULL;
        }}
    }}
    if (lib) {{
        ish_loaded = lib;
        strncpy(ish_loaded_path, chosen, sizeof ish_loaded_path - 1);
    }}
    ISH_UNLOCK();
    return lib;
}}

IshLib *ish_go_loaded(void) {{
    ISH_LOCK();
    IshLib *lib = ish_loaded;
    ISH_UNLOCK();
    return lib;
}}

void ish_go_free(IshLib *lib, char *response) {{
    lib->ish_ffi_free(response);
}}

''' + "".join(wrappers)]
    go_methods = []
    for name, go in PLAIN.items():
        short = name.removeprefix("ish_ffi_")
        if name == "ish_ffi_abi_version":
            go_methods.append("// AbiVersion wraps ish_ffi_abi_version.\nfunc (l *Lib) AbiVersion() uint32 {\n\treturn uint32(C.ish_go_abi_version(l.p))\n}\n\n")
        elif name == "ish_ffi_call":
            go_methods.append("// Call wraps ish_ffi_call: the answer envelope, false for a NULL answer.\nfunc (l *Lib) Call(operation, payload string) (string, bool) {\n"
                              "\tcOperation, cPayload := C.CString(operation), C.CString(payload)\n\tdefer C.free(unsafe.Pointer(cOperation))\n\tdefer C.free(unsafe.Pointer(cPayload))\n"
                              "\treturn l.take(C.ish_go_call(l.p, cOperation, cPayload))\n}\n\n")
        elif name in ("ish_ffi_callback_complete", "ish_ffi_callback_fail", "ish_ffi_callback_chunk"):
            go_methods.append(f"// {go} wraps {name}.\nfunc (l *Lib) {go}(id uint64, text string) int32 {{\n\tcText := C.CString(text)\n\tdefer C.free(unsafe.Pointer(cText))\n"
                              f"\treturn int32(C.ish_go_{short}(l.p, C.uint64_t(id), cText))\n}}\n\n")
        elif name == "ish_ffi_callback_reject_async":
            go_methods.append(f"// {go} wraps {name}.\nfunc (l *Lib) {go}(id uint64) int32 {{\n\treturn int32(C.ish_go_{short}(l.p, C.uint64_t(id)))\n}}\n\n")
        elif name == "ish_ffi_cancellation_token_create":
            go_methods.append(f"// {go} wraps {name}.\nfunc (l *Lib) {go}() uint64 {{\n\treturn uint64(C.ish_go_{short}(l.p))\n}}\n\n")
        elif name in ("ish_ffi_cancellation_token_cancel_id", "ish_ffi_cancellation_token_release"):
            go_methods.append(f"// {go} wraps {name}.\nfunc (l *Lib) {go}(id uint64) int32 {{\n\treturn int32(C.ish_go_{short}(l.p, C.uint64_t(id)))\n}}\n\n")
        elif name == "ish_ffi_spawn_completion":
            go_methods.append(f"// {go} wraps {name}: the entry point starts on a Rust thread and answers through goIshCompletion.\nfunc (l *Lib) {go}(entry, payload string, user uintptr, tokenID uint64, timeoutMs, handlers uint32) int32 {{\n"
                              "\tcEntry, cPayload := C.CString(entry), C.CString(payload)\n\tdefer C.free(unsafe.Pointer(cEntry))\n\tdefer C.free(unsafe.Pointer(cPayload))\n"
                              f"\treturn int32(C.ish_go_{short}(l.p, cEntry, cPayload, C.uintptr_t(user), C.uint64_t(tokenID), C.uint32_t(timeoutMs), C.uint32_t(handlers)))\n}}\n\n")
    for name, go in retained.items():
        short = name.removeprefix("ish_ffi_")
        go_methods.append(f"// {go} wraps {name}: the opened object's answer envelope, false for a NULL answer. The session answers through goIshCompletion.\n"
                          f"func (l *Lib) {go}(payload string, user uintptr, timeoutMs uint32) (string, bool) {{\n\tcPayload := C.CString(payload)\n\tdefer C.free(unsafe.Pointer(cPayload))\n"
                          f"\treturn l.take(C.ish_go_{short}(l.p, cPayload, C.uintptr_t(user), C.uint32_t(timeoutMs)))\n}}\n\n")
    native_go = BANNER + '''
// Package native is the cgo layer: the library loader and one binding per bound ish.h function. It contains no behaviour
// beyond marshalling C types.
package native

/*
#cgo linux LDFLAGS: -ldl
#cgo CFLAGS: -D_GNU_SOURCE
#include <stdlib.h>
#include "bridge.h"
*/
import "C"

import (
	"unsafe"
)

// Lib is the loaded ISH native library.
type Lib struct{ p *C.IshLib }

// Load loads the process's library on first use (explicit path, ISH_NATIVE_LIBRARY, the platform file name) and checks its
// ABI version; it returns the failure text, empty on success.
func Load(explicit string) string {
	cPath := C.CString(explicit)
	defer C.free(unsafe.Pointer(cPath))
	var cErr *C.char
	C.ish_go_load(cPath, &cErr)
	defer C.free(unsafe.Pointer(cErr))
	return C.GoString(cErr)
}

// Loaded is the library Load loaded.
func Loaded() *Lib {
	return &Lib{p: C.ish_go_loaded()}
}

func (l *Lib) take(ptr *C.char) (string, bool) {
	defer C.ish_go_free(l.p, ptr)
	return C.GoString(ptr), ptr != nil
}

// CompletionDispatch receives every completion-mode request and notice (id, name, arguments).
var CompletionDispatch func(user uintptr, id uint64, name, args string)

//export goIshCompletion
func goIshCompletion(id C.uint64_t, name *C.char, args *C.char, user unsafe.Pointer) {
	defer func() { _ = recover() }() // a panic must never cross the cgo boundary
	CompletionDispatch(uintptr(user), uint64(id), C.GoString(name), C.GoString(args))
}

''' + "".join(go_methods)
    return {"native/ish.h": header_text, "native/bridge.h": "".join(h), "native/bridge.c": "".join(c), "native/native.go": native_go}

"""Go emission of the native layer: the library loader and the raw FFI binding, generated from ish.h, the ABI manifest and
the runtime description (library lookup order, ABI version). The loader is C (the cgo layer); Go only marshals strings and
integers across it. No operation name is spelled here."""

from __future__ import annotations

import re

from go_native_loader import bundle_files, go_loader
from go_util import BANNER, pascal_words

# The ish.h functions the runtime binds (runtime.json: blocking call, completion session, cancellation tokens, one retained
# open per entry class and the persistence connector), their Go method and the way each is called.
PLAIN = {
    "ish_ffi_abi_version": "AbiVersion",
    "ish_ffi_abi_check": "AbiCheck",
    "ish_ffi_union_variant": "UnionVariant",
    "ish_ffi_envelope_normalize": "EnvelopeNormalize",
    "ish_ffi_error_details": "ErrorDetails",
    "ish_ffi_host_error": "HostError",
    "ish_ffi_call": "Call",
    "ish_ffi_callback_complete": "CallbackComplete",
    "ish_ffi_callback_fail": "CallbackFail",
    "ish_ffi_callback_answers_later": "CallbackAnswersLater",
    "ish_ffi_callback_on_loop": "CallbackOnLoop",
    "ish_ffi_callback_chunk": "CallbackChunk",
    "ish_ffi_cancellation_token_create": "TokenCreate",
    "ish_ffi_cancellation_token_cancel_id": "TokenCancelID",
    "ish_ffi_cancellation_token_release": "TokenRelease",
    "ish_ffi_cancellation_token_is_cancelled_id": "TokenIsCancelledID",
    "ish_ffi_cancellation_token_live_count": "TokenLiveCount",
    "ish_ffi_spawn_completion": "SpawnCompletion",
    "ish_ffi_host_stream_wait": "HostStreamWait",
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
    entries = [c["creator"]["completion_entry"] for c in d["classes"].values() if (c.get("creator") or {}).get("kind") == "entry"] + [d["runtime"]["connector"]["entry"], d["runtime"]["agent"]["sessions"]["entry"]]
    return {e: pascal_words(e.removeprefix("ish_ffi_").removesuffix("_completion")) for e in entries}


def native_files(d: dict, header_text: str) -> dict[str, str]:
    retained = retained_entries(d)
    funcs = header_functions(header_text, ["ish_ffi_free", *PLAIN, *retained])
    abi = d["abi"]
    c_banner = "/* " + BANNER[3:].strip() + " */\n"
    h = [c_banner, "#ifndef ISH_GO_BRIDGE_H\n#define ISH_GO_BRIDGE_H\n\n#include \"ish.h\"\n\n",
         "typedef struct IshLib IshLib;\n",
         "/* Opens the library at path and binds every entry point. On failure returns NULL: *symbol_out names the entry point the library lacks, else\n"
         " * *reason_out is the system loader's own text (malloc'd, the caller frees it; NULL when the loader gave none). Lookup, the ABI check and\n"
         " * every decision are the caller's. */\n",
         "IshLib *ish_go_open(const char *path, const char **symbol_out, char **reason_out);\n",
         "/* Releases a library that was opened but not adopted. */\n",
         "void ish_go_release(IshLib *lib);\n",
         "void ish_go_free(IshLib *lib, char *response);\n",
         "extern void goIshCompletion(uint64_t id, char *name, char *args, void *user);\n"]
    wrappers = []
    sigs = {
        "ish_ffi_abi_version": ("uint32_t ish_go_abi_version(IshLib *lib)", "return lib->ish_ffi_abi_version();"),
        "ish_ffi_abi_check": ("char *ish_go_abi_check(IshLib *lib, uint32_t major, uint32_t minor)", "return lib->ish_ffi_abi_check(major, minor);"),
        "ish_ffi_union_variant": ("char *ish_go_union_variant(IshLib *lib, const char *union_name, const char *value_json)", "return lib->ish_ffi_union_variant(union_name, value_json);"),
        "ish_ffi_envelope_normalize": ("char *ish_go_envelope_normalize(IshLib *lib, const char *raw)", "return lib->ish_ffi_envelope_normalize(raw);"),
        "ish_ffi_error_details": ("char *ish_go_error_details(IshLib *lib, const char *code, const char *details_json)", "return lib->ish_ffi_error_details(code, details_json);"),
        "ish_ffi_host_error": ("char *ish_go_host_error(IshLib *lib, const char *code, const char *details_json)", "return lib->ish_ffi_host_error(code, details_json);"),
        "ish_ffi_call": ("char *ish_go_call(IshLib *lib, const char *operation, const char *payload)", "return lib->ish_ffi_call(operation, payload);"),
        "ish_ffi_callback_complete": ("int32_t ish_go_callback_complete(IshLib *lib, uint64_t id, const char *result)", "return lib->ish_ffi_callback_complete(id, result);"),
        "ish_ffi_callback_fail": ("int32_t ish_go_callback_fail(IshLib *lib, uint64_t id, const char *text)", "return lib->ish_ffi_callback_fail(id, text);"),
        "ish_ffi_callback_answers_later": ("int32_t ish_go_callback_answers_later(IshLib *lib, uint64_t id)", "return lib->ish_ffi_callback_answers_later(id);"),
        "ish_ffi_callback_on_loop": ("int32_t ish_go_callback_on_loop(IshLib *lib, uint64_t id, uint64_t event_loop)", "return lib->ish_ffi_callback_on_loop(id, event_loop);"),
        "ish_ffi_callback_chunk": ("int32_t ish_go_callback_chunk(IshLib *lib, uint64_t id, const char *text)", "return lib->ish_ffi_callback_chunk(id, text);"),
        "ish_ffi_cancellation_token_create": ("uint64_t ish_go_cancellation_token_create(IshLib *lib)", "return lib->ish_ffi_cancellation_token_create();"),
        "ish_ffi_cancellation_token_cancel_id": ("int32_t ish_go_cancellation_token_cancel_id(IshLib *lib, uint64_t id)", "return lib->ish_ffi_cancellation_token_cancel_id(id);"),
        "ish_ffi_cancellation_token_release": ("int32_t ish_go_cancellation_token_release(IshLib *lib, uint64_t id)", "return lib->ish_ffi_cancellation_token_release(id);"),
        "ish_ffi_cancellation_token_is_cancelled_id": ("int32_t ish_go_cancellation_token_is_cancelled_id(IshLib *lib, uint64_t id)", "return lib->ish_ffi_cancellation_token_is_cancelled_id(id);"),
        "ish_ffi_cancellation_token_live_count": ("uint64_t ish_go_cancellation_token_live_count(IshLib *lib)", "return lib->ish_ffi_cancellation_token_live_count();"),
        "ish_ffi_spawn_completion": ("int32_t ish_go_spawn_completion(IshLib *lib, const char *entry, const char *payload, uintptr_t user, uint64_t token_id, uint32_t timeout_ms, uint32_t handlers)",
                                     "return lib->ish_ffi_spawn_completion(entry, payload, NULL, (ish_completion_callback)goIshCompletion, (void *)user, token_id, timeout_ms, handlers);"),
        "ish_ffi_host_stream_wait": ("char *ish_go_host_stream_wait(IshLib *lib, const char *request)", "return lib->ish_ffi_host_stream_wait(request, NULL, NULL, NULL);"),
    }
    for name in PLAIN:
        _ret, params = funcs[name]
        # the wrapper bodies above must agree with ish.h: the arity of every bound function is checked
        expect = {"ish_ffi_abi_version": 0, "ish_ffi_abi_check": 2, "ish_ffi_union_variant": 2, "ish_ffi_envelope_normalize": 1, "ish_ffi_error_details": 2, "ish_ffi_host_error": 2,
                                   "ish_ffi_call": 2, "ish_ffi_callback_complete": 2, "ish_ffi_callback_fail": 2, "ish_ffi_callback_answers_later": 1, "ish_ffi_callback_on_loop": 2,
                  "ish_ffi_callback_chunk": 2, "ish_ffi_cancellation_token_create": 0, "ish_ffi_cancellation_token_cancel_id": 1,
                  "ish_ffi_cancellation_token_release": 1, "ish_ffi_cancellation_token_is_cancelled_id": 1, "ish_ffi_cancellation_token_live_count": 0, "ish_ffi_spawn_completion": 8,
                  "ish_ffi_host_stream_wait": 4}[name]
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
    members = "".join(f"    {funcs[n][0]} (*{n})({', '.join(f'{ptype} {pname}' for ptype, pname in funcs[n][1]) or 'void'});\n" for n in used)
    table = "".join(f'    {{"{n}", offsetof(IshLib, {n})}},\n' for n in used)
    c = [c_banner, f"""#include "bridge.h"
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
typedef HMODULE ish_dl_handle;
#else
#include <dlfcn.h>
typedef void *ish_dl_handle;
#endif

struct IshLib {{
    ish_dl_handle handle;
{members}}};

/* Every entry point the SDK binds, with the place of its pointer in IshLib. */
static const struct {{
    const char *name;
    size_t offset;
}} ish_symbols[] = {{
{table}}};

static void *ish_symbol(ish_dl_handle handle, const char *name) {{
#ifdef _WIN32
    return (void *)GetProcAddress(handle, name);
#else
    return dlsym(handle, name);
#endif
}}

/* The name of the first entry point the library lacks, else NULL. */
static const char *bind_symbols(IshLib *lib) {{
    for (size_t index = 0; index < sizeof ish_symbols / sizeof *ish_symbols; index++) {{
        void *symbol = ish_symbol(lib->handle, ish_symbols[index].name);
        if (!symbol) return ish_symbols[index].name;
        memcpy((char *)lib + ish_symbols[index].offset, &symbol, sizeof symbol);
    }}
    return NULL;
}}

#ifndef _WIN32
static char *copy_error(ish_dl_handle handle, const char *text) {{
    return (!handle && text) ? strdup(text) : NULL;
}}
#endif

#ifdef _WIN32
/* The UTF-8 text as UTF-16 (malloc'd), or NULL when it is not valid UTF-8. Windows' wide calls take any path; the ANSI ones only what the
 * code page can spell. */
static wchar_t *widen(const char *text) {{
    int size = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, text, -1, NULL, 0);
    wchar_t *wide = size > 0 ? malloc((size_t)size * sizeof *wide) : NULL;
    if (wide && MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, text, -1, wide, size) != size) {{
        free(wide);
        return NULL;
    }}
    return wide;
}}

/* A wide text as an allocated UTF-8 copy, or NULL. */
static char *utf8_of(const wchar_t *text) {{
    int size = WideCharToMultiByte(CP_UTF8, 0, text, -1, NULL, 0, NULL, NULL);
    char *copy = size > 0 ? malloc((size_t)size) : NULL;
    if (copy && WideCharToMultiByte(CP_UTF8, 0, text, -1, copy, size, NULL, NULL) != size) {{
        free(copy);
        copy = NULL;
    }}
    return copy;
}}

/* The operating system's text of the last error, as UTF-8 (malloc'd), or NULL. */
static char *win_error(void) {{
    DWORD err = GetLastError();
    LPWSTR buf = NULL;
    DWORD len = FormatMessageW(
        FORMAT_MESSAGE_ALLOCATE_BUFFER | FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
        NULL, err, 0, (LPWSTR)&buf, 0, NULL);
    if (!len || !buf) return NULL;
    char *copy = utf8_of(buf);
    LocalFree(buf);
    return copy;
}}
#endif

/* Opens the library at the absolute path. Windows: the wide call, and the library's own dependencies are searched for in its folder and
 * the system folders only (never the current folder or PATH). */
static ish_dl_handle open_handle(const char *path, char **reason_out) {{
#ifdef _WIN32
    wchar_t *wide = widen(path);
    ish_dl_handle handle = wide ? LoadLibraryExW(wide, NULL, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS) : NULL;
    if (!handle && wide) *reason_out = win_error();
    free(wide);
    return handle;
#else
    ish_dl_handle handle = dlopen(path, RTLD_NOW | RTLD_LOCAL);
    *reason_out = copy_error(handle, dlerror());
    return handle;
#endif
}}

static void close_handle(ish_dl_handle handle) {{
    if (!handle) return;
#ifdef _WIN32
    FreeLibrary(handle);
#else
    dlclose(handle);
#endif
}}

IshLib *ish_go_open(const char *path, const char **symbol_out, char **reason_out) {{
    *symbol_out = NULL;
    *reason_out = NULL;
    ish_dl_handle handle = open_handle(path, reason_out);
    IshLib *lib = handle ? calloc(1, sizeof(IshLib)) : NULL;
    if (!lib) {{
        close_handle(handle);
        return NULL;
    }}
    lib->handle = handle;
    *symbol_out = bind_symbols(lib);
    if (*symbol_out) {{
        close_handle(handle);
        free(lib);
        return NULL;
    }}
    return lib;
}}

void ish_go_release(IshLib *lib) {{
    if (!lib) return;
    close_handle(lib->handle);
    free(lib);
}}

void ish_go_free(IshLib *lib, char *response) {{
    lib->ish_ffi_free(response);
}}

""" + "".join(wrappers)]
    go_methods = []
    for name, go in PLAIN.items():
        short = name.removeprefix("ish_ffi_")
        if name == "ish_ffi_abi_version":
            go_methods.append("// AbiVersion wraps ish_ffi_abi_version.\nfunc (l *Lib) AbiVersion() uint32 {\n\treturn uint32(C.ish_go_abi_version(l.p))\n}\n\n")
        elif name == "ish_ffi_abi_check":
            go_methods.append("// AbiCheck wraps ish_ffi_abi_check: Rust's answer envelope on whether the library serves ABI major.minor, false for a NULL answer.\n"
                              "func (l *Lib) AbiCheck(major, minor uint32) (string, bool) {\n\treturn l.take(C.ish_go_abi_check(l.p, C.uint32_t(major), C.uint32_t(minor)))\n}\n\n")
        elif name == "ish_ffi_union_variant":
            go_methods.append("// UnionVariant wraps ish_ffi_union_variant.\nfunc (l *Lib) UnionVariant(unionName, valueJSON string) (string, bool) {\n"
                              "\tcName, cValue := C.CString(unionName), C.CString(valueJSON)\n\tdefer C.free(unsafe.Pointer(cName))\n\tdefer C.free(unsafe.Pointer(cValue))\n"
                              "\treturn l.take(C.ish_go_union_variant(l.p, cName, cValue))\n}\n\n")
        elif name == "ish_ffi_envelope_normalize":
            go_methods.append("// EnvelopeNormalize wraps ish_ffi_envelope_normalize: Rust's normalised envelope of a raw native answer (the raw text is NULL when raw is not given).\n"
                              "func (l *Lib) EnvelopeNormalize(raw string, given bool) (string, bool) {\n\tif !given {\n\t\treturn l.take(C.ish_go_envelope_normalize(l.p, nil))\n\t}\n"
                              "\tcRaw := C.CString(raw)\n\tdefer C.free(unsafe.Pointer(cRaw))\n\treturn l.take(C.ish_go_envelope_normalize(l.p, cRaw))\n}\n\n")
        elif name == "ish_ffi_error_details":
            go_methods.append("// ErrorDetails wraps ish_ffi_error_details.\nfunc (l *Lib) ErrorDetails(code, detailsJSON string) (string, bool) {\n"
                              "\tcCode, cDetails := C.CString(code), C.CString(detailsJSON)\n\tdefer C.free(unsafe.Pointer(cCode))\n\tdefer C.free(unsafe.Pointer(cDetails))\n"
                              "\treturn l.take(C.ish_go_error_details(l.p, cCode, cDetails))\n}\n\n")
        elif name == "ish_ffi_host_error":
            go_methods.append("// HostError wraps ish_ffi_host_error: the catalogue's failure envelope of a host-side code, its message template filled from the details.\n"
                              "func (l *Lib) HostError(code, detailsJSON string) (string, bool) {\n"
                              "\tcCode, cDetails := C.CString(code), C.CString(detailsJSON)\n\tdefer C.free(unsafe.Pointer(cCode))\n\tdefer C.free(unsafe.Pointer(cDetails))\n"
                              "\treturn l.take(C.ish_go_host_error(l.p, cCode, cDetails))\n}\n\n")
        elif name == "ish_ffi_host_stream_wait":
            go_methods.append("// HostStreamWait wraps ish_ffi_host_stream_wait, with nothing to cancel: the answer envelope, false for a NULL answer.\nfunc (l *Lib) HostStreamWait(request string) (string, bool) {\n"
                              "\tcRequest := C.CString(request)\n\tdefer C.free(unsafe.Pointer(cRequest))\n\treturn l.take(C.ish_go_host_stream_wait(l.p, cRequest))\n}\n\n")
        elif name == "ish_ffi_call":
            go_methods.append("// Call wraps ish_ffi_call: the answer envelope, false for a NULL answer.\nfunc (l *Lib) Call(operation, payload string) (string, bool) {\n"
                              "\tcOperation, cPayload := C.CString(operation), C.CString(payload)\n\tdefer C.free(unsafe.Pointer(cOperation))\n\tdefer C.free(unsafe.Pointer(cPayload))\n"
                              "\treturn l.take(C.ish_go_call(l.p, cOperation, cPayload))\n}\n\n")
        elif name in ("ish_ffi_callback_complete", "ish_ffi_callback_fail", "ish_ffi_callback_chunk"):
            go_methods.append(f"// {go} wraps {name}.\nfunc (l *Lib) {go}(id uint64, text string) int32 {{\n\tcText := C.CString(text)\n\tdefer C.free(unsafe.Pointer(cText))\n"
                              f"\treturn int32(C.ish_go_{short}(l.p, C.uint64_t(id), cText))\n}}\n\n")
        elif name == "ish_ffi_callback_answers_later":
            go_methods.append(f"// {go} wraps {name}.\nfunc (l *Lib) {go}(id uint64) int32 {{\n\treturn int32(C.ish_go_{short}(l.p, C.uint64_t(id)))\n}}\n\n")
        elif name == "ish_ffi_callback_on_loop":
            go_methods.append(f"// {go} wraps {name}.\nfunc (l *Lib) {go}(id, eventLoop uint64) int32 {{\n\treturn int32(C.ish_go_{short}(l.p, C.uint64_t(id), C.uint64_t(eventLoop)))\n}}\n\n")
        elif name in ("ish_ffi_cancellation_token_create", "ish_ffi_cancellation_token_live_count"):
            go_methods.append(f"// {go} wraps {name}.\nfunc (l *Lib) {go}() uint64 {{\n\treturn uint64(C.ish_go_{short}(l.p))\n}}\n\n")
        elif name in ("ish_ffi_cancellation_token_cancel_id", "ish_ffi_cancellation_token_release", "ish_ffi_cancellation_token_is_cancelled_id"):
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
    OPEN = go_loader(abi, d["errors"]["host"], BANNER)[1]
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

'''+ OPEN +'''
func (l *Lib) take(ptr *C.char) (string, bool) {
	defer C.ish_go_free(l.p, ptr)
	return C.GoString(ptr), ptr != nil
}

// CompletionDispatch receives every completion-mode request and notice (id, name, arguments).
var CompletionDispatch func(user uintptr, id uint64, name, args string)

//export goIshCompletion
func goIshCompletion(id C.uint64_t, name *C.char, args *C.char, user unsafe.Pointer) {
	CompletionDispatch(uintptr(user), uint64(id), C.GoString(name), C.GoString(args))
}

''' + "".join(go_methods)
    loader_go, _ = go_loader(abi, d["errors"]["host"], BANNER)
    return {"internal/native/loader.go": loader_go, "internal/native/ish.h": header_text, "internal/native/bridge.h": "".join(h), "internal/native/bridge.c": "".join(c), "internal/native/native.go": native_go,
            **bundle_files(BANNER)}

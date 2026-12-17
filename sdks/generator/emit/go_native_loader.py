"""The Go loader (internal/native/native.go, the part above the bindings): the one native-library lookup of
targets/native_library.py in Go. The lookup, the one-library rule and the typed failures are Go code; C (bridge.c) only opens the
file and binds the entry points. The ABI check is Rust's: the ish package passes the opened library's ish_ffi_abi_check answer
through ish_ffi_envelope_normalize like every native answer."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.append(str(Path(__file__).resolve().parents[1]))
from targets import native_library as lib  # noqa: E402

TEMPLATE = r'''%(banner)s
package native

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync"
)

%(comment)s
//
// Step 3 is the library embedded (go:embed) in the per-platform module of this build (sdks/go/native/<goos>-<goarch>, selected by build tags,
// bundled_<goos>_<goarch>.go): it is extracted like the jar's copy in Java, because the system loader cannot open an embedded file.

// Env is the environment variable that names the native library.
const Env = "%(env)s"

// AbiMajor and AbiMinor are the ABI this SDK was generated against; Rust's ish_ffi_abi_check decides whether the library serves it.
const (
	AbiMajor = %(major)d
	AbiMinor = %(minor)d
)

var files = map[string]string{%(files)s}

var architectures = map[string]string{%(architectures)s}

var bundledFiles = map[string]string{
%(bundled)s}

// Failure is a loader failure: the catalogue's host error (error-codes.json host_codes) with its details and the operating system's own
// text as the cause. The ish package raises it as the catalogue's error.
type Failure struct {
	Code    string
	Details map[string]any
	Cause   error
}

func (f *Failure) Error() string { return f.Code }

func hostError(code string, cause error, details map[string]any) *Failure {
	return &Failure{Code: code, Details: details, Cause: cause}
}

// process is the one library of this process: the first load decides. loading serializes loads; access protects lib and path.
var process struct {
	loading sync.Mutex
	access  sync.RWMutex
	lib     *Lib
	path    string
}

func systemKey() string {
	switch runtime.GOOS {
	case "windows":
		return "windows"
	case "darwin":
		return "macos"
	}
	return "linux"
}

// readPath reads one lookup input: the trimmed path, and whether one was given (blank is none); a NUL byte is the catalogue's nul_byte.
func readPath(text string) (string, bool, *Failure) {
	if strings.ContainsRune(text, 0) {
		return "", false, hostError("nul_byte", nil, nil)
	}
	path := strings.TrimSpace(text)
	return path, path != "", nil
}

func mustBeFile(path string) (string, *Failure) {
	if info, err := os.Stat(path); err != nil || !info.Mode().IsRegular() {
		return "", hostError("library_not_found", nil, map[string]any{"path": path})
	}
	return path, nil
}

// BundledRelative is the package-relative path of the bundled copy for an operating system key and a processor name, if the table lists it.
func BundledRelative(system, machine string) (string, bool) {
	relative, listed := bundledFiles[system+"-"+architectures[strings.ToLower(machine)]]
	return relative, listed
}

// ExtractBytes writes the library bytes to <temporary directory>/ish-harness/<abi>-<sha256>/<name>: the path depends only on the content, so
// every process and every call gets the same file and nothing is created per process; an intact file is reused as it is (a loaded Windows
// DLL can be neither replaced nor deleted), a missing or damaged one is written to a temporary file (0600) and renamed into place
// (concurrent processes are safe: a lost race finds the same bytes already there).
func ExtractBytes(name string, data []byte) (string, error) {
	sum := sha256.Sum256(data)
	directory := filepath.Join(os.TempDir(), "ish-harness", strconv.Itoa(AbiMajor)+"."+strconv.Itoa(AbiMinor)+"-"+hex.EncodeToString(sum[:]))
	library := filepath.Join(directory, name)
	if !intact(library, data) {
		if err := publish(directory, library, data); err != nil {
			return "", err
		}
	}
	return library, nil
}

func intact(library string, data []byte) bool {
	existing, err := os.ReadFile(library)
	return err == nil && bytes.Equal(existing, data)
}

// publish writes the bytes beside the library and renames them into place. A damaged file in the way is removed first (some systems do not
// replace); a file that cannot be replaced (a loaded Windows DLL) or that another process placed meanwhile is fine when its bytes are intact.
func publish(directory, library string, data []byte) error {
	made := os.MkdirAll(directory, 0o755)
	part, err := os.CreateTemp(directory, "part-*.tmp")
	if err = errors.Join(made, err); err != nil {
		return err
	}
	defer os.Remove(part.Name())
	return place(part, part.Name(), library, data)
}

// place writes the bytes to the temporary file and renames it into place.
func place(part io.WriteCloser, name, library string, data []byte) error {
	_, err := part.Write(data)
	if err = errors.Join(err, part.Close()); err != nil {
		return err
	}
	if !replace(name, library) && !intact(library, data) {
		return hostError("library_load_failed", nil, map[string]any{"path": library})
	}
	return nil
}

func replace(part, library string) bool {
	return os.Rename(part, library) == nil || (os.Remove(library) == nil && os.Rename(part, library) == nil)
}

// bundled is the copy bundled with the package, extracted: the path of the library embedded in this build's platform module, and whether this
// platform lists one and the module carries it.
func bundled() (string, bool, *Failure) {
	data, relative, present := bundledCopy()
	if !present {
		return "", false, nil
	}
	path, err := ExtractBytes(relative[strings.LastIndex(relative, "/")+1:], data)
	return path, err == nil, extractFailure(err, relative)
}

// bundledCopy is the bytes of the copy this build's platform module carries, its package-relative path, and whether this platform lists one and
// the module carries it.
func bundledCopy() ([]byte, string, bool) {
	relative, listed := BundledRelative(systemKey(), runtime.GOARCH)
	if !listed {
		return nil, "", false
	}
	data, present := bundledBytes(relative)
	return data, relative, present
}

// extractFailure is the loader failure of an extraction that failed: the failure the extraction raised, else library_load_failed with the error as its cause.
func extractFailure(err error, relative string) *Failure {
	var failure *Failure
	switch {
	case err == nil:
		return nil
	case errors.As(err, &failure):
		return failure
	}
	return hostError("library_load_failed", err, map[string]any{"path": "/" + relative})
}

// Locate is the library to load: the explicit path, else configured (the value of ISH_NATIVE_LIBRARY), each an existing regular file; else the
// bundled copy; else the platform file name for the system loader.
func Locate(explicit, configured string) (string, *Failure) {
	given, ok, failure := firstGiven(explicit, configured)
	if failure != nil {
		return "", failure
	}
	if ok {
		return mustBeFile(given)
	}
	return bundledOrSystem()
}

// firstGiven is the first lookup input that was given: the explicit path, else configured.
func firstGiven(explicit, configured string) (string, bool, *Failure) {
	given, ok, failure := readPath(explicit)
	if failure != nil || ok {
		return given, ok, failure
	}
	return readPath(configured)
}

// bundledOrSystem is the bundled copy, else the platform file name for the system loader.
func bundledOrSystem() (string, *Failure) {
	path, found, failure := bundled()
	if failure != nil || found {
		return path, failure
	}
	return files[systemKey()], nil
}

func sameFile(a, b string) bool {
	x, errA := os.Stat(a)
	y, errB := os.Stat(b)
	return a == b || (errA == nil && errB == nil && os.SameFile(x, y))
}

func reuse(explicit string) error {
	asked, ok, failure := readPath(explicit)
	if failure != nil {
		return failure
	}
	if ok && other(asked) {
		details := map[string]any{"loaded": process.path, "asked": asked}
		return hostError("library_already_loaded", nil, details)
	}
	return nil
}

// other reports whether the path names a file other than the library already loaded.
func other(asked string) bool {
	return !Loaded().SameHandle(asked) && !sameFile(asked, process.path)
}

func adopt(lib *Lib, path string, check func(*Lib) error) error {
	if err := check(lib); err != nil {
		lib.release()
		return err
	}
	process.access.Lock()
	defer process.access.Unlock()
	process.lib, process.path = lib, path
	return nil
}

// Load loads the process's library on first use. It returns nil, a *Failure of the loader, or the error check answers: check is the
// ABI check, which calls ish_ffi_abi_check on the opened library and opens Rust's answer like every native answer.
func Load(explicit string, check func(*Lib) error) error {
	process.loading.Lock()
	defer process.loading.Unlock()
	if Loaded() != nil {
		return reuse(explicit)
	}
	path, failure := Locate(explicit, os.Getenv(Env))
	if failure != nil {
		return failure
	}
	lib, failure := open(path)
	if failure != nil {
		return failure
	}
	return adopt(lib, path, check)
}

// Loaded is the library Load loaded, or nil if not yet loaded.
func Loaded() *Lib {
	process.access.RLock()
	defer process.access.RUnlock()
	return process.lib
}
'''

OPEN = r'''
// nativeText is the operating system's own text of a loader failure.
type nativeText string

func (text nativeText) Error() string { return string(text) }

func (l *Lib) release() { C.ish_go_release(l.p) }

func open(path string) (*Lib, *Failure) {
	cPath := C.CString(path)
	defer C.free(unsafe.Pointer(cPath))
	var symbol *C.char
	var reason *C.char
	p := C.ish_go_open(cPath, &symbol, &reason)
	defer C.free(unsafe.Pointer(reason))
	switch {
	case p != nil:
		return &Lib{p: p}, nil
	case symbol != nil:
		missing := map[string]any{"symbol": C.GoString(symbol)}
		return nil, hostError("library_symbol_missing", nil, missing)
	case reason != nil:
		return nil, hostError("library_load_failed", nativeText(C.GoString(reason)), map[string]any{"path": path})
	}
	return nil, hostError("library_load_failed", nil, map[string]any{"path": path})
}
'''


def go_loader(abi: dict, host_codes: dict, banner: str) -> tuple[str, str]:
    """(loader.go, the cgo functions native.go adds). The codes the loader raises must be catalogue codes with the details it reports."""
    expected = {"library_not_found": ["path"], "library_load_failed": ["path"], "library_symbol_missing": ["symbol"],
                "library_already_loaded": ["loaded", "asked"]}
    for code, names in expected.items():
        if code not in host_codes or list(host_codes[code]["required"]) != names:
            raise SystemExit(f"error-codes.json host_codes {code} no longer has the details {names} the Go loader reports")
    files = ", ".join(f'"{system}": "{name}"' for system, name in lib.FILES.items())
    architectures = ", ".join(f'"{machine}": "{arch}"' for machine, arch in lib.ARCHITECTURES.items())
    bundled = "".join(f'\t"{system}-{arch}": "{lib.bundled_relative(system, arch)}",\n' for system, arch in lib.PLATFORMS)
    text = TEMPLATE % {"banner": banner, "comment": lib.comment("//"), "env": lib.ENV, "major": abi["major"], "minor": abi["minor"], "files": files,
                       "architectures": architectures, "bundled": bundled}
    return text, OPEN


MODULE_GO = '''%(banner)s
// Package bundle carries the ISH native library of %(goos)s/%(goarch)s (%(bundled)s) for the Go SDK: the release stages the file into this
// module (the generated tree holds only a placeholder, so the SDK builds without it), the SDK embeds it and extracts it before loading.
package bundle

import "embed"

//go:embed native
var files embed.FS

// Read is the bundled file at a package-relative path (native/<os>-<arch>/<file>) and whether this module carries it.
func Read(relative string) ([]byte, bool) {
	data, err := files.ReadFile(relative)
	return data, err == nil
}
'''

SELECT_GO = '''%(banner)s
//go:build %(constraint)s

package native

import bundle "%(module)s"

// bundledBytes is the library embedded in this platform's module.
func bundledBytes(relative string) ([]byte, bool) { return bundle.Read(relative) }
'''

NONE_GO = '''%(banner)s
//go:build %(constraint)s

package native

// bundledBytes: no release module carries a library for this platform, so the bundled step finds nothing.
func bundledBytes(string) ([]byte, bool) { return nil, false }
'''

PLACEHOLDER = (
    "The release stages the native library of this platform at %(bundled)s before it tags this module; the generated tree\n"
    "carries this file only, so the SDK builds (and finds no bundled copy) without the staged library.\n"
)


def bundle_files(banner: str) -> dict[str, str]:
    """The per-platform Go modules (native/<goos>-<goarch>: go.mod, bundle.go, a placeholder under native/) and the build-tagged
    selection of the module of the build (internal/native/bundled_<goos>_<goarch>.go, bundled_none.go)."""
    out: dict[str, str] = {}
    modules = lib.go_modules()
    for m in modules:
        out[f"{m['dir']}/go.mod"] = f"module {m['module']}\n\ngo 1.26\n"
        out[f"{m['dir']}/bundle.go"] = MODULE_GO % {"banner": banner, **m}
        out[f"{m['dir']}/native/README.txt"] = PLACEHOLDER % m
        out[f"internal/native/bundled_{m['goos']}_{m['goarch']}.go"] = SELECT_GO % {"banner": banner, **m}
    none = " && ".join(f"!({m['constraint']})" for m in modules)
    out["internal/native/bundled_none.go"] = NONE_GO % {"banner": banner, "constraint": none}
    return out

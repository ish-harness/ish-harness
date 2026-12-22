"""The Go loader (internal/native/native.go, the part above the bindings): the one native-library lookup of
targets/native_library.py in Go. The lookup, the one-library rule and the typed failures are Go code; C (bridge.c) only opens the
file and binds the entry points. The ABI check is Rust's: the ish package passes the opened library's ish_ffi_abi_check answer
through ish_ffi_envelope_normalize like every native answer."""

from __future__ import annotations

import json
import sys
from pathlib import Path

sys.path.append(str(Path(__file__).resolve().parents[1]))
from targets import native_library as lib  # noqa: E402

TEMPLATE = r'''%(banner)s
package native

import (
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

// trimmed is the characters trimmed from both ends of the value of Env, and the only ones: the six ASCII white-space characters
// (strings.TrimSpace would also remove a no-break space and U+0085, which the other SDKs keep).
const trimmed = %(trim)s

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

// process is the one library of this process: the first load decides. loading serializes loads; access protects lib.
var process struct {
	loading sync.Mutex
	access  sync.RWMutex
	lib     *Lib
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
	path := strings.Trim(text, trimmed)
	return path, path != "", nil
}

func mustBeFile(path string) (string, *Failure) {
	if info, err := os.Stat(path); err != nil || !info.Mode().IsRegular() {
		return "", hostError("library_not_found", nil, map[string]any{"path": path})
	}
	absolute, err := filepath.Abs(path)
	if err != nil {
		return "", hostError("library_not_found", err, map[string]any{"path": path})
	}
	return absolute, nil
}

// BundledRelative is the package-relative path of the bundled copy for an operating system key and a processor name, if the table lists it.
func BundledRelative(system, machine string) (string, bool) {
	relative, listed := bundledFiles[system+"-"+architectures[strings.ToLower(machine)]]
	return relative, listed
}

// CacheBase is the per-user folder the bundled library is extracted under, chosen by the rules of the job supervisor's cache (ish-caps
// jobs/embedded.rs): ISH_CACHE_DIR; LOCALAPPDATA on Windows; ~/Library/Caches on macOS; XDG_CACHE_HOME; ~/.cache; XDG_RUNTIME_DIR (each
// an absolute path, with an ish folder added); else TemporaryBase. getenv reads the environment, goos is runtime.GOOS and user the
// UserTag.
func CacheBase(getenv func(string) string, goos, temporary, user string) string {
	for _, root := range cacheRoots(getenv, goos) {
		if root != "" {
			return filepath.Join(root, "ish")
		}
	}
	return TemporaryBase(temporary, user)
}

// cacheRoots is the candidate folders in order: "" for one that does not apply on this system or whose variable is unset or relative.
func cacheRoots(getenv func(string) string, goos string) []string {
	home := absolute(getenv("HOME"))
	return []string{
		absolute(getenv("ISH_CACHE_DIR")),
		only(goos == "windows", absolute(getenv("LOCALAPPDATA"))),
		only(goos == "darwin", under(home, "Library", "Caches")),
		absolute(getenv("XDG_CACHE_HOME")),
		under(home, ".cache"),
		absolute(getenv("XDG_RUNTIME_DIR")),
	}
}

// absolute is the path when it is absolute, else "" (a relative location in the environment is ignored, as the XDG rules say).
func absolute(path string) string {
	if filepath.IsAbs(path) {
		return path
	}
	return ""
}

func only(applies bool, path string) string {
	if applies {
		return path
	}
	return ""
}

// under is the folder below home, or "" without a home.
func under(home string, names ...string) string {
	if home == "" {
		return ""
	}
	return filepath.Join(append([]string{home}, names...)...)
}

// TemporaryBase is <temporary directory>/ish-<user>: the user's own folder in the temporary directory, which may be shared (a Windows
// service can have C:\Windows\Temp). The name only keeps users apart; what makes it safe is the check every folder passes (Private): a
// folder another user made first is refused, never used.
func TemporaryBase(temporary, user string) string {
	return filepath.Join(temporary, "ish-"+user)
}

// ExtractBytes writes the library bytes under the user's own cache folder (CacheBase) and answers the path of the file to load. A cache
// folder that cannot be used (a read-only home) falls back to the user's own folder in the temporary directory (TemporaryBase).
func ExtractBytes(name string, data []byte) (string, error) {
	user := UserTag()
	path, err := ExtractBytesIn(CacheBase(os.Getenv, runtime.GOOS, os.TempDir(), user), name, data)
	if err != nil {
		if fallback, again := ExtractBytesIn(TemporaryBase(os.TempDir(), user), name, data); again == nil {
			return fallback, nil
		}
	}
	return path, err
}

// ExtractBytesIn writes the library bytes to <base>/native/<abi>-<sha256>/<name>: the path depends only on the content, so every process
// and every call gets the same file and nothing is created per process. The base, native and <abi>-<sha256> folders are created owner-only
// (0700); each, and the file, must be a real folder or file (not a link) owned by the current user that no one else can write, or the
// extraction is refused (library_load_failed), because another local user who controls a folder on the path could swap the file before it
// is loaded. A file whose sha256 is the bundled copy's is reused as it is (a loaded Windows DLL can be neither replaced nor deleted); a
// missing, damaged or foreign one is written to a temporary file (0600) and renamed into place (concurrent processes are safe: a lost race
// finds the same bytes already there). The answer is the file whose sha256 was checked last, in a folder only this user can change.
func ExtractBytesIn(base, name string, data []byte) (string, error) {
	sum := sha256.Sum256(data)
	native := filepath.Join(base, "native")
	directory := filepath.Join(native, strconv.Itoa(AbiMajor)+"."+strconv.Itoa(AbiMinor)+"-"+hex.EncodeToString(sum[:]))
	if err := privateFolders(base, native, directory); err != nil {
		return "", err
	}
	library := filepath.Join(directory, name)
	if err := placed(directory, library, data, sum); err != nil {
		return "", err
	}
	return library, nil
}

func privateFolders(folders ...string) error {
	for _, folder := range folders {
		if err := privateFolder(folder); err != nil {
			return err
		}
	}
	return nil
}

// privateFolder creates the folder (and any missing parent) owner-only and checks it.
func privateFolder(folder string) error {
	if err := errors.Join(os.MkdirAll(folder, 0o700), ownFolder(folder)); err != nil {
		return hostError("library_load_failed", err, map[string]any{"path": folder})
	}
	return nil
}

// ownFolder is nil when the folder is a real folder (not a link) of the current user that no one else can write.
func ownFolder(folder string) error {
	info, err := os.Lstat(folder)
	if err != nil {
		return err
	}
	if !info.IsDir() || !mine(folder, info.Sys(), uint32(info.Mode().Perm())) {
		return hostError("library_load_failed", nil, map[string]any{"path": folder})
	}
	return nil
}

// placed makes the library the bundled copy, verified: a missing, damaged or foreign file is replaced first.
func placed(directory, library string, data []byte, sum [sha256.Size]byte) error {
	if verified(library, sum) {
		return nil
	}
	if err := publish(directory, library, data); err != nil {
		return err
	}
	if !verified(library, sum) {
		return hostError("library_load_failed", nil, map[string]any{"path": library})
	}
	return nil
}

// verified reports whether the library is a regular file of the current user that no one else can write and whose sha256 is sum.
func verified(library string, sum [sha256.Size]byte) bool {
	info, err := os.Lstat(library)
	if err != nil || !info.Mode().IsRegular() || !mine(library, info.Sys(), uint32(info.Mode().Perm())) {
		return false
	}
	return contentSum(library) == sum
}

// Private reports whether a file or folder (not a link) passes the extraction's check: it belongs to the current user and no one else
// can change it (owner_unix.go, owner_windows.go: mine).
func Private(path string) bool {
	info, err := os.Lstat(path)
	return err == nil && mine(path, info.Sys(), uint32(info.Mode().Perm()))
}

// contentSum is the sha256 of the file's bytes (all zero when it cannot be read, which no content hashes to).
func contentSum(path string) [sha256.Size]byte {
	data, err := os.ReadFile(path)
	if err != nil {
		return [sha256.Size]byte{}
	}
	return sha256.Sum256(data)
}

// publish writes the bytes beside the library and renames them into place. A file in the way that cannot be replaced directly is removed
// first (some systems do not replace); one that cannot be removed (a loaded Windows DLL) is left to the caller's check.
func publish(directory, library string, data []byte) error {
	part, err := os.CreateTemp(directory, "part-*.tmp")
	if err != nil {
		return hostError("library_load_failed", err, map[string]any{"path": directory})
	}
	defer os.Remove(part.Name())
	return place(part, part.Name(), library, data)
}

// place writes the bytes to the temporary file and renames it into place.
func place(part io.WriteCloser, name, library string, data []byte) error {
	_, err := part.Write(data)
	if err = errors.Join(err, part.Close()); err != nil {
		return hostError("library_load_failed", err, map[string]any{"path": library})
	}
	if os.Rename(name, library) != nil {
		os.Remove(library)
		os.Rename(name, library)
	}
	return nil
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

// Locate is the library to load, always by its absolute path (never a bare name the system loader would search for): configured (the value
// of ISH_NATIVE_LIBRARY) when given, an existing regular file; else the bundled copy; else library_not_found.
func Locate(configured string) (string, *Failure) {
	given, ok, failure := readPath(configured)
	if failure != nil {
		return "", failure
	}
	if ok {
		return mustBeFile(given)
	}
	path, found, failure := bundled()
	if failure != nil || found {
		return path, failure
	}
	return "", hostError("library_not_found", nil, map[string]any{"path": files[systemKey()]})
}

func adopt(lib *Lib, check func(*Lib) error) error {
	if err := check(lib); err != nil {
		lib.release()
		return err
	}
	process.access.Lock()
	defer process.access.Unlock()
	process.lib = lib
	return nil
}

// Load loads the process's library on first use. It returns nil, a *Failure of the loader, or the error check answers: check is the
// ABI check, which calls ish_ffi_abi_check on the opened library and opens Rust's answer like every native answer.
func Load(check func(*Lib) error) error {
	process.loading.Lock()
	defer process.loading.Unlock()
	if Loaded() != nil {
		return nil
	}
	path, failure := Locate(os.Getenv(Env))
	if failure != nil {
		return failure
	}
	lib, failure := open(path)
	if failure != nil {
		return failure
	}
	return adopt(lib, check)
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

// OpenAndRelease opens the library at path, binds every entry point and releases it again: the system loader's part of Load, without the
// ABI check (the lookup tests load a copy from a folder whose name is not ASCII).
func OpenAndRelease(path string) *Failure {
	lib, failure := open(path)
	if failure == nil {
		lib.release()
	}
	return failure
}
'''


def go_loader(abi: dict, host_codes: dict, banner: str) -> tuple[str, str]:
    """(loader.go, the cgo functions native.go adds). The codes the loader raises must be catalogue codes with the details it reports."""
    expected = {"library_not_found": ["path"], "library_load_failed": ["path"], "library_symbol_missing": ["symbol"], "nul_byte": []}
    for code, names in expected.items():
        if code not in host_codes or list(host_codes[code]["required"]) != names:
            raise SystemExit(f"error-codes.json host_codes {code} no longer has the details {names} the Go loader reports")
    files = ", ".join(f'"{system}": "{name}"' for system, name in lib.FILES.items())
    architectures = ", ".join(f'"{machine}": "{arch}"' for machine, arch in lib.ARCHITECTURES.items())
    bundled = "".join(f'\t"{system}-{arch}": "{lib.bundled_relative(system, arch)}",\n' for system, arch in lib.PLATFORMS)
    text = TEMPLATE % {"banner": banner, "comment": lib.comment("//"), "env": lib.ENV, "trim": json.dumps(lib.TRIM), "major": abi["major"], "minor": abi["minor"], "files": files,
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


OWNER_UNIX_GO = """%(banner)s
//go:build !windows

package native

import (
	"strconv"
	"syscall"
)

// UserTag names the user's own folder in the temporary directory: the user id.
func UserTag() string { return strconv.Itoa(syscall.Getuid()) }

// OwnerOnly reports, without changing anything, whether a file or folder belongs to the current user and no one else can write it.
func OwnerOnly(path string) bool { return Private(path) }

// mine reports whether a file or folder, by its system data (FileInfo.Sys) and permission bits, belongs to the current user and no one
// else can write it (no group or other write bit).
func mine(_ string, sys any, perm uint32) bool {
	stat, ok := sys.(*syscall.Stat_t)
	return ok && int(stat.Uid) == syscall.Getuid() && perm&0o022 == 0
}
"""

OWNER_WINDOWS_GO = """%(banner)s
//go:build windows

package native

import (
	"syscall"
	"unsafe"
)

// The Windows security calls of advapi32 (the standard library's syscall package loads them; no other module is needed).
var (
	advapi32                 = syscall.NewLazyDLL("advapi32.dll")
	procGetNamedSecurityInfo = advapi32.NewProc("GetNamedSecurityInfoW")
	procSetNamedSecurityInfo = advapi32.NewProc("SetNamedSecurityInfoW")
	procInitializeAcl        = advapi32.NewProc("InitializeAcl")
	procAddAccessAllowedAce  = advapi32.NewProc("AddAccessAllowedAceEx")
)

const (
	seFileObject           = 1          // SE_FILE_OBJECT
	ownerSecurityInfo      = 0x1        // OWNER_SECURITY_INFORMATION
	daclSecurityInfo       = 0x4        // DACL_SECURITY_INFORMATION
	protectedDaclInfo      = 0x80000000 // PROTECTED_DACL_SECURITY_INFORMATION: nothing inherited from the parent
	aclRevision            = 2          // ACL_REVISION
	inheritToFilesFolders  = 0x3        // OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
	fileAllAccess          = 0x1F01FF   // FILE_ALL_ACCESS
	accessAllowedAceType   = 0          // ACCESS_ALLOWED_ACE_TYPE
	accessDeniedAceType    = 1          // ACCESS_DENIED_ACE_TYPE
	ownerOnlyAclBufferSize = 256
)

// UserTag names the user's own folder in the temporary directory: the security identifier that owns this process's new files (the
// token's default owner), "" when it cannot be read (then no folder passes mine: an unreadable owner never matches, and a lock for ""
// fails, so nothing is extracted).
func UserTag() string { return processOwner() }

// OwnerOnly reports, without changing anything, whether a file or folder belongs to this process's owner and its access list allows only
// that owner.
func OwnerOnly(path string) bool {
	found, onlyOwner := security(path)
	return found == processOwner() && onlyOwner
}

// processOwner is the SID string of the token's default owner: the owner of every file and folder this process creates.
func processOwner() string {
	token, err := syscall.OpenCurrentProcessToken()
	if err != nil {
		return ""
	}
	defer token.Close()
	buffer := make([]byte, 512)
	var size uint32
	if syscall.GetTokenInformation(token, syscall.TokenOwner, &buffer[0], uint32(len(buffer)), &size) != nil {
		return ""
	}
	sid, _ := (*(**syscall.SID)(unsafe.Pointer(&buffer[0]))).String()
	return sid
}

// mine reports whether a file or folder belongs to this process's owner and its access list allows only that owner. Windows folders
// carry access lists, not modes: one created in a shared temporary directory (C:\\Windows\\Temp) inherits entries that let any user add
// files, so a file or folder the owner has is first locked to the owner alone (a protected list with one entry, inherited by what is
// created inside); one another user owns is refused and left alone.
func mine(path string, _ any, _ uint32) bool {
	owner := processOwner()
	found, onlyOwner := security(path)
	return found == owner && (onlyOwner || lock(path, owner))
}

// security is the owner SID of the path and whether its access list allows no one but that owner (deny entries are fine; a missing list
// allows everyone).
func security(path string) (string, bool) {
	name, err := syscall.UTF16PtrFromString(path)
	if err != nil {
		return "", false
	}
	var owner *syscall.SID
	var acl unsafe.Pointer
	var descriptor uintptr
	status, _, _ := procGetNamedSecurityInfo.Call(uintptr(unsafe.Pointer(name)), seFileObject, ownerSecurityInfo|daclSecurityInfo,
		uintptr(unsafe.Pointer(&owner)), 0, uintptr(unsafe.Pointer(&acl)), 0, uintptr(unsafe.Pointer(&descriptor)))
	if status != 0 {
		return "", false
	}
	defer syscall.LocalFree(syscall.Handle(descriptor))
	text, _ := owner.String()
	return text, acl != nil && onlyAllows(acl, text)
}

// onlyAllows reports whether every entry of the access list at acl is a deny entry or allows the SID text and no one else.
func onlyAllows(acl unsafe.Pointer, sid string) bool {
	count := int(*(*uint16)(unsafe.Add(acl, 4)))
	entry := unsafe.Add(acl, 8)
	for index := 0; index < count; index++ {
		if !allowsOnly(entry, sid) {
			return false
		}
		entry = unsafe.Add(entry, *(*uint16)(unsafe.Add(entry, 2)))
	}
	return true
}

// allowsOnly reports whether one access-list entry is a deny entry or an allow entry for the SID text (ACE header, mask, then the SID).
func allowsOnly(entry unsafe.Pointer, sid string) bool {
	kind := *(*byte)(entry)
	text, _ := (*syscall.SID)(unsafe.Add(entry, 8)).String()
	return kind == accessDeniedAceType || (kind == accessAllowedAceType && text == sid)
}

// lock replaces the access list of a path the owner has with one entry, full access for the owner, inherited by files and folders inside
// and not by the parent's entries; it reports whether the path now passes.
func lock(path, owner string) bool {
	sid, err := syscall.StringToSid(owner)
	name, nameErr := syscall.UTF16PtrFromString(path)
	if err != nil || nameErr != nil {
		return false
	}
	acl := make([]byte, ownerOnlyAclBufferSize)
	procInitializeAcl.Call(uintptr(unsafe.Pointer(&acl[0])), uintptr(len(acl)), aclRevision)
	procAddAccessAllowedAce.Call(uintptr(unsafe.Pointer(&acl[0])), aclRevision, inheritToFilesFolders, fileAllAccess, uintptr(unsafe.Pointer(sid)))
	procSetNamedSecurityInfo.Call(uintptr(unsafe.Pointer(name)), seFileObject, daclSecurityInfo|protectedDaclInfo, 0, 0, uintptr(unsafe.Pointer(&acl[0])), 0)
	found, onlyOwner := security(path)
	return found == owner && onlyOwner
}
"""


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
    out["internal/native/owner_unix.go"] = OWNER_UNIX_GO % {"banner": banner}
    out["internal/native/owner_windows.go"] = OWNER_WINDOWS_GO % {"banner": banner}
    return out

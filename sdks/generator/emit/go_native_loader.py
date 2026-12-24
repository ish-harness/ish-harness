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

// mustBeFile answers the configured library: an existing file named by an absolute path (a relative one would be read from the current
// folder).
func mustBeFile(path string) (string, *Failure) {
	if info, err := os.Stat(path); err != nil || !info.Mode().IsRegular() || !filepath.IsAbs(path) {
		return "", hostError("library_not_found", nil, map[string]any{"path": path})
	}
	return path, nil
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

// ExtractBytes writes the library bytes under the user's cache base (CacheBase) and answers the path of the file to load. The loader
// shares that base with the core, so it is checked and never changed. A cache base that cannot be used (a read-only home, a folder others
// can write, another user's folder, a link) is left as it is and the bytes go under the user's own folder in the temporary directory
// (TemporaryBase); when that fails too, the failure is the cache base's.
func ExtractBytes(name string, data []byte) (string, error) {
	user := UserTag()
	path, err := ExtractBytesIn(CacheBase(os.Getenv, runtime.GOOS, os.TempDir(), user), true, name, data)
	if err != nil {
		if fallback, again := ExtractBytesIn(TemporaryBase(os.TempDir(), user), false, name, data); again == nil {
			return fallback, nil
		}
	}
	return path, err
}

// ExtractBytesIn writes the library bytes to <base>/native/<abi>-<sha256>/<name> (targets/native_library.py EXTRACTION): the path
// depends only on the content, so every process and every call gets the same file and nothing is created per process. Every folder on
// the path from the base down, and the file, must be a real folder or file (a symbolic link, a Windows junction or any other reparse
// point is refused before its owner is read) owned by the current user that no other user can write, or the extraction is refused
// (library_load_failed), because another local user who controls a folder on the path could swap the file before it is loaded.
//
// shared says the base is one the loader shares with the core (the cache base): it is created when missing and checked, and its mode or
// access list is never changed (owned). A base that is the loader's alone (the temporary base) and the native and <abi>-<sha256> folders
// are created owner-only (0700) and, on Windows, locked to the owner when their access list allows anyone else (mine).
//
// The sha256 of the bytes is computed once, for the folder name. A file already there is reused when its bytes equal the bundled bytes (a
// loaded Windows DLL can be neither replaced nor deleted); a missing, damaged or foreign one is written to a temporary file (0600) and
// renamed into place (concurrent processes are safe: a lost race finds the same bytes already there). The answer is the file whose
// bytes were compared last, in a folder only this user can change.
func ExtractBytesIn(base string, shared bool, name string, data []byte) (string, error) {
	sum := sha256.Sum256(data)
	native := filepath.Join(base, "%(folder)s")
	directory := filepath.Join(native, strconv.Itoa(AbiMajor)+"."+strconv.Itoa(AbiMinor)+"-"+hex.EncodeToString(sum[:]))
	if err := ownFolder(base, shared); err != nil {
		return "", err
	}
	if err := privateFolders(native, directory); err != nil {
		return "", err
	}
	library := filepath.Join(directory, name)
	if err := placed(directory, library, data); err != nil {
		return "", err
	}
	return library, nil
}

// privateFolders creates and checks folders that are the loader's alone.
func privateFolders(folders ...string) error {
	for _, folder := range folders {
		if err := ownFolder(folder, false); err != nil {
			return err
		}
	}
	return nil
}

// ownFolder creates the folder (and any missing parent) owner-only and checks it is a real folder of the current user that no one else can
// write (passes). The folder it is in is checked first (encloses): in one where another user can swap it, nothing is created. That one is
// read through a link: what counts is the folder the other is made in. The folder itself is not (Lstat), which reports a symbolic link, a
// Windows junction and every other reparse point as something that is not a folder: each is refused here, before its owner or access list
// is read through it and before anything is written to it.
func ownFolder(folder string, shared bool) error {
	enclosing := func(parent string, info os.FileInfo) bool { return encloses(parent, info.Sys()) }
	if err := privateFolder(filepath.Dir(folder), os.Stat, enclosing); err != nil {
		return err
	}
	return privateFolder(folder, os.Lstat, func(own string, info os.FileInfo) bool {
		return passes(shared, own, info.Sys(), uint32(info.Mode().Perm()))
	})
}

// privateFolder creates the folder (and any missing parent) owner-only; library_load_failed naming it when it cannot be made, is no folder
// or fails the check.
func privateFolder(folder string, read func(string) (os.FileInfo, error), check func(string, os.FileInfo) bool) error {
	made := os.MkdirAll(folder, 0o700)
	info, err := read(folder)
	if err = errors.Join(made, err); err != nil || !info.IsDir() || !check(folder, info) {
		return hostError("library_load_failed", err, map[string]any{"path": folder})
	}
	return nil
}

// passes is the check of a folder: owned for one the loader shares (nothing is changed), mine for one that is the loader's alone.
func passes(shared bool, folder string, sys any, perm uint32) bool {
	if shared {
		return owned(folder, sys, perm)
	}
	return mine(folder, sys, perm)
}

// placed makes the library the bundled copy, verified: a missing, damaged or foreign file is replaced first. Only the holder of the
// lock beside the folder (<folder>.lock) changes the file, one process at a time: without it, processes that start together replace
// each other's copy, and on Windows one that reads the copy while another replaces it is refused the file.
func placed(directory, library string, data []byte) error {
	if verified(library, data) {
		return nil
	}
	unlock, err := lockFile(directory + ".lock")
	if err != nil {
		return hostError("library_load_failed", err, map[string]any{"path": directory + ".lock"})
	}
	defer unlock()
	// Another process may have placed it meanwhile.
	if verified(library, data) {
		return nil
	}
	if err := publish(directory, library, data); err != nil {
		return err
	}
	if !verified(library, data) {
		return hostError("library_load_failed", nil, map[string]any{"path": library})
	}
	return nil
}

// verified reports whether the library is a regular file of the current user that no one else can write and whose bytes are the bundled
// bytes (compared, not hashed again: the one sha256 of a start is the folder name's).
func verified(library string, data []byte) bool {
	info, err := os.Lstat(library)
	if err != nil || !info.Mode().IsRegular() || !mine(library, info.Sys(), uint32(info.Mode().Perm())) {
		return false
	}
	content, err := os.ReadFile(library)
	return same(content, err, data)
}

// same reports whether the file was read and holds exactly the bundled bytes.
func same(content []byte, err error, data []byte) bool {
	return err == nil && bytes.Equal(content, data)
}

// Private reports whether a file or folder (not a link) passes the extraction's check: it belongs to the current user and no one else
// can change it (owner_unix.go, owner_windows.go: mine).
func Private(path string) bool {
	info, err := os.Lstat(path)
	return err == nil && mine(path, info.Sys(), uint32(info.Mode().Perm()))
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
	return secondStep()
}

// secondStep is the lookup's second step: the bundled library, or library_not_found naming the platform file.
func secondStep() (string, *Failure) {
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
    text = TEMPLATE % {"banner": banner, "comment": lib.comment("//"), "env": lib.ENV, "folder": lib.EXTRACTION_FOLDER, "trim": json.dumps(lib.TRIM), "major": abi["major"], "minor": abi["minor"], "files": files,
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
	"os"
	"slices"
	"strconv"
	"syscall"
)

// lockFile takes the exclusive lock of the file at path (made owner-only when it is not there), waiting while another holds it;
// unlock releases it. A process that ends releases its locks.
func lockFile(path string) (unlock func(), err error) {
	file, err := os.OpenFile(path, os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		return nil, err
	}
	for {
		err = syscall.Flock(int(file.Fd()), syscall.LOCK_EX)
		if err != syscall.EINTR {
			break
		}
	}
	if err != nil {
		file.Close()
		return nil, err
	}
	return func() { file.Close() }, nil
}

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

// owned is the check of a folder the loader shares with the core. With Unix modes it is mine: neither ever changes a mode.
func owned(path string, sys any, perm uint32) bool { return mine(path, sys, perm) }

// encloses reports whether no other user can swap what the current user has in a folder, by the folder's system data: it belongs to the
// current user or root, and has the sticky bit (/tmp) or no group or other write bit. A sticky folder's owner can still rename what is in it.
func encloses(_ string, sys any) bool {
	stat, ok := sys.(*syscall.Stat_t)
	return ok && slices.Contains([]int{syscall.Getuid(), 0}, int(stat.Uid)) && (uint32(stat.Mode)&syscall.S_ISVTX != 0 || stat.Mode&0o022 == 0)
}
"""

OWNER_WINDOWS_GO = """%(banner)s
//go:build windows

package native

import (
	"os"
	"slices"
	"strings"
	"syscall"
	"unsafe"
)

// lockFile takes the exclusive lock of the file at path (made when it is not there), waiting while another holds it; unlock releases
// it. A process that ends releases its locks.
func lockFile(path string) (unlock func(), err error) {
	file, err := os.OpenFile(path, os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		return nil, err
	}
	const exclusive = 0x2 // LOCKFILE_EXCLUSIVE_LOCK
	var whole syscall.Overlapped
	locked, _, failure := procLockFileEx.Call(file.Fd(), exclusive, 0, 1, 0, uintptr(unsafe.Pointer(&whole)))
	if locked == 0 {
		file.Close()
		return nil, failure
	}
	return func() {
		procUnlockFileEx.Call(file.Fd(), 0, 1, 0, uintptr(unsafe.Pointer(&whole)))
		file.Close()
	}, nil
}

var (
	kernel32         = syscall.NewLazyDLL("kernel32.dll")
	procLockFileEx   = kernel32.NewProc("LockFileEx")
	procUnlockFileEx = kernel32.NewProc("UnlockFileEx")
)

// The Windows security calls of advapi32 (the standard library's syscall package loads them; no other module is needed).
var (
	advapi32                 = syscall.NewLazyDLL("advapi32.dll")
	procGetNamedSecurityInfo = advapi32.NewProc("GetNamedSecurityInfoW")
	procSetNamedSecurityInfo = advapi32.NewProc("SetNamedSecurityInfoW")
	procInitializeAcl        = advapi32.NewProc("InitializeAcl")
	procAddAccessAllowedAce  = advapi32.NewProc("AddAccessAllowedAceEx")
	procGetWindowsDirectory  = syscall.NewLazyDLL("kernel32.dll").NewProc("GetSystemWindowsDirectoryW")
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
	inheritOnlyAce         = 0x8        // INHERIT_ONLY_ACE: the entry is for what is created inside, not for the folder
	swapRights             = %(swap)s // FILE_DELETE_CHILD | DELETE | WRITE_DAC | WRITE_OWNER | GENERIC_ALL
	ownerOnlyAclBufferSize = 256
	unknownEntry           = "?" // stands for an access-list entry that is neither a plain allow nor a deny entry: no SID is spelled so
)

// systemAccounts are the accounts a folder the loader shares may allow besides its owner and its user: the operating system's own (SYSTEM and the
// Administrators group), which can take any folder anyway.
var systemAccounts = []string{%(system)s}

// enclosingAccounts are the accounts that may be able to swap what is in the folder a base is made in, besides its owner and its user: the
// system's own and TrustedInstaller.
var enclosingAccounts = []string{%(enclosing)s}

// UserTag names the user's own folder in the temporary directory: the security identifier that owns this process's new files (the
// token's default owner), "" when it cannot be read (then no folder passes mine: an unreadable owner never matches, and a lock for ""
// fails, so nothing is extracted).
func UserTag() string { return processOwner() }

// OwnerOnly reports, without changing anything, whether a file or folder belongs to this process's owner and its access list allows only
// that owner.
func OwnerOnly(path string) bool {
	owner := processOwner()
	found, allowed, listed, _ := security(path, allowedSid)
	return listed && found == owner && within(allowed, []string{owner})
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

// mine reports whether a file or folder that is the loader's alone belongs to this process's owner and its access list allows only that
// owner. Windows folders carry access lists, not modes: one created in a shared temporary directory (C:\\Windows\\Temp) inherits entries
// that let any user add files, so a file or folder the owner has is first locked to the owner alone (a protected list with one entry,
// inherited by what is created inside); one another user owns is refused and left alone.
func mine(path string, _ any, _ uint32) bool {
	owner := processOwner()
	found, allowed, listed, _ := security(path, allowedSid)
	return found == owner && ((listed && within(allowed, []string{owner})) || lock(path, owner))
}

// owned reports, without changing anything, whether a folder the loader shares with the core belongs to this process's owner and its
// access list allows only that owner, the account the process runs as and the operating system's own accounts (systemAccounts). The
// list is never rewritten: the core's supervisor cache lives in the same folder.
func owned(path string, _ any, _ uint32) bool {
	owner := processOwner()
	found, allowed, listed, _ := security(path, allowedSid)
	return listed && found == owner && within(allowed, append([]string{owner, processUser(owner)}, systemAccounts...))
}

// encloses reports whether no other user can swap what the current user has in a folder: it belongs to the user or the system's own accounts,
// and its access list gives no one else a right of swapRights. A junction is followed: what counts is the folder the base is made in. A list
// that cannot be read refuses the folder, but for the system's temporary folder, whose list an ordinary user may not read.
func encloses(path string, _ any) bool {
	owner := processOwner()
	accounts := append([]string{owner, processUser(owner)}, enclosingAccounts...)
	found, swappers, listed, status := security(path, swapperSid)
	if status != 0 {
		return systemTemporary(path)
	}
	return listed && slices.Contains(accounts, found) && within(swappers, accounts)
}

// systemTemporary reports whether the path is Temp in the Windows folder.
func systemTemporary(path string) bool {
	buffer := make([]uint16, syscall.MAX_PATH)
	length, _, _ := procGetWindowsDirectory.Call(uintptr(unsafe.Pointer(&buffer[0])), uintptr(len(buffer)))
	return length > 0 && int(length) < len(buffer) && strings.EqualFold(path, syscall.UTF16ToString(buffer)+`\\Temp`)
}

// processUser is the SID string of the account this process runs as (owner when it cannot be read: no further account is allowed then).
func processUser(owner string) string {
	token, err := syscall.OpenCurrentProcessToken()
	if err != nil {
		return owner
	}
	defer token.Close()
	user, err := token.GetTokenUser()
	if err != nil {
		return owner
	}
	sid, _ := user.User.Sid.String()
	return sid
}

// security is the owner SID of the path ("" when it cannot be read), the SIDs sids answers for the entries of its access list, whether it has
// a list at all (a missing list allows everyone), and the error code when it cannot be read (0 when it was). GetNamedSecurityInfoW opens the path by name and would follow a junction: ownFolder and
// verified have already refused every reparse point, and encloses means the folder behind it.
func security(path string, sids func(unsafe.Pointer) []string) (string, []string, bool, uintptr) {
	name, err := syscall.UTF16PtrFromString(path)
	if err != nil {
		return "", nil, false, uintptr(syscall.EINVAL)
	}
	var owner *syscall.SID
	var acl unsafe.Pointer
	var descriptor uintptr
	status, _, _ := procGetNamedSecurityInfo.Call(uintptr(unsafe.Pointer(name)), seFileObject, ownerSecurityInfo|daclSecurityInfo,
		uintptr(unsafe.Pointer(&owner)), 0, uintptr(unsafe.Pointer(&acl)), 0, uintptr(unsafe.Pointer(&descriptor)))
	if status != 0 {
		return "", nil, false, status
	}
	defer syscall.LocalFree(syscall.Handle(descriptor))
	text, _ := owner.String()
	if acl == nil {
		return text, nil, false, status
	}
	return text, allowedBy(acl, sids), true, status
}

// allowedBy lists the SIDs sids answers for each entry of the access list at acl.
func allowedBy(acl unsafe.Pointer, sids func(unsafe.Pointer) []string) []string {
	count := int(*(*uint16)(unsafe.Add(acl, 4)))
	entry := unsafe.Add(acl, 8)
	var allowed []string
	for index := 0; index < count; index++ {
		allowed = append(allowed, sids(entry)...)
		entry = unsafe.Add(entry, *(*uint16)(unsafe.Add(entry, 2)))
	}
	return allowed
}

// allowedSid is who one access-list entry allows (ACE header, mask, then the SID): no one for a deny entry, the SID of an allow entry,
// and unknownEntry for any other kind of entry, which is no account's SID, so a list that holds one never passes.
func allowedSid(entry unsafe.Pointer) []string {
	switch *(*byte)(entry) {
	case accessDeniedAceType:
		return nil
	case accessAllowedAceType:
		text, _ := (*syscall.SID)(unsafe.Add(entry, 8)).String()
		return []string{text}
	}
	return []string{unknownEntry}
}

// swapperSid is allowedSid for an entry that applies to the folder itself and gives a right of swapRights, no one for any other.
func swapperSid(entry unsafe.Pointer) []string {
	if *(*byte)(unsafe.Add(entry, 1))&inheritOnlyAce != 0 || *(*uint32)(unsafe.Add(entry, 4))&swapRights == 0 {
		return nil
	}
	return allowedSid(entry)
}

// ownerRights is OWNER RIGHTS: an entry for it gives the owner of the path its rights and no one else. Every caller checks the owner apart.
const ownerRights = %(owner_rights)s

// within reports whether every SID the list allows is one of accounts, or ownerRights.
func within(allowed, accounts []string) bool {
	for _, sid := range allowed {
		if sid != ownerRights && !slices.Contains(accounts, sid) {
			return false
		}
	}
	return true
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
	return OwnerOnly(path)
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
    out["internal/native/owner_windows.go"] = OWNER_WINDOWS_GO % {"banner": banner, "system": ", ".join(json.dumps(sid) for sid in lib.WINDOWS_SYSTEM_ACCOUNTS),
                                                                    "enclosing": ", ".join(json.dumps(sid) for sid in lib.WINDOWS_ENCLOSING_ACCOUNTS), "swap": f"{lib.WINDOWS_SWAP_RIGHTS:#x}",
                                                                    "owner_rights": json.dumps(lib.WINDOWS_OWNER_RIGHTS)}
    return out

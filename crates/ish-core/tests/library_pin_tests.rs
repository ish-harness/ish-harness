//! A host may unload libish_core (koffi does, at every Node.js environment teardown) while Rust
//! threads it started still run; on Windows that unmapped the DLL under them and crashed the
//! exiting process with 0xC0000005. Once a host has called in, unloading must leave the library
//! mapped. The test loads the cdylib Cargo built next to this test binary, the way a host does.

use std::ffi::c_void;
use std::path::PathBuf;

fn cdylib() -> PathBuf {
    let name = if cfg!(windows) {
        "ish_core.dll"
    } else if cfg!(target_os = "macos") {
        "libish_core.dylib"
    } else {
        "libish_core.so"
    };
    // `cargo test` links tests against the rlib and need not build the cdylib, so build it when it is
    // missing (Cargo has released its build lock by the time tests run), then look for it under the
    // test binary's ancestors and their deps/ directories.
    let exe = std::env::current_exe().expect("test binary path");
    let find = || {
        exe.ancestors()
            .skip(1)
            .flat_map(|dir| [dir.join(name), dir.join("deps").join(name)])
            .find(|path| path.exists())
    };
    if let Some(path) = find() {
        return path;
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut build = std::process::Command::new(cargo);
    build.args(["build", "-p", "ish-core", "--lib"]);
    if !cfg!(debug_assertions) {
        build.arg("--release");
    }
    let status = build.status().expect("run cargo build for the cdylib");
    assert!(status.success(), "cargo build -p ish-core --lib failed");
    find().unwrap_or_else(|| {
        panic!(
            "{name} was not built in any directory above {}",
            exe.display()
        )
    })
}

#[cfg(unix)]
mod os {
    use super::c_void;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    pub fn load(path: &std::path::Path, flags: i32) -> *mut c_void {
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        unsafe { libc::dlopen(path.as_ptr(), flags) }
    }
    pub fn open(path: &std::path::Path) -> *mut c_void {
        load(path, libc::RTLD_NOW | libc::RTLD_LOCAL)
    }
    pub fn symbol(module: *mut c_void, name: &str) -> *mut c_void {
        let name = CString::new(name).unwrap();
        unsafe { libc::dlsym(module, name.as_ptr()) }
    }
    pub fn close(module: *mut c_void) {
        unsafe { libc::dlclose(module) };
    }
    pub fn still_loaded(path: &std::path::Path) -> bool {
        !load(path, libc::RTLD_NOW | libc::RTLD_NOLOAD).is_null()
    }
}

#[cfg(windows)]
mod os {
    use super::c_void;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }
    fn wide(path: &std::path::Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }
    pub fn open(path: &std::path::Path) -> *mut c_void {
        unsafe { LoadLibraryW(wide(path).as_ptr()) }
    }
    pub fn symbol(module: *mut c_void, name: &str) -> *mut c_void {
        let name = format!("{name}\0");
        unsafe { GetProcAddress(module, name.as_ptr()) }
    }
    pub fn close(module: *mut c_void) {
        unsafe { FreeLibrary(module) };
    }
    pub fn still_loaded(path: &std::path::Path) -> bool {
        !unsafe { GetModuleHandleW(wide(path).as_ptr()) }.is_null()
    }
}

#[test]
fn a_host_unloading_the_library_after_calling_in_leaves_it_mapped() {
    let path = cdylib();
    let module = os::open(&path);
    assert!(!module.is_null(), "could not load {}", path.display());
    let version = os::symbol(module, "ish_ffi_abi_version");
    assert!(!version.is_null(), "ish_ffi_abi_version is not exported");
    // SAFETY: the export's C signature is `uint32_t ish_ffi_abi_version(void)`.
    let version: extern "C" fn() -> u32 = unsafe { std::mem::transmute(version) };
    assert_eq!(version() >> 16, ish_data_plane::abi::C_ABI_VERSION >> 16);
    // What koffi does at environment teardown: release every reference it took.
    os::close(module);
    assert!(
        os::still_loaded(&path),
        "{} was unmapped while Rust threads may still run in it",
        path.display()
    );
}

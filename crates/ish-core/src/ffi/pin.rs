//! Keeps libish_core mapped for the rest of the process once a host has called into it.
//!
//! Rust threads outlive every native call: the shared Tokio runtime's workers, the WASI epoch
//! ticker (a thread that wakes every 5 ms for the life of the process), detached host-callback
//! threads. A host that unloads the library while one of them exists unmaps code that thread is
//! about to execute. Hosts do unload it: koffi (the TypeScript SDK) `dlclose`s / `FreeLibrary`s
//! every library it loaded when a Node.js environment is torn down, which happens at every process
//! exit and worker termination. glibc and dyld keep an image with live thread-local destructors
//! mapped, but Windows unmaps a DLL as soon as its reference count reaches zero, so a thread that
//! woke in the gap before `ExitProcess` crashed the exiting process with an access violation
//! (0xC0000005). Pinning makes every unload request a no-op.

use std::collections::VecDeque;
use std::sync::Once;

/// Pin the image that contains this code so no `dlclose`/`FreeLibrary` can unmap it. Idempotent
/// and cheap after the first call; a failure leaves the library as it was.
pub(crate) fn pin_library() {
    static PIN: Once = Once::new();
    PIN.call_once(|| {
        // SAFETY: the address is a function of this image; the OS calls only read it.
        let _ = unsafe { pin_image_containing(pin_library as *const std::ffi::c_void) };
    });
}

/// Pin the image a host callback lives in: Rust threads call it, and are still on their way out of
/// it after the host has answered. koffi's trampolines are in its addon, which Node.js unloads with
/// the last environment that loaded it, such as a worker thread that ends right after its call.
pub(crate) fn pin_callback(callback: super::IshCompletionCallback) {
    static PINNED: parking_lot::Mutex<Recent> = parking_lot::Mutex::new(Recent(VecDeque::new()));
    let address = callback as *const std::ffi::c_void;
    if PINNED.lock().is_new(address as usize) {
        // SAFETY: as above; an address in no image (a runtime-made stub) is left alone.
        let _ = unsafe { pin_image_containing(address) };
    }
}

/// The callbacks whose images were pinned last. A process has a few (one per environment of a host that loaded the library), and a
/// host that makes a new stub for each call only forgets the older ones: pinning again is harmless.
struct Recent(VecDeque<usize>);

impl Recent {
    const KEPT: usize = 16;

    fn is_new(&mut self, address: usize) -> bool {
        let new = !self.0.contains(&address);
        if new {
            self.0.truncate(Self::KEPT - 1);
            self.0.push_front(address);
        }
        new
    }
}

#[cfg(test)]
#[test]
fn callbacks_that_take_turns_are_pinned_once_each() {
    let mut recent = Recent(VecDeque::new());
    let pins = [1, 2, 3, 1, 2, 3, 1, 2].map(|address| recent.is_new(address));
    assert_eq!(pins, [true, true, true, false, false, false, false, false]);
    assert!((10..100).all(|stub| recent.is_new(stub)));
    assert_eq!(recent.0.len(), Recent::KEPT);
}

#[cfg(windows)]
unsafe fn pin_image_containing(address: *const std::ffi::c_void) -> bool {
    const GET_MODULE_HANDLE_EX_FLAG_PIN: u32 = 0x1;
    const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x4;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleExW(
            flags: u32,
            module_name: *const u16,
            module: *mut *mut std::ffi::c_void,
        ) -> i32;
    }
    let mut module = std::ptr::null_mut();
    GetModuleHandleExW(
        GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
        address.cast(),
        &mut module,
    ) != 0
}

#[cfg(unix)]
unsafe fn pin_image_containing(address: *const std::ffi::c_void) -> bool {
    let mut info: libc::Dl_info = std::mem::zeroed();
    if libc::dladdr(address, &mut info) == 0 || info.dli_fname.is_null() {
        return false;
    }
    // RTLD_NOLOAD takes one more reference on the image already loaded, never a second copy, and
    // RTLD_NODELETE keeps it mapped after its last dlclose. The handle is deliberately leaked.
    !libc::dlopen(
        info.dli_fname,
        libc::RTLD_NOW | libc::RTLD_NOLOAD | libc::RTLD_NODELETE,
    )
    .is_null()
}

#[cfg(not(any(unix, windows)))]
unsafe fn pin_image_containing(_: *const std::ffi::c_void) -> bool {
    false
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use super::super::*;
    use std::ffi::{c_void, CStr, CString};

    unsafe fn load(path: &CStr, flags: i32) -> *mut c_void {
        libc::dlopen(path.as_ptr(), libc::RTLD_NOW | flags)
    }

    /// Whether the image at `path` is mapped after `call` was given a function of it as a host callback and the host unloaded it.
    fn stays_mapped(path: &CStr, call: impl FnOnce(IshCompletionCallback)) -> bool {
        unsafe {
            let image = load(path, 0);
            assert!(!image.is_null(), "{path:?} does not load");
            let function = libc::dlsym(image, c"__ctype_get_mb_cur_max".as_ptr());
            assert!(!function.is_null());
            // Never called: it only is an address in that image.
            call(std::mem::transmute::<*mut c_void, IshCompletionCallback>(
                function,
            ));
            libc::dlclose(image);
            let left = load(path, libc::RTLD_NOLOAD);
            if !left.is_null() {
                libc::dlclose(left);
            }
            !left.is_null()
        }
    }

    /// The image of a host's `notify` is still mapped after the host unloads it, whichever entry point was given it.
    #[test]
    fn the_image_of_a_host_callback_stays_mapped() {
        // A small library of glibc no process has loaded, one copy (an image of its own) per case.
        let system = [
            "/lib/x86_64-linux-gnu",
            "/lib/aarch64-linux-gnu",
            "/lib64",
            "/usr/lib",
        ]
        .iter()
        .map(|folder| std::path::Path::new(folder).join("libBrokenLocale.so.1"))
        .find(|path| path.exists())
        .expect("glibc's libBrokenLocale.so.1");
        let folder = tempfile::tempdir().unwrap();
        let copy = |name: &str| {
            let path = folder.path().join(name);
            std::fs::copy(&system, &path).unwrap();
            CString::new(path.to_str().unwrap()).unwrap()
        };
        assert!(
            !stays_mapped(&copy("unpinned.so"), |_| ()),
            "an image nobody pinned stays: this test proves nothing"
        );
        assert!(stays_mapped(&copy("spawned.so"), |notify| {
            let status = unsafe {
                ish_ffi_spawn_completion(
                    c"no_such_entry".as_ptr(),
                    c"{}".as_ptr(),
                    None,
                    Some(notify),
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                )
            };
            assert_eq!(status, 1);
        }));
        assert!(stays_mapped(&copy("watched.so"), |notify| {
            let pump = pump::ish_ffi_pump_create();
            assert_eq!(
                pump::ish_ffi_pump_watch(pump, Some(notify), std::ptr::null_mut()),
                0
            );
            assert_eq!(pump::ish_ffi_pump_release(pump), 0);
        }));
    }
}

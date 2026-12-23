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

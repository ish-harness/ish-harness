//! What the library offers Node.js itself: the wake-up of an event loop whose sessions are routed to
//! a pump, as a Node-API module of this library.
//!
//! A C callback made with koffi must not be called from a thread of Rust that can outlive the
//! environment it was made in (the main thread's or a worker's): Node unloads koffi when a worker
//! ends or is terminated, under any thread that is inside such a callback, and no JavaScript runs
//! first that could stop it. A thread-safe function is made for this: calling it never waits for the
//! event loop, and Node ends it with its environment. So a JavaScript host gives Rust no callback at
//! all. Its sessions name [`pump::ended`] and are always routed to the host's pump, and `watch` has
//! the event loop call a function when that pump holds something.
//!
//! `process.dlopen` of the library answers `{ notify, watch(pump, wake) }`: `notify` is the address of
//! [`pump::ended`]. The Node-API symbols are looked up in the running process, so the library needs
//! none of them where no Node loads it.

use super::pump;
use parking_lot::Mutex;
use std::ffi::{c_char, c_void, CStr};
use std::sync::{Arc, OnceLock};

type Env = *mut c_void;
type Handle = *mut c_void;
type Waker = *mut c_void;
type Status = i32;

const OK: Status = 0;
const QUEUE_FULL: Status = 15;
const CLOSING: Status = 16;
/// `NAPI_AUTO_LENGTH`.
const AUTO_LENGTH: usize = usize::MAX;
/// `napi_tsfn_nonblocking` and `napi_tsfn_release`.
const NONBLOCKING: i32 = 0;
const RELEASE: i32 = 0;

type Callback = unsafe extern "C" fn(Env, *mut c_void) -> Handle;
type Finalize = unsafe extern "C" fn(Env, *mut c_void, *mut c_void);

macro_rules! node_api {
    ($($name:ident($($arg:ty),*);)*) => {
        /// The functions of Node-API this module uses, by their C names.
        #[allow(non_snake_case)]
        struct NodeApi { $($name: unsafe extern "C" fn($($arg),*) -> Status,)* }

        impl NodeApi {
            fn load() -> Option<Self> {
                Some(Self { $($name: {
                    let symbol = symbol(concat!(stringify!($name), "\0"))?;
                    // SAFETY: the process's function of this name has this signature (Node-API is ABI-stable).
                    unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) -> Status>(symbol) }
                },)* })
            }

            /// Functions that do nothing and succeed.
            #[cfg(test)]
            fn stubs() -> Self {
                Self { $($name: {
                    unsafe extern "C" fn stub($(_: $arg),*) -> Status { OK }
                    stub
                },)* }
            }
        }
    };
}

node_api! {
    napi_create_bigint_uint64(Env, u64, *mut Handle);
    napi_create_function(Env, *const c_char, usize, Callback, *mut c_void, *mut Handle);
    napi_create_string_utf8(Env, *const c_char, usize, *mut Handle);
    napi_create_threadsafe_function(Env, Handle, Handle, Handle, usize, usize, *mut c_void, Option<Finalize>, *mut c_void, *mut c_void, *mut Waker);
    napi_call_threadsafe_function(Waker, *mut c_void, i32);
    napi_release_threadsafe_function(Waker, i32);
    napi_unref_threadsafe_function(Env, Waker);
    napi_get_cb_info(Env, *mut c_void, *mut usize, *mut Handle, *mut Handle, *mut *mut c_void);
    napi_get_value_int64(Env, Handle, *mut i64);
    napi_set_named_property(Env, Handle, *const c_char, Handle);
    napi_throw_error(Env, *const c_char, *const c_char);
}

fn api() -> Option<&'static NodeApi> {
    static API: OnceLock<Option<NodeApi>> = OnceLock::new();
    API.get_or_init(NodeApi::load).as_ref()
}

/// The address of a symbol of the running process; `name` ends with a NUL.
#[cfg(unix)]
fn symbol(name: &str) -> Option<*mut c_void> {
    let name = CStr::from_bytes_with_nul(name.as_bytes()).ok()?;
    // SAFETY: a lookup by a NUL-terminated name.
    let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    (!found.is_null()).then_some(found)
}

/// The address of a symbol of the running program, or of the DLL a host keeps Node in.
#[cfg(windows)]
fn symbol(name: &str) -> Option<*mut c_void> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleA(name: *const c_char) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    let name = CStr::from_bytes_with_nul(name.as_bytes()).ok()?;
    [
        std::ptr::null(),
        c"node.dll".as_ptr(),
        c"libnode.dll".as_ptr(),
    ]
    .into_iter()
    .find_map(|module| {
        // SAFETY: lookups by NUL-terminated names; NULL names the program itself.
        let found = unsafe {
            let module = GetModuleHandleA(module);
            if module.is_null() {
                return None;
            }
            GetProcAddress(module, name.as_ptr())
        };
        (!found.is_null()).then_some(found)
    })
}

#[cfg(not(any(unix, windows)))]
fn symbol(_: &str) -> Option<*mut c_void> {
    None
}

/// The thread-safe function that wakes one event loop, until its environment ends. Node may free it as
/// soon as its finalizer returned, so it is only ever called under this lock, which the finalizer takes.
struct Loop {
    api: &'static NodeApi,
    pump: u64,
    waker: Mutex<Option<WakerRef>>,
}

struct WakerRef(Waker);
// SAFETY: a thread-safe function may be called from any thread.
unsafe impl Send for WakerRef {}

impl Loop {
    /// Have the event loop call its function; `false` once the environment ends. Never waits for the loop:
    /// one wake-up waits in the queue at most, and it drains the pump after everything queued before it.
    fn wake(&self) -> bool {
        let mut waker = self.waker.lock();
        let Some(WakerRef(function)) = *waker else {
            return false;
        };
        // SAFETY: the function is alive while `waker` holds it.
        let status = unsafe {
            (self.api.napi_call_threadsafe_function)(function, std::ptr::null_mut(), NONBLOCKING)
        };
        if status == OK || status == QUEUE_FULL {
            return true;
        }
        // The function is not used again. When the environment closes it, Node counts this thread out itself
        // and the finalizer releases the pump. After any other failure the loop can never be told of what the
        // pump holds, so the pump is released here: its requests fail instead of waiting.
        *waker = None;
        drop(waker);
        if status != CLOSING {
            self.give_up(function);
        }
        false
    }

    /// Nothing will wake the event loop: its function and its pump are released.
    fn give_up(&self, function: Waker) {
        // SAFETY: this side's share of the function, which nothing else gives back once `waker` is empty.
        unsafe { (self.api.napi_release_threadsafe_function)(function, RELEASE) };
        pump::ish_ffi_pump_release(self.pump);
    }

    /// Start the thread that wakes the event loop: 0, or the status [`pump::watch`] failed with. A loop that
    /// cannot be watched loses its pump.
    fn watched(self: &Arc<Self>) -> i32 {
        let watching = Watching(self.clone());
        let status = pump::watch(self.pump, move || watching.wake());
        if status != 0 {
            pump::ish_ffi_pump_release(self.pump);
        }
        status
    }
}

/// What the watching thread holds of its loop. The thread ends with its pump (or never starts), and the
/// function that would wake the loop is then given back: the pumps of streams come and go within one
/// environment.
struct Watching(Arc<Loop>);

impl Watching {
    fn wake(&self) -> bool {
        self.0.wake()
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        // Under the lock, as every call of the function: its finalizer takes it too.
        let mut waker = self.0.waker.lock();
        if let Some(WakerRef(function)) = waker.take() {
            // SAFETY: this side's share of the function, which nothing else gives back once `waker` is empty.
            unsafe { (self.0.api.napi_release_threadsafe_function)(function, RELEASE) };
        }
    }
}

/// A watched pump: what the finalizer of its thread-safe function ends.
struct Watched {
    event_loop: Arc<Loop>,
}

/// The environment ends, by whatever way (`process.exit`, the end of a worker, `worker.terminate()`):
/// nothing calls into it again, and what Rust still asks of its sessions fails instead of waiting.
unsafe extern "C" fn environment_ended(_: Env, data: *mut c_void, _: *mut c_void) {
    pump::guarded((), || {
        let watched = Box::from_raw(data.cast::<Watched>());
        if let Some(WakerRef(function)) = watched.event_loop.waker.lock().take() {
            (watched.event_loop.api.napi_release_threadsafe_function)(function, RELEASE);
        }
        pump::ish_ffi_pump_release(watched.event_loop.pump);
    })
}

/// `watch(pump, wake)`: the event loop calls `wake()` when pump `pump` holds something no blocked thread
/// takes. It does not keep the loop alive. The pump is released with the environment. Answers 0n, or the status
/// of `ish_ffi_spawn_completion` for a thread that could not be started: the pump is then released.
unsafe extern "C" fn watch(env: Env, info: *mut c_void) -> Handle {
    pump::guarded(std::ptr::null_mut(), || {
        let null = std::ptr::null_mut;
        let Some(api) = api() else {
            return null();
        };
        let mut args: [Handle; 2] = [null(), null()];
        let (mut count, mut pump, mut name, mut function) = (args.len(), 0, null(), null());
        let read = (api.napi_get_cb_info)(
            env,
            info,
            &mut count,
            args.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ) == OK
            && (api.napi_get_value_int64)(env, args[0], &mut pump) == OK
            && (api.napi_create_string_utf8)(env, c"ish".as_ptr(), AUTO_LENGTH, &mut name) == OK;
        let pump = pump.unsigned_abs();
        let event_loop = Arc::new(Loop {
            api,
            pump,
            waker: Mutex::new(None),
        });
        let watched = Box::into_raw(Box::new(Watched {
            event_loop: event_loop.clone(),
        }));
        let made = read
            && (api.napi_create_threadsafe_function)(
                env,
                args[1],
                null(),
                name,
                1,
                1,
                watched.cast(),
                Some(environment_ended),
                null(),
                null(),
                &mut function,
            ) == OK;
        if !made {
            drop(Box::from_raw(watched));
            (api.napi_throw_error)(
                env,
                std::ptr::null(),
                c"the pump cannot be watched".as_ptr(),
            );
            return null();
        }
        (api.napi_unref_threadsafe_function)(env, function);
        *event_loop.waker.lock() = Some(WakerRef(function));
        let mut answer = null();
        let status = u64::from(event_loop.watched().unsigned_abs());
        (api.napi_create_bigint_uint64)(env, status, &mut answer);
        answer
    })
}

/// The entry point Node calls in each environment that loads the library as a module (`process.dlopen`).
///
/// # Safety
/// Called by Node with a live environment and the module's `exports` object, which stays empty when Node does
/// not offer the functions this module needs.
#[export_name = "napi_register_module_v1"]
unsafe extern "C" fn register(env: Env, exports: Handle) -> Handle {
    pump::guarded(exports, || {
        let Some(api) = api() else {
            return exports;
        };
        let (mut notify, mut function) = (std::ptr::null_mut(), std::ptr::null_mut());
        let address = pump::ended as super::IshCompletionCallback as usize as u64;
        let _ = (api.napi_create_bigint_uint64)(env, address, &mut notify) == OK
            && (api.napi_set_named_property)(env, exports, c"notify".as_ptr(), notify) == OK
            && (api.napi_create_function)(
                env,
                c"watch".as_ptr(),
                AUTO_LENGTH,
                watch,
                std::ptr::null_mut(),
                &mut function,
            ) == OK
            && (api.napi_set_named_property)(env, exports, c"watch".as_ptr(), function) == OK;
        exports
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static RELEASED: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn released(_: Waker, _: i32) -> Status {
        RELEASED.fetch_add(1, Ordering::SeqCst);
        OK
    }

    fn woken(call: unsafe extern "C" fn(Waker, *mut c_void, i32) -> Status) -> (bool, i32, usize) {
        let before = RELEASED.load(Ordering::SeqCst);
        let mut api = NodeApi::stubs();
        api.napi_call_threadsafe_function = call;
        api.napi_release_threadsafe_function = released;
        let event_loop = Loop {
            api: Box::leak(Box::new(api)),
            pump: pump::ish_ffi_pump_create(),
            waker: Mutex::new(Some(WakerRef(std::ptr::null_mut()))),
        };
        let woken = event_loop.wake();
        assert_eq!(
            event_loop.wake(),
            woken,
            "a function that failed is used again"
        );
        (
            woken,
            pump::ish_ffi_pump_release(event_loop.pump),
            RELEASED.load(Ordering::SeqCst) - before,
        )
    }

    static GIVEN_BACK: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn given_back(_: Waker, _: i32) -> Status {
        GIVEN_BACK.fetch_add(1, Ordering::SeqCst);
        OK
    }

    /// The pumps of streams come and go within one environment: each gives its function back when it ends.
    #[test]
    fn a_released_pump_gives_its_function_back() {
        let mut api = NodeApi::stubs();
        api.napi_release_threadsafe_function = given_back;
        let event_loop = Arc::new(Loop {
            api: Box::leak(Box::new(api)),
            pump: pump::ish_ffi_pump_create(),
            waker: Mutex::new(Some(WakerRef(std::ptr::null_mut()))),
        });
        assert_eq!(event_loop.watched(), 0);
        assert_eq!(pump::ish_ffi_pump_release(event_loop.pump), 0);
        for _ in 0..1000 {
            if GIVEN_BACK.load(Ordering::SeqCst) == 1 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the function of a released pump is still held");
    }

    /// A loop that cannot be woken any more keeps no pump whose requests would wait for good: the environment's
    /// end releases the pump of one that closes, the failed wake-up that of any other.
    #[test]
    fn a_wake_up_that_fails_releases_the_pump() {
        unsafe extern "C" fn full(_: Waker, _: *mut c_void, _: i32) -> Status {
            QUEUE_FULL
        }
        unsafe extern "C" fn closing(_: Waker, _: *mut c_void, _: i32) -> Status {
            CLOSING
        }
        unsafe extern "C" fn failing(_: Waker, _: *mut c_void, _: i32) -> Status {
            9
        }
        assert_eq!(woken(full), (true, 0, 0));
        assert_eq!(woken(closing), (false, 0, 0));
        assert_eq!(woken(failing), (false, 5, 1));

        // The thread that would wake the loop cannot be started: the caller is told, and nothing is kept.
        let unwatched = |pump| {
            let event_loop = Arc::new(Loop {
                api: Box::leak(Box::new(NodeApi::stubs())),
                pump,
                waker: Mutex::new(Some(WakerRef(std::ptr::null_mut()))),
            });
            let status = event_loop.watched();
            let given_up = event_loop.waker.lock().is_none();
            (status, given_up)
        };
        let pump = pump::ish_ffi_pump_create();
        let refused = crate::ffi::test_pause::refuse_threads(pump::WATCHER);
        assert_eq!(unwatched(pump), (4, true));
        drop(refused);
        assert_eq!(pump::ish_ffi_pump_release(pump), 5);
        let pump = pump::ish_ffi_pump_create();
        assert_eq!(unwatched(pump), (0, false));
        assert_eq!(pump::ish_ffi_pump_release(pump), 0);
    }
}

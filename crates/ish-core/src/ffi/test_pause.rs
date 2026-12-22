//! Pause points for the lock-order and race tests: a test registers a callback for a handle at a
//! named point and the code calls it there. In a build without tests `at` does nothing.

#[cfg(test)]
pub(crate) use points::{at, clear, set};

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn at(_point: &'static str, _handle: &str) {}

#[cfg(test)]
mod points {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};

    type Pause = Arc<dyn Fn() + Send + Sync>;

    fn pauses() -> &'static Mutex<HashMap<(&'static str, String), Pause>> {
        static PAUSES: OnceLock<Mutex<HashMap<(&'static str, String), Pause>>> = OnceLock::new();
        PAUSES.get_or_init(Default::default)
    }

    /// Call `pause` when the code reaches `point` for `handle` (handles are unique per test).
    pub(crate) fn set(point: &'static str, handle: &str, pause: impl Fn() + Send + Sync + 'static) {
        pauses()
            .lock()
            .unwrap()
            .insert((point, handle.to_owned()), Arc::new(pause));
    }

    /// Forget every pause of `handle`.
    pub(crate) fn clear(handle: &str) {
        pauses().lock().unwrap().retain(|(_, key), _| key != handle);
    }

    pub(crate) fn at(point: &'static str, handle: &str) {
        let pause = pauses()
            .lock()
            .unwrap()
            .get(&(point, handle.to_owned()))
            .cloned();
        if let Some(pause) = pause {
            pause();
        }
    }
}

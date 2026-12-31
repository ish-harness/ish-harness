//! Windows: the wait of a `WAIT`, which has a thread of its own. `std` only, and apart from the system calls, so
//! that it is tested on every system.

use std::time::Duration;

/// Looks every `pause` until `ready` answers. `None` once the client that asked is `gone`: ish asks again with a
/// connection of its own, and nobody is left to read this one's answer, so its thread is not kept.
pub fn until_answered_or_gone<T>(mut ready: impl FnMut() -> Option<T>, mut gone: impl FnMut() -> bool, pause: Duration) -> Option<T> {
    loop {
        if let Some(answer) = ready() {
            return Some(answer);
        }
        if gone() {
            return None;
        }
        std::thread::sleep(pause);
    }
}

#[cfg(test)]
mod tests {
    use super::until_answered_or_gone;
    use std::time::Duration;

    #[test]
    fn a_wait_ends_with_its_answer_or_when_its_client_has_gone() {
        // The call returns at the given look, the client goes away at the other.
        let wait = |returns: u32, leaves: u32| {
            let (mut looks, mut asked) = (0, 0);
            let ready = || {
                looks += 1;
                (looks >= returns).then_some("done")
            };
            let gone = || {
                asked += 1;
                asked >= leaves
            };
            let answer = until_answered_or_gone(ready, gone, Duration::ZERO);
            (answer, looks)
        };
        assert_eq!(wait(5, 100), (Some("done"), 5));
        assert_eq!(wait(1_000, 3), (None, 3));
    }
}

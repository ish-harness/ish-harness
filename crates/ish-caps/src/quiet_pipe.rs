//! Writes into a pipe whose reader may be gone, without a `SIGPIPE`.
//!
//! A Rust program ignores the signal, but ish-core is also a library inside programs that do not: in a Go program, a
//! write that Rust's own threads make into a closed pipe ends the whole process. The signal is held back on the writing
//! thread for the write alone, and one that the write raised is taken off before it is let through again, so the write
//! answers `BrokenPipe` and nothing else changes: not the program's handler, and not what a child process inherits.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::AsyncWrite;

/// Runs `write` with `SIGPIPE` held back on this thread.
#[cfg(unix)]
pub fn without_sigpipe<T>(write: impl FnOnce() -> T) -> T {
    // Safety: the sets are initialised by `sigemptyset`, `pthread_sigmask` and `sigpending` before they are read, and
    // `sigwait` is only called for a signal that is pending, so it does not block.
    unsafe {
        let mut pipe: libc::sigset_t = std::mem::zeroed();
        let mut before: libc::sigset_t = std::mem::zeroed();
        let mut pending: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut pipe);
        libc::sigaddset(&mut pipe, libc::SIGPIPE);
        libc::pthread_sigmask(libc::SIG_BLOCK, &pipe, &mut before);
        libc::sigpending(&mut pending);
        let was_pending = libc::sigismember(&pending, libc::SIGPIPE) == 1;
        let answer = write();
        libc::sigpending(&mut pending);
        if !was_pending && libc::sigismember(&pending, libc::SIGPIPE) == 1 {
            let mut taken = 0;
            libc::sigwait(&pipe, &mut taken);
        }
        libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
        answer
    }
}

/// Windows has no such signal.
#[cfg(not(unix))]
pub fn without_sigpipe<T>(write: impl FnOnce() -> T) -> T {
    write()
}

/// A writer into a pipe (a child's standard input), written [`without_sigpipe`].
pub struct QuietPipe<W>(pub W);

impl<W: AsyncWrite + Unpin> AsyncWrite for QuietPipe<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        without_sigpipe(|| Pin::new(&mut self.0).poll_write(cx, bytes))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        without_sigpipe(|| Pin::new(&mut self.0).poll_flush(cx))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        without_sigpipe(|| Pin::new(&mut self.0).poll_shutdown(cx))
    }
}

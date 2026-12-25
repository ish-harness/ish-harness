//! Writes into a pipe whose reader may be gone, without a `SIGPIPE`.
//!
//! A Rust program ignores the signal, but ish-core is also a library inside programs that do not: in a Go program, a
//! write that Rust's own threads make into a closed pipe ends the whole process. Only the write is kept from it: the
//! program's handler and what a child process inherits stay as they are. macOS raises the signal for the process, so
//! the pipe itself is told not to; Linux raises it for the writing thread, which holds it back for the write and takes
//! one the write raised off before it is let through again. A `SIGPIPE` sent to the whole process from outside while
//! the write runs, when no other thread can take it, is taken off with the write's own.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::AsyncWrite;

/// What a pipe to write into is: on Unix, a file descriptor.
#[cfg(unix)]
pub trait Pipe: std::os::fd::AsRawFd {}
#[cfg(unix)]
impl<T: std::os::fd::AsRawFd> Pipe for T {}

/// What a pipe to write into is: Windows has no signal to keep a write from.
#[cfg(not(unix))]
pub trait Pipe {}
#[cfg(not(unix))]
impl<T> Pipe for T {}

/// Runs `write` on `pipe` so that it cannot raise `SIGPIPE`.
#[cfg(target_vendor = "apple")]
pub fn without_sigpipe<W: Pipe, T>(pipe: &mut W, write: impl FnOnce(&mut W) -> T) -> T {
    // Safety: an option of a descriptor that `pipe` holds open.
    unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETNOSIGPIPE, 1) };
    write(pipe)
}

/// Runs `write` on `pipe` so that it cannot raise `SIGPIPE`.
#[cfg(all(unix, not(target_vendor = "apple")))]
pub fn without_sigpipe<W: Pipe, T>(pipe: &mut W, write: impl FnOnce(&mut W) -> T) -> T {
    // Safety: the sets are initialised by `sigemptyset`, `pthread_sigmask` and `sigpending` before they are read, and
    // `sigwait` is only called for a signal that is pending, so it does not block.
    unsafe {
        let mut signal: libc::sigset_t = std::mem::zeroed();
        let mut before: libc::sigset_t = std::mem::zeroed();
        let mut pending: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut signal);
        libc::sigaddset(&mut signal, libc::SIGPIPE);
        libc::pthread_sigmask(libc::SIG_BLOCK, &signal, &mut before);
        libc::sigpending(&mut pending);
        let was_pending = libc::sigismember(&pending, libc::SIGPIPE) == 1;
        let answer = write(pipe);
        libc::sigpending(&mut pending);
        if !was_pending && libc::sigismember(&pending, libc::SIGPIPE) == 1 {
            let mut taken = 0;
            libc::sigwait(&signal, &mut taken);
        }
        libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
        answer
    }
}

/// Windows has no such signal.
#[cfg(not(unix))]
pub fn without_sigpipe<W: Pipe, T>(pipe: &mut W, write: impl FnOnce(&mut W) -> T) -> T {
    write(pipe)
}

/// A writer into a pipe (a child's standard input), written [`without_sigpipe`].
pub struct QuietPipe<'a, W>(pub &'a mut W);

impl<W: AsyncWrite + Pipe + Unpin> AsyncWrite for QuietPipe<'_, W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        without_sigpipe(self.0, |pipe| Pin::new(pipe).poll_write(cx, bytes))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        without_sigpipe(self.0, |pipe| Pin::new(pipe).poll_flush(cx))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        without_sigpipe(self.0, |pipe| Pin::new(pipe).poll_shutdown(cx))
    }
}

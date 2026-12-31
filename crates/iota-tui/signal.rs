//! SIGTERM and SIGINT. Their default action ends the process with the terminal
//! still in raw mode on the alternate screen, so while the TUI holds it they
//! only raise a flag, which the event loop polls.
//!
//! SIGHUP keeps its default action. It announces a terminal that has hung up,
//! and crossterm reads such a terminal (zero bytes, forever) without returning
//! to the event loop. With a handler installed, the process would spin on a
//! core instead of dying.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

static TERMINATE: AtomicBool = AtomicBool::new(false);

/// Whether a termination signal has arrived since [`catch_termination`].
pub(crate) fn terminate_requested() -> bool {
    TERMINATE.load(Ordering::Relaxed)
}

/// Restores each signal's previous disposition on drop: once the terminal is
/// given back, a signal should end the process again, because a server slow to
/// shut down must stay interruptible.
pub(crate) struct Caught {
    #[cfg(unix)]
    previous: Vec<(libc::c_int, libc::sigaction)>,
}

#[cfg(unix)]
extern "C" fn note_termination(_signal: libc::c_int) {
    TERMINATE.store(true, Ordering::Relaxed);
}

/// Install `action` for `signal`, returning the action it replaces.
#[cfg(unix)]
fn swap_action(signal: libc::c_int, action: &libc::sigaction) -> io::Result<libc::sigaction> {
    // SAFETY: `sigaction` is plain C data for which all-zero is a valid value,
    // and both pointers come from references that outlive the call.
    let (status, previous) = unsafe {
        let mut previous: libc::sigaction = std::mem::zeroed();
        (libc::sigaction(signal, action, &mut previous), previous)
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(previous)
}

#[cfg(unix)]
pub(crate) fn catch_termination() -> io::Result<Caught> {
    TERMINATE.store(false, Ordering::Relaxed);
    // SAFETY: an all-zero `sigaction` is a valid value, `sigemptyset` is given
    // its own mask to initialize, and the handler only stores to an atomic,
    // which is async-signal-safe.
    let action = unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = note_termination as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        action
    };
    let mut caught = Caught {
        previous: Vec::new(),
    };
    for signal in [libc::SIGTERM, libc::SIGINT] {
        caught
            .previous
            .push((signal, swap_action(signal, &action)?));
    }
    Ok(caught)
}

#[cfg(not(unix))]
pub(crate) fn catch_termination() -> io::Result<Caught> {
    Ok(Caught {})
}

#[cfg(unix)]
impl Drop for Caught {
    fn drop(&mut self) {
        for (signal, action) in &self.previous {
            // Nothing to do about a failure on the way out.
            let _ = swap_action(*signal, action);
        }
    }
}

//! SIGTERM, SIGINT and SIGHUP for a daemon. Their default action ends the
//! process at once, which loses what was typed since the journal's last tick, so
//! the first one stops the server in order instead.

use std::io;

use crate::Stopper;

#[cfg(unix)]
mod unix {
    use std::io::{self, Read};
    use std::os::fd::IntoRawFd;
    use std::sync::atomic::{AtomicI32, Ordering};

    use crate::Stopper;

    /// The write end of the pipe the handler wakes the waiting thread with.
    static WAKE: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn wake(_signal: libc::c_int) {
        let byte = 0u8;
        // SAFETY: `write` is async-signal-safe and `byte` outlives the call. A
        // descriptor that is not open only makes it fail.
        unsafe {
            libc::write(
                WAKE.load(Ordering::Relaxed),
                (&raw const byte).cast::<libc::c_void>(),
                1,
            );
        }
    }

    /// `signal`'s action, replaced by `action` when there is one.
    fn swap_action(
        signal: libc::c_int,
        action: Option<&libc::sigaction>,
    ) -> io::Result<libc::sigaction> {
        // SAFETY: `sigaction` is plain C data for which all-zero is a valid
        // value; `action` is null or a live reference, and `previous` outlives
        // the call.
        let (status, previous) = unsafe {
            let mut previous: libc::sigaction = std::mem::zeroed();
            let action = action.map_or(std::ptr::null(), std::ptr::from_ref);
            (libc::sigaction(signal, action, &mut previous), previous)
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(previous)
    }

    pub(super) fn stop_on_termination(stopper: Stopper) -> io::Result<()> {
        let (mut reader, writer) = io::pipe()?;
        // Never closed: a handler may run for as long as the process does.
        WAKE.store(writer.into_raw_fd(), Ordering::Relaxed);
        // SAFETY: an all-zero `sigaction` is a valid value, `sigemptyset` is
        // given its own mask to initialize, and the handler is
        // async-signal-safe.
        let action = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = wake as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            action
        };
        let mut caught = Vec::new();
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            // One the process was started to ignore (`nohup`, a shell's
            // background job) stays ignored.
            if swap_action(signal, None)?.sa_sigaction != libc::SIG_IGN {
                caught.push((signal, swap_action(signal, Some(&action))?));
            }
        }
        std::thread::spawn(move || {
            if reader.read_exact(&mut [0]).is_err() {
                return;
            }
            // A second signal ends the process, so a server that is slow to
            // stop, or stuck, can still be interrupted.
            for (signal, previous) in &caught {
                let _ = swap_action(*signal, Some(previous));
            }
            log::info!("stopping on a signal");
            stopper.stop();
        });
        Ok(())
    }
}

/// Have the first SIGTERM, SIGINT or SIGHUP stop the server. The second has the
/// action it had before. Process-wide, so for a binary to call, once. Does
/// nothing on Windows.
pub fn stop_on_termination(stopper: Stopper) -> io::Result<()> {
    #[cfg(unix)]
    return unix::stop_on_termination(stopper);
    #[cfg(not(unix))]
    {
        let _ = stopper;
        Ok(())
    }
}

//! Background-domain scheduler for Lua coroutines.
//!
//! The scheduler owns a [`tokio::runtime::Handle`] (Shape A: the runtime
//! itself is owned by the binary, typically `iota-server`) and a map of
//! live jobs. Each job is a tokio task that drives a Lua coroutine via
//! mlua's async integration; the scheduler's role is ownership,
//! cancellation, and error routing — not resumption logic, which mlua
//! handles internally.
//!
//! This module currently contains only the skeleton types. Spawning and
//! error reporting land in subsequent steps.

use parking_lot::Mutex;
use slotmap::SlotMap;
use tokio::{runtime::Handle, task::AbortHandle};
use tokio_util::sync::CancellationToken;

slotmap::new_key_type! {
    /// Stable identifier for a spawned job.
    pub struct JobId;
}

/// Per-job bookkeeping held by the scheduler.
///
/// Both handles are kept: the [`CancellationToken`] lets Rust async
/// primitives inside Lua observe cancellation cooperatively, while the
/// [`AbortHandle`] lets the scheduler forcibly stop a task that is not
/// in a cancellable state.
#[derive(Debug)]
pub(crate) struct JobSlot {
    pub(crate) abort_handle: AbortHandle,
    pub(crate) cancellation_token: CancellationToken,
}

/// Background-domain scheduler.
///
/// Hold one of these per editor process, shared via `Arc` with any
/// subsystem that needs to spawn Lua work.
#[derive(Debug)]
pub struct Scheduler {
    handle: Handle,
    jobs: Mutex<SlotMap<JobId, JobSlot>>,
}

impl Scheduler {
    /// Create a scheduler bound to an existing tokio runtime handle.
    pub fn new(handle: Handle) -> Self {
        Self {
            handle,
            jobs: Mutex::new(SlotMap::with_key()),
        }
    }

    /// Borrow the runtime handle this scheduler is bound to.
    pub fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Number of jobs currently tracked by the scheduler.
    pub fn active_job_count(&self) -> usize {
        self.jobs.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn new_scheduler_has_no_jobs() {
        let scheduler = Scheduler::new(Handle::current());
        assert_eq!(scheduler.active_job_count(), 0);
    }
}

//! Background-domain scheduler for Lua coroutines and Rust async work.
//!
//! The scheduler owns a [`tokio::runtime::Handle`] (the runtime itself is
//! owned by the binary, e.g. `iota-server`) and a map of live jobs. Each
//! job is a tokio task; when it runs Lua, mlua's async integration handles
//! coroutine resumption. The scheduler's role is ownership, cancellation,
//! and error routing — not resumption logic.
//!
//! # Boundary contract
//!
//! 1. Background tasks must never block the interactive thread.
//! 2. No locks held across `.await` (compiler-enforced via
//!    `clippy::await_holding_lock`).
//! 3. State updates back to `Editor` use a snapshot-then-apply pattern.
//!    Until a tick loop exists, awaited Rust functions return their result
//!    directly to the calling Lua coroutine.

use std::future::Future;
use std::sync::Arc;

use crossbeam_channel::Sender;
use parking_lot::Mutex;
use slotmap::SlotMap;
use tokio::{runtime::Handle, task::AbortHandle};
use tokio_util::sync::CancellationToken;

use crate::task::{JobCancel, JobError};

slotmap::new_key_type! {
    /// Stable identifier for a spawned job.
    pub struct JobId;
}

/// Per-job bookkeeping held by the scheduler.
///
/// The [`CancellationToken`] lets Rust async primitives inside the job
/// observe cooperative cancellation; the [`AbortHandle`] is the forced-stop
/// fallback for tasks that ignore the token.
#[derive(Debug)]
pub(crate) struct JobSlot {
    pub(crate) abort_handle: AbortHandle,
    pub(crate) cancellation_token: CancellationToken,
}

/// Background-domain scheduler.
///
/// Construct one per editor process and share via `Arc` with any subsystem
/// that needs to spawn Lua or Rust async work.
#[derive(Debug)]
pub struct Scheduler {
    handle: Handle,
    jobs: Mutex<SlotMap<JobId, JobSlot>>,
    error_sink: Option<Sender<JobError>>,
}

impl Scheduler {
    /// Create a scheduler bound to an existing tokio runtime handle, with
    /// errors silently dropped on the floor.
    pub fn new(handle: Handle) -> Self {
        Self {
            handle,
            jobs: Mutex::new(SlotMap::with_key()),
            error_sink: None,
        }
    }

    /// Create a scheduler that routes job errors to `sink`.
    ///
    /// The sender is a non-blocking `crossbeam_channel` so failures observed
    /// inside a tokio task can cross back to a synchronous reader (e.g. the
    /// interactive thread's message area drainer) without an async lock.
    pub fn with_error_sink(handle: Handle, sink: Sender<JobError>) -> Self {
        Self {
            handle,
            jobs: Mutex::new(SlotMap::with_key()),
            error_sink: Some(sink),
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

    /// Spawn a job on the scheduler's runtime.
    ///
    /// The closure receives a [`JobCancel`] handle; ignore it for fire-and-
    /// forget work, or `select!` on `cancel.cancelled()` for cooperative
    /// cancellation. The slot is removed automatically when the future
    /// completes *or is aborted*; errors are routed to the configured error
    /// sink.
    pub fn spawn<F, Fut>(self: &Arc<Self>, f: F) -> JobId
    where
        F: FnOnce(JobCancel) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), JobError>> + Send + 'static,
    {
        let token = CancellationToken::new();
        let cancel = JobCancel::new(token.clone());
        let scheduler = Arc::clone(self);

        let mut jobs = self.jobs.lock();
        jobs.insert_with_key(move |key| {
            let cleanup_scheduler = Arc::clone(&scheduler);
            // Built before the future exists, so it becomes part of the
            // future's captured state rather than something the future
            // would construct after starting. An abort delivered before the
            // first poll still drops this guard.
            let guard = JobGuard {
                scheduler: cleanup_scheduler,
                id: key,
                error: None,
            };
            let task = scheduler.handle.spawn(async move {
                let mut guard = guard;
                let result = f(cancel).await;
                if let Err(e) = result {
                    guard.error = Some(e);
                }
            });
            JobSlot {
                abort_handle: task.abort_handle(),
                cancellation_token: token,
            }
        })
    }

    /// Signal cooperative cancellation for a single job.
    ///
    /// Returns `true` if the job was found and signalled. The job is not
    /// forcibly stopped; it must observe its `JobCancel` to exit. Use
    /// [`abort`](Self::abort) for forced termination.
    pub fn cancel(&self, id: JobId) -> bool {
        let jobs = self.jobs.lock();
        if let Some(slot) = jobs.get(id) {
            slot.cancellation_token.cancel();
            true
        } else {
            false
        }
    }

    /// Signal cooperative cancellation for every active job.
    ///
    /// Used on editor shutdown. Pair with a deadline-based abort sweep if
    /// some jobs may be unable to observe cancellation.
    pub fn cancel_all(&self) {
        let jobs = self.jobs.lock();
        for slot in jobs.values() {
            slot.cancellation_token.cancel();
        }
    }

    /// Forcibly abort a job (also flips its cancellation token).
    ///
    /// Returns `true` if the job was found. The slot is always removed, even
    /// when the abort lands before the task's first poll — [`JobGuard`] is
    /// constructed as part of the future's captured state, not inside its
    /// body, so its `Drop` still runs. Prefer [`cancel`](Self::cancel) when
    /// the job is known to cooperate.
    pub fn abort(&self, id: JobId) -> bool {
        let jobs = self.jobs.lock();
        if let Some(slot) = jobs.get(id) {
            slot.cancellation_token.cancel();
            slot.abort_handle.abort();
            true
        } else {
            false
        }
    }

    /// Internal: remove a finished job's slot and route its error, if any.
    ///
    /// Invoked from `JobGuard::drop`, so it runs whether the task completed
    /// normally, returned an error, or was aborted mid-`.await`.
    fn finish_job(&self, id: JobId, error: Option<JobError>) {
        self.jobs.lock().remove(id);
        if let Some(e) = error
            && let Some(sink) = &self.error_sink
        {
            // Best-effort: a closed sink means no one is listening, which
            // is acceptable on shutdown. Never panic from a finished job.
            let _ = sink.send(e);
        }
    }
}

/// RAII slot cleanup, alive for the duration of a spawned job.
///
/// Constructed in [`Scheduler::spawn`] before the job's future is built, then
/// moved into it — so it is part of the future's captured state rather than
/// a value the future would create after starting. That is what makes
/// `Drop` reach `finish_job` in every case: normal completion, an error
/// return, an abort mid-`.await`, and an abort delivered before the future
/// is ever polled. Without that ordering the last case would leak the slot.
struct JobGuard {
    scheduler: Arc<Scheduler>,
    id: JobId,
    error: Option<JobError>,
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        self.scheduler.finish_job(self.id, self.error.take());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::*;

    /// Block until the scheduler reports zero active jobs, or fail the test.
    async fn await_drain(scheduler: &Scheduler) {
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if scheduler.active_job_count() == 0 {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(result.is_ok(), "scheduler did not drain in 2s");
    }

    #[tokio::test]
    async fn new_scheduler_has_no_jobs() {
        let scheduler = Scheduler::new(Handle::current());
        assert_eq!(scheduler.active_job_count(), 0);
    }

    #[tokio::test]
    async fn spawn_runs_future_and_self_removes() {
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let ran = Arc::new(AtomicBool::new(false));
        let ran_clone = Arc::clone(&ran);

        scheduler.spawn(move |_cancel| async move {
            ran_clone.store(true, Ordering::SeqCst);
            Ok(())
        });

        await_drain(&scheduler).await;
        assert!(ran.load(Ordering::SeqCst));
        assert_eq!(scheduler.active_job_count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_assigns_unique_ids() {
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let (tx, rx) = crossbeam_channel::unbounded();
        for _ in 0..5 {
            let tx = tx.clone();
            scheduler.spawn(move |cancel| async move {
                cancel.cancelled().await;
                let _ = tx.send(());
                Ok(())
            });
        }
        // All five slots are populated before any cancel runs.
        assert_eq!(scheduler.active_job_count(), 5);
        scheduler.cancel_all();

        // Drain completion signals.
        for _ in 0..5 {
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        await_drain(&scheduler).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn errors_routed_to_sink() {
        let (err_tx, err_rx) = crossbeam_channel::unbounded();
        let scheduler = Arc::new(Scheduler::with_error_sink(Handle::current(), err_tx));
        scheduler.spawn(|_cancel| async { Err(JobError::Lua(mlua::Error::external("boom"))) });
        let err = err_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(err, JobError::Lua(_)));
        await_drain(&scheduler).await;
    }

    #[tokio::test]
    async fn no_sink_drops_errors_silently() {
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        scheduler.spawn(|_cancel| async { Err(JobError::Cancelled) });
        await_drain(&scheduler).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_signals_running_job() {
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (finished_tx, finished_rx) = crossbeam_channel::unbounded();

        let id = scheduler.spawn(move |cancel| async move {
            let _ = started_tx.send(());
            cancel.cancelled().await;
            let _ = finished_tx.send(());
            Err(JobError::Cancelled)
        });

        // Make sure the job has actually entered its body before we cancel.
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(scheduler.cancel(id));
        finished_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        await_drain(&scheduler).await;
    }

    #[tokio::test]
    async fn cancel_unknown_id_returns_false() {
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let id = scheduler.spawn(|_cancel| async { Ok(()) });
        await_drain(&scheduler).await;
        // After completion the slot is gone; cancelling is a no-op.
        assert!(!scheduler.cancel(id));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_all_signals_every_job() {
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let (tx, rx) = crossbeam_channel::unbounded();
        for _ in 0..3 {
            let tx = tx.clone();
            scheduler.spawn(move |cancel| async move {
                cancel.cancelled().await;
                let _ = tx.send(());
                Ok(())
            });
        }
        // Wait for the slots to be populated, then cancel them all.
        assert_eq!(scheduler.active_job_count(), 3);
        scheduler.cancel_all();
        for _ in 0..3 {
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        await_drain(&scheduler).await;
    }

    /// Counterpart to `abort_before_first_poll_frees_the_slot`: aborting a
    /// job already running (and ignoring its cancel handle) still reaches
    /// `JobGuard::drop` on the ordinary post-`.await` path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abort_stops_uncooperative_job() {
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let (started_tx, started_rx) = crossbeam_channel::unbounded();

        // This job ignores its cancel handle; only abort can stop it.
        let id = scheduler.spawn(move |_cancel| async move {
            let _ = started_tx.send(());
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });

        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(scheduler.abort(id));
        await_drain(&scheduler).await;
    }

    /// A single-threaded runtime lets us abort a job before tokio has ever
    /// polled its future, which is exactly the window where `JobGuard`
    /// must already be live for the slot to be freed.
    #[tokio::test]
    async fn abort_before_first_poll_frees_the_slot() {
        let scheduler = Arc::new(Scheduler::new(Handle::current()));

        let id = scheduler.spawn(move |cancel| async move {
            cancel.cancelled().await;
            Ok(())
        });
        scheduler.abort(id);

        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(scheduler.active_job_count(), 0);
    }

    /// An abort racing an already-completing job must not double-remove or
    /// otherwise wedge the slot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abort_racing_completion_is_harmless() {
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let id = scheduler.spawn(|_cancel| async { Ok(()) });
        scheduler.abort(id);
        await_drain(&scheduler).await;
    }

    /// Shutting down the runtime while a job is still parked on its cancel
    /// token must neither panic nor hang, matching editor shutdown where
    /// jobs may not have observed `cancel_all` yet.
    #[test]
    fn shutdown_with_pending_job_does_not_hang() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let scheduler = Arc::new(Scheduler::new(runtime.handle().clone()));
        runtime.block_on(async {
            scheduler.spawn(move |cancel| async move {
                cancel.cancelled().await;
                Ok(())
            });
        });

        runtime.shutdown_timeout(Duration::from_secs(2));
    }
}

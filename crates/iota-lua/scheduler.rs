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
///
/// `abort_handle` is `None` for the window between the slot's insertion and
/// the end of [`Scheduler::spawn`], during which the task does not exist yet.
/// An abort arriving inside that window records `abort_requested` instead,
/// and `spawn` applies it when it installs the handle.
#[derive(Debug)]
pub(crate) struct JobSlot {
    pub(crate) abort_handle: Option<AbortHandle>,
    pub(crate) abort_requested: bool,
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
    ///
    /// The `jobs` lock is released across the spawn — it has to be, since
    /// tokio drops the future inline on the calling thread when the runtime
    /// has already shut down, re-entering `finish_job`. Two contract points
    /// follow:
    ///
    /// - A job spawned onto a runtime that has already shut down is dropped
    ///   inline, before `spawn` returns. The returned [`JobId`] then names a
    ///   job that has already finished and left no slot behind, exactly as if
    ///   it had run and completed.
    /// - An [`abort`](Self::abort) that lands while `spawn` is between
    ///   registering the slot and installing the [`AbortHandle`] is recorded
    ///   on the slot and honoured as soon as the handle is stored.
    pub fn spawn<F, Fut>(self: &Arc<Self>, f: F) -> JobId
    where
        F: FnOnce(JobCancel) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), JobError>> + Send + 'static,
    {
        let token = CancellationToken::new();
        let cancel = JobCancel::new(token.clone());

        let key = {
            let mut jobs = self.jobs.lock();
            jobs.insert(JobSlot {
                abort_handle: None,
                abort_requested: false,
                cancellation_token: token,
            })
        };

        // Part of the future's captured state rather than a value the future
        // builds after starting, so the slot is freed even when the future is
        // dropped without ever being polled.
        let guard = JobGuard {
            scheduler: Arc::clone(self),
            id: key,
            error: None,
        };
        // The `jobs` lock must be free here: when the runtime has already
        // shut down, tokio drops the future inline on this thread, and
        // `JobGuard::drop` then re-enters `finish_job` before `spawn` returns.
        let abort_handle = self
            .handle
            .spawn(async move {
                let mut guard = guard;
                let result = f(cancel).await;
                if let Err(e) = result {
                    guard.error = Some(e);
                }
            })
            .abort_handle();

        let mut jobs = self.jobs.lock();
        // A missing slot means the job already finished — inline as above, or
        // on a worker thread — and the handle has nothing left to abort.
        if let Some(slot) = jobs.get_mut(key) {
            let installed = slot.abort_handle.insert(abort_handle);
            if slot.abort_requested {
                installed.abort();
            }
        }
        key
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
    /// Returns `true` if the job was found. Aborting bypasses Drop on values
    /// owned by the task, so prefer [`cancel`](Self::cancel) when the job is
    /// known to cooperate.
    ///
    /// The slot is always removed, even when the abort lands before the
    /// task's first poll: [`JobGuard`] is part of the future's captured state,
    /// so its `Drop` runs when the future is dropped unpolled. An abort that
    /// arrives before [`spawn`](Self::spawn) has installed the task's
    /// [`AbortHandle`] is recorded on the slot and applied there instead.
    pub fn abort(&self, id: JobId) -> bool {
        let mut jobs = self.jobs.lock();
        if let Some(slot) = jobs.get_mut(id) {
            slot.cancellation_token.cancel();
            if let Some(handle) = &slot.abort_handle {
                handle.abort();
            } else {
                slot.abort_requested = true;
            }
            true
        } else {
            false
        }
    }

    /// Internal: remove a finished job's slot and route its error, if any.
    ///
    /// Invoked from `JobGuard::drop`, so it runs whether the task completed
    /// normally, returned an error, or was aborted mid-`.await`. It may also
    /// run on the spawning thread, from inside `spawn` itself, which is why
    /// that function releases the `jobs` lock before spawning: this lock is
    /// not reentrant.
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
/// return, an abort mid-`.await`, and any drop of the future before its first
/// poll (an early abort, or a spawn onto a shut-down runtime). Without that
/// ordering those last cases would leak the slot.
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

    /// The spawn window has no task yet, so `abort` cannot reach an
    /// `AbortHandle`. Racing it there is not deterministically reproducible,
    /// so drive the state machine directly: the request must be recorded on
    /// the slot for `spawn` to apply, not silently dropped.
    #[tokio::test]
    async fn abort_before_handle_is_installed_records_the_request() {
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let token = CancellationToken::new();
        let id = scheduler.jobs.lock().insert(JobSlot {
            abort_handle: None,
            abort_requested: false,
            cancellation_token: token.clone(),
        });

        assert!(scheduler.abort(id));
        assert!(token.is_cancelled());

        let jobs = scheduler.jobs.lock();
        assert!(jobs.get(id).unwrap().abort_requested);
    }

    /// Spawning onto the handle of an already-shut-down runtime: tokio drops
    /// the future inline on the calling thread, so `JobGuard::drop` reaches
    /// `finish_job` while `Scheduler::spawn` is still on the stack. The
    /// `jobs` lock must not be held at that moment.
    #[test]
    fn spawn_after_runtime_shutdown_neither_deadlocks_nor_leaks() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.shutdown_timeout(Duration::from_secs(1));

        let (tx, rx) = crossbeam_channel::unbounded();
        std::thread::spawn(move || {
            let scheduler = Arc::new(Scheduler::new(handle));
            scheduler.spawn(|cancel| async move {
                cancel.cancelled().await;
                Ok(())
            });
            let _ = tx.send(scheduler.active_job_count());
        });

        let reported = rx.recv_timeout(Duration::from_secs(2));
        assert!(
            reported.is_ok(),
            "spawn on a shut-down runtime did not return within 2s"
        );
        assert_eq!(reported.unwrap(), 0, "inline drop left the slot behind");
    }
}

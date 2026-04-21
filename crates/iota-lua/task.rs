//! Internal task plumbing for the [`Scheduler`](crate::scheduler::Scheduler).
//!
//! Each spawned Lua job runs as a tokio task owned by the scheduler. This
//! module will house the helpers that wrap `tokio::task::JoinHandle` with
//! cancellation and error routing; for now it exposes only the shared
//! `JobError` type so the scheduler and its callers can agree on a vocabulary.

use tokio_util::sync::CancellationToken;

/// Errors produced when a Lua job finishes abnormally.
///
/// The scheduler never panics on a job failure — it converts every
/// terminal outcome into one of these variants and hands it to the
/// configured error reporter.
#[derive(Debug, thiserror::Error)]
pub enum JobError {
    /// The Lua function returned an error (runtime error, bad argument,
    /// raised `error()`, etc.).
    #[error("lua error: {0}")]
    Lua(#[from] mlua::Error),

    /// The tokio task itself failed — typically an abort or a panic inside
    /// a Rust async primitive.
    #[error("task join error: {0}")]
    Join(#[from] tokio::task::JoinError),

    /// The job was cancelled cooperatively via its [`CancellationToken`].
    #[error("job cancelled")]
    Cancelled,
}

/// Handle handed to each spawned job so it can observe cooperative cancellation.
///
/// Thin wrapper around [`CancellationToken`] kept as a separate type so the
/// public API can evolve (e.g. to carry deadlines, parent/child relationships)
/// without breaking callers.
#[derive(Clone, Debug)]
pub struct JobCancel {
    token: CancellationToken,
}

impl JobCancel {
    pub(crate) fn new(token: CancellationToken) -> Self {
        Self { token }
    }

    /// Returns `true` once the job has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Resolves when the job is cancelled. Use inside `tokio::select!`
    /// to make Rust async primitives cancellable from Lua's perspective.
    pub async fn cancelled(&self) {
        self.token.cancelled().await;
    }
}

pub mod buffer;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod buffers;
pub mod client_request;
pub mod command;
pub mod completion;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod crash_recovery;
pub mod decorations;
pub mod diagnostics;
pub mod display;
pub mod error;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod graphemes;
pub mod highlight;
pub mod io_effects;
pub mod journal;
pub mod keymap;
pub mod lsp;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod macros;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod manual;
pub mod node;
pub mod panel;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod parity;
pub mod paths;
pub mod project_search;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod recovery;
pub mod register;
pub mod replace_jobs;
pub mod runtime;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::print_stdout)]
mod scans;
pub mod scheduler;
pub mod search_jobs;
pub(crate) mod stale;
pub mod state;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod surround;
pub(crate) mod syntax;
pub mod syntax_jobs;
pub mod task;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod test_support;
pub(crate) mod text;
pub mod ui;
pub mod view;
pub mod watch;
pub mod word_jobs;
pub mod workspace;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod workspace_sessions;

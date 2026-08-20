//! Background attach-parse jobs (`docs/async-loop.org` AL1-6/8).
//!
//! `buffer:set_language` on a buffer past [`SYNC_PARSE_MAX`] snapshots the
//! store and spawns a scheduler job that parses off the interactive thread;
//! [`install_ready`] drains completed parses on the main thread, catches the
//! tree up to edits typed during the parse, and installs it. Smaller buffers —
//! every test and most real files — and headless embeddings with no
//! [`SyntaxJobs`] app-data keep parsing inline, byte-for-byte as before.

use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender, unbounded};
use iota_core::buffer::BufferId;
use iota_core::editor::Editor;
use iota_core::textstore::TextStore;
use iota_treesitter::{CatchUp, Syntax};
use mlua::Lua;
use parking_lot::Mutex;
use tree_sitter::{Parser, Tree};

use crate::scheduler::Scheduler;
use crate::syntax;

/// Buffers larger than this parse in the background; smaller ones inline.
/// Measured 2026-07-10: the bundled rust grammar parses at ~4–5 MB/s
/// (release), so 64 KiB is ~15 ms inline — tolerable for an explicit
/// `set-language`, which is a command, not a keystroke, but the ceiling of
/// tolerable: everything larger goes to the background (`docs/async-loop.org`
/// AL1-6). Conveniently, iota's own two largest sources (~150–180 KB)
/// exercise the background path when dogfooding.
pub const SYNC_PARSE_MAX: usize = 64 * 1024;

/// The doorbell rung after a parse completes. The server enqueues a wake event
/// through it so an otherwise-idle loop learns a result is ready; the default
/// is a no-op for embeddings that drain synchronously.
type Waker = Arc<dyn Fn() + Send + Sync>;

/// A completed background parse, carried from the scheduler job back to the
/// main thread. A parse failure rides in `result` rather than as a scheduler
/// `JobError`, so the install step can clear the pending marker instead of
/// losing the failure to the error sink.
pub struct ParseDone {
    buffer: BufferId,
    generation: u64,
    name: String,
    result: Result<(Parser, Tree), iota_treesitter::Error>,
    parsed_version: u64,
}

/// App-data companion to the [`SyntaxStore`](crate::syntax): the scheduler
/// handle, the parse-result channel, the doorbell rung after each completion,
/// and the byte size past which an attach parses in the background.
struct SyntaxJobs {
    scheduler: Arc<Scheduler>,
    tx: Sender<ParseDone>,
    rx: Receiver<ParseDone>,
    waker: Mutex<Waker>,
    threshold: usize,
}

/// Install the background-parse machinery with the default [`SYNC_PARSE_MAX`]
/// threshold. The server calls this once at startup; tests use
/// [`install_with_threshold`]. Absent it, `set_language` always parses inline.
pub fn install(lua: &Lua, scheduler: Arc<Scheduler>) {
    install_with_threshold(lua, scheduler, SYNC_PARSE_MAX);
}

/// [`install`] with an explicit threshold — tests set a tiny one so small
/// fixtures exercise the background path.
pub fn install_with_threshold(lua: &Lua, scheduler: Arc<Scheduler>, threshold: usize) {
    let (tx, rx) = unbounded();
    let waker: Waker = Arc::new(|| {});
    lua.set_app_data(SyntaxJobs {
        scheduler,
        tx,
        rx,
        waker: Mutex::new(waker),
        threshold,
    });
}

/// Set the doorbell rung after each parse completes. No-op default; the server
/// installs one that enqueues its wake event.
pub fn set_waker(lua: &Lua, waker: Arc<dyn Fn() + Send + Sync>) {
    if let Some(jobs) = lua.app_data_ref::<SyntaxJobs>() {
        *jobs.waker.lock() = waker;
    }
}

/// The background threshold in bytes, or `None` when no [`SyntaxJobs`] is
/// installed (headless embeddings, most tests) — the signal to `set_language`
/// that every attach parses inline.
pub(crate) fn background_threshold(lua: &Lua) -> Option<usize> {
    lua.app_data_ref::<SyntaxJobs>().map(|jobs| jobs.threshold)
}

/// Spawn a background parse of `store` for `id`. The job runs the pure
/// [`parse_snapshot`](iota_treesitter::parse_snapshot), sends the result, then
/// rings the doorbell — parse errors travel inside [`ParseDone`], so the job
/// itself always returns `Ok`. It ignores its
/// [`JobCancel`](crate::task::JobCancel): a parse has no await points to
/// observe cancellation at, and a stale result is discarded by the generation
/// check regardless. A long parse occupies a runtime worker thread for its
/// duration; `spawn_blocking` is the refinement if that is ever observed to
/// contend.
pub(crate) fn spawn(
    lua: &Lua,
    buffer: BufferId,
    name: String,
    generation: u64,
    store: Box<dyn TextStore>,
    parsed_version: u64,
) {
    let Some(jobs) = lua.app_data_ref::<SyntaxJobs>() else {
        return;
    };
    let tx = jobs.tx.clone();
    let waker = jobs.waker.lock().clone();
    let scheduler = Arc::clone(&jobs.scheduler);
    drop(jobs);

    scheduler.spawn(move |_cancel| async move {
        let result = iota_treesitter::parse_snapshot(&name, store.as_ref());
        let _ = tx.send(ParseDone {
            buffer,
            generation,
            name,
            result,
            parsed_version,
        });
        waker();
        Ok(())
    });
}

/// Drain and install every completed parse, returning the buffers whose syntax
/// was installed (the server full-repaints those). Per result: a generation
/// mismatch (a detach or re-attach superseded it) or a vanished buffer drops
/// it; a parse error clears the marker and warns; a good parse is assembled,
/// caught up to the buffer's current version, and installed — respawning
/// instead when the catch-up log overflowed.
pub fn install_ready(lua: &Lua) -> Vec<BufferId> {
    let mut installed = Vec::new();
    let done: Vec<ParseDone> = match lua.app_data_ref::<SyntaxJobs>() {
        Some(jobs) => jobs.rx.try_iter().collect(),
        None => return installed,
    };
    for parse in done {
        install_one(lua, parse, &mut installed);
    }
    installed
}

fn install_one(lua: &Lua, parse: ParseDone, installed: &mut Vec<BufferId>) {
    let ParseDone {
        buffer,
        generation,
        name,
        result,
        parsed_version,
    } = parse;

    // A detach or re-attach bumped the generation (or cleared the marker)
    // while the parse ran: discard the result and leave the current marker —
    // a newer request owns it. This generation-discard is the only
    // cancellation a parse admits (`docs/async-loop.org` AL1-7).
    if syntax::pending_generation(lua, buffer) != Some(generation) {
        return;
    }

    let (parser, tree) = match result {
        Ok(parsed) => parsed,
        Err(err) => {
            log::warn!("background parse of `{name}` failed: {err}");
            syntax::clear_pending(lua, buffer, generation);
            return;
        }
    };

    let mut syn = Syntax::from_background(&name, parser, tree, parsed_version);

    // `catch_up` needs `&mut Buffer`; scope the `Editor` borrow so the
    // highlight attach below (which re-borrows `Editor` through Lua policy)
    // never overlaps it — the borrow discipline `highlight::refresh` follows.
    let caught_up = {
        let mut editor = lua.app_data_mut::<Editor>();
        editor
            .as_mut()
            .and_then(|e| e.buffer_mut(buffer))
            .map(|buf| syn.catch_up(buf))
    };

    match caught_up {
        // The buffer closed while the parse ran; drop the orphan marker.
        None => syntax::clear_pending(lua, buffer, generation),
        Some(CatchUp::Done) => {
            if syntax::install_ready_syntax(lua, buffer, generation, syn) {
                // Reuse the inline attach so theme-policy resolution and the
                // full-repaint flag behave identically to a synchronous attach.
                if let Err(err) = crate::highlight::attach(lua, buffer, &name) {
                    log::warn!("highlight attach after background parse failed: {err}");
                }
                installed.push(buffer);
            }
        }
        Some(CatchUp::Overflowed) => respawn(lua, buffer, name, generation),
    }
}

/// Over-cap edits landed mid-parse; replaying them would splice O(cap)
/// `Tree::edit`s onto a now-stale tree, so `docs/async-loop.org` §4's rule is to
/// discard and reparse from a fresh snapshot. Stays pending under a fresh
/// generation.
fn respawn(lua: &Lua, buffer: BufferId, name: String, generation: u64) {
    let Some(generation) = syntax::repending(lua, buffer, generation) else {
        return;
    };
    let snapshot = {
        let mut editor = lua.app_data_mut::<Editor>();
        editor
            .as_mut()
            .and_then(|e| e.buffer_mut(buffer))
            .map(|buf| {
                let _ = buf.take_syntax_edits();
                (buf.snapshot_store(), buf.version())
            })
    };
    match snapshot {
        Some((store, version)) => spawn(lua, buffer, name, generation, store, version),
        None => syntax::clear_pending(lua, buffer, generation),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use tokio::runtime::Handle;

    use super::*;
    use crate::buffer::BufferHandle;
    use crate::runtime::LuaRuntime;

    /// A threshold small enough that tiny fixtures take the background path.
    const TINY: usize = 8;

    fn setup(text: &str, threshold: usize) -> (LuaRuntime, BufferId) {
        let mut editor = Editor::new();
        let id = editor.create_buffer_from_text(text);
        let runtime = LuaRuntime::new(editor).unwrap();
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        install_with_threshold(runtime.lua(), scheduler, threshold);
        runtime
            .lua()
            .globals()
            .set("buf", BufferHandle::new(id))
            .unwrap();
        (runtime, id)
    }

    /// Drive the runtime (letting the parse job run during the awaits) until
    /// `install_ready` reports `id` installed, or fail on a deadline.
    async fn drain_until_installed(runtime: &LuaRuntime, id: BufferId) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if install_ready(runtime.lua()).contains(&id) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "background parse never installed"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[tokio::test]
    async fn under_threshold_attaches_inline() {
        let (runtime, id) = setup("fn f() {}\n", 1024);
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();

        // No pending marker, and a query answers immediately: inline attach.
        assert_eq!(syntax::pending_generation(runtime.lua(), id), None);
        let attached: bool = runtime.eval(r#"buf:syntax_node_at(0, 0) ~= nil"#).unwrap();
        assert!(attached, "inline attach answers queries at once");
        let lang: Option<String> = runtime.eval(r#"buf:language()"#).unwrap();
        assert_eq!(lang.as_deref(), Some("rust"));
    }

    #[tokio::test]
    async fn over_threshold_backgrounds_then_installs() {
        let (runtime, id) = setup("fn main() { let x = 1; }\n", TINY);
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();

        // Returns fast: pending, queries detached, but language() reports intent.
        assert!(syntax::pending_generation(runtime.lua(), id).is_some());
        let node_detached: bool = runtime.eval(r#"buf:syntax_node_at(0, 0) == nil"#).unwrap();
        assert!(node_detached, "syntax_node_at detached while pending");
        let root_detached: bool = runtime.eval(r#"buf:syntax_root() == nil"#).unwrap();
        assert!(root_detached, "syntax_root detached while pending");
        let lang: Option<String> = runtime.eval(r#"buf:language()"#).unwrap();
        assert_eq!(
            lang.as_deref(),
            Some("rust"),
            "language() reports the request"
        );

        drain_until_installed(&runtime, id).await;

        assert_eq!(syntax::pending_generation(runtime.lua(), id), None);
        let attached: bool = runtime.eval(r#"buf:syntax_node_at(0, 0) ~= nil"#).unwrap();
        assert!(attached, "queries answer after install");
        let lang: Option<String> = runtime.eval(r#"buf:language()"#).unwrap();
        assert_eq!(lang.as_deref(), Some("rust"));
    }

    #[tokio::test]
    async fn install_catches_up_edits_typed_during_parse() {
        let (runtime, id) = setup("fn main() {}\n", TINY);
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();
        assert!(syntax::pending_generation(runtime.lua(), id).is_some());

        // Type while the parse is in flight; the edit lands in the syntax log
        // and must be replayed at install.
        runtime.exec(r#"buf:insert(11, "let x = 1;")"#).unwrap();

        drain_until_installed(&runtime, id).await;

        // The installed tree reflects the post-snapshot edit, and the query
        // runs at the current version (no detached nil, no E_STALE).
        let kind: Option<String> = runtime
            .eval(r#"(function() local n = buf:syntax_node_at(11, 12); return n and n.kind end)()"#)
            .unwrap();
        assert_eq!(
            kind.as_deref(),
            Some("let_declaration"),
            "catch-up replayed the edit"
        );
    }

    #[tokio::test]
    async fn detach_before_install_stays_detached() {
        let (runtime, id) = setup("fn main() { let x = 1; }\n", TINY);
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();
        assert!(syntax::pending_generation(runtime.lua(), id).is_some());

        // Detach cancels the pending attach: the in-flight result is discarded
        // on arrival by the generation check.
        runtime.exec(r#"buf:set_language(nil)"#).unwrap();
        assert_eq!(syntax::pending_generation(runtime.lua(), id), None);

        // Let the orphaned parse complete; it installs nothing.
        for _ in 0..50 {
            assert!(
                install_ready(runtime.lua()).is_empty(),
                "detached parse must not install"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let lang: Option<String> = runtime.eval(r#"buf:language()"#).unwrap();
        assert_eq!(lang, None, "detached buffer stays detached");
        let detached: bool = runtime.eval(r#"buf:syntax_node_at(0, 0) == nil"#).unwrap();
        assert!(detached);
    }

    #[tokio::test]
    async fn reattach_installs_only_the_second_language() {
        let (runtime, id) = setup("fn main() { let x = 1; }\n", TINY);
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();
        runtime.exec(r#"buf:set_language("lua")"#).unwrap();
        // The lua request owns the marker now.
        let lang: Option<String> = runtime.eval(r#"buf:language()"#).unwrap();
        assert_eq!(lang.as_deref(), Some("lua"));

        drain_until_installed(&runtime, id).await;

        // Only the lua parse installs; the rust result is discarded by
        // generation, so later drains install nothing more.
        let lang: Option<String> = runtime.eval(r#"buf:language()"#).unwrap();
        assert_eq!(lang.as_deref(), Some("lua"), "only the lua parse installed");
        for _ in 0..20 {
            assert!(install_ready(runtime.lua()).is_empty());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let attached: bool = runtime.eval(r#"buf:syntax_node_at(0, 0) ~= nil"#).unwrap();
        assert!(attached, "the lua tree answers queries");
    }

    #[tokio::test]
    async fn waker_rings_when_a_parse_completes() {
        let (runtime, id) = setup("fn main() { let x = 1; }\n", TINY);
        let woken = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&woken);
        set_waker(
            runtime.lua(),
            Arc::new(move || flag.store(true, Ordering::SeqCst)),
        );

        runtime.exec(r#"buf:set_language("rust")"#).unwrap();

        // The doorbell is rung after the result is sent, so once it has rung
        // the result is already queued and a single drain installs it.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !woken.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "waker never rang");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(install_ready(runtime.lua()).contains(&id));
    }

    #[tokio::test]
    async fn install_ready_drops_a_vanished_buffer() {
        let (runtime, id) = setup("fn main() { let x = 1; }\n", TINY);
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();
        assert!(syntax::pending_generation(runtime.lua(), id).is_some());

        // Close the buffer while the parse is in flight.
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            editor.close_buffer(id);
        }

        // The completed parse targets a buffer that no longer exists:
        // install_ready must drop it without panicking, installing nothing and
        // clearing the orphan marker.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(
                install_ready(runtime.lua()).is_empty(),
                "vanished buffer must not install"
            );
            if syntax::pending_generation(runtime.lua(), id).is_none() {
                break;
            }
            assert!(Instant::now() < deadline, "parse never processed");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

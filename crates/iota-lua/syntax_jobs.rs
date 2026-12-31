//! Background parse jobs (`docs/async-loop.org` AL1-6/8, §7.1).
//!
//! Two kinds of parse leave the interactive thread. An *attach* on a buffer
//! past [`SYNC_PARSE_MAX`] parses a snapshot from nothing; the buffer reads as
//! detached until it lands. A *reparse* takes over when a render's incremental
//! parse exceeds [`REPARSE_BUDGET`]: the highlighter keeps drawing from the
//! previous tree with the edits spliced in, and the finished tree replaces it.
//!
//! [`install_ready`] drains completed parses on the main thread, catches each
//! up to the edits typed meanwhile, and installs it. Smaller buffers and
//! headless embeddings with no [`SyntaxJobs`] app-data parse inline, to
//! completion.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use iota_core::buffer::{Buffer, BufferId};
use iota_core::editor::Editor;
use iota_core::textstore::TextStore;
use iota_treesitter::{CatchUp, Error, Reparse, Synced, Syntax};
use mlua::Lua;

use crate::scheduler::{JobId, Scheduler};
use crate::syntax;

/// Buffers larger than this parse in the background; smaller ones inline.
/// Measured 2026-07-10: the bundled rust grammar parses at ~4–5 MB/s
/// (release), so 64 KiB is ~15 ms inline. That is only just tolerable, even
/// for an explicit `set-language` (a command, not a keystroke), so everything
/// larger goes to the background (`docs/async-loop.org` AL1-6). iota's own two
/// largest sources (~150–180 KB) exercise the background path when dogfooding.
pub const SYNC_PARSE_MAX: usize = 64 * 1024;

/// How long a render waits for its incremental parse. Ordinary edits finish
/// in well under half of it: 0.4 ms on 200 KiB of rust, 2 ms on 200 KiB of
/// fenced markdown or 150 KB of lua. Past it the edit is one that reshaped the
/// parse (an unclosed quote or bracket), whose cost has no useful upper bound.
/// The rest of a 16 ms frame is left for the spans and the wire.
const REPARSE_BUDGET: Duration = Duration::from_millis(4);

/// The same for a parse from nothing, which follows an edit too large to log
/// (a replace-all, not a keystroke) and has no older tree to draw from
/// meanwhile: one frame.
const FULL_PARSE_BUDGET: Duration = Duration::from_millis(16);

/// How long a reparse whose text has since been edited may keep running. Long
/// enough that typing on lands an occasional fresher tree and does not start a
/// job per key; short enough that a parse made pointless by the next key (the
/// closing quote) does not delay the useful one.
const STALE_PARSE_GRACE: Duration = Duration::from_millis(250);

/// The doorbell rung after a parse completes. The server enqueues a wake event
/// through it so an otherwise-idle loop learns a result is ready; the default
/// is a no-op for embeddings that drain synchronously.
type Waker = Arc<dyn Fn() + Send + Sync>;

/// What a job was asked for.
#[derive(Debug, Clone)]
enum Purpose {
    /// Attach `name`, for the pending marker stamped `generation`.
    Attach { name: String, generation: u64 },
    /// Finish the parse a render gave up on.
    Reparse,
}

/// A completed background parse, carried from the scheduler job back to the
/// main thread. A parse failure is carried in `result` rather than as a
/// scheduler `JobError`, so the install step can clear the pending marker
/// instead of losing the failure to the error sink.
struct ParseDone {
    buffer: BufferId,
    ticket: u64,
    purpose: Purpose,
    result: Result<Box<Syntax>, Error>,
    elapsed: Duration,
}

/// A job that has not reported back.
struct Running {
    ticket: u64,
    job: JobId,
    /// Set once the text it parses has been edited; see [`STALE_PARSE_GRACE`].
    stale: Arc<AtomicBool>,
}

/// One buffer's background parsing.
#[derive(Default)]
struct Track {
    /// At most one: a second would only compete with the first for a result
    /// one of them has to throw away.
    running: Option<Running>,
    /// Whether the last parse exceeded its budget. The next one probably will
    /// too, so renders stop trying, until a background parse turns out fast.
    slow: bool,
}

/// App-data companion to the [`SyntaxStore`](crate::syntax): the scheduler
/// handle, the parse-result channel, the doorbell rung after each completion,
/// and the byte size past which an attach parses in the background.
struct SyntaxJobs {
    scheduler: Arc<Scheduler>,
    tx: Sender<ParseDone>,
    rx: Receiver<ParseDone>,
    waker: Waker,
    threshold: usize,
    reparse_budget: Duration,
    full_parse_budget: Duration,
    tracks: HashMap<BufferId, Track>,
    next_ticket: u64,
}

impl SyntaxJobs {
    /// Run `parse` off the main thread as `buffer`'s one job. A parse can
    /// take seconds and never yields, so it goes to the blocking pool, where
    /// it cannot starve the runtime's workers.
    fn start(
        &mut self,
        buffer: BufferId,
        purpose: Purpose,
        parse: impl FnOnce(iota_treesitter::Stop<'_>) -> Result<Syntax, Error> + Send + 'static,
    ) {
        self.cancel(buffer);
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        let stale = Arc::new(AtomicBool::new(false));
        let overtaken = Arc::clone(&stale);
        let tx = self.tx.clone();
        let waker = Arc::clone(&self.waker);
        let job = self.scheduler.spawn(move |cancel| async move {
            let parsed = tokio::task::spawn_blocking(move || {
                let started = Instant::now();
                let stop = || {
                    cancel.is_cancelled()
                        || (overtaken.load(Ordering::Relaxed)
                            && started.elapsed() >= STALE_PARSE_GRACE)
                };
                (parse(&stop).map(Box::new), started.elapsed())
            })
            .await;
            // The pool drops the closure when the runtime is shutting down.
            let (result, elapsed) = parsed.unwrap_or((Err(Error::ParseFailed), Duration::MAX));
            let _ = tx.send(ParseDone {
                buffer,
                ticket,
                purpose,
                result,
                elapsed,
            });
            waker();
            Ok(())
        });
        self.tracks.entry(buffer).or_default().running = Some(Running { ticket, job, stale });
    }

    /// Stop `buffer`'s job, if one is running. Its report is ignored.
    fn cancel(&mut self, buffer: BufferId) {
        if let Some(running) = self
            .tracks
            .get_mut(&buffer)
            .and_then(|track| track.running.take())
        {
            self.scheduler.cancel(running.job);
        }
    }

    /// Start the reparse `syn` still needs, or, if one is running on text that
    /// has since been edited, tell it so.
    fn pursue(&mut self, id: BufferId, syn: &mut Syntax, buffer: &Buffer) -> Result<(), Error> {
        if let Some(running) = self.tracks.entry(id).or_default().running.as_ref() {
            if syn.outran_fork() {
                running.stale.store(true, Ordering::Relaxed);
            }
            return Ok(());
        }
        let reparse: Reparse = syn.fork(buffer)?;
        self.start(id, Purpose::Reparse, move |stop| reparse.run(stop));
        Ok(())
    }
}

/// The runtime waits for its blocking tasks when it is dropped, so a long
/// parse left running would hold up the editor's exit.
impl Drop for SyntaxJobs {
    fn drop(&mut self) {
        let buffers: Vec<BufferId> = self.tracks.keys().copied().collect();
        for buffer in buffers {
            self.cancel(buffer);
        }
    }
}

/// Install the background-parse machinery with the default [`SYNC_PARSE_MAX`]
/// threshold. The server calls this once at startup; tests use
/// [`install_with_threshold`]. Absent it, every parse runs inline to
/// completion.
pub fn install(lua: &Lua, scheduler: Arc<Scheduler>) {
    install_with_threshold(lua, scheduler, SYNC_PARSE_MAX);
}

/// [`install`] with an explicit threshold — tests set a tiny one so small
/// fixtures exercise the background path.
pub fn install_with_threshold(lua: &Lua, scheduler: Arc<Scheduler>, threshold: usize) {
    let (tx, rx) = unbounded();
    lua.set_app_data(SyntaxJobs {
        scheduler,
        tx,
        rx,
        waker: Arc::new(|| {}),
        threshold,
        reparse_budget: REPARSE_BUDGET,
        full_parse_budget: FULL_PARSE_BUDGET,
        tracks: HashMap::new(),
        next_ticket: 0,
    });
}

/// Set the doorbell rung after each parse completes. No-op default; the server
/// installs one that enqueues its wake event.
pub fn set_waker(lua: &Lua, waker: Arc<dyn Fn() + Send + Sync>) {
    if let Some(mut jobs) = lua.app_data_mut::<SyntaxJobs>() {
        jobs.waker = waker;
    }
}

/// Replace the parse budgets: zero defers every render's parse, so a small
/// fixture takes the path a pathological one would.
#[doc(hidden)]
pub fn set_budgets(lua: &Lua, reparse: Duration, full_parse: Duration) {
    if let Some(mut jobs) = lua.app_data_mut::<SyntaxJobs>() {
        jobs.reparse_budget = reparse;
        jobs.full_parse_budget = full_parse;
    }
}

/// The background threshold in bytes, or `None` when no [`SyntaxJobs`] is
/// installed (headless embeddings, most tests) — the signal to `set_language`
/// that every attach parses inline.
pub(crate) fn background_threshold(lua: &Lua) -> Option<usize> {
    lua.app_data_ref::<SyntaxJobs>().map(|jobs| jobs.threshold)
}

/// Spawn a background attach parse of `store` for `id`, replacing whatever
/// job the buffer had. Parse errors travel inside [`ParseDone`], so the job
/// itself always returns `Ok`.
pub(crate) fn spawn(
    lua: &Lua,
    buffer: BufferId,
    name: String,
    generation: u64,
    store: Box<dyn TextStore>,
    parsed_version: u64,
) {
    let Some(mut jobs) = lua.app_data_mut::<SyntaxJobs>() else {
        return;
    };
    let purpose = Purpose::Attach {
        name: name.clone(),
        generation,
    };
    jobs.start(buffer, purpose, move |stop| {
        Syntax::from_snapshot(&name, store.as_ref(), parsed_version, stop)
    });
}

/// Forget `buffer`'s background parsing: its language was detached or
/// attached anew, so a running job's report is no longer wanted.
pub(crate) fn forget(lua: &Lua, buffer: BufferId) {
    if let Some(mut jobs) = lua.app_data_mut::<SyntaxJobs>() {
        jobs.cancel(buffer);
        jobs.tracks.remove(&buffer);
    }
}

/// Bring `syn` up to `buffer` for drawing. Without [`SyntaxJobs`] that is a
/// plain [`Syntax::sync`]. With it the parse has a budget; past that, `syn`
/// keeps its previous structure at the new offsets and a background job
/// finishes the parse. While the buffer is known to be slow the budget is not
/// spent at all.
pub(crate) fn sync_for_render(
    lua: &Lua,
    id: BufferId,
    syn: &mut Syntax,
    buffer: &mut Buffer,
) -> Result<(), Error> {
    let Some(mut jobs) = lua.app_data_mut::<SyntaxJobs>() else {
        return syn.sync(buffer);
    };
    let slow = jobs.tracks.get(&id).is_some_and(|track| track.slow);
    let mut synced = syn.defer(buffer);
    if synced == Synced::Deferred && !slow {
        let budget = if syn.is_lost() {
            jobs.full_parse_budget
        } else {
            jobs.reparse_budget
        };
        synced = syn.sync_within(buffer, budget)?;
    }
    match synced {
        Synced::Current => jobs.cancel(id),
        Synced::Deferred => {
            jobs.tracks.entry(id).or_default().slow = true;
            jobs.pursue(id, syn, buffer)?;
        }
    }
    Ok(())
}

/// Drain and install every completed parse, returning the buffers whose syntax
/// was installed (the server renders their windows). Per result: one that no
/// longer belongs to the buffer's current job (a detach or re-attach
/// superseded it) or whose buffer is gone is dropped; a parse error warns; a
/// good parse is caught up to the buffer's current version and installed. A
/// parse that gave up because its text was edited, or that fell too many edits
/// behind, is started over on the current text.
pub fn install_ready(lua: &Lua) -> Vec<BufferId> {
    let mut installed = Vec::new();
    forget_closed(lua);
    let done: Vec<ParseDone> = match lua.app_data_ref::<SyntaxJobs>() {
        Some(jobs) => jobs.rx.try_iter().collect(),
        None => return installed,
    };
    for parse in done {
        install_one(lua, parse, &mut installed);
    }
    installed
}

/// Stop the parses of buffers that have closed and drop their attach markers.
fn forget_closed(lua: &Lua) {
    let closed: Vec<BufferId> = {
        let Some(jobs) = lua.app_data_ref::<SyntaxJobs>() else {
            return;
        };
        let editor = lua.app_data_ref::<Editor>();
        let open = |id| editor.as_ref().is_some_and(|e| e.buffer(id).is_some());
        let tracked = jobs.tracks.keys().copied();
        tracked.filter(|&id| !open(id)).collect()
    };
    for id in closed {
        forget(lua, id);
        if let Some(generation) = syntax::pending_generation(lua, id) {
            syntax::clear_pending(lua, id, generation);
        }
    }
}

fn install_one(lua: &Lua, parse: ParseDone, installed: &mut Vec<BufferId>) {
    {
        let Some(mut jobs) = lua.app_data_mut::<SyntaxJobs>() else {
            return;
        };
        let budget = jobs.reparse_budget;
        let Some(track) = jobs.tracks.get_mut(&parse.buffer) else {
            return;
        };
        if track.running.as_ref().map(|running| running.ticket) != Some(parse.ticket) {
            return;
        }
        track.running = None;
        if matches!(parse.purpose, Purpose::Reparse) {
            track.slow = parse.elapsed > budget;
        }
    }
    match parse.purpose {
        Purpose::Attach { name, generation } => {
            install_attach(lua, parse.buffer, name, generation, parse.result, installed);
        }
        Purpose::Reparse => install_reparse(lua, parse.buffer, parse.result, installed),
    }
}

fn install_attach(
    lua: &Lua,
    buffer: BufferId,
    name: String,
    generation: u64,
    result: Result<Box<Syntax>, Error>,
    installed: &mut Vec<BufferId>,
) {
    // A detach or re-attach bumped the generation (or cleared the marker)
    // while the parse ran: discard the result and leave the current marker —
    // a newer request owns it.
    if syntax::pending_generation(lua, buffer) != Some(generation) {
        return;
    }

    let mut syn = match result {
        Ok(syn) => *syn,
        Err(err) => {
            log::warn!("background parse of `{name}` failed: {err}");
            syntax::clear_pending(lua, buffer, generation);
            return;
        }
    };

    // `catch_up` needs `&mut Buffer`; scope the `Editor` borrow so the
    // highlight attach below (which re-borrows `Editor` through Lua policy)
    // never overlaps it — the borrow discipline `highlight::refresh` follows.
    // The render that follows finishes the parse if the budget runs out.
    let caught_up = {
        let mut editor = lua.app_data_mut::<Editor>();
        editor
            .as_mut()
            .and_then(|e| e.buffer_mut(buffer))
            .map(|buf| syn.catch_up(buf, REPARSE_BUDGET))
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

fn install_reparse(
    lua: &Lua,
    id: BufferId,
    result: Result<Box<Syntax>, Error>,
    installed: &mut Vec<BufferId>,
) {
    let mut done = match result {
        Ok(done) => Some(done),
        Err(Error::Interrupted) => None,
        // Not retried here, or a parse that always fails would loop; the next
        // edit's render tries again.
        Err(err) => {
            log::warn!("background reparse failed: {err}");
            return;
        }
    };
    let Some(mut syn) = syntax::take(lua, id) else {
        return;
    };
    if done.as_mut().is_some_and(|done| syn.adopt(done)) {
        // The render that follows parses the edits made meanwhile, inline or
        // in another job.
        crate::highlight::replaced(lua, id);
        installed.push(id);
    } else if syn.is_exact() {
        // A structural query finished the parse first, and no render followed
        // to show it in the windows drawn from the older structure.
        installed.push(id);
    } else {
        let mut editor = lua.app_data_mut::<Editor>();
        let buffer = editor.as_mut().and_then(|editor| editor.buffer_mut(id));
        if let (Some(buffer), Some(mut jobs)) = (buffer, lua.app_data_mut::<SyntaxJobs>()) {
            syn.defer(buffer);
            if let Err(err) = jobs.pursue(id, &mut syn, buffer) {
                log::warn!("background reparse failed to start: {err}");
            }
        }
    }
    syntax::put(lua, id, syn);
    // Freed off the main thread: see `Syntax::adopt`.
    if let (Some(done), Some(jobs)) = (done, lua.app_data_ref::<SyntaxJobs>()) {
        jobs.scheduler.spawn(move |_| async move {
            drop(done);
            Ok(())
        });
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

        // Returns quickly: pending, queries detached, but language() reports
        // the requested one.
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

    // ── Reparses a render gave up on ─────────────────────────────────────

    /// Enough valid lua that an unclosed quote at the top costs seconds to
    /// parse in any build.
    fn long_table() -> String {
        let row = "  { name = \"widget\", size = 12, tags = { \"a\", 'b' } },\n";
        format!("return {{\n{}}}\n", row.repeat(6000))
    }

    /// An attached lua buffer whose every render parses in the background.
    fn deferring(text: &str) -> (LuaRuntime, BufferId) {
        let (runtime, id) = setup(text, usize::MAX);
        runtime.exec(r#"buf:set_language("lua")"#).unwrap();
        refresh(&runtime, id);
        set_budgets(runtime.lua(), Duration::ZERO, Duration::ZERO);
        (runtime, id)
    }

    /// What a render does to the syntax state.
    fn refresh(runtime: &LuaRuntime, id: BufferId) {
        crate::highlight::refresh(runtime.lua(), id, &Default::default());
    }

    fn exact(runtime: &LuaRuntime, id: BufferId) -> bool {
        let syn = syntax::take(runtime.lua(), id).unwrap();
        let exact = syn.is_exact();
        syntax::put(runtime.lua(), id, syn);
        exact
    }

    /// The node kinds covering `at`, without the sync a query does first.
    fn drawn_kinds(runtime: &LuaRuntime, id: BufferId, at: usize) -> Vec<String> {
        let syn = syntax::take(runtime.lua(), id).unwrap();
        let chain = syn.ancestors_at(at, at);
        syntax::put(runtime.lua(), id, syn);
        chain.into_iter().map(|node| node.kind.to_owned()).collect()
    }

    fn jobs_started(runtime: &LuaRuntime) -> u64 {
        let jobs = runtime.lua().app_data_ref::<SyntaxJobs>().unwrap();
        jobs.next_ticket
    }

    fn slow(runtime: &LuaRuntime, id: BufferId) -> bool {
        let jobs = runtime.lua().app_data_ref::<SyntaxJobs>().unwrap();
        jobs.tracks.get(&id).is_some_and(|track| track.slow)
    }

    fn scheduler(runtime: &LuaRuntime) -> Arc<Scheduler> {
        let jobs = runtime.lua().app_data_ref::<SyntaxJobs>().unwrap();
        Arc::clone(&jobs.scheduler)
    }

    /// The server's idle loop: install what lands and render it.
    async fn render_until_exact(runtime: &LuaRuntime, id: BufferId, limit: Duration) {
        let deadline = Instant::now() + limit;
        while !exact(runtime, id) {
            assert!(Instant::now() < deadline, "the reparse never landed");
            tokio::time::sleep(Duration::from_millis(2)).await;
            if install_ready(runtime.lua()).contains(&id) {
                refresh(runtime, id);
            }
        }
    }

    async fn until_idle(scheduler: &Scheduler, limit: Duration) {
        let deadline = Instant::now() + limit;
        while scheduler.active_job_count() > 0 {
            assert!(Instant::now() < deadline, "the job was never stopped");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[tokio::test]
    async fn a_parse_past_its_budget_moves_to_the_background() {
        let (runtime, id) = deferring("local x = 1\n");
        runtime.exec(r#"buf:insert(11, " local y = 2")"#).unwrap();
        refresh(&runtime, id);
        assert!(!exact(&runtime, id), "the render did not wait");
        assert_eq!(jobs_started(&runtime), 1);

        render_until_exact(&runtime, id, Duration::from_secs(5)).await;
        let landed = drawn_kinds(&runtime, id, 18);
        assert_eq!(landed.first().map(String::as_str), Some("identifier"));
        assert_eq!(
            jobs_started(&runtime),
            1,
            "an exact tree needs no more jobs"
        );
    }

    /// The highlighter draws from the older tree meanwhile, so its offsets
    /// have to follow the text.
    #[tokio::test]
    async fn the_older_tree_keeps_up_with_the_text_until_the_parse_lands() {
        let (runtime, id) = deferring("local x = 1\nlocal s = \"two\"\n");
        let before = drawn_kinds(&runtime, id, 23);
        assert!(before.iter().any(|kind| kind == "string"), "{before:?}");
        runtime.exec(r#"buf:insert(0, "-- four\n")"#).unwrap();
        refresh(&runtime, id);
        assert!(!exact(&runtime, id));
        assert_eq!(drawn_kinds(&runtime, id, 31), before);
    }

    #[tokio::test]
    async fn typing_on_does_not_start_a_job_per_key() {
        let (runtime, id) = deferring("local x = 1\n");
        for _ in 0..50 {
            runtime.exec(r#"buf:insert(11, "0")"#).unwrap();
            refresh(&runtime, id);
        }
        assert_eq!(jobs_started(&runtime), 1);

        // The first job's text is fifty keys old, so exactly one more follows
        // it, for all of them.
        render_until_exact(&runtime, id, Duration::from_secs(5)).await;
        assert_eq!(jobs_started(&runtime), 2);
        let text: String = runtime
            .eval(
                r#"(function() local n = buf:syntax_node_at(10, 12); return n.kind .. n.to end)()"#,
            )
            .unwrap();
        assert_eq!(text, "number61");
    }

    #[tokio::test]
    async fn an_overtaken_parse_is_abandoned_for_the_newer_text() {
        let (runtime, id) = deferring(&long_table());
        runtime.exec(r#"buf:insert(9, '"')"#).unwrap();
        refresh(&runtime, id);
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Closing the quote again makes the parse in flight pointless; left
        // to finish, it would hold up the cheap one far past this limit.
        runtime.exec("buf:delete(9, 10)").unwrap();
        refresh(&runtime, id);
        assert_eq!(jobs_started(&runtime), 1, "one job at a time");
        render_until_exact(&runtime, id, Duration::from_secs(5)).await;
        assert_eq!(jobs_started(&runtime), 2);
    }

    #[tokio::test]
    async fn a_slow_buffer_goes_straight_to_the_background_until_a_parse_is_fast() {
        let (runtime, id) = deferring("local x = 1\n");
        runtime.exec(r#"buf:insert(11, "0")"#).unwrap();
        refresh(&runtime, id);
        assert!(slow(&runtime, id));

        // The budget is now ample, but the buffer is still marked slow.
        let ample = Duration::from_secs(60);
        set_budgets(runtime.lua(), ample, ample);
        runtime.exec(r#"buf:insert(11, "0")"#).unwrap();
        refresh(&runtime, id);
        assert!(!exact(&runtime, id));

        render_until_exact(&runtime, id, Duration::from_secs(5)).await;
        assert!(!slow(&runtime, id));
        let started = jobs_started(&runtime);
        runtime.exec(r#"buf:insert(11, "0")"#).unwrap();
        refresh(&runtime, id);
        assert!(exact(&runtime, id), "back to parsing inline");
        assert_eq!(jobs_started(&runtime), started);
    }

    /// Commands that act on the structure cannot use an approximate one.
    #[tokio::test]
    async fn a_structural_query_waits_for_the_exact_tree() {
        let (runtime, id) = deferring("local x = 1\n");
        runtime.exec(r#"buf:insert(12, "local y = 2\n")"#).unwrap();
        refresh(&runtime, id);
        assert!(!exact(&runtime, id));
        let epoch = crate::highlight::epoch(runtime.lua(), id);
        let kind: String = runtime.eval("buf:syntax_node_at(12, 23).kind").unwrap();
        assert_eq!(kind, "variable_declaration");
        assert!(exact(&runtime, id));

        // The windows drew the older tree at this version, so the exact one
        // has to reach them, and the job has nothing left to add.
        refresh(&runtime, id);
        assert_ne!(crate::highlight::epoch(runtime.lua(), id), epoch);
        until_idle(&scheduler(&runtime), Duration::from_secs(5)).await;
        assert!(install_ready(runtime.lua()).is_empty());
    }

    /// The query may come from another window's command, so nothing redraws
    /// this buffer afterward except when the job completes.
    #[tokio::test]
    async fn a_parse_a_query_finished_first_still_reaches_the_windows() {
        let (runtime, id) = deferring("local x = 1\n");
        runtime.exec(r#"buf:insert(12, "local y = 2\n")"#).unwrap();
        refresh(&runtime, id);
        assert!(!exact(&runtime, id));
        runtime.exec("buf:syntax_root()").unwrap();
        assert!(exact(&runtime, id));

        drain_until_installed(&runtime, id).await;
        let epoch = crate::highlight::epoch(runtime.lua(), id);
        refresh(&runtime, id);
        assert_ne!(crate::highlight::epoch(runtime.lua(), id), epoch);
    }

    /// With the tree lost the windows are drawn unstyled, and must be told of
    /// the styles that a query brings back.
    #[tokio::test]
    async fn a_query_after_an_edit_log_overflow_restyles_the_windows() {
        let (runtime, id) = deferring(&"local x = 1\n".repeat(600));
        runtime
            .exec("for i = 600, 1, -1 do buf:insert((i - 1) * 12, \"local y = 2\\n\") end")
            .unwrap();
        refresh(&runtime, id);
        assert!(!exact(&runtime, id));
        let epoch = crate::highlight::epoch(runtime.lua(), id);
        runtime.exec("buf:syntax_root()").unwrap();
        refresh(&runtime, id);
        assert_ne!(crate::highlight::epoch(runtime.lua(), id), epoch);
    }

    #[tokio::test]
    async fn an_edit_log_overflow_converges_through_the_background() {
        let (runtime, id) = deferring("local x = 1\n");
        crate::command::Dispatcher::new(scheduler(&runtime))
            .install(runtime.lua())
            .unwrap();
        crate::keymap::install(runtime.lua()).unwrap();
        crate::highlight::attach(runtime.lua(), id, "lua").unwrap();
        let styled = |line: usize| {
            let spans = crate::highlight::line_spans(runtime.lua(), id, &[line]).unwrap();
            !spans[&line].is_empty()
        };
        refresh(&runtime, id);
        assert!(styled(0));
        runtime
            .exec(r#"for _ = 1, 2000 do buf:insert(0, "f()\n") end"#)
            .unwrap();
        refresh(&runtime, id);
        assert!(!exact(&runtime, id));
        assert!(!styled(0), "no tree describes the text yet");
        render_until_exact(&runtime, id, Duration::from_secs(5)).await;
        let kinds = drawn_kinds(&runtime, id, 8006);
        assert_eq!(kinds.first().map(String::as_str), Some("identifier"));
        assert!(styled(0) && styled(2000));
    }

    #[tokio::test]
    async fn a_parse_nobody_needs_anymore_is_stopped() {
        let (runtime, id) = deferring(&long_table());
        runtime.exec(r#"buf:insert(9, '"')"#).unwrap();
        refresh(&runtime, id);
        tokio::time::sleep(Duration::from_millis(20)).await;
        // The query parses the repaired text itself.
        runtime
            .exec("buf:delete(9, 10); buf:syntax_root()")
            .unwrap();
        refresh(&runtime, id);
        until_idle(&scheduler(&runtime), Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn detaching_or_closing_stops_the_parse() {
        for stop in ["detach", "attach", "close from Lua", "close"] {
            let (runtime, id) = deferring(&long_table());
            runtime.exec(r#"buf:insert(9, '"')"#).unwrap();
            refresh(&runtime, id);
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(scheduler(&runtime).active_job_count(), 1);
            match stop {
                "detach" => runtime.exec("buf:set_language(nil)").unwrap(),
                "attach" => runtime.exec(r#"buf:set_language("json")"#).unwrap(),
                "close from Lua" => runtime.exec("buf:close()").unwrap(),
                _ => {
                    let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
                    editor.close_buffer(id);
                }
            }
            // Closed from Lua, the job stops without needing a wake to notice
            // the close.
            if stop != "close from Lua" {
                assert!(install_ready(runtime.lua()).is_empty());
            }
            until_idle(&scheduler(&runtime), Duration::from_secs(2)).await;
            assert!(install_ready(runtime.lua()).is_empty(), "{stop}");
        }
    }

    /// Dropping the background runtime waits for its blocking tasks.
    #[test]
    fn quitting_does_not_wait_for_a_parse() {
        let background = tokio::runtime::Runtime::new().unwrap();
        let guard = background.enter();
        let (runtime, id) = deferring(&long_table());
        drop(guard);
        runtime.exec(r#"buf:insert(9, '"')"#).unwrap();
        refresh(&runtime, id);
        std::thread::yield_now();
        let started = Instant::now();
        drop(runtime);
        drop(background);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// Without the background machinery nothing would ever finish a deferred
    /// parse, so there is no deferring.
    #[test]
    fn an_embedding_without_jobs_parses_to_completion() {
        let mut editor = Editor::new();
        let id = editor.create_buffer_from_text(&long_table()[..40 * 1024]);
        let runtime = LuaRuntime::new(editor).unwrap();
        let handle = BufferHandle::new(id);
        runtime.lua().globals().set("buf", handle).unwrap();
        runtime.exec(r#"buf:set_language("lua")"#).unwrap();
        runtime.exec(r#"buf:insert(9, "'")"#).unwrap();
        refresh(&runtime, id);
        assert!(exact(&runtime, id));
    }

    #[tokio::test]
    async fn a_background_attach_brings_its_injected_layers() {
        let (runtime, id) = setup("text\n\n```lua\nlocal x = 1\n```\n", TINY);
        runtime.exec(r#"buf:set_language("markdown")"#).unwrap();
        drain_until_installed(&runtime, id).await;
        let syn = syntax::take(runtime.lua(), id).unwrap();
        assert!(syn.is_exact());
        assert!(syn.layers().iter().any(|layer| layer.language() == "lua"));
    }

    /// The state leaves the store while a query runs, so an error path that
    /// does not put it back would detach the language.
    #[test]
    fn a_malformed_capture_range_leaves_the_language_attached() {
        let (runtime, id) = {
            let mut editor = Editor::new();
            let id = editor.create_buffer_from_text("local x = 1\n");
            (LuaRuntime::new(editor).unwrap(), id)
        };
        let handle = BufferHandle::new(id);
        runtime.lua().globals().set("buf", handle).unwrap();
        runtime.exec(r#"buf:set_language("lua")"#).unwrap();
        for opts in ["{ from = 'x' }", "{ to = {} }"] {
            let raised: bool = runtime
                .eval(&format!(
                    "not pcall(function() buf:syntax_captures('(identifier) @i', {opts}) end)"
                ))
                .unwrap();
            assert!(raised);
        }
        let language: Option<String> = runtime.eval("buf:language()").unwrap();
        assert_eq!(language.as_deref(), Some("lua"));
        let found: usize = runtime
            .eval("#buf:syntax_captures('(identifier) @i')")
            .unwrap();
        assert_eq!(found, 1);
    }
}

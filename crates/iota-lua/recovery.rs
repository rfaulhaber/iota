//! Lua-level tests for the external-change policy (`runtime/core/recovery.lua`,
//! docs/workspaces_sessions.org WS-17) and `iota.buffer.reload`.
//!
//! The watcher is simulated: a test runs the `file-changed` hook from outside
//! any coroutine, as `watch::drain` does, then dispatches the spawned work and
//! drives the io. `iota.status` / `iota.message` are replaced by recorders
//! that keep the text and the buffer they were addressed to (WS-18).

use std::time::Duration;

use iota_core::editor::Editor;
use iota_core::view::ViewId;
use slotmap::Key;

use crate::client_request::ClientRequestEffect;
use crate::command::Dispatcher;
use crate::keymap::InputRouter;
use crate::runtime::LuaRuntime;
use crate::test_support::{TEST_CLIENT, client_requests, cmd, setup, ui_effects, undo, view_text};
use crate::ui;

const OLD: &str = "0123456789\nabcdefghij\n";
/// Same length as [`OLD`], so a caret keeps its offset when the file is
/// rewritten.
const NEW: &str = "ABCDEFGHIJ\n9876543210\n";

/// Pump the dispatcher until every parked command (a read, a prompt) has
/// resumed.
async fn drive_io(rt: &LuaRuntime, d: &mut Dispatcher) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while d.parked_count() > 0 {
        d.pump(rt.lua()).unwrap();
        if d.parked_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(
            std::time::Instant::now() < deadline,
            "io command never completed"
        );
    }
}

/// Record every `iota.status` / `iota.message` as `"<kind>: <text>"`, with
/// ` @<buffer id>` appended when it was addressed to a buffer, and count each
/// `buffer-open` in `OPENS` (the view it named, or `false`).
fn install_recorders(rt: &LuaRuntime) {
    rt.exec(
        r#"
        SAID = {}
        local function record(kind)
          return function(text, opts)
            local at = opts and opts.buffer and (" @" .. tostring(opts.buffer:id())) or ""
            SAID[#SAID + 1] = kind .. ": " .. text .. at
          end
        end
        iota.status = record("status")
        iota.message = record("message")
        OPENS = {}
        iota.hook.add("buffer-open", function(ev)
          OPENS[#OPENS + 1] = ev.view and ev.view:id() or false
        end, { id = "test.opens" })
        "#,
    )
    .unwrap();
}

/// What was said since the last call.
fn said(rt: &LuaRuntime) -> Vec<String> {
    rt.eval("local out = SAID; SAID = {}; return out").unwrap()
}

fn opens(rt: &LuaRuntime) -> usize {
    rt.eval("return #OPENS").unwrap()
}

fn write(dir: &tempfile::TempDir, name: &str, text: &str) -> String {
    let path = format!("{}/{name}", dir.path().display());
    fs_err::write(&path, text).unwrap();
    path
}

/// Open `path` into `v`, remember its buffer as the global `BUF`, and return
/// the buffer's id as the recorders print it.
async fn open(
    r: &mut InputRouter,
    rt: &LuaRuntime,
    d: &mut Dispatcher,
    v: ViewId,
    path: &str,
) -> String {
    cmd(r, rt, d, v, "edit", &[path]);
    drive_io(rt, d).await;
    rt.lua().globals().set("PATH", path).unwrap();
    rt.exec("BUF = iota.buffer.find(PATH)").unwrap();
    rt.eval("return tostring(BUF:id())").unwrap()
}

/// A fresh runtime with `OLD` on disk and open in the startup view.
async fn fixture() -> (
    LuaRuntime,
    Dispatcher,
    InputRouter,
    ViewId,
    tempfile::TempDir,
    String,
    String,
) {
    let (rt, mut d, mut r, v) = setup();
    install_recorders(&rt);
    let dir = tempfile::tempdir().unwrap();
    let path = write(&dir, "a.txt", OLD);
    let id = open(&mut r, &rt, &mut d, v, &path).await;
    (rt, d, r, v, dir, path, id)
}

/// What `watch::drain` does for a change to `BUF`, then the dispatch the
/// server's ownerless `after_segment` does.
fn fire(rt: &LuaRuntime, d: &mut Dispatcher, kind: &str) {
    rt.lua().globals().set("KIND", kind).unwrap();
    rt.exec(
        r#"iota.hook.run("file-changed", { buffer = BUF, path = BUF:file_path(), kind = KIND })"#,
    )
    .unwrap();
    d.drain_spawns(rt.lua());
}

fn define_caret_commands(rt: &LuaRuntime) {
    rt.exec(
        r#"iota.command.define("caret_at", function(ctx)
             local at = tonumber(ctx.args[1])
             ctx.view:set_selections({ { anchor = at, head = at } })
           end)
           iota.command.define("two_cursors", function(ctx)
             ctx.view:set_selections({ { anchor = 0, head = 0 }, { anchor = 6, head = 10 } }, 2)
           end)"#,
    )
    .unwrap();
}

fn caret_at(r: &mut InputRouter, rt: &LuaRuntime, d: &mut Dispatcher, v: ViewId, offset: usize) {
    cmd(r, rt, d, v, "caret_at", &[&offset.to_string()]);
}

/// A view's cursors as `(anchor, head)` pairs in display order, and the
/// primary's index.
fn cursor_set(rt: &LuaRuntime, view: ViewId) -> (Vec<(usize, usize)>, usize) {
    let editor = rt.lua().app_data_ref::<Editor>().unwrap();
    let view = editor.view(view).unwrap();
    let buffer = editor.buffer(view.buffer_id()).unwrap();
    let snapshot = view.snapshot(buffer);
    (
        snapshot
            .cursors
            .iter()
            .map(|c| (c.anchor, c.head))
            .collect(),
        snapshot.primary,
    )
}

fn head(rt: &LuaRuntime, view: ViewId) -> usize {
    let (cursors, primary) = cursor_set(rt, view);
    cursors[primary].1
}

fn is_modified(rt: &LuaRuntime) -> bool {
    rt.eval("return BUF:is_modified()").unwrap()
}

/// The focused view of the last layout the commands since the previous call
/// emitted.
fn focused_view(rt: &LuaRuntime) -> ViewId {
    ui_effects(rt)
        .into_iter()
        .rev()
        .find_map(|e| match e {
            ui::UiEffect::Layout { focused, .. } => Some(focused),
            _ => None,
        })
        .expect("no layout emitted")
}

/// Split `v`'s window; the new window's view.
fn split(r: &mut InputRouter, rt: &LuaRuntime, d: &mut Dispatcher, v: ViewId) -> ViewId {
    ui_effects(rt);
    cmd(r, rt, d, v, "split", &[]);
    focused_view(rt)
}

/// The command a prompt is parked on, and its message.
fn pending_prompt(rt: &LuaRuntime) -> Option<(crate::command::CommandId, String)> {
    client_requests(rt).into_iter().find_map(|e| match e {
        ClientRequestEffect::Prompt {
            command, message, ..
        } => Some((command, message)),
        _ => None,
    })
}

fn modified_message(path: &str, id: &str) -> String {
    format!("message: {path} changed on disk; unsaved changes kept (reload discards them) @{id}")
}

/// A clean buffer whose file changed reloads in place: the text is the file's,
/// the buffer is unmodified, the report is addressed to the buffer, and
/// `buffer-open` runs again naming the view that shows it.
#[tokio::test]
async fn a_changed_file_reloads_a_clean_buffer() {
    let (rt, mut d, _r, v, _dir, path, id) = fixture().await;
    let before = opens(&rt);
    said(&rt);

    fs_err::write(&path, NEW).unwrap();
    fire(&rt, &mut d, "modified");
    drive_io(&rt, &mut d).await;

    assert_eq!(view_text(&rt, v), NEW);
    assert!(!is_modified(&rt));
    assert_eq!(
        said(&rt),
        vec![format!("status: reloaded {path} (changed on disk) @{id}")]
    );
    assert_eq!(opens(&rt), before + 1, "modes and the LSP see the reload");
    let named: bool = rt
        .eval(&format!("return OPENS[#OPENS] == {}", v.data().as_ffi()))
        .unwrap();
    assert!(named, "the payload names the view showing the buffer");
}

/// Every view on the buffer keeps its own cursor set across the reload, a
/// multi-cursor set with its anchors and primary included.
#[tokio::test]
async fn every_view_keeps_its_own_cursors() {
    let (rt, mut d, mut r, v, _dir, path, _id) = fixture().await;
    define_caret_commands(&rt);
    let other = split(&mut r, &rt, &mut d, v);
    cmd(&mut r, &rt, &mut d, v, "two_cursors", &[]);
    caret_at(&mut r, &rt, &mut d, other, 15);
    let first = cursor_set(&rt, v);
    assert_eq!(first, (vec![(0, 0), (6, 10)], 1));

    fs_err::write(&path, NEW).unwrap();
    fire(&rt, &mut d, "modified");
    drive_io(&rt, &mut d).await;

    assert_eq!(view_text(&rt, v), NEW);
    assert_eq!(cursor_set(&rt, v), first);
    assert_eq!(cursor_set(&rt, other), (vec![(15, 15)], 0));
}

/// A caret past the new end is clamped to it; another view's stays.
#[tokio::test]
async fn a_caret_past_the_new_end_is_clamped() {
    let (rt, mut d, mut r, v, _dir, path, _id) = fixture().await;
    define_caret_commands(&rt);
    let other = split(&mut r, &rt, &mut d, v);
    caret_at(&mut r, &rt, &mut d, v, 15);
    caret_at(&mut r, &rt, &mut d, other, 2);

    fs_err::write(&path, "short\n").unwrap();
    fire(&rt, &mut d, "modified");
    drive_io(&rt, &mut d).await;

    assert_eq!(view_text(&rt, v), "short\n");
    assert_eq!(head(&rt, v), 6);
    assert_eq!(head(&rt, other), 2);
}

/// A caret the new text would leave inside a multi-byte character moves back
/// to the character's start, as the engine requires.
#[tokio::test]
async fn a_caret_inside_a_new_multibyte_character_snaps_back() {
    let (rt, mut d, mut r, v, _dir, path, _id) = fixture().await;
    define_caret_commands(&rt);
    caret_at(&mut r, &rt, &mut d, v, 2);

    // "a" is byte 0, "é" bytes 1..3: offset 2 is between them.
    fs_err::write(&path, "a\u{e9}cdefghij\n").unwrap();
    fire(&rt, &mut d, "modified");
    drive_io(&rt, &mut d).await;

    assert_eq!(view_text(&rt, v), "a\u{e9}cdefghij\n");
    assert_eq!(head(&rt, v), 1);
}

/// The reload is one undo node: a single undo brings back the text the buffer
/// held before it.
#[tokio::test]
async fn one_undo_restores_the_text_from_before_the_reload() {
    let (rt, mut d, _r, v, _dir, path, _id) = fixture().await;

    fs_err::write(&path, NEW).unwrap();
    fire(&rt, &mut d, "modified");
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), NEW);

    assert!(undo(&rt, v));
    assert_eq!(view_text(&rt, v), OLD);
}

/// A buffer with unsaved changes keeps its text and reports why.
#[tokio::test]
async fn a_modified_buffer_keeps_its_text() {
    let (rt, mut d, mut r, v, _dir, path, id) = fixture().await;
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap();
    said(&rt);

    fs_err::write(&path, NEW).unwrap();
    fire(&rt, &mut d, "modified");
    drive_io(&rt, &mut d).await;

    assert_eq!(view_text(&rt, v), format!("X{OLD}"));
    assert!(is_modified(&rt));
    assert_eq!(said(&rt), vec![modified_message(&path, &id)]);
}

/// A removed file produces a message; the text stays whether or not the buffer
/// is modified.
#[tokio::test]
async fn a_removed_file_is_a_message() {
    let (rt, mut d, mut r, v, _dir, path, id) = fixture().await;
    said(&rt);
    fs_err::remove_file(&path).unwrap();

    fire(&rt, &mut d, "removed");
    assert_eq!(d.parked_count(), 0, "nothing to reload");
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap();
    fire(&rt, &mut d, "removed");

    let line = format!("message: {path} removed on disk (saving recreates it) @{id}");
    assert_eq!(said(&rt), vec![line.clone(), line]);
    assert_eq!(view_text(&rt, v), format!("X{OLD}"));
}

/// With `file.autoread` off a clean buffer is only told about the change,
/// whether the setting is off for the buffer or for its workspace.
#[tokio::test]
async fn autoread_off_reports_without_reloading() {
    let (rt, mut d, _r, v, _dir, path, id) = fixture().await;
    said(&rt);
    fs_err::write(&path, NEW).unwrap();
    let line = format!("message: {path} changed on disk (reload to load it) @{id}");

    rt.exec(r#"iota.settings.set("file.autoread", false, { buffer = BUF })"#)
        .unwrap();
    fire(&rt, &mut d, "modified");
    assert_eq!(d.parked_count(), 0);
    assert_eq!(said(&rt), vec![line.clone()]);
    assert_eq!(view_text(&rt, v), OLD);

    rt.exec(
        r#"iota.settings.set("file.autoread", nil, { buffer = BUF })
           iota.settings.set("file.autoread", false, { scope = "workspace", buffer = BUF })"#,
    )
    .unwrap();
    fire(&rt, &mut d, "modified");
    assert_eq!(d.parked_count(), 0);
    assert_eq!(said(&rt), vec![line]);
    assert_eq!(view_text(&rt, v), OLD);

    rt.exec(r#"iota.settings.set("file.autoread", nil, { scope = "workspace", buffer = BUF })"#)
        .unwrap();
    fire(&rt, &mut d, "modified");
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), NEW, "back to the default: reload");
}

/// The user typing between the change and the end of the read makes the
/// buffer modified: the reload must not replace that text.
#[tokio::test]
async fn typing_during_the_read_refuses_the_reload() {
    let (rt, mut d, mut r, v, _dir, path, id) = fixture().await;
    said(&rt);

    fs_err::write(&path, NEW).unwrap();
    fire(&rt, &mut d, "modified");
    assert_eq!(d.parked_count(), 1, "the reload is parked on its read");
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "Z").unwrap();
    drive_io(&rt, &mut d).await;

    assert_eq!(view_text(&rt, v), format!("Z{OLD}"));
    assert_eq!(said(&rt), vec![modified_message(&path, &id)]);
}

/// Changes that arrive while a reload is parked each start a reload of their
/// own, and only the latest applies — whichever read finishes first — so the
/// buffer ends with the newest text after exactly one load.
#[tokio::test]
async fn only_the_latest_of_racing_reloads_applies() {
    let (rt, mut d, _r, v, _dir, path, id) = fixture().await;
    said(&rt);
    let before = opens(&rt);

    fire(&rt, &mut d, "modified");
    assert_eq!(d.parked_count(), 1);
    fs_err::write(&path, NEW).unwrap();
    fire(&rt, &mut d, "modified");
    fire(&rt, &mut d, "modified");
    assert_eq!(d.parked_count(), 3, "every change starts its own read");
    drive_io(&rt, &mut d).await;

    assert_eq!(view_text(&rt, v), NEW);
    assert_eq!(opens(&rt), before + 1, "the superseded reads are discarded");
    assert_eq!(
        said(&rt),
        vec![format!("status: reloaded {path} (changed on disk) @{id}")]
    );
}

/// A C-g sweep drops a parked reload without running its tail; the next
/// change reloads as if it had never started.
#[tokio::test]
async fn a_swept_reload_does_not_block_the_buffer() {
    let (rt, mut d, _r, v, _dir, path, _id) = fixture().await;

    fire(&rt, &mut d, "modified");
    assert_eq!(d.parked_count(), 1);
    d.cancel_all();
    fs_err::write(&path, NEW).unwrap();

    fire(&rt, &mut d, "modified");
    assert_eq!(d.parked_count(), 1);
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), NEW);
}

/// A buffer closed while its reload reads is left alone: nothing is applied,
/// nothing is reported.
#[tokio::test]
async fn a_buffer_closed_during_the_read_is_left_alone() {
    let (rt, mut d, _r, _v, _dir, path, _id) = fixture().await;
    said(&rt);

    fs_err::write(&path, NEW).unwrap();
    fire(&rt, &mut d, "modified");
    rt.exec("BUF:close()").unwrap();
    drive_io(&rt, &mut d).await;

    assert!(said(&rt).is_empty());
    assert!(!rt.eval::<bool>("return iota.buffer.is_open(BUF)").unwrap());
    let shown = rt.eval::<bool>("return iota.buffer.find(PATH) ~= nil");
    assert!(!shown.unwrap(), "the file did not come back");
}

/// A `file-changed` for a buffer that is already gone is ignored.
#[tokio::test]
async fn a_change_to_a_closed_buffer_is_ignored() {
    let (rt, mut d, _r, _v, _dir, _path, _id) = fixture().await;
    said(&rt);
    rt.exec("BUF:close()").unwrap();

    rt.exec(r#"iota.hook.run("file-changed", { buffer = BUF, path = PATH, kind = "modified" })"#)
        .unwrap();
    d.drain_spawns(rt.lua());

    assert!(said(&rt).is_empty());
    assert_eq!(d.parked_count(), 0);
}

/// A file that cannot be read any more (here: a directory now stands at the
/// path) leaves the buffer as it was and reports it.
#[tokio::test]
async fn an_unreadable_file_is_reported_and_leaves_the_buffer() {
    let (rt, mut d, _r, v, _dir, path, id) = fixture().await;
    said(&rt);
    fs_err::remove_file(&path).unwrap();
    fs_err::create_dir(&path).unwrap();

    fire(&rt, &mut d, "modified");
    drive_io(&rt, &mut d).await;

    assert_eq!(view_text(&rt, v), OLD);
    assert!(!is_modified(&rt));
    let out = said(&rt);
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(
        out[0].starts_with(&format!("message: reload {path}: "))
            && out[0].ends_with(&format!(" @{id}")),
        "{out:?}"
    );
}

/// The position store's held cursors for a buffer no window shows survive a
/// reload: the window that returns to the buffer lands where it left it.
#[tokio::test]
async fn the_held_position_survives_a_reload() {
    let (rt, mut d, mut r, v, dir, path, _id) = fixture().await;
    define_caret_commands(&rt);
    let other = write(&dir, "b.txt", "beta\n");
    caret_at(&mut r, &rt, &mut d, v, 15);
    cmd(&mut r, &rt, &mut d, v, "edit", &[&other]);
    drive_io(&rt, &mut d).await;
    let shown = focused_view(&rt);

    fs_err::write(&path, NEW).unwrap();
    fire(&rt, &mut d, "modified");
    drive_io(&rt, &mut d).await;

    cmd(&mut r, &rt, &mut d, shown, "buffer-alternate", &[]);
    let back = focused_view(&rt);
    assert_eq!(view_text(&rt, back), NEW);
    assert_eq!(head(&rt, back), 15);
}

/// `reload` on a modified buffer asks first; declining keeps the text, saying
/// yes replaces it and keeps the caret where it was.
#[tokio::test]
async fn reload_asks_before_discarding_changes() {
    let (rt, mut d, mut r, v, _dir, path, _id) = fixture().await;
    define_caret_commands(&rt);
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "junk")
        .unwrap();
    said(&rt);

    cmd(&mut r, &rt, &mut d, v, "reload", &[]);
    let (prompt, message) = pending_prompt(&rt).expect("a modified buffer is asked about");
    assert_eq!(
        message,
        format!("discard unsaved changes to {path}? (y/n) ")
    );
    d.resolve(prompt, Some("n".to_owned()));
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), format!("junk{OLD}"));
    assert_eq!(said(&rt), vec!["message: reload: cancelled".to_owned()]);

    caret_at(&mut r, &rt, &mut d, v, 9);
    cmd(&mut r, &rt, &mut d, v, "reload", &[]);
    let (prompt, _) = pending_prompt(&rt).unwrap();
    d.resolve(prompt, Some("y".to_owned()));
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), OLD);
    assert!(!is_modified(&rt));
    assert_eq!(head(&rt, v), 9, "the caret is kept, not reset to the top");
    assert_eq!(said(&rt), vec![format!("status: opened {path}")]);
}

/// A dismissed prompt cancels as well.
#[tokio::test]
async fn a_dismissed_reload_prompt_cancels() {
    let (rt, mut d, mut r, v, _dir, _path, _id) = fixture().await;
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "junk")
        .unwrap();
    said(&rt);

    cmd(&mut r, &rt, &mut d, v, "reload", &[]);
    let (prompt, _) = pending_prompt(&rt).unwrap();
    d.resolve(prompt, None);
    drive_io(&rt, &mut d).await;

    assert_eq!(view_text(&rt, v), format!("junk{OLD}"));
    assert_eq!(said(&rt), vec!["message: reload: cancelled".to_owned()]);
}

/// `reload` of an unmodified buffer has nothing to discard, so like `reload!`
/// / vim's `:e!` of a modified one it loads straight away, without a prompt.
#[tokio::test]
async fn reload_asks_only_when_there_is_something_to_discard() {
    let (rt, mut d, mut r, v, _dir, path, _id) = fixture().await;
    said(&rt);

    fs_err::write(&path, NEW).unwrap();
    cmd(&mut r, &rt, &mut d, v, "reload", &[]);
    assert!(pending_prompt(&rt).is_none());
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), NEW);

    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "junk")
        .unwrap();
    cmd(&mut r, &rt, &mut d, v, "reload!", &[]);
    assert!(pending_prompt(&rt).is_none());
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), NEW);

    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "junk")
        .unwrap();
    cmd(&mut r, &rt, &mut d, v, "e!", &[]);
    assert!(pending_prompt(&rt).is_none());
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), NEW);
}

/// A buffer with no file has nothing to reload, so even with unsaved changes
/// it reports that without asking first.
#[tokio::test]
async fn reload_of_a_pathless_buffer_reports_it() {
    let (rt, mut d, mut r, v) = setup();
    install_recorders(&rt);
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "junk")
        .unwrap();

    cmd(&mut r, &rt, &mut d, v, "reload", &[]);
    assert!(pending_prompt(&rt).is_none());
    drive_io(&rt, &mut d).await;

    assert_eq!(
        said(&rt),
        vec!["message: reload: the buffer has no file".to_owned()]
    );
}

/// `reload <path>` adopts another file, and a path that does not exist yet
/// is adopted as a new file rather than refused: only a reload of the
/// buffer's own file requires the file to be there.
#[tokio::test]
async fn reload_with_a_path_adopts_it_even_when_new() {
    let (rt, mut d, mut r, v, dir, _path, _id) = fixture().await;
    let other = write(&dir, "b.txt", "beta\n");
    said(&rt);

    cmd(&mut r, &rt, &mut d, v, "reload", &[&other]);
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), "beta\n");
    assert_eq!(said(&rt), vec![format!("status: opened {other}")]);

    let fresh = format!("{}/new.txt", dir.path().display());
    cmd(&mut r, &rt, &mut d, v, "reload", &[&fresh]);
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), "");
    assert_eq!(said(&rt), vec![format!("status: \"{fresh}\" [new file]")]);
    let adopted: String = rt.eval("return BUF:file_path()").unwrap();
    assert_eq!(adopted, fresh);
}

/// `reload` of the buffer's own file, once the file is gone, fails instead of
/// emptying the buffer.
#[tokio::test]
async fn reload_of_a_deleted_file_leaves_the_buffer() {
    let (rt, mut d, mut r, v, _dir, path, _id) = fixture().await;
    fs_err::remove_file(&path).unwrap();
    said(&rt);

    cmd(&mut r, &rt, &mut d, v, "reload", &[]);
    drive_io(&rt, &mut d).await;

    assert_eq!(view_text(&rt, v), OLD);
    assert!(!is_modified(&rt));
    assert_eq!(said(&rt), vec![format!("message: {path} no longer exists")]);

    // Naming the buffer's own file, in another spelling, is the same reload.
    let dir = camino::Utf8Path::new(&path).parent().unwrap();
    let spelled = format!("{dir}/./a.txt");
    cmd(&mut r, &rt, &mut d, v, "reload", &[&spelled]);
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), OLD);
    assert_eq!(
        said(&rt),
        vec![format!("message: {spelled} no longer exists")]
    );
}

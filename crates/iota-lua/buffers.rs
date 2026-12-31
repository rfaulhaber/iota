//! The navigation contract (plan item 79): a window switches the buffer it
//! shows without touching the buffer it showed before. `edit` opens a file
//! into its own buffer (or switches to it when already open), and the buffer
//! left behind stays reachable through the switcher. `reload` loads in place,
//! and killing a buffer gives every window that showed it another buffer.

use iota_core::editor::Editor;
use iota_core::view::ViewId;
use std::time::Duration;

use crate::client_request::ClientRequestEffect;
use crate::command::Dispatcher;
use crate::keymap::InputRouter;
use crate::runtime::LuaRuntime;
use crate::test_support::{
    TEST_CLIENT, client_requests, cmd, key, set_state, setup, setup_emacs, ui_effects, view_text,
};
use crate::ui;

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

/// The focused view of the client's last emitted layout, and the window
/// count.
fn focused(rt: &LuaRuntime) -> (ViewId, usize) {
    let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
    effects
        .into_iter()
        .rev()
        .find_map(|e| match e {
            ui::UiEffect::Layout {
                focused, windows, ..
            } => Some((focused, windows.len())),
            _ => None,
        })
        .expect("no layout emitted")
}

fn buffer_count(rt: &LuaRuntime) -> usize {
    rt.lua()
        .app_data_ref::<Editor>()
        .unwrap()
        .buffer_ids()
        .count()
}

fn write(dir: &tempfile::TempDir, name: &str, text: &str) -> String {
    let path = format!("{}/{name}", dir.path().display());
    fs_err::write(&path, text).unwrap();
    path
}

/// `edit` of a second file leaves the first buffer open with its text and
/// shows the new one in a fresh view; the startup scratch buffer, untouched,
/// is reused by the first load.
#[tokio::test]
async fn edit_opens_a_new_buffer_and_keeps_the_old_one() {
    let (rt, mut d, mut r, v) = setup();
    let dir = tempfile::tempdir().unwrap();
    let a = write(&dir, "a.txt", "alpha");
    let b = write(&dir, "b.txt", "beta");

    cmd(&mut r, &rt, &mut d, v, "edit", &[&a]);
    drive_io(&rt, &mut d).await;
    assert_eq!(
        view_text(&rt, v),
        "alpha",
        "the empty scratch is loaded in place"
    );
    assert_eq!(buffer_count(&rt), 1);

    // Edit the first buffer so it is worth keeping, then open the second.
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "!").unwrap();
    cmd(&mut r, &rt, &mut d, v, "edit", &[&b]);
    drive_io(&rt, &mut d).await;
    let (shown, windows) = focused(&rt);
    assert_ne!(shown, v, "a fresh view shows the new buffer");
    assert_eq!(windows, 1, "in the same window");
    assert_eq!(view_text(&rt, shown), "beta");
    assert_eq!(
        view_text(&rt, v),
        "!alpha",
        "the first buffer keeps its unsaved text"
    );
    assert_eq!(buffer_count(&rt), 2);
    assert!(
        rt.eval::<bool>("return #iota.buffers() == 2").unwrap(),
        "both reachable through iota.buffers()"
    );
}

/// `edit` of a file already open switches to its buffer instead of loading a
/// second copy, and `buffer-alternate` toggles back to where the caret was
/// left.
#[tokio::test]
async fn edit_of_an_open_file_switches_and_alternate_returns_to_the_left_caret() {
    let (rt, mut d, mut r, v) = setup();
    let dir = tempfile::tempdir().unwrap();
    let a = write(&dir, "a.txt", "alpha\nsecond");
    let b = write(&dir, "b.txt", "beta");
    cmd(&mut r, &rt, &mut d, v, "edit", &[&a]);
    drive_io(&rt, &mut d).await;
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap(); // caret at 1, modified
    cmd(&mut r, &rt, &mut d, v, "edit", &[&b]);
    drive_io(&rt, &mut d).await;
    let (vb, _) = focused(&rt);
    assert_eq!(view_text(&rt, vb), "beta");

    cmd(&mut r, &rt, &mut d, vb, "edit", &[&a]);
    drive_io(&rt, &mut d).await;
    let (va, _) = focused(&rt);
    assert_eq!(
        view_text(&rt, va),
        "Xalpha\nsecond",
        "switched, not reloaded"
    );
    assert_eq!(buffer_count(&rt), 2);
    assert_eq!(
        rt.lua()
            .app_data_ref::<Editor>()
            .unwrap()
            .view(va)
            .unwrap()
            .primary()
            .head_offset(
                rt.lua()
                    .app_data_ref::<Editor>()
                    .unwrap()
                    .buffer(
                        rt.lua()
                            .app_data_ref::<Editor>()
                            .unwrap()
                            .view(va)
                            .unwrap()
                            .buffer_id()
                    )
                    .unwrap()
            )
            .unwrap(),
        1,
        "the caret is back where the buffer was left"
    );

    cmd(&mut r, &rt, &mut d, va, "buffer-alternate", &[]);
    let (vb2, _) = focused(&rt);
    assert_eq!(view_text(&rt, vb2), "beta");
    // Bare `buffer` reads a name with the alternate as its default
    // (docs/commands.org §7): an empty submit is the alternate.
    cmd(&mut r, &rt, &mut d, vb2, "buffer", &[]);
    assert_eq!(
        rt.lua()
            .app_data_ref::<Editor>()
            .unwrap()
            .view(vb2)
            .unwrap()
            .state(),
        "command-line"
    );
    let statuses: Vec<String> = ui_effects(&rt)
        .into_iter()
        .filter_map(|e| match e {
            ui::UiEffect::Status(s) => Some(s),
            _ => None,
        })
        .collect();
    assert!(
        statuses
            .iter()
            .any(|s| s.starts_with("Buffer (default ") && s.ends_with("a.txt): ")),
        "{statuses:?}"
    );
    r.feed_key(rt.lua(), &mut d, TEST_CLIENT, vb2, "<cr>", None)
        .unwrap();
    let (va2, _) = focused(&rt);
    assert_eq!(view_text(&rt, va2), "Xalpha\nsecond");
}

/// `reload` is the in-place load: the buffer's text is replaced from disk
/// and the view stays. The unsaved "junk" makes it ask first.
#[tokio::test]
async fn reload_replaces_the_buffer_in_place() {
    let (rt, mut d, mut r, v) = setup();
    let dir = tempfile::tempdir().unwrap();
    let a = write(&dir, "a.txt", "alpha");
    cmd(&mut r, &rt, &mut d, v, "edit", &[&a]);
    drive_io(&rt, &mut d).await;
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "junk")
        .unwrap();
    cmd(&mut r, &rt, &mut d, v, "reload", &[]);
    let prompt = client_requests(&rt)
        .into_iter()
        .find_map(|e| match e {
            ClientRequestEffect::Prompt { command, .. } => Some(command),
            _ => None,
        })
        .expect("reload on a modified buffer asks first");
    d.resolve(prompt, Some("y".to_owned()));
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), "alpha");
    assert_eq!(buffer_count(&rt), 1);
}

/// `buffer <n>` / `<name>` / `buffer-next` / `buffer-prev` walk the open
/// buffers; an ambiguous name only reports that more than one buffer matches.
#[tokio::test]
async fn buffer_commands_select_by_index_name_and_neighbour() {
    let (rt, mut d, mut r, v) = setup();
    let dir = tempfile::tempdir().unwrap();
    let a = write(&dir, "one.txt", "1");
    let b = write(&dir, "two.txt", "2");
    let c = write(&dir, "three.txt", "3");
    cmd(&mut r, &rt, &mut d, v, "edit", &[&a]);
    drive_io(&rt, &mut d).await;
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "!").unwrap();
    cmd(&mut r, &rt, &mut d, v, "edit", &[&b]);
    drive_io(&rt, &mut d).await;
    let (v2, _) = focused(&rt);
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v2, "!").unwrap();
    cmd(&mut r, &rt, &mut d, v2, "edit", &[&c]);
    drive_io(&rt, &mut d).await;
    let (v3, _) = focused(&rt);
    assert_eq!(buffer_count(&rt), 3);

    cmd(&mut r, &rt, &mut d, v3, "buffer", &["1"]);
    let (s1, _) = focused(&rt);
    assert_eq!(view_text(&rt, s1), "!1");
    cmd(&mut r, &rt, &mut d, s1, "buffer", &["three"]);
    let (s3, _) = focused(&rt);
    assert_eq!(view_text(&rt, s3), "3");
    cmd(&mut r, &rt, &mut d, s3, "buffer-next", &[]);
    let (s1b, _) = focused(&rt);
    assert_eq!(view_text(&rt, s1b), "!1", "next wraps to the first");
    cmd(&mut r, &rt, &mut d, s1b, "buffer-prev", &[]);
    let (s3b, _) = focused(&rt);
    assert_eq!(view_text(&rt, s3b), "3");
    let _ = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
    cmd(&mut r, &rt, &mut d, s3b, "buffer", &["t"]);
    let messages: Vec<String> = rt
        .lua()
        .app_data_ref::<ui::UiEffects>()
        .unwrap()
        .drain()
        .into_iter()
        .filter_map(|e| match e {
            ui::UiEffect::Message(m) => Some(m),
            _ => None,
        })
        .collect();
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("more than one buffer")),
        "{messages:?}"
    );
}

/// `kill-buffer` closes the buffer. A window showing it switches to its
/// alternate, or to a fresh scratch for the last buffer. Without `!`, killing
/// a modified buffer is refused.
#[tokio::test]
async fn kill_buffer_rehomes_windows_and_refuses_unsaved_changes() {
    let (rt, mut d, mut r, v) = setup();
    let dir = tempfile::tempdir().unwrap();
    let a = write(&dir, "a.txt", "alpha");
    let b = write(&dir, "b.txt", "beta");
    cmd(&mut r, &rt, &mut d, v, "edit", &[&a]);
    drive_io(&rt, &mut d).await;
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "!").unwrap();
    cmd(&mut r, &rt, &mut d, v, "edit", &[&b]);
    drive_io(&rt, &mut d).await;
    let (vb, _) = focused(&rt);
    assert_eq!(buffer_count(&rt), 2);

    cmd(&mut r, &rt, &mut d, vb, "kill-buffer", &[]);
    let (va, windows) = focused(&rt);
    assert_eq!(windows, 1);
    assert_eq!(
        view_text(&rt, va),
        "!alpha",
        "the window shows the alternate"
    );
    assert_eq!(buffer_count(&rt), 1);

    let _ = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
    cmd(&mut r, &rt, &mut d, va, "kill-buffer", &[]);
    assert_eq!(buffer_count(&rt), 1, "a modified buffer is refused");
    cmd(&mut r, &rt, &mut d, va, "kill-buffer", &["!"]);
    let (vs, _) = focused(&rt);
    assert_eq!(
        view_text(&rt, vs),
        "",
        "the last buffer's window gets a fresh scratch"
    );
    assert_eq!(buffer_count(&rt), 1);
}

/// Lua may close a buffer that a window shows, unsaved or not. The window goes
/// on to its alternate, and the file is opened again where its caret was.
#[tokio::test]
async fn closing_a_buffer_from_lua_moves_its_window_on() {
    let (rt, mut d, mut r, v) = setup();
    let dir = tempfile::tempdir().unwrap();
    let names = ["a.txt", "b.txt", "c.txt"].map(|name| write(&dir, name, name));
    for name in &names {
        cmd(&mut r, &rt, &mut d, v, "edit", &[name]);
        drive_io(&rt, &mut d).await;
    }
    let (last, _) = focused(&rt);
    cmd(&mut r, &rt, &mut d, last, "buffer", &["a.txt"]);
    let (first, _) = focused(&rt);
    rt.exec(
        r#"DOOMED = iota.buffer.resolve("a.txt")
           local views = DOOMED:views()
           views[#views]:set_selections({ { anchor = 4, head = 4 } })
           DOOMED:insert(0, "!")
           DOOMED:close()
           DOOMED:close()"#,
    )
    .unwrap();

    let (next, windows) = focused(&rt);
    assert_ne!(next, first);
    assert_eq!((view_text(&rt, next).as_str(), windows), ("c.txt", 1));
    assert_eq!(buffer_count(&rt), 2);
    cmd(&mut r, &rt, &mut d, next, "edit", &[&names[0]]);
    drive_io(&rt, &mut d).await;
    let (again, _) = focused(&rt);
    assert_eq!(view_text(&rt, again), "a.txt");
    let editor = rt.lua().app_data_ref::<Editor>().unwrap();
    let view = editor.view(again).unwrap();
    let text = editor.buffer(view.buffer_id()).unwrap();
    assert_eq!(view.primary().head_offset(text), Some(5));
}

/// `:bd! name` closes the buffer it names whatever is unsaved in it, and
/// `:bd!` alone the one in the window.
#[tokio::test]
async fn ex_bd_bang_closes_the_buffer_it_names() {
    for command in ["bd!", "bdelete!"] {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.txt", "alpha");
        let b = write(&dir, "b.txt", "beta");
        cmd(&mut r, &rt, &mut d, v, "edit", &[&a]);
        drive_io(&rt, &mut d).await;
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "!").unwrap();
        cmd(&mut r, &rt, &mut d, v, "edit", &[&b]);
        drive_io(&rt, &mut d).await;
        let (vb, _) = focused(&rt);
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, vb, "?").unwrap();
        assert_eq!(buffer_count(&rt), 2);

        cmd(&mut r, &rt, &mut d, vb, command, &["a.txt"]);
        assert_eq!(buffer_count(&rt), 1, "{command} a.txt");
        assert_eq!(view_text(&rt, vb), "?beta", "{command} a.txt");

        cmd(&mut r, &rt, &mut d, vb, command, &[]);
        let (vs, _) = focused(&rt);
        assert_eq!(view_text(&rt, vs), "", "{command}");
    }
}

/// `edit` in one of two windows on the same buffer switches only that window
/// (the other keeps showing the old buffer). This guards against the item-72
/// flip.
#[tokio::test]
async fn edit_in_a_split_switches_only_that_window() {
    let (rt, mut d, mut r, v) = setup();
    let dir = tempfile::tempdir().unwrap();
    let a = write(&dir, "a.txt", "alpha");
    let b = write(&dir, "b.txt", "beta");
    cmd(&mut r, &rt, &mut d, v, "edit", &[&a]);
    drive_io(&rt, &mut d).await;
    set_state(&rt, v, "normal");
    key(&mut r, &rt, &mut d, v, "C-w");
    key(&mut r, &rt, &mut d, v, "s");
    let (second, windows) = focused(&rt);
    assert_eq!(windows, 2);
    assert_ne!(second, v);
    cmd(&mut r, &rt, &mut d, second, "edit", &[&b]);
    drive_io(&rt, &mut d).await;
    let (shown, windows) = focused(&rt);
    assert_eq!(windows, 2);
    assert_eq!(view_text(&rt, shown), "beta");
    assert_eq!(
        view_text(&rt, v),
        "alpha",
        "the other window still shows the first buffer"
    );
}

/// `list-buffers` rows carry index, modified flag and name; `<cr>` on a row
/// shows that buffer in the window the list came from.
#[tokio::test]
async fn list_buffers_rows_and_enter_switches() {
    let (rt, mut d, mut r, v) = setup();
    let dir = tempfile::tempdir().unwrap();
    let a = write(&dir, "a.txt", "alpha");
    let b = write(&dir, "b.txt", "beta");
    cmd(&mut r, &rt, &mut d, v, "edit", &[&a]);
    drive_io(&rt, &mut d).await;
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "!").unwrap();
    cmd(&mut r, &rt, &mut d, v, "edit", &[&b]);
    drive_io(&rt, &mut d).await;
    let (vb, _) = focused(&rt);
    set_state(&rt, vb, "normal");
    cmd(&mut r, &rt, &mut d, vb, "list-buffers", &[]);
    let (results, windows) = focused(&rt);
    assert_eq!(windows, 2, "the results split");
    let text = view_text(&rt, results);
    assert!(text.contains("  1 + ") && text.contains("a.txt"), "{text}");
    assert!(text.contains("  2   ") && text.contains("b.txt"), "{text}");
    key(&mut r, &rt, &mut d, results, "<cr>");
    let (shown, _) = focused(&rt);
    assert_eq!(view_text(&rt, shown), "!alpha");
}

/// A name given with `buffer:set_name` comes before the path, which comes
/// before the stand-in. The path stays what the buffer reads and writes.
#[tokio::test]
async fn a_buffers_name_is_the_given_one_then_its_path() {
    let (rt, _d, _r, _v) = setup();
    let names = rt
        .eval::<Vec<String>>(
            r#"local buf = iota.buffers()[1]
               local names = { iota.buffer.name(buf) }
               assert(buf:name() == nil)
               buf:set_file_path("/tmp/a.txt")
               names[2] = iota.buffer.name(buf)
               assert(buf:name() == nil)
               buf:set_name("notes")
               names[3] = iota.buffer.name(buf)
               assert(buf:name() == "notes" and buf:file_path() == "/tmp/a.txt")
               buf:set_name("")
               names[4] = iota.buffer.name(buf)
               buf:set_name("notes")
               buf:set_name(nil)
               names[5] = iota.buffer.name(buf)
               return names"#,
        )
        .unwrap();
    assert_eq!(
        names,
        [
            "[No Name]",
            "/tmp/a.txt",
            "notes",
            "/tmp/a.txt",
            "/tmp/a.txt"
        ]
    );
}

// ── Buffer names on a typed command line ─────────────────────────────

/// Type `line` at the command line of whichever package is loaded, without
/// submitting it.
fn type_command(rt: &LuaRuntime, d: &mut Dispatcher, r: &mut InputRouter, v: ViewId, line: &str) {
    if rt
        .eval::<bool>("return iota.state.__defs.normal ~= nil")
        .unwrap()
    {
        set_state(rt, v, "normal");
        key(r, rt, d, v, ":");
    } else {
        key(r, rt, d, v, "M-x");
    }
    r.feed_text(rt.lua(), d, TEST_CLIENT, v, line).unwrap();
}

/// Type `line` and submit it: the messages that brought, and the view the
/// window shows if it changed.
fn run_typed(
    rt: &LuaRuntime,
    d: &mut Dispatcher,
    r: &mut InputRouter,
    v: ViewId,
    line: &str,
) -> (Vec<String>, Option<ViewId>) {
    type_command(rt, d, r, v, line);
    ui_effects(rt);
    key(r, rt, d, v, "<cr>");
    let (mut messages, mut shown) = (Vec::new(), None);
    for effect in ui_effects(rt) {
        match effect {
            ui::UiEffect::Message(message) => messages.push(message),
            ui::UiEffect::Layout { focused, .. } => shown = Some(focused),
            _ => {}
        }
    }
    (messages, shown)
}

/// Open a buffer called each of `names`, with unsaved text that says which it
/// is: its name and its place in the list.
fn open_named(rt: &LuaRuntime, names: &[&str]) {
    for (i, name) in names.iter().enumerate() {
        rt.lua().globals().set("NAME", *name).unwrap();
        rt.exec(&format!(
            r##"local buf = iota.create_buffer("")
               buf:insert(0, NAME .. "#{i}")
               buf:set_name(NAME)"##
        ))
        .unwrap();
    }
}

/// The text of every open buffer but the startup one, which is empty.
fn open_texts(rt: &LuaRuntime) -> Vec<String> {
    rt.eval(
        r#"local out = {}
           for _, buf in ipairs(iota.buffers()) do
             if buf:len_bytes() > 0 then out[#out + 1] = buf:text() end
           end
           table.sort(out)
           return out"#,
    )
    .unwrap()
}

const NOTHING_SAID: [&str; 0] = [];

const VIM: fn() -> (LuaRuntime, Dispatcher, InputRouter, ViewId) = setup;
const EMACS: fn() -> (LuaRuntime, Dispatcher, InputRouter, ViewId) = setup_emacs;

#[tokio::test]
async fn a_typed_buffer_name_keeps_its_spaces() {
    for (package, command) in [
        (VIM, "b"),
        (VIM, "buffer"),
        (EMACS, "buffer"),
        (EMACS, "switch-to-buffer"),
    ] {
        let (rt, mut d, mut r, v) = package();
        open_named(&rt, &["git: iota", "git: dotfiles", "git: iota-old"]);
        let line = format!("{command} git: iota ");
        let (messages, shown) = run_typed(&rt, &mut d, &mut r, v, &line);
        assert_eq!(messages, NOTHING_SAID, "{line}");
        assert_eq!(view_text(&rt, shown.unwrap()), "git: iota#0", "{line}");
    }
}

/// Which typed words a name takes: all of them, but for a choice declared
/// after it. A command that declares anything else after the buffer keeps the
/// plain split, and no grammar's escapes apply.
#[tokio::test]
async fn a_buffer_parameter_takes_the_rest_of_the_line() {
    let (rt, _d, _r, _v) = setup();
    rt.exec(
        r#"local buffer = { "name", type = "buffer" }
           iota.command.define("tag", function() end, { params = { buffer, { "tag" } } })
           local function split(name, text)
             return table.concat(iota.command.split_args(name, text, { unescape = true }), "|")
           end
           local function same(got, want) assert(got == want, got) end
           same(split("kill-buffer", " git: iota  !  "), "git: iota|!")
           same(split("kill-buffer", " git: iota!"), "git: iota!")
           same(split("kill-buffer", " !"), "!")
           same(split("kill-buffer", ""), "")
           same(split("buffer", " git: iota !"), "git: iota !")
           same(split("buffer", [[ a\ b]]), [[a\ b]])
           same(split("tag", " one two"), "one|two")"#,
    )
    .unwrap();
}

/// Every spelling that closes a buffer closes the one named, and once that is
/// gone, no other.
#[tokio::test]
async fn a_typed_kill_closes_only_the_buffer_it_names() {
    for (package, line) in [
        (VIM, "kill-buffer git: iota !"),
        (VIM, "bd git: iota !"),
        (VIM, "bdelete git: iota !"),
        (VIM, "bd! git: iota"),
        (VIM, "bdelete! git: iota"),
        (EMACS, "kill-buffer git: iota !"),
    ] {
        let (rt, mut d, mut r, v) = package();
        open_named(&rt, &["git: iota", "git: dotfiles"]);
        let (messages, _) = run_typed(&rt, &mut d, &mut r, v, line);
        assert_eq!(messages, NOTHING_SAID, "{line}");
        assert_eq!(open_texts(&rt), ["git: dotfiles#1"], "{line}");

        let (messages, _) = run_typed(&rt, &mut d, &mut r, v, line);
        assert_eq!(messages, ["no buffer matches git: iota"], "{line}");
        assert_eq!(open_texts(&rt), ["git: dotfiles#1"], "{line}");
    }
}

#[tokio::test]
async fn a_typed_kill_without_a_bang_refuses_unsaved_changes() {
    for line in ["kill-buffer git: iota", "bd git: iota", "bdelete git: iota"] {
        let (rt, mut d, mut r, v) = setup();
        open_named(&rt, &["git: iota", "git: dotfiles"]);
        let (messages, _) = run_typed(&rt, &mut d, &mut r, v, line);
        assert_eq!(
            messages,
            ["E89: No write since last change for buffer git: iota"],
            "{line}"
        );
        assert_eq!(open_texts(&rt).len(), 2, "{line}");
    }
}

/// Nothing in a name says which of the buffers that share it is meant.
#[tokio::test]
async fn a_shared_name_is_ambiguous() {
    for line in [
        "kill-buffer notes !",
        "bd! notes",
        "buffer notes",
        "b notes",
    ] {
        let (rt, mut d, mut r, v) = setup();
        open_named(&rt, &["notes", "notes"]);
        let (messages, _) = run_typed(&rt, &mut d, &mut r, v, line);
        assert_eq!(messages, ["more than one buffer matches notes"], "{line}");
        assert_eq!(open_texts(&rt), ["notes#0", "notes#1"], "{line}");
        assert_eq!(view_text(&rt, v), "", "{line}");
    }
}

/// A number is a buffer's place in the list, unless another is called that.
#[tokio::test]
async fn a_number_that_is_also_a_name_is_ambiguous() {
    let (rt, mut d, mut r, v) = setup();
    open_named(&rt, &["first", "2", "7"]);
    let index_two = rt
        .eval::<String>("return iota.buffer.list()[2].name")
        .unwrap();
    assert_eq!(index_two, "first");
    let (messages, _) = run_typed(&rt, &mut d, &mut r, v, "kill-buffer 2 !");
    assert_eq!(messages, ["more than one buffer matches 2"]);
    assert_eq!(open_texts(&rt).len(), 3);
    let (messages, _) = run_typed(&rt, &mut d, &mut r, v, "kill-buffer 7 !");
    assert_eq!(messages, NOTHING_SAID);
    assert_eq!(open_texts(&rt), ["2#1", "first#0"]);
    let (messages, _) = run_typed(&rt, &mut d, &mut r, v, "kill-buffer 7 !");
    assert_eq!(messages, ["no buffer 7"]);
}

/// What a command line cannot tell apart is not guessed: a name that ends in
/// the bang, and names that differ in the blanks around them.
#[tokio::test]
async fn a_kill_that_reads_two_ways_closes_nothing() {
    for names in [["git", "git !"], ["git", "git "]] {
        let (rt, mut d, mut r, v) = setup();
        open_named(&rt, &names);
        let (messages, _) = run_typed(&rt, &mut d, &mut r, v, "kill-buffer git !");
        assert_eq!(messages, ["more than one buffer matches git"], "{names:?}");
        assert_eq!(open_texts(&rt).len(), 2, "{names:?}");
    }
}

/// The bang of vim's `:bd!` is on the command, so none of it is in the name.
#[tokio::test]
async fn a_bang_on_the_command_leaves_nothing_to_guess() {
    for command in ["bd!", "bdelete!"] {
        let (rt, mut d, mut r, v) = setup();
        open_named(&rt, &["git", "git !"]);
        let (messages, _) = run_typed(&rt, &mut d, &mut r, v, &format!("{command} git"));
        assert_eq!(messages, NOTHING_SAID, "{command}");
        assert_eq!(open_texts(&rt), ["git !#1"], "{command}");
        let (messages, _) = run_typed(&rt, &mut d, &mut r, v, &format!("{command} git !"));
        assert_eq!(messages, NOTHING_SAID, "{command}");
        assert_eq!(open_texts(&rt), [""; 0], "{command}");
    }
}

/// When the only buffer a line can mean is called all of it, the bang is part
/// of the name, and discarding its changes takes one more.
#[tokio::test]
async fn a_name_that_ends_in_the_bang_closes_its_only_buffer() {
    let (rt, mut d, mut r, v) = setup();
    open_named(&rt, &["git !", "notes"]);
    let (messages, _) = run_typed(&rt, &mut d, &mut r, v, "kill-buffer git !");
    assert_eq!(
        messages,
        ["E89: No write since last change for buffer git !"]
    );
    let (messages, _) = run_typed(&rt, &mut d, &mut r, v, "kill-buffer git ! !");
    assert_eq!(messages, NOTHING_SAID);
    assert_eq!(open_texts(&rt), ["notes#1"]);
}

#[tokio::test]
async fn a_script_kills_the_buffer_it_holds() {
    let (rt, mut d, mut r, v) = setup();
    open_named(&rt, &["git", "git !"]);
    rt.exec(
        r#"local held
           for _, buf in ipairs(iota.buffers()) do if buf:name() == "git" then held = buf end end
           iota.command.define("kill-held", function(ctx)
             iota.command.run(ctx, "kill-buffer", { held, "!" })
           end)"#,
    )
    .unwrap();
    cmd(&mut r, &rt, &mut d, v, "kill-held", &[]);
    assert_eq!(open_texts(&rt), ["git !#1"]);
}

/// A path that has the bang does not settle it when another buffer is called
/// all of the text.
#[tokio::test]
async fn a_bang_in_the_path_leaves_another_buffers_name_ambiguous() {
    let (rt, mut d, mut r, v) = setup();
    open_named(&rt, &["git", "git !"]);
    rt.exec("iota.buffers()[2]:set_file_path('/src/git !')")
        .unwrap();
    let (messages, _) = run_typed(&rt, &mut d, &mut r, v, "kill-buffer git !");
    assert_eq!(messages, ["more than one buffer matches git"]);
    assert_eq!(open_texts(&rt).len(), 2);
}

/// The bang may be the end of a part of the name or the path too.
#[tokio::test]
async fn a_bang_that_a_part_of_the_name_has_does_not_discard() {
    for (name, path) in [
        ("git ! old", None),
        ("src/git !", None),
        ("notes", Some("/src/git !")),
    ] {
        let (rt, mut d, mut r, v) = setup();
        open_named(&rt, &[name]);
        rt.lua().globals().set("PATH", path).unwrap();
        rt.exec("iota.buffers()[2]:set_file_path(PATH)").unwrap();
        let (messages, _) = run_typed(&rt, &mut d, &mut r, v, "kill-buffer git !");
        assert_eq!(
            messages,
            [format!("E89: No write since last change for buffer {name}")]
        );
        let (messages, _) = run_typed(&rt, &mut d, &mut r, v, "kill-buffer git ! !");
        assert_eq!(messages, NOTHING_SAID, "{name}");
        assert_eq!(open_texts(&rt), [""; 0], "{name}");
    }
}

/// Open the page `command` fills and close its window with `q`: its buffer
/// stays open. The view the window is back to.
fn read_page(
    rt: &LuaRuntime,
    d: &mut Dispatcher,
    r: &mut InputRouter,
    v: ViewId,
    command: &str,
) -> ViewId {
    let (messages, page) = run_typed(rt, d, r, v, command);
    assert_eq!(messages, NOTHING_SAID, "{command}");
    key(r, rt, d, page.unwrap(), "q");
    focused(rt).0
}

/// A page about something has it in its name. Once read, the page does not
/// stand in the way of a file that part of a name finds.
#[tokio::test]
async fn a_part_of_a_name_finds_the_file_and_not_a_page_about_it() {
    for page in ["help split", "describe-command split"] {
        for line in [
            "b split",
            "buffer split",
            "bd split !",
            "bd! split",
            "kill-buffer split !",
        ] {
            let (rt, mut d, mut r, v) = setup();
            open_named(&rt, &["other.rs", "split.rs"]);
            let v = read_page(&rt, &mut d, &mut r, v, page);
            let (messages, shown) = run_typed(&rt, &mut d, &mut r, v, line);
            assert_eq!(messages, NOTHING_SAID, "{page}, {line}");
            if line.starts_with("b ") || line.starts_with("buffer") {
                assert_eq!(
                    view_text(&rt, shown.unwrap()),
                    "split.rs#1",
                    "{page}, {line}"
                );
            } else {
                let left = open_texts(&rt);
                assert!(!left.contains(&"split.rs#1".to_owned()), "{page}, {line}");
                assert!(left.contains(&"other.rs#0".to_owned()), "{page}, {line}");
            }
        }
    }
}

/// The page is still there for its whole name, which is what completion
/// types, and for its place in the list.
#[tokio::test]
async fn a_page_is_found_by_its_whole_name_or_its_index() {
    for (line, found) in [
        ("b Help: split", true),
        ("b 2", true),
        ("b split", false),
        ("b Help", false),
    ] {
        let (rt, mut d, mut r, v) = setup();
        let v = read_page(&rt, &mut d, &mut r, v, "help split");
        let (messages, shown) = run_typed(&rt, &mut d, &mut r, v, line);
        if found {
            assert_eq!(messages, NOTHING_SAID, "{line}");
            assert!(view_text(&rt, shown.unwrap()).contains("split"), "{line}");
        } else {
            let part = line.trim_start_matches("b ");
            assert_eq!(messages, [format!("no buffer matches {part}")]);
        }
    }
}

/// A prompt hands over what was typed, blanks and all.
#[tokio::test]
async fn blanks_around_an_index_do_not_matter() {
    let (rt, _d, _r, _v) = setup();
    open_named(&rt, &["first", "second"]);
    let found: String = rt
        .eval(r#"return iota.buffer.resolve(" 2 "):name()"#)
        .unwrap();
    assert_eq!(found, "first");
}

/// A file keeps being found by its path, whole or in part, once it has a name.
#[tokio::test]
async fn a_named_file_is_found_by_its_path_too() {
    for (line, found) in [
        ("b /tmp/dir/my file.txt", true),
        ("b my file", true),
        ("b my notes", true),
        ("b other", false),
    ] {
        let (rt, mut d, mut r, v) = setup();
        open_named(&rt, &["my notes", "scratch"]);
        rt.exec(
            r#"for _, buf in ipairs(iota.buffers()) do
                 if buf:name() == "my notes" then buf:set_file_path("/tmp/dir/my file.txt") end
               end"#,
        )
        .unwrap();
        let (messages, shown) = run_typed(&rt, &mut d, &mut r, v, line);
        if found {
            assert_eq!(messages, NOTHING_SAID, "{line}");
            assert_eq!(view_text(&rt, shown.unwrap()), "my notes#0", "{line}");
        } else {
            assert_eq!(messages, ["no buffer matches other"]);
        }
    }
}

/// An empty answer to `buffer` is the alternate itself, whatever other buffer
/// has its name.
#[tokio::test]
async fn the_default_buffer_is_the_alternate_not_its_name() {
    let (rt, mut d, mut r, v) = setup();
    open_named(&rt, &["notes", "notes"]);
    let first = run_typed(&rt, &mut d, &mut r, v, "b 3").1.unwrap();
    assert_eq!(view_text(&rt, first), "notes#1");
    let second = run_typed(&rt, &mut d, &mut r, first, "b 2").1.unwrap();
    assert_eq!(view_text(&rt, second), "notes#0");

    run_typed(&rt, &mut d, &mut r, second, "b");
    key(&mut r, &rt, &mut d, second, "<cr>");
    let (back, _) = focused(&rt);
    assert_eq!(view_text(&rt, back), "notes#1");
}

/// The default may close while its prompt waits.
#[tokio::test]
async fn a_default_that_closed_meanwhile_is_not_replaced_by_another() {
    let (rt, mut d, mut r, v) = setup();
    open_named(&rt, &["notes", "notes-old"]);
    let first = run_typed(&rt, &mut d, &mut r, v, "b 2").1.unwrap();
    let second = run_typed(&rt, &mut d, &mut r, first, "b 1").1.unwrap();
    run_typed(&rt, &mut d, &mut r, second, "b");
    rt.exec("iota.buffers()[2]:close()").unwrap();
    ui_effects(&rt);
    key(&mut r, &rt, &mut d, second, "<cr>");
    assert!(ui_effects(&rt).contains(&ui::UiEffect::Message("the buffer was closed".to_owned())),);
    assert_eq!(view_text(&rt, second), "");
}

/// Completing a name that is partly typed replaces all of it.
#[tokio::test]
async fn completing_a_buffer_name_replaces_what_was_typed_of_it() {
    for (package, command) in [
        (VIM, "b"),
        (VIM, "bd!"),
        (VIM, "kill-buffer"),
        (EMACS, "switch-to-buffer"),
    ] {
        for (typed, name) in [
            ("git: io", "git: iota"),
            ("git: ", "git: iota"),
            ("/tmp/a.t", "/tmp/a.txt"),
        ] {
            let (rt, mut d, mut r, v) = package();
            open_named(&rt, &[name]);
            type_command(&rt, &mut d, &mut r, v, &format!("{command} {typed}"));
            // Open the panel, select its first row, accept it.
            for token in ["<tab>", "<tab>", "<cr>"] {
                key(&mut r, &rt, &mut d, v, token);
            }
            let line = rt
                .eval::<Option<String>>(
                    "return iota.commandline.line(iota.buffers()[1]:views()[1])",
                )
                .unwrap();
            assert_eq!(line, Some(format!("{command} {name}")), "{command} {typed}");
        }
    }
}

/// A name may hold a newline, and `list-buffers` still gives each buffer one
/// row: `<cr>` reads the index off the row it is on.
#[tokio::test]
async fn list_buffers_keeps_a_name_on_its_row() {
    let (rt, mut d, mut r, v) = setup();
    set_state(&rt, v, "normal");
    rt.exec(r#"iota.buffers()[1]:set_name("one\n  7 two")"#)
        .unwrap();
    cmd(&mut r, &rt, &mut d, v, "list-buffers", &[]);
    let (results, _) = focused(&rt);
    let text = view_text(&rt, results);
    assert_eq!(text.lines().next(), Some("  1   one   7 two"), "{text}");
}

/// The window that shows the list is not in it, whatever it showed before,
/// and the other rows keep the numbers `buffer` takes.
#[tokio::test]
async fn list_buffers_leaves_out_its_own_window() {
    let (rt, mut d, mut r, v) = setup();
    set_state(&rt, v, "normal");
    cmd(&mut r, &rt, &mut d, v, "list-modes", &[]);
    let (results, _) = focused(&rt);
    open_named(&rt, &["notes"]);
    let row = rt
        .eval::<String>("return string.format('%3d + %s', #iota.buffers(), 'notes')")
        .unwrap();
    assert_eq!(row, "  3 + notes");
    cmd(&mut r, &rt, &mut d, results, "list-buffers", &[]);
    assert_eq!(view_text(&rt, results), format!("  1   [No Name]\n{row}\n"));
    assert!(ui_effects(&rt).contains(&ui::UiEffect::Status("2 buffers".to_owned())));
}

/// Results that are no longer on screen are a buffer like any other: the list
/// opens a window of its own and does not fill them.
#[tokio::test]
async fn list_buffers_has_a_row_for_results_that_left_the_screen() {
    let (rt, mut d, mut r, v) = setup();
    set_state(&rt, v, "normal");
    cmd(&mut r, &rt, &mut d, v, "list-modes", &[]);
    let (left, _) = focused(&rt);
    cmd(&mut r, &rt, &mut d, left, "close-window", &[]);
    assert_eq!(focused(&rt), (v, 1));
    let text = view_text(&rt, left);
    cmd(&mut r, &rt, &mut d, v, "list-buffers", &[]);
    let (results, _) = focused(&rt);
    assert_ne!(results, left);
    assert_eq!(
        view_text(&rt, results),
        "  1   [No Name]\n  2 + Modes\n",
        "beside it: {text}"
    );
    assert_eq!(view_text(&rt, left), text);
}

/// The command line's `buffer` source completes buffer names after `b `.
#[tokio::test]
async fn buffer_completion_source_lists_names_after_a_buffer_command() {
    let (rt, mut d, mut r, v) = setup();
    let dir = tempfile::tempdir().unwrap();
    let a = write(&dir, "alpha.txt", "alpha");
    cmd(&mut r, &rt, &mut d, v, "edit", &[&a]);
    drive_io(&rt, &mut d).await;
    let names: Vec<String> = rt
        .eval(
            r#"
            local src
            for _, s in ipairs(iota.completion.__sources or iota.completion.sources()) do
              if s.name == "buffer" then src = s end
            end
            return src.complete({ text = "b al", prefix = "al" })
            "#,
        )
        .unwrap();
    assert_eq!(names.len(), 1);
    assert!(names[0].ends_with("alpha.txt"), "{names:?}");
    let none: Option<Vec<String>> = rt
        .eval(
            r#"
            local src
            for _, s in ipairs(iota.completion.__sources or iota.completion.sources()) do
              if s.name == "buffer" then src = s end
            end
            return src.complete({ text = "split al", prefix = "al" })
            "#,
        )
        .unwrap();
    assert!(none.is_none(), "other commands get no buffer names");
}

// ── KS-8: the jump list (docs/keybinding_packages.org §8) ──────────────────

/// A buffer switch pushes the position left; `jump-back` returns to it —
/// across buffers, landing on the remembered caret — and `jump-forward`
/// comes back to where the walk started.
#[tokio::test]
async fn jump_back_and_forward_cross_buffers() {
    let (rt, mut d, mut r, v) = setup();
    let dir = tempfile::tempdir().unwrap();
    let a = write(&dir, "a.txt", "alpha\nsecond");
    let b = write(&dir, "b.txt", "beta");
    cmd(&mut r, &rt, &mut d, v, "edit", &[&a]);
    drive_io(&rt, &mut d).await;
    rt.exec(r#"iota.command.define("probe", function(ctx) ctx.view:set_selections({ { anchor = 7, head = 7 } }) end)"#).unwrap();
    cmd(&mut r, &rt, &mut d, v, "probe", &[]);
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap(); // dirty, caret 8
    cmd(&mut r, &rt, &mut d, v, "edit", &[&b]);
    drive_io(&rt, &mut d).await;
    let (vb, _) = focused(&rt);
    assert_eq!(view_text(&rt, vb), "beta");

    cmd(&mut r, &rt, &mut d, vb, "jump-back", &[]);
    let (va, _) = focused(&rt);
    assert_eq!(view_text(&rt, va), "alpha\nsXecond");
    let head = {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(va).unwrap();
        view.primary()
            .head_offset(editor.buffer(view.buffer_id()).unwrap())
            .unwrap()
    };
    assert_eq!(head, 8, "back at the position the switch left");

    cmd(&mut r, &rt, &mut d, va, "jump-forward", &[]);
    let (vb2, _) = focused(&rt);
    assert_eq!(view_text(&rt, vb2), "beta");
    let _ = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
    cmd(&mut r, &rt, &mut d, vb2, "jump-forward", &[]);
    let messages: Vec<String> = rt
        .lua()
        .app_data_ref::<ui::UiEffects>()
        .unwrap()
        .drain()
        .into_iter()
        .filter_map(|e| match e {
            ui::UiEffect::Message(m) => Some(m),
            _ => None,
        })
        .collect();
    assert!(
        messages.iter().any(|m| m == "at the newest position"),
        "{messages:?}"
    );
}

/// An accepted search pushes the origin; `jump-back` returns there within
/// the buffer. Entries whose buffer was killed are skipped, and the ring
/// caps at a hundred.
#[tokio::test]
async fn jump_list_records_searches_skips_closed_buffers_and_caps() {
    let (rt, mut d, mut r, v) = setup();
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo bar foo")
        .unwrap();
    set_state(&rt, v, "normal");
    key(&mut r, &rt, &mut d, v, "0");
    for token in ["/", "f", "o", "o"] {
        key(&mut r, &rt, &mut d, v, token);
    }
    r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
        .unwrap();
    let head = |rt: &LuaRuntime, v: ViewId| {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(v).unwrap();
        view.primary()
            .head_offset(editor.buffer(view.buffer_id()).unwrap())
            .unwrap()
    };
    assert_eq!(head(&rt, v), 8);
    cmd(&mut r, &rt, &mut d, v, "jump-back", &[]);
    assert_eq!(head(&rt, v), 0, "back where the search began");
    cmd(&mut r, &rt, &mut d, v, "jump-forward", &[]);
    assert_eq!(head(&rt, v), 8);

    // A killed buffer's entry is skipped on the walk.
    let dir = tempfile::tempdir().unwrap();
    let a = write(&dir, "a.txt", "alpha");
    let b = write(&dir, "b.txt", "beta");
    cmd(&mut r, &rt, &mut d, v, "edit", &[&a]);
    drive_io(&rt, &mut d).await;
    let (va, _) = focused(&rt);
    cmd(&mut r, &rt, &mut d, va, "edit", &[&b]);
    drive_io(&rt, &mut d).await;
    let (vb, _) = focused(&rt);
    rt.exec(
        r#"iota.command.define("probe", function(ctx)
        local _, err = iota.buffer.kill(ctx, iota.buffer.find(ctx.args[1]), true)
        assert(not err, err)
    end)"#,
    )
    .unwrap();
    cmd(&mut r, &rt, &mut d, vb, "probe", &[&a]);
    // a.txt was not shown anywhere, so the kill switches no window.
    assert_eq!(
        view_text(&rt, vb),
        "beta",
        "the shown buffer survives the kill"
    );
    cmd(&mut r, &rt, &mut d, vb, "jump-back", &[]);
    let (landed, _) = focused(&rt);
    assert_eq!(
        view_text(&rt, landed),
        "foo bar foo",
        "a.txt's entry is skipped; the scratch's position is next"
    );

    // The cap: many pushes keep the newest hundred.
    rt.exec(
        r#"iota.command.define("probe", function(ctx)
        for _ = 1, 150 do
          ctx.view:set_selections({ { anchor = 0, head = 0 } })
          iota.jumps.push(ctx)
          ctx.view:set_selections({ { anchor = 4, head = 4 } })
          iota.jumps.push(ctx)
        end
        local entries = iota.jumps.list(ctx)
        _G.count = #entries
    end)"#,
    )
    .unwrap();
    cmd(&mut r, &rt, &mut d, landed, "probe", &[]);
    assert_eq!(rt.eval::<i64>("return count").unwrap(), 100);
}

/// emacs: `C-SPC` pushes the mark ring (the window's jump list) and
/// `C-u C-SPC` pops it, oldest mark last.
#[tokio::test]
async fn emacs_universal_argument_set_mark_pops_the_mark_ring() {
    let (rt, mut d, mut r, v) = setup_emacs();
    r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello world")
        .unwrap();
    let head = |rt: &LuaRuntime| {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(v).unwrap();
        view.primary()
            .head_offset(editor.buffer(view.buffer_id()).unwrap())
            .unwrap()
    };
    key(&mut r, &rt, &mut d, v, "M-<");
    key(&mut r, &rt, &mut d, v, "C- "); // mark at 0
    key(&mut r, &rt, &mut d, v, "C-g");
    for _ in 0..5 {
        key(&mut r, &rt, &mut d, v, "C-f");
    }
    key(&mut r, &rt, &mut d, v, "C- "); // mark at 5
    key(&mut r, &rt, &mut d, v, "C-g");
    key(&mut r, &rt, &mut d, v, "C-e");
    assert_eq!(head(&rt), 11);
    key(&mut r, &rt, &mut d, v, "C-u");
    key(&mut r, &rt, &mut d, v, "C- ");
    assert_eq!(head(&rt), 5, "the newest mark first");
    key(&mut r, &rt, &mut d, v, "C-u");
    key(&mut r, &rt, &mut d, v, "C- ");
    assert_eq!(head(&rt), 0, "then the older one");
    key(&mut r, &rt, &mut d, v, "C-u");
    key(&mut r, &rt, &mut d, v, "C- ");
    assert_eq!(head(&rt), 0, "the oldest end holds");
}

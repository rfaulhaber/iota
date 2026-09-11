//! The navigation contract (plan item 79): a window switches the buffer it
//! shows without touching the buffer it showed before. `edit` opens a file
//! into its own buffer (or switches to it when already open), the buffer
//! left behind stays reachable through the switcher, `reload` is the old
//! in-place load, and killing a buffer re-homes every window that showed it.

use iota_core::editor::Editor;
use iota_core::view::ViewId;
use std::time::Duration;

use crate::command::Dispatcher;
use crate::keymap::tests::{TEST_CLIENT, cmd, key, set_state, setup, view_text};
use crate::runtime::LuaRuntime;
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
    cmd(&mut r, &rt, &mut d, vb2, "buffer", &[]); // bare `buffer` is the alternate too
    let (va2, _) = focused(&rt);
    assert_eq!(view_text(&rt, va2), "Xalpha\nsecond");
}

/// `reload` (vim's `:e!`) is the old in-place load: the buffer's text is
/// replaced from disk and the view stays.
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
    drive_io(&rt, &mut d).await;
    assert_eq!(view_text(&rt, v), "alpha");
    assert_eq!(buffer_count(&rt), 1);
}

/// `buffer <n>` / `<name>` / `buffer-next` / `buffer-prev` walk the open
/// buffers; an ambiguous name is refused.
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

/// `kill-buffer` closes the buffer; a window showing it switches to its
/// alternate, the last buffer's window to a fresh scratch; a modified buffer
/// is refused without `!`.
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

/// `edit` in one of two windows on the same buffer switches only that window
/// (the other keeps showing the old buffer) — the item-72 flip is gone.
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

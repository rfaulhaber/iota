//! Text units (docs/text-units.org, item 79 F7): the extended grapheme
//! cluster is what one horizontal step and one single-character delete count
//! in — through base/cua's keys, the vim and emacs packages, the prompts, and
//! the `unit = "char"` opt-out.

use iota_core::editor::Editor;
use iota_core::view::ViewId;

use crate::command::Dispatcher;
use crate::keymap::InputRouter;
use crate::runtime::LuaRuntime;
use crate::test_support::{
    TEST_CLIENT, cmd, key, set_state, setup, setup_cua, setup_emacs, ui_effects, undo, view_text,
};
use crate::ui::UiEffect;
use crate::view::ViewHandle;

/// COMBINING ACUTE ACCENT: two bytes that extend the scalar before them.
const ACUTE: &str = "\u{301}";
/// A four-person ZWJ family: seven scalars, one cluster, two cells.
const FAMILY: &str = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";

/// The primary caret's byte offset, read off the editor so the assertion does
/// not route through the seam under test.
fn caret(rt: &LuaRuntime, v: ViewId) -> usize {
    let editor = rt.lua().app_data_ref::<Editor>().unwrap();
    let view = editor.view(v).unwrap();
    let buffer = editor.buffer(view.buffer_id()).unwrap();
    view.primary().head_offset(buffer).unwrap()
}

fn seed(rt: &LuaRuntime, r: &mut InputRouter, d: &mut Dispatcher, v: ViewId, text: &str) {
    r.feed_text(rt.lua(), d, TEST_CLIENT, v, text).unwrap();
}

/// Park one collapsed caret per offset, through the seam a package command
/// would use.
fn place(rt: &LuaRuntime, r: &mut InputRouter, d: &mut Dispatcher, v: ViewId, offsets: &[usize]) {
    let sels: Vec<String> = offsets
        .iter()
        .map(|o| format!("{{ anchor = {o}, head = {o} }}"))
        .collect();
    rt.exec(&format!(
        r#"iota.command.define("place_caret", function(ctx) ctx.view:set_selections({{ {} }}) end)"#,
        sels.join(", ")
    ))
    .unwrap();
    cmd(r, rt, d, v, "place_caret", &[]);
}

/// Expose `v` to Lua as `TEST_VIEW`, the way a package command sees `ctx.view`.
fn expose(rt: &LuaRuntime, v: ViewId) {
    rt.lua()
        .globals()
        .set("TEST_VIEW", ViewHandle::new(v))
        .unwrap();
}

fn last_status(rt: &LuaRuntime) -> Option<String> {
    ui_effects(rt)
        .into_iter()
        .rev()
        .find_map(|effect| match effect {
            UiEffect::Status(text) => Some(text),
            _ => None,
        })
}

// ── base / cua: the default unit ─────────────────────────────────────

#[tokio::test]
async fn backspace_deletes_a_whole_combining_sequence() {
    let (rt, mut d, mut r, v) = setup_cua();
    seed(&rt, &mut r, &mut d, v, &format!("ae{ACUTE}"));
    key(&mut r, &rt, &mut d, v, "<bs>");
    assert_eq!(view_text(&rt, v), "a");
    assert_eq!(caret(&rt, v), 1);
}

#[tokio::test]
async fn delete_forward_removes_a_zwj_family_whole() {
    let (rt, mut d, mut r, v) = setup_cua();
    seed(&rt, &mut r, &mut d, v, &format!("{FAMILY}x"));
    place(&rt, &mut r, &mut d, v, &[0]);
    key(&mut r, &rt, &mut d, v, "<del>");
    assert_eq!(view_text(&rt, v), "x");
}

#[tokio::test]
async fn left_and_right_step_clusters() {
    let (rt, mut d, mut r, v) = setup_cua();
    // a | e◌́ | b — bytes 0, 1..4, 4..5.
    seed(&rt, &mut r, &mut d, v, &format!("ae{ACUTE}b"));
    assert_eq!(caret(&rt, v), 5);
    key(&mut r, &rt, &mut d, v, "<left>");
    assert_eq!(caret(&rt, v), 4);
    key(&mut r, &rt, &mut d, v, "<left>");
    assert_eq!(caret(&rt, v), 1, "the whole cluster, not its mark");
    key(&mut r, &rt, &mut d, v, "<right>");
    assert_eq!(caret(&rt, v), 4);
    key(&mut r, &rt, &mut d, v, "<right>");
    assert_eq!(caret(&rt, v), 5);
}

#[tokio::test]
async fn vertical_motion_lands_on_a_cluster_start() {
    let (rt, mut d, mut r, v) = setup_cua();
    // Line 1 ("e◌́x") starts at byte 4: e(4) ◌́(5..7) x(7). Byte column 1
    // falls between the "e" and its mark, column 2 inside the mark, column
    // 3 after it.
    seed(&rt, &mut r, &mut d, v, &format!("abc\ne{ACUTE}x"));
    place(&rt, &mut r, &mut d, v, &[1]);
    key(&mut r, &rt, &mut d, v, "<down>");
    assert_eq!(caret(&rt, v), 4, "floored to the cluster start");
    place(&rt, &mut r, &mut d, v, &[2]);
    key(&mut r, &rt, &mut d, v, "<down>");
    assert_eq!(caret(&rt, v), 4, "a column inside a scalar floors too");
    place(&rt, &mut r, &mut d, v, &[3]);
    key(&mut r, &rt, &mut d, v, "<down>");
    assert_eq!(caret(&rt, v), 7, "a column on a boundary stays");
    // Back up, the byte column (3) is kept: line 0 has a boundary there.
    key(&mut r, &rt, &mut d, v, "<up>");
    assert_eq!(caret(&rt, v), 3);
}

#[tokio::test]
async fn crlf_is_one_cluster_for_backspace() {
    let (rt, mut d, mut r, v) = setup_cua();
    seed(&rt, &mut r, &mut d, v, "a\r\nb");
    place(&rt, &mut r, &mut d, v, &[3]);
    key(&mut r, &rt, &mut d, v, "<bs>");
    assert_eq!(view_text(&rt, v), "ab");
}

#[tokio::test]
async fn two_carets_each_delete_a_cluster_and_undo_restores_both() {
    let (rt, mut d, mut r, v) = setup_cua();
    let text = format!("e{ACUTE} e{ACUTE}");
    seed(&rt, &mut r, &mut d, v, &text);
    place(&rt, &mut r, &mut d, v, &[3, 7]);
    key(&mut r, &rt, &mut d, v, "<bs>");
    assert_eq!(view_text(&rt, v), " ");
    assert!(undo(&rt, v));
    assert_eq!(view_text(&rt, v), text);
}

#[tokio::test]
async fn char_unit_opts_out_per_call() {
    let (rt, mut d, mut r, v) = setup_cua();
    seed(&rt, &mut r, &mut d, v, &format!("e{ACUTE}x"));
    expose(&rt, v);
    place(&rt, &mut r, &mut d, v, &[3]);
    rt.exec(r#"TEST_VIEW:move("left", { unit = "char" })"#)
        .unwrap();
    assert_eq!(caret(&rt, v), 1, "one scalar back lands inside the cluster");
    rt.exec(r#"TEST_VIEW:move("left")"#).unwrap();
    assert_eq!(caret(&rt, v), 0, "the default steps out of it");
    place(&rt, &mut r, &mut d, v, &[3]);
    rt.exec(r#"TEST_VIEW:move("left")"#).unwrap();
    assert_eq!(
        caret(&rt, v),
        0,
        "the default from the cluster's end skips it whole"
    );
    place(&rt, &mut r, &mut d, v, &[3]);
    rt.exec(r#"TEST_VIEW:delete_backward()"#).unwrap();
    assert_eq!(
        view_text(&rt, v),
        "x",
        "the default deletes the cluster whole"
    );
    assert!(undo(&rt, v));
    place(&rt, &mut r, &mut d, v, &[4]);
    rt.exec(r#"TEST_VIEW:delete_backward({ unit = "char" })"#)
        .unwrap();
    assert_eq!(view_text(&rt, v), "e\u{301}", "one scalar: the x");
    rt.exec(r#"TEST_VIEW:delete_backward({ unit = "char" })"#)
        .unwrap();
    assert_eq!(view_text(&rt, v), "e", "one scalar: the mark alone");
}

#[tokio::test]
async fn an_unknown_unit_raises() {
    let (rt, mut d, mut r, v) = setup_cua();
    seed(&rt, &mut r, &mut d, v, "ab");
    expose(&rt, v);
    let err = rt
        .exec(r#"TEST_VIEW:delete_backward({ unit = "word" })"#)
        .unwrap_err()
        .to_string();
    assert!(err.contains("invalid text unit"), "{err}");
    assert_eq!(view_text(&rt, v), "ab");
    rt.exec(
        r#"iota.command.define("probe_unit", function(ctx)
             PROBE_ERR = select(2, pcall(function() return ctx.buffer:next_boundary(0, "word") end))
           end)"#,
    )
    .unwrap();
    cmd(&mut r, &rt, &mut d, v, "probe_unit", &[]);
    let err: String = rt.eval("tostring(PROBE_ERR)").unwrap();
    assert!(err.contains("invalid text unit"), "{err}");
}

#[tokio::test]
async fn buffer_boundary_methods_take_the_unit() {
    let (rt, mut d, mut r, v) = setup_cua();
    seed(&rt, &mut r, &mut d, v, &format!("e{ACUTE}x"));
    rt.exec(
        r#"iota.command.define("probe", function(ctx)
             local b = ctx.buffer
             PROBE = {
               b:next_boundary(0), b:next_boundary(0, "char"), b:next_boundary(0, "grapheme"),
               b:prev_boundary(3), b:prev_boundary(3, "char"),
               b:next_boundary(4) == nil, b:prev_boundary(0) == nil,
             }
           end)"#,
    )
    .unwrap();
    cmd(&mut r, &rt, &mut d, v, "probe", &[]);
    assert_eq!(rt.eval::<usize>("PROBE[1]").unwrap(), 3);
    assert_eq!(rt.eval::<usize>("PROBE[2]").unwrap(), 1);
    assert_eq!(rt.eval::<usize>("PROBE[3]").unwrap(), 3);
    assert_eq!(rt.eval::<usize>("PROBE[4]").unwrap(), 0);
    assert_eq!(rt.eval::<usize>("PROBE[5]").unwrap(), 1);
    assert!(rt.eval::<bool>("PROBE[6]").unwrap());
    assert!(rt.eval::<bool>("PROBE[7]").unwrap());
}

#[tokio::test]
async fn text_graphemes_and_drop_last_split_detached_strings() {
    let (rt, _d, _r, _v) = setup_cua();
    assert_eq!(
        rt.eval::<String>("iota.text.drop_last('ae\\u{301}')")
            .unwrap(),
        "a"
    );
    assert_eq!(rt.eval::<String>("iota.text.drop_last('')").unwrap(), "");
    assert_eq!(rt.eval::<String>("iota.text.drop_last('a')").unwrap(), "");
    let count: usize = rt
        .eval(&format!("#iota.text.graphemes('a{FAMILY}b')"))
        .unwrap();
    assert_eq!(count, 3);
    let middle: String = rt
        .eval(&format!("iota.text.graphemes('a{FAMILY}b')[2]"))
        .unwrap();
    assert_eq!(middle, FAMILY);
}

// ── the prompts (TU-5) ───────────────────────────────────────────────

#[tokio::test]
async fn command_line_backspace_drops_a_cluster() {
    let (rt, mut d, mut r, v) = setup();
    set_state(&rt, v, "normal");
    key(&mut r, &rt, &mut d, v, ":");
    key(&mut r, &rt, &mut d, v, "g");
    seed(&rt, &mut r, &mut d, v, &format!("e{ACUTE}"));
    assert_eq!(last_status(&rt).as_deref(), Some(":ge\u{301}"));
    key(&mut r, &rt, &mut d, v, "<bs>");
    assert_eq!(last_status(&rt).as_deref(), Some(":g"));
}

#[tokio::test]
async fn search_prompt_backspace_drops_a_cluster() {
    let (rt, mut d, mut r, v) = setup();
    seed(&rt, &mut r, &mut d, v, "fe\u{301} f");
    set_state(&rt, v, "normal");
    key(&mut r, &rt, &mut d, v, "0");
    key(&mut r, &rt, &mut d, v, "/");
    key(&mut r, &rt, &mut d, v, "f");
    seed(&rt, &mut r, &mut d, v, &format!("e{ACUTE}"));
    let status = last_status(&rt).unwrap_or_default();
    assert!(status.starts_with("/fe\u{301}"), "{status:?}");
    key(&mut r, &rt, &mut d, v, "<bs>");
    let status = last_status(&rt).unwrap_or_default();
    assert!(status.starts_with("/f"), "{status:?}");
    assert!(!status.contains('e'), "{status:?}");
}

// ── vim (TU-4) ───────────────────────────────────────────────────────

#[tokio::test]
async fn vim_x_and_shift_x_take_the_cluster() {
    let (rt, mut d, mut r, v) = setup();
    seed(&rt, &mut r, &mut d, v, &format!("e{ACUTE}b"));
    set_state(&rt, v, "normal");
    key(&mut r, &rt, &mut d, v, "0");
    key(&mut r, &rt, &mut d, v, "x");
    assert_eq!(view_text(&rt, v), "b");
    assert!(undo(&rt, v));
    assert_eq!(view_text(&rt, v), "e\u{301}b");
    // On the "b": `X` takes the whole cluster before it.
    place(&rt, &mut r, &mut d, v, &[3]);
    key(&mut r, &rt, &mut d, v, "X");
    assert_eq!(view_text(&rt, v), "b");
    assert_eq!(caret(&rt, v), 0);
}

#[tokio::test]
async fn vim_h_l_and_dl_step_clusters() {
    let (rt, mut d, mut r, v) = setup();
    seed(&rt, &mut r, &mut d, v, &format!("ae{ACUTE}b"));
    set_state(&rt, v, "normal");
    key(&mut r, &rt, &mut d, v, "0");
    key(&mut r, &rt, &mut d, v, "l");
    assert_eq!(caret(&rt, v), 1);
    key(&mut r, &rt, &mut d, v, "l");
    assert_eq!(caret(&rt, v), 4);
    key(&mut r, &rt, &mut d, v, "h");
    assert_eq!(caret(&rt, v), 1);
    // The operator form goes through the Lua motion, not `view:move` — the
    // two implementations must agree.
    key(&mut r, &rt, &mut d, v, "d");
    key(&mut r, &rt, &mut d, v, "l");
    assert_eq!(view_text(&rt, v), "ab");
}

#[tokio::test]
async fn vim_r_replaces_the_whole_cluster() {
    let (rt, mut d, mut r, v) = setup();
    seed(&rt, &mut r, &mut d, v, &format!("e{ACUTE}b"));
    set_state(&rt, v, "normal");
    key(&mut r, &rt, &mut d, v, "0");
    key(&mut r, &rt, &mut d, v, "r");
    key(&mut r, &rt, &mut d, v, "y");
    assert_eq!(view_text(&rt, v), "yb");
    assert_eq!(caret(&rt, v), 0);
}

#[tokio::test]
async fn vim_dot_repeat_replays_the_corrected_insert_without_a_stray_mark() {
    let (rt, mut d, mut r, v) = setup();
    seed(&rt, &mut r, &mut d, v, "Z");
    set_state(&rt, v, "normal");
    key(&mut r, &rt, &mut d, v, "0");
    key(&mut r, &rt, &mut d, v, "i");
    key(&mut r, &rt, &mut d, v, "a");
    seed(&rt, &mut r, &mut d, v, &format!("e{ACUTE}"));
    key(&mut r, &rt, &mut d, v, "<bs>");
    key(&mut r, &rt, &mut d, v, "b");
    key(&mut r, &rt, &mut d, v, "<esc>");
    assert_eq!(view_text(&rt, v), "abZ");
    // The record dropped the whole cluster, so `.` types "ab" — a record that
    // dropped one scalar would replay "aeb" here.
    key(&mut r, &rt, &mut d, v, ".");
    assert_eq!(view_text(&rt, v), "aabbZ");
}

#[tokio::test]
async fn vim_replace_mode_types_over_one_cluster_per_cluster() {
    let (rt, mut d, mut r, v) = setup();
    seed(&rt, &mut r, &mut d, v, "xyz");
    set_state(&rt, v, "normal");
    key(&mut r, &rt, &mut d, v, "0");
    key(&mut r, &rt, &mut d, v, "R");
    seed(&rt, &mut r, &mut d, v, &format!("e{ACUTE}"));
    assert_eq!(
        view_text(&rt, v),
        "e\u{301}yz",
        "one cluster over one character"
    );
}

// ── emacs (TU-4) ─────────────────────────────────────────────────────

#[tokio::test]
async fn emacs_char_motions_and_deletes_take_clusters() {
    let (rt, mut d, mut r, v) = setup_emacs();
    seed(&rt, &mut r, &mut d, v, &format!("ae{ACUTE}b"));
    assert_eq!(caret(&rt, v), 5);
    key(&mut r, &rt, &mut d, v, "C-b");
    assert_eq!(caret(&rt, v), 4);
    key(&mut r, &rt, &mut d, v, "C-b");
    assert_eq!(caret(&rt, v), 1);
    key(&mut r, &rt, &mut d, v, "C-f");
    assert_eq!(caret(&rt, v), 4);
    key(&mut r, &rt, &mut d, v, "<bs>");
    assert_eq!(view_text(&rt, v), "ab");
    key(&mut r, &rt, &mut d, v, "C-d");
    assert_eq!(view_text(&rt, v), "a");
}

#[tokio::test]
async fn emacs_transpose_chars_swaps_two_clusters() {
    let (rt, mut d, mut r, v) = setup_emacs();
    seed(&rt, &mut r, &mut d, v, &format!("e{ACUTE}b"));
    place(&rt, &mut r, &mut d, v, &[3]);
    key(&mut r, &rt, &mut d, v, "C-t");
    assert_eq!(view_text(&rt, v), "be\u{301}");
    assert_eq!(caret(&rt, v), 4);
}

#[tokio::test]
async fn vertical_motion_into_an_empty_line_and_through_crlf_endings() {
    let (rt, mut d, mut r, v) = setup_cua();
    // "ab\r\n" (0..4) | "e◌́x\r\n" (4..10: e 4, mark 5..7, x 7, CRLF 8..10) | "" (10)
    seed(&rt, &mut r, &mut d, v, &format!("ab\r\ne{ACUTE}x\r\n"));
    place(&rt, &mut r, &mut d, v, &[2]);
    key(&mut r, &rt, &mut d, v, "<down>");
    assert_eq!(
        caret(&rt, v),
        4,
        "column 2 is inside the mark: floored to the e"
    );
    key(&mut r, &rt, &mut d, v, "<down>");
    assert_eq!(caret(&rt, v), 10, "the empty last line");
    key(&mut r, &rt, &mut d, v, "<bs>");
    assert_eq!(view_text(&rt, v), "ab\r\ne\u{301}x", "CRLF goes as one");
    key(&mut r, &rt, &mut d, v, "<up>");
    assert_eq!(
        caret(&rt, v),
        2,
        "column 4 clamps to line 0's two characters"
    );
}

#[tokio::test]
async fn vim_replace_mode_typed_mark_joins_the_base_and_replays_the_same() {
    // Typed one keystroke at a time, "e" overwrites "x" and the mark joins
    // the "e"; the record replays as one cluster over one character — the
    // same text either way (docs/text-units.org TU-5).
    let (rt, mut d, mut r, v) = setup();
    seed(&rt, &mut r, &mut d, v, "xyz\nxyz");
    set_state(&rt, v, "normal");
    key(&mut r, &rt, &mut d, v, "g");
    key(&mut r, &rt, &mut d, v, "g");
    key(&mut r, &rt, &mut d, v, "0");
    key(&mut r, &rt, &mut d, v, "R");
    key(&mut r, &rt, &mut d, v, "e");
    seed(&rt, &mut r, &mut d, v, ACUTE);
    key(&mut r, &rt, &mut d, v, "<esc>");
    assert_eq!(view_text(&rt, v), "e\u{301}yz\nxyz");
    key(&mut r, &rt, &mut d, v, "j");
    key(&mut r, &rt, &mut d, v, "0");
    key(&mut r, &rt, &mut d, v, ".");
    assert_eq!(view_text(&rt, v), "e\u{301}yz\ne\u{301}yz");
}

#[tokio::test]
async fn vim_insert_record_drops_what_the_buffer_backspace_removed() {
    // The typed indicators pair with what was already on the line, so the
    // buffer's last cluster (🇫🇷) is not the record's (🇷): the record drops
    // the bytes the caret retreated over, and `.` replays the survivor.
    let (rt, mut d, mut r, v) = setup();
    seed(&rt, &mut r, &mut d, v, "\u{1F1FA}\n\u{1F1FA}");
    set_state(&rt, v, "normal");
    key(&mut r, &rt, &mut d, v, "g");
    key(&mut r, &rt, &mut d, v, "g");
    key(&mut r, &rt, &mut d, v, "A");
    seed(&rt, &mut r, &mut d, v, "\u{1F1F8}\u{1F1EB}\u{1F1F7}");
    key(&mut r, &rt, &mut d, v, "<bs>");
    key(&mut r, &rt, &mut d, v, "<esc>");
    assert_eq!(view_text(&rt, v), "\u{1F1FA}\u{1F1F8}\n\u{1F1FA}");
    key(&mut r, &rt, &mut d, v, "j");
    key(&mut r, &rt, &mut d, v, ".");
    assert_eq!(view_text(&rt, v), "\u{1F1FA}\u{1F1F8}\n\u{1F1FA}\u{1F1F8}");
}

// ── Line endings ─────────────────────────────────────────────────────

#[tokio::test]
async fn a_form_feed_or_unicode_separator_is_an_ordinary_character_in_its_line() {
    for sep in ["\u{b}", "\u{c}", "\u{85}", "\u{2028}", "\u{2029}"] {
        let text = format!("one\na{sep}bc\nlast");
        let line_end = 4 + 3 + sep.len();
        let (rt, mut d, mut r, v) = setup_cua();
        seed(&rt, &mut r, &mut d, v, &text);
        place(&rt, &mut r, &mut d, v, &[4]);
        key(&mut r, &rt, &mut d, v, "<right>");
        key(&mut r, &rt, &mut d, v, "<right>");
        assert_eq!(caret(&rt, v), 5 + sep.len(), "{sep:?}: one step over it");
        key(&mut r, &rt, &mut d, v, "<end>");
        assert_eq!(caret(&rt, v), line_end, "{sep:?}");
        key(&mut r, &rt, &mut d, v, "<home>");
        assert_eq!(caret(&rt, v), 4, "{sep:?}");
        key(&mut r, &rt, &mut d, v, "<down>");
        assert_eq!(caret(&rt, v), line_end + 1, "{sep:?}: the next line");

        let (rt, mut d, mut r, v) = setup();
        seed(&rt, &mut r, &mut d, v, &text);
        set_state(&rt, v, "normal");
        place(&rt, &mut r, &mut d, v, &[line_end - 1]);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_text(&rt, v), "one\nlast", "{sep:?}: the whole line");
    }
}

#[tokio::test]
async fn a_lone_cr_ends_its_line() {
    let (rt, mut d, mut r, v) = setup_cua();
    seed(&rt, &mut r, &mut d, v, "one\rtwo\rlast");
    place(&rt, &mut r, &mut d, v, &[5]);
    key(&mut r, &rt, &mut d, v, "<end>");
    assert_eq!(caret(&rt, v), 7, "before the CR, not after it");
    key(&mut r, &rt, &mut d, v, "<up>");
    assert_eq!(caret(&rt, v), 3);

    let (rt, mut d, mut r, v) = setup();
    seed(&rt, &mut r, &mut d, v, "one\rtwo\rlast");
    set_state(&rt, v, "normal");
    place(&rt, &mut r, &mut d, v, &[5]);
    key(&mut r, &rt, &mut d, v, "d");
    key(&mut r, &rt, &mut d, v, "d");
    assert_eq!(view_text(&rt, v), "one\rlast");
}

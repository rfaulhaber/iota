//! Slice KS-7's parity table (docs/keybinding_packages.org K-13, §6): one
//! scenario table of editing ideas, each row run under every package that
//! expresses it — vim, emacs, cua — asserting the resulting text and,
//! where the packages land in the same place, the caret. A `None` column
//! is a documented non-goal for that package, not a failure. This table is
//! the phase's exit test and the regression net for every later keymap
//! change; rows accrete as later slices add more of the packages' surface.

use iota_core::editor::Editor;
use iota_core::view::ViewId;

use crate::client_request::ClientRequestEffect;
use crate::command::Dispatcher;
use crate::runtime::LuaRuntime;
use crate::test_support::{
    TEST_CLIENT, client_requests, key, set_state, setup, setup_cua, setup_emacs, view_text,
};

struct Row {
    name: &'static str,
    text: &'static str,
    caret: usize,
    vim: Option<&'static [&'static str]>,
    emacs: Option<&'static [&'static str]>,
    cua: Option<&'static [&'static str]>,
    expect_text: &'static str,
    expect_caret: Option<usize>,
    /// Where vim's caret rules differ by design (`<esc>` steps back one,
    /// a paste lands on the pasted text), the vim column of the same row;
    /// `None` means vim shares `expect_caret`.
    vim_caret: Option<usize>,
    /// Answers for the prompts a package's keys raise (emacs's `M-%` asks
    /// for the pattern and the replacement through client requests, not
    /// typed keys), consumed in order by whichever run prompts.
    answers: &'static [&'static str],
}

const ROWS: &[Row] = &[
    Row {
        name: "delete the word under the caret",
        text: "foo bar",
        caret: 0,
        vim: Some(&["d", "i", "w"]),
        emacs: Some(&["M-d"]),
        // cua's word-forward motion consumes the trailing space to land on
        // the next word's start, so a select+delete pair would eat " " too
        // and leave "bar", not vim/emacs's "foo"-only " bar".
        cua: None,
        expect_text: " bar",
        expect_caret: Some(0),
        vim_caret: None,
        answers: &[],
    },
    Row {
        name: "delete to the end of the line",
        text: "hello world",
        caret: 0,
        vim: Some(&["d", "$"]),
        emacs: Some(&["C-k"]),
        cua: Some(&["S-<end>", "<del>"]),
        expect_text: "",
        expect_caret: Some(0),
        vim_caret: None,
        answers: &[],
    },
    Row {
        name: "yank a line and paste it below",
        text: "one\ntwo",
        caret: 0,
        vim: Some(&["y", "y", "p"]),
        emacs: Some(&["C-a", "C-k", "C-k", "C-y", "C-y"]),
        // cua has no linewise yank/paste-below idiom; its clipboard is a
        // flat character range, not a register of whole lines.
        cua: None,
        expect_text: "one\none\ntwo",
        // emacs's point sits after the yanked text — at the following
        // original line's start; vim's `p` lands on the first non-blank of
        // the pasted line (KS-4).
        expect_caret: Some(8),
        vim_caret: Some(4),
        answers: &[],
    },
    Row {
        name: "move a word then delete a character",
        text: "foo bar",
        caret: 0,
        vim: Some(&["w", "x"]),
        emacs: Some(&["M-f", "C-f", "C-d"]),
        cua: Some(&["C-<right>", "<del>"]),
        expect_text: "foo ar",
        expect_caret: Some(4),
        vim_caret: None,
        answers: &[],
    },
    Row {
        name: "undo a change",
        text: "abc",
        caret: 0,
        vim: Some(&["x", "u"]),
        emacs: Some(&["C-d", "C-/"]),
        cua: Some(&["<del>", "C-z"]),
        expect_text: "abc",
        expect_caret: Some(0),
        vim_caret: None,
        answers: &[],
    },
    Row {
        name: "select a word and type over it",
        text: "foo bar",
        caret: 0,
        vim: Some(&["v", "e", "c", "X", "<esc>"]),
        emacs: Some(&["C- ", "M-f", "C-w", "X"]),
        cua: Some(&["S-<right>", "S-<right>", "S-<right>", "X"]),
        expect_text: "X bar",
        expect_caret: Some(1),
        // vim's `<esc>` steps back onto the `X` (KS-4).
        vim_caret: Some(0),
        answers: &[],
    },
    Row {
        name: "go to the line start and insert",
        text: "abc",
        caret: 2,
        vim: Some(&["0", "i", "X", "<esc>"]),
        emacs: Some(&["C-a", "X"]),
        cua: Some(&["<home>", "X"]),
        expect_text: "Xabc",
        expect_caret: Some(1),
        // vim's `<esc>` steps back onto the `X` (KS-4).
        vim_caret: Some(0),
        answers: &[],
    },
    Row {
        name: "delete a whole line",
        text: "one\ntwo\nthree",
        caret: 4,
        vim: Some(&["d", "d"]),
        emacs: Some(&["C-a", "C-k", "C-k"]),
        cua: Some(&["<home>", "S-<down>", "<del>"]),
        expect_text: "one\nthree",
        expect_caret: Some(4),
        vim_caret: None,
        answers: &[],
    },
    Row {
        name: "search forward and land on the next match",
        text: "foo bar foo",
        caret: 0,
        vim: Some(&["/", "f", "o", "o", "<cr>"]),
        emacs: Some(&["C-s", "f", "o", "o", "<cr>"]),
        cua: Some(&["C-f", "f", "o", "o", "<cr>"]),
        // All three land on the same (first) match, but disagree on what
        // "the caret" means there: vim's `/` reports the match start (0),
        // while emacs isearch and cua's find both report the match end (3).
        // None doesn't skip the match under the starting caret for any of
        // them, so the second "foo" at 8 is never reached.
        expect_text: "foo bar foo",
        expect_caret: None,
        vim_caret: None,
        answers: &[],
    },
    Row {
        name: "join this line with the next",
        text: "foo\nbar",
        caret: 0,
        vim: Some(&["J"]),
        emacs: Some(&["C-n", "M-^"]),
        cua: Some(&["<end>", "<del>", " "]),
        expect_text: "foo bar",
        // emacs and cua leave the caret after the joining space; vim's `J`
        // lands on the space itself (KS-4).
        expect_caret: Some(4),
        vim_caret: Some(3),
        answers: &[],
    },
    Row {
        name: "replace the character under the caret",
        text: "abc",
        caret: 0,
        vim: Some(&["r", "X"]),
        emacs: Some(&["C-d", "X"]),
        cua: Some(&["<del>", "X"]),
        expect_text: "Xbc",
        expect_caret: Some(1),
        // vim's `r` stays on the replaced character (KS-4).
        vim_caret: Some(0),
        answers: &[],
    },
    Row {
        name: "upcase the word under the caret",
        text: "foo bar",
        caret: 0,
        vim: Some(&["g", "U", "i", "w"]),
        emacs: Some(&["M-u"]),
        // cua has no case operator.
        cua: None,
        expect_text: "FOO bar",
        // emacs's `M-u` leaves point after the word; vim's case operators
        // rest at the region start (KS-4).
        expect_caret: Some(3),
        vim_caret: Some(0),
        answers: &[],
    },
    Row {
        name: "open a line below and type on it",
        text: "foo\nbar",
        caret: 0,
        vim: Some(&["o", "X", "<esc>"]),
        emacs: Some(&["C-e", "<cr>", "X"]),
        cua: Some(&["<end>", "<cr>", "X"]),
        expect_text: "foo\nX\nbar",
        expect_caret: Some(5),
        // vim's `<esc>` steps back onto the `X` (KS-4).
        vim_caret: Some(4),
        answers: &[],
    },
    Row {
        name: "substitute every match on the line",
        text: "foo",
        caret: 0,
        vim: Some(&[":", "s", "/", "o", "/", "0", "/", "g", "<cr>"]),
        // `M-%` prompts for the pattern and the replacement (the row's
        // `answers`); `!` then replaces every match.
        emacs: Some(&["M-%", "!"]),
        // cua has no replace binding; `replace` is reachable only through
        // the command line it does not bind.
        cua: None,
        expect_text: "f00",
        // emacs's query-replace leaves point after the last replacement;
        // vim's `:s` rests on the substituted line's first non-blank.
        expect_caret: Some(3),
        vim_caret: Some(0),
        answers: &["o", "0"],
    },
    Row {
        name: "search forward, then jump back to where you were",
        text: "foo\nbar\nfoo",
        caret: 0,
        vim: Some(&["/", "f", "o", "o", "<cr>", "C-o"]),
        emacs: Some(&["C-s", "f", "o", "o", "<cr>", "C-u", "C- "]),
        // cua binds no jump-back key.
        cua: None,
        expect_text: "foo\nbar\nfoo",
        expect_caret: Some(0),
        vim_caret: None,
        answers: &[],
    },
    Row {
        // "e" + COMBINING ACUTE ACCENT is one character to every package: the
        // editing unit is the grapheme cluster (docs/text-units.org TU-4).
        name: "delete the character under the caret when it is a composed sequence",
        text: "ae\u{301}b",
        caret: 1,
        vim: Some(&["x"]),
        emacs: Some(&["C-d"]),
        cua: Some(&["<del>"]),
        expect_text: "ab",
        expect_caret: Some(1),
        vim_caret: None,
        answers: &[],
    },
];

/// The primary caret's byte offset, read from the editor directly so the
/// assertion doesn't route through the seam under test.
fn caret_offset(rt: &LuaRuntime, v: ViewId) -> usize {
    let editor = rt.lua().app_data_ref::<Editor>().unwrap();
    let view = editor.view(v).unwrap();
    let buffer = editor.buffer(view.buffer_id()).unwrap();
    view.primary().head_offset(buffer).unwrap()
}

/// Collapse the primary cursor to a byte offset, bypassing the keymap so
/// each row starts from its own literal caret rather than wherever seeding
/// the text left it.
fn set_caret(rt: &LuaRuntime, v: ViewId, offset: usize) {
    let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
    let (view, buffer) = editor.view_and_buffer_mut(v).unwrap();
    view.primary().move_to(buffer, offset).unwrap();
}

/// Settle the client requests a key parked on: a clipboard read is
/// declined the way a client without a clipboard does (the yank falls back
/// to the kill ring), a prompt takes the row's next answer. A prompt with
/// no answer left is a wrong row, not a package difference.
fn settle(
    rt: &LuaRuntime,
    d: &mut Dispatcher,
    row: &Row,
    package: &str,
    answers: &mut std::slice::Iter<'_, &str>,
) {
    // A resolution can park the next request (the second `M-%` prompt is
    // raised only once the first is answered), so settle until a pass
    // resolves nothing.
    loop {
        let mut resolved = false;
        for effect in client_requests(rt) {
            match effect {
                ClientRequestEffect::ClipboardRead { command, .. } => {
                    d.resolve(command, None);
                    resolved = true;
                }
                ClientRequestEffect::Prompt { command, .. } => {
                    let answer = answers.next();
                    assert!(
                        answer.is_some(),
                        "{}: {package} prompted with no answer left",
                        row.name
                    );
                    d.resolve(command, Some((*answer.unwrap()).to_owned()));
                    resolved = true;
                }
                _ => {}
            }
        }
        d.pump(rt.lua()).unwrap();
        if !resolved {
            break;
        }
    }
}

fn check(rt: &LuaRuntime, v: ViewId, row: &Row, package: &str) {
    assert_eq!(
        view_text(rt, v),
        row.expect_text,
        "{}: {package} text",
        row.name
    );
    let expect = match (package, row.vim_caret) {
        ("vim", Some(caret)) => Some(caret),
        _ => row.expect_caret,
    };
    if let Some(caret) = expect {
        assert_eq!(caret_offset(rt, v), caret, "{}: {package} caret", row.name);
    }
}

#[tokio::test]
async fn parity_vim() {
    for row in ROWS {
        let Some(keys) = row.vim else { continue };
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, row.text)
            .unwrap();
        set_state(&rt, v, "normal");
        set_caret(&rt, v, row.caret);
        let mut answers = row.answers.iter();
        for token in keys {
            key(&mut r, &rt, &mut d, v, token);
            settle(&rt, &mut d, row, "vim", &mut answers);
        }
        check(&rt, v, row, "vim");
    }
}

#[tokio::test]
async fn parity_emacs() {
    for row in ROWS {
        let Some(keys) = row.emacs else { continue };
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, row.text)
            .unwrap();
        set_caret(&rt, v, row.caret);
        let mut answers = row.answers.iter();
        for token in keys {
            key(&mut r, &rt, &mut d, v, token);
            settle(&rt, &mut d, row, "emacs", &mut answers);
        }
        check(&rt, v, row, "emacs");
    }
}

#[tokio::test]
async fn parity_cua() {
    for row in ROWS {
        let Some(keys) = row.cua else { continue };
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, row.text)
            .unwrap();
        set_caret(&rt, v, row.caret);
        let mut answers = row.answers.iter();
        for token in keys {
            key(&mut r, &rt, &mut d, v, token);
            settle(&rt, &mut d, row, "cua", &mut answers);
        }
        check(&rt, v, row, "cua");
    }
}

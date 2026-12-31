//! Slice KS-7's parity table (docs/keybinding_packages.org K-13, §6): one
//! scenario table of editing ideas, each row run under every package that
//! supports it (vim, emacs, cua), asserting the resulting text and, where the
//! packages land in the same place, the caret. A `None` column is a
//! documented non-goal for that package, not a failure. This table is the
//! phase's exit test and guards every later keymap change against regressions;
//! later slices add rows as the packages gain features.
//!
//! Some rows (Phase 11, docs/workspaces_sessions.org §10) need more than the
//! startup scratch buffer: a file on disk for `reload`, and a rust project
//! under a scripted language server for a rename. A row names its [`Stage`];
//! the runner builds it and settles whatever the keys park on: prompts, reads
//! and writes, the server's one request.

use std::time::Duration;

use camino::Utf8PathBuf;
use crossbeam_channel::unbounded;
use iota_core::editor::Editor;
use iota_core::view::ViewId;
use iota_lsp::message::{Message, RequestId};
use iota_lsp::transport::{ScriptedPeer, scripted_pair};
use iota_lsp::uri::file_uri;
use serde_json::json;

use crate::client_request::ClientRequestEffect;
use crate::command::Dispatcher;
use crate::keymap::InputRouter;
use crate::lsp::TransportFactory;
use crate::runtime::LuaRuntime;
use crate::test_support::{
    Package, TEST_CLIENT, client_requests, cmd, key, set_state, setup_package, ui_effects,
    view_text,
};
use crate::ui::UiEffect;

/// What a row runs over.
enum Stage {
    /// The startup scratch buffer, `text` typed into it.
    Scratch,
    /// A file whose content on disk is `disk`, opened with `edit`, then
    /// `text` typed over it — so the buffer starts modified.
    File { disk: &'static str },
    /// A rust project under a scripted language server: `src/main.rs`
    /// ([`MAIN_BEFORE`]) open in the window, `src/lib.rs` ([`LIB_BEFORE`])
    /// not open. The peer answers the one rename it is asked with an edit
    /// in each file; `lib` is what `lib.rs` must hold on disk afterward.
    Rename { lib: &'static str },
}

const MAIN_BEFORE: &str = "fn old_name() {}\n";
const LIB_BEFORE: &str = "pub fn old_name() {}\n";

struct Row {
    name: &'static str,
    stage: Stage,
    text: &'static str,
    caret: usize,
    vim: Option<&'static [&'static str]>,
    emacs: Option<&'static [&'static str]>,
    cua: Option<&'static [&'static str]>,
    expect_text: &'static str,
    expect_caret: Option<usize>,
    /// The caret vim's run ends at, for rows where vim's caret rules differ by
    /// design (`<esc>` steps back one, a paste lands on the pasted text);
    /// `None` means vim shares `expect_caret`.
    vim_caret: Option<usize>,
    /// Answers for the prompts a package's keys raise (emacs's `M-%` asks
    /// for the pattern and the replacement through client requests, not
    /// typed keys), consumed in order by whichever run prompts.
    answers: &'static [&'static str],
    /// A status or message the run must have shown. For a row whose text is
    /// meant to come out unchanged (a declined prompt), this checks that the
    /// prompt was asked at all.
    expect_message: Option<&'static str>,
}

const ROWS: &[Row] = &[
    Row {
        name: "delete the word under the caret",
        stage: Stage::Scratch,
        text: "foo bar",
        caret: 0,
        vim: Some(&["d", "i", "w"]),
        emacs: Some(&["M-d"]),
        // cua's word-forward motion consumes the trailing space to land on
        // the next word's start, so a select+delete pair would delete the " "
        // too and leave "bar", where vim and emacs delete only "foo" and leave
        // " bar".
        cua: None,
        expect_text: " bar",
        expect_caret: Some(0),
        vim_caret: None,
        answers: &[],
        expect_message: None,
    },
    Row {
        name: "delete to the end of the line",
        stage: Stage::Scratch,
        text: "hello world",
        caret: 0,
        vim: Some(&["D"]),
        emacs: Some(&["C-k"]),
        cua: Some(&["S-<end>", "<del>"]),
        expect_text: "",
        expect_caret: Some(0),
        vim_caret: None,
        answers: &[],
        expect_message: None,
    },
    Row {
        name: "yank a line and paste it below",
        stage: Stage::Scratch,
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
        expect_message: None,
    },
    Row {
        name: "move a word then delete a character",
        stage: Stage::Scratch,
        text: "foo bar",
        caret: 0,
        vim: Some(&["w", "x"]),
        emacs: Some(&["M-f", "C-f", "C-d"]),
        cua: Some(&["C-<right>", "<del>"]),
        expect_text: "foo ar",
        expect_caret: Some(4),
        vim_caret: None,
        answers: &[],
        expect_message: None,
    },
    Row {
        name: "undo a change",
        stage: Stage::Scratch,
        text: "abc",
        caret: 0,
        vim: Some(&["x", "u"]),
        emacs: Some(&["C-d", "C-/"]),
        cua: Some(&["<del>", "C-z"]),
        expect_text: "abc",
        expect_caret: Some(0),
        vim_caret: None,
        answers: &[],
        expect_message: None,
    },
    Row {
        name: "select a word and type over it",
        stage: Stage::Scratch,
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
        expect_message: None,
    },
    Row {
        name: "go to the line start and insert",
        stage: Stage::Scratch,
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
        expect_message: None,
    },
    Row {
        name: "delete a whole line",
        stage: Stage::Scratch,
        text: "one\ntwo\nthree",
        caret: 4,
        vim: Some(&["d", "d"]),
        emacs: Some(&["C-a", "C-k", "C-k"]),
        cua: Some(&["<home>", "S-<down>", "<del>"]),
        expect_text: "one\nthree",
        expect_caret: Some(4),
        vim_caret: None,
        answers: &[],
        expect_message: None,
    },
    Row {
        name: "search forward and land on the next match",
        stage: Stage::Scratch,
        text: "foo bar foo",
        caret: 0,
        vim: Some(&["/", "f", "o", "o", "<cr>"]),
        emacs: Some(&["C-s", "f", "o", "o", "<cr>"]),
        cua: Some(&["C-f", "f", "o", "o", "<cr>"]),
        // All three land on the same (first) match, but disagree on what
        // "the caret" means there: vim's `/` reports the match start (0),
        // while emacs isearch and cua's find both report the match end (3).
        // None of them skips the match under the starting caret, so the second
        // "foo" at 8 is never reached.
        expect_text: "foo bar foo",
        expect_caret: None,
        vim_caret: None,
        answers: &[],
        expect_message: None,
    },
    Row {
        name: "join this line with the next",
        stage: Stage::Scratch,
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
        expect_message: None,
    },
    Row {
        name: "replace the character under the caret",
        stage: Stage::Scratch,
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
        expect_message: None,
    },
    Row {
        name: "upcase the word under the caret",
        stage: Stage::Scratch,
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
        expect_message: None,
    },
    Row {
        name: "open a line below and type on it",
        stage: Stage::Scratch,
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
        expect_message: None,
    },
    Row {
        name: "substitute every match on the line",
        stage: Stage::Scratch,
        text: "foo",
        caret: 0,
        vim: Some(&[":", "s", "/", "o", "/", "0", "/", "g", "<cr>"]),
        // `M-%` reads the pattern and the replacement in the command line
        // (docs/commands.org §7); `!` then replaces every match.
        emacs: Some(&["M-%", "o", "<cr>", "0", "<cr>", "!"]),
        // cua has no replace binding; `replace` is reachable only through
        // the command line it does not bind.
        cua: None,
        expect_text: "f00",
        // emacs's query-replace leaves point after the last replacement;
        // vim's `:s` rests on the substituted line's first non-blank.
        expect_caret: Some(3),
        vim_caret: Some(0),
        answers: &[],
        expect_message: None,
    },
    Row {
        name: "search forward, then jump back to where you were",
        stage: Stage::Scratch,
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
        expect_message: None,
    },
    Row {
        // "e" + COMBINING ACUTE ACCENT is one character to every package: the
        // editing unit is the grapheme cluster (docs/text-units.org TU-4).
        name: "delete the character under the caret when it is a composed sequence",
        stage: Stage::Scratch,
        text: "ae\u{301}b",
        caret: 1,
        vim: Some(&["x"]),
        emacs: Some(&["C-d"]),
        cua: Some(&["<del>"]),
        expect_text: "ab",
        expect_caret: Some(1),
        vim_caret: None,
        answers: &[],
        expect_message: None,
    },
    Row {
        // `reload` on a modified buffer asks first (docs/workspaces_sessions.org
        // WS-17); `n` keeps every change. Both command lines reach the neutral
        // command by name; cua binds no command line, so it cannot.
        name: "reload a modified buffer and keep your changes",
        stage: Stage::File { disk: "disk\n" },
        text: "typed ",
        caret: 0,
        vim: Some(&[":", "r", "e", "l", "o", "a", "d", "<cr>"]),
        emacs: Some(&["M-x", "r", "e", "l", "o", "a", "d", "<cr>"]),
        cua: None,
        expect_text: "typed disk\n",
        expect_caret: Some(0),
        vim_caret: None,
        answers: &["n"],
        expect_message: Some("reload: cancelled"),
    },
    Row {
        name: "reload a modified buffer and discard your changes",
        stage: Stage::File { disk: "disk\n" },
        text: "typed ",
        caret: 0,
        vim: Some(&[":", "r", "e", "l", "o", "a", "d", "<cr>"]),
        emacs: Some(&["M-x", "r", "e", "l", "o", "a", "d", "<cr>"]),
        cua: None,
        expect_text: "disk\n",
        // The caret is kept, not reset to the top (WS-17).
        expect_caret: Some(0),
        vim_caret: None,
        answers: &["y"],
        expect_message: None,
    },
    Row {
        // A rename that reaches a second file is previewed and asked about
        // (docs/workspaces_sessions.org WS-23); `n` applies nothing anywhere.
        // `lsp-rename` reads the new name in the command line first
        // (docs/commands.org §7); the preview question stays a prompt.
        name: "rename a symbol across files, then decline",
        stage: Stage::Rename { lib: LIB_BEFORE },
        text: "",
        caret: 3,
        vim: Some(&[
            ":", "l", "s", "p", "-", "r", "e", "n", "a", "m", "e", "<cr>", "n", "e", "w", "_", "n",
            "a", "m", "e", "<cr>",
        ]),
        emacs: Some(&[
            "M-x", "l", "s", "p", "-", "r", "e", "n", "a", "m", "e", "<cr>", "n", "e", "w", "_",
            "n", "a", "m", "e", "<cr>",
        ]),
        cua: None,
        expect_text: MAIN_BEFORE,
        expect_caret: Some(3),
        vim_caret: None,
        answers: &["n"],
        expect_message: Some("rename cancelled"),
    },
    Row {
        name: "rename a symbol across files and accept",
        stage: Stage::Rename {
            lib: "pub fn new_name() {}\n",
        },
        text: "",
        caret: 3,
        vim: Some(&[
            ":", "l", "s", "p", "-", "r", "e", "n", "a", "m", "e", "<cr>", "n", "e", "w", "_", "n",
            "a", "m", "e", "<cr>",
        ]),
        emacs: Some(&[
            "M-x", "l", "s", "p", "-", "r", "e", "n", "a", "m", "e", "<cr>", "n", "e", "w", "_",
            "n", "a", "m", "e", "<cr>",
        ]),
        cua: None,
        expect_text: "fn new_name() {}\n",
        // Mark gravity decides where a caret inside the replaced name lands;
        // package policy does not.
        expect_caret: None,
        vim_caret: None,
        answers: &["y"],
        expect_message: Some("renamed in 2 buffers (1 loaded, saved)"),
    },
];

/// One row's run under one package: the runtime, and for the staged rows
/// the directory holding the file or the project and the server's peer.
struct Run {
    rt: LuaRuntime,
    d: Dispatcher,
    r: InputRouter,
    v: ViewId,
    _dir: Option<tempfile::TempDir>,
    root: Option<Utf8PathBuf>,
    peer: Option<ScriptedPeer>,
}

/// The primary caret's byte offset, read from the editor directly so the
/// assertion doesn't route through the code under test.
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

/// Pump until no command is parked — the read an `edit` waits on.
async fn settle_io(rt: &LuaRuntime, d: &mut Dispatcher) {
    for _ in 0..400 {
        d.pump(rt.lua()).unwrap();
        if d.parked_count() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("an io command never completed");
}

/// Build the row's stage under `package`, with `row.text` typed and the
/// caret at `row.caret`.
async fn start(row: &Row, package: Package) -> Run {
    let mut run = match row.stage {
        Stage::Scratch => {
            let (rt, d, r, v) = setup_package(package, None);
            Run {
                rt,
                d,
                r,
                v,
                _dir: None,
                root: None,
                peer: None,
            }
        }
        Stage::File { disk } => {
            let (rt, mut d, mut r, v) = setup_package(package, None);
            let dir = tempfile::tempdir().unwrap();
            let path = Utf8PathBuf::from_path_buf(dir.path().join("row.txt")).unwrap();
            fs_err::write(path.as_std_path(), disk).unwrap();
            cmd(&mut r, &rt, &mut d, v, "edit", &[path.as_str()]);
            settle_io(&rt, &mut d).await;
            Run {
                rt,
                d,
                r,
                v,
                _dir: Some(dir),
                root: None,
                peer: None,
            }
        }
        Stage::Rename { .. } => {
            let (peers_tx, peers) = unbounded();
            let factory: TransportFactory = Box::new(move |_, _, _| {
                let (transport, peer) = scripted_pair();
                let _ = peers_tx.send(peer);
                Ok(Box::new(transport))
            });
            let (rt, mut d, mut r, v) = setup_package(package, Some(factory));
            let dir = tempfile::tempdir().unwrap();
            let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
            fs_err::write(root.join("Cargo.toml").as_std_path(), "[package]").unwrap();
            fs_err::create_dir_all(root.join("src").as_std_path()).unwrap();
            let main = root.join("src").join("main.rs");
            fs_err::write(main.as_std_path(), MAIN_BEFORE).unwrap();
            fs_err::write(root.join("src").join("lib.rs").as_std_path(), LIB_BEFORE).unwrap();
            rt.exec(
                r#"iota.lsp.register{
                     name = "scripted", cmd = "scripted", languages = { "rust" },
                     root_markers = { "Cargo.toml" },
                   }"#,
            )
            .unwrap();
            cmd(&mut r, &rt, &mut d, v, "edit", &[main.as_str()]);
            settle_io(&rt, &mut d).await;
            let mut peer = peers
                .try_recv()
                .expect("opening a rust file under a registered server spawns it");
            handshake(&rt, &mut peer).await;
            Run {
                rt,
                d,
                r,
                v,
                _dir: Some(dir),
                root: Some(root),
                peer: Some(peer),
            }
        }
    };
    if !row.text.is_empty() {
        run.r
            .feed_text(run.rt.lua(), &mut run.d, TEST_CLIENT, run.v, row.text)
            .unwrap();
    }
    if package == Package::Vim {
        set_state(&run.rt, run.v, "normal");
    }
    set_caret(&run.rt, run.v, row.caret);
    run
}

/// The server's side of the opening handshake: answer `initialize` as a
/// rename-capable server, then pump the client until it has sent
/// `initialized` and the `didOpen` for the file. Requests are refused until
/// the instance is ready.
async fn handshake(rt: &LuaRuntime, peer: &mut ScriptedPeer) {
    let Message::Request { id, method, .. } = recv(peer).await else {
        panic!("expected the initialize request");
    };
    assert_eq!(method, "initialize");
    peer.send(Message::Response {
        id,
        result: Ok(json!({ "capabilities": { "renameProvider": true } })),
    })
    .await
    .unwrap();
    for _ in 0..400 {
        crate::lsp::drain(rt.lua());
        match tokio::time::timeout(Duration::from_millis(5), peer.recv()).await {
            Ok(Some(Message::Notification { method, .. })) if method == "textDocument/didOpen" => {
                return;
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("the peer saw EOF during the handshake"),
            Err(_) => {}
        }
    }
    panic!("the server never sent didOpen");
}

async fn recv(peer: &mut ScriptedPeer) -> Message {
    tokio::time::timeout(Duration::from_secs(2), peer.recv())
        .await
        .expect("timed out waiting for a message")
        .expect("the peer saw EOF")
}

/// Answer the rename with `new_name` over `old_name` in both files: `main.rs`
/// (open) at columns 3..11, `lib.rs` (not open) at 7..15.
async fn answer_rename(peer: &mut ScriptedPeer, id: RequestId, root: &Utf8PathBuf) {
    let edit = |line: u32, from: u32, to: u32| {
        json!([{
            "range": { "start": { "line": line, "character": from },
                       "end": { "line": line, "character": to } },
            "newText": "new_name",
        }])
    };
    let mut changes = serde_json::Map::new();
    changes.insert(file_uri(&root.join("src").join("main.rs")), edit(0, 3, 11));
    changes.insert(file_uri(&root.join("src").join("lib.rs")), edit(0, 7, 15));
    peer.send(Message::Response {
        id,
        result: Ok(json!({ "changes": changes })),
    })
    .await
    .unwrap();
}

/// Settle what a key parked on, until nothing is parked and nothing new
/// arrived: a clipboard read is declined the way a client without a
/// clipboard does (the yank falls back to the kill ring), a prompt takes the
/// row's next answer, a read or a write lands, the peer answers the server's
/// one request. A prompt with no answer left is a wrong row, not a package
/// difference. A resolution can park the next request (the rename's
/// preview question is raised only once the server has answered), hence
/// the loop.
async fn settle(
    run: &mut Run,
    row: &Row,
    package: Package,
    answers: &mut std::slice::Iter<'_, &str>,
) {
    for _ in 0..400 {
        let mut progressed = false;
        for effect in client_requests(&run.rt) {
            match effect {
                ClientRequestEffect::ClipboardRead { command, .. } => {
                    run.d.resolve(command, None);
                    progressed = true;
                }
                ClientRequestEffect::Prompt { command, .. } => {
                    let answer = answers.next();
                    assert!(
                        answer.is_some(),
                        "{}: {} prompted with no answer left",
                        row.name,
                        package.name()
                    );
                    run.d.resolve(command, Some((*answer.unwrap()).to_owned()));
                    progressed = true;
                }
                _ => {}
            }
        }
        if let Some(peer) = run.peer.as_mut() {
            match tokio::time::timeout(Duration::from_millis(1), peer.recv()).await {
                Ok(Some(Message::Request { id, method, .. })) => {
                    assert_eq!(method, "textDocument/rename", "{}", row.name);
                    answer_rename(peer, id, run.root.as_ref().unwrap()).await;
                    progressed = true;
                }
                // Document sync notifications: nothing to answer.
                Ok(Some(_)) => progressed = true,
                Ok(None) => panic!("{}: the peer saw EOF", row.name),
                Err(_) => {}
            }
            crate::lsp::drain(run.rt.lua());
        }
        if run.d.parked_count() > 0
            && run
                .d
                .pump_blocking(run.rt.lua(), Duration::from_millis(2))
                .unwrap()
        {
            progressed = true;
        }
        run.d.pump(run.rt.lua()).unwrap();
        run.d.drain_spawns(run.rt.lua());
        if !progressed && run.d.parked_count() == 0 {
            return;
        }
    }
    panic!("{}: {} never settled", row.name, package.name());
}

fn check(run: &Run, row: &Row, package: Package) {
    assert_eq!(
        view_text(&run.rt, run.v),
        row.expect_text,
        "{}: {} text",
        row.name,
        package.name()
    );
    let expect = match (package, row.vim_caret) {
        (Package::Vim, Some(caret)) => Some(caret),
        _ => row.expect_caret,
    };
    if let Some(caret) = expect {
        assert_eq!(
            caret_offset(&run.rt, run.v),
            caret,
            "{}: {} caret",
            row.name,
            package.name()
        );
    }
    if let Some(message) = row.expect_message {
        let shown: Vec<String> = ui_effects(&run.rt)
            .into_iter()
            .filter_map(|effect| match effect {
                UiEffect::Status(text) | UiEffect::Message(text) => Some(text),
                _ => None,
            })
            .collect();
        assert!(
            shown.iter().any(|text| text == message),
            "{}: {} never showed {message:?}; shown: {shown:?}",
            row.name,
            package.name()
        );
    }
    if let Stage::Rename { lib } = row.stage {
        let on_disk = fs_err::read_to_string(
            run.root
                .as_ref()
                .unwrap()
                .join("src")
                .join("lib.rs")
                .as_std_path(),
        )
        .unwrap();
        assert_eq!(
            on_disk,
            lib,
            "{}: {} lib.rs on disk",
            row.name,
            package.name()
        );
    }
}

async fn run_rows(package: Package) {
    for row in ROWS {
        let keys = match package {
            Package::Vim => row.vim,
            Package::Emacs => row.emacs,
            Package::Cua => row.cua,
        };
        let Some(keys) = keys else { continue };
        let mut run = start(row, package).await;
        let mut answers = row.answers.iter();
        for token in keys {
            key(&mut run.r, &run.rt, &mut run.d, run.v, token);
            settle(&mut run, row, package, &mut answers).await;
        }
        check(&run, row, package);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn parity_vim() {
    run_rows(Package::Vim).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn parity_emacs() {
    run_rows(Package::Emacs).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn parity_cua() {
    run_rows(Package::Cua).await;
}

/// What a help row leaves behind once its keys have run.
enum HelpExpect {
    /// The results page starts with this text.
    PageStart(&'static str),
    /// The results page holds each of these fragments.
    PageHas(&'static [&'static str]),
    /// The view the keys were fed to rests in this state.
    State(&'static str),
}

/// Slice RS-3's table (docs/documentation_and_polish.org §3): the help
/// commands, reached from each package's own keys. `keys` open the command
/// line (or are the whole row when `line` is `None`); `line` is typed into
/// it and submitted.
struct HelpRow {
    name: &'static str,
    vim: Option<&'static [&'static str]>,
    emacs: Option<&'static [&'static str]>,
    cua: Option<&'static [&'static str]>,
    line: Option<&'static str>,
    expect: HelpExpect,
}

const HELP_ROWS: &[HelpRow] = &[
    HelpRow {
        name: "help searches the registries",
        vim: Some(&[":"]),
        emacs: Some(&["M-x"]),
        cua: Some(&["M-x"]),
        line: Some("help save"),
        expect: HelpExpect::PageHas(&["save — Save the buffer"]),
    },
    HelpRow {
        name: "describe-command names the source and the base key",
        vim: Some(&[":"]),
        emacs: Some(&["M-x"]),
        cua: Some(&["M-x"]),
        line: Some("describe-command save"),
        expect: HelpExpect::PageHas(&["source: base/init.lua", "C-s  (base)"]),
    },
    HelpRow {
        name: "describe-command lists the emacs chord",
        vim: None,
        emacs: Some(&["M-x"]),
        cua: None,
        line: Some("describe-command save"),
        expect: HelpExpect::PageHas(&["C-x C-s  (state:insert)"]),
    },
    HelpRow {
        name: "f1 opens the help index",
        vim: Some(&["<f1>"]),
        emacs: Some(&["<f1>"]),
        cua: Some(&["<f1>"]),
        line: None,
        expect: HelpExpect::PageStart("iota "),
    },
    HelpRow {
        name: "the command line opens",
        vim: Some(&[":"]),
        emacs: Some(&["M-x"]),
        cua: Some(&["M-x"]),
        line: None,
        expect: HelpExpect::State("command-line"),
    },
];

/// The state `v` rests in, read from the editor directly.
fn view_state_of(rt: &LuaRuntime, v: ViewId) -> String {
    let editor = rt.lua().app_data_ref::<Editor>().unwrap();
    editor.view(v).unwrap().state().to_owned()
}

/// The text of the window the last layout focused — the results page a help
/// command just filled — or `None` when no layout was emitted.
fn results_text(rt: &LuaRuntime) -> Option<String> {
    ui_effects(rt)
        .into_iter()
        .rev()
        .find_map(|effect| match effect {
            UiEffect::Layout { focused, .. } => Some(view_text(rt, focused)),
            _ => None,
        })
}

async fn run_help_rows(package: Package) {
    for row in HELP_ROWS {
        let keys = match package {
            Package::Vim => row.vim,
            Package::Emacs => row.emacs,
            Package::Cua => row.cua,
        };
        let Some(keys) = keys else { continue };
        let (rt, mut d, mut r, v) = setup_package(package, None);
        if package == Package::Vim {
            set_state(&rt, v, "normal");
        }
        for token in keys {
            key(&mut r, &rt, &mut d, v, token);
        }
        if let Some(line) = row.line {
            r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, line).unwrap();
            key(&mut r, &rt, &mut d, v, "<cr>");
        }
        match row.expect {
            HelpExpect::State(state) => {
                assert_eq!(
                    view_state_of(&rt, v),
                    state,
                    "{}: {} state",
                    row.name,
                    package.name()
                );
            }
            HelpExpect::PageStart(prefix) => {
                let page = results_text(&rt);
                assert!(
                    page.as_deref().is_some_and(|text| text.starts_with(prefix)),
                    "{}: {} page: {page:?}",
                    row.name,
                    package.name()
                );
            }
            HelpExpect::PageHas(fragments) => {
                let page = results_text(&rt);
                for fragment in fragments {
                    assert!(
                        page.as_deref().is_some_and(|text| text.contains(fragment)),
                        "{}: {} page lacks {fragment:?}: {page:?}",
                        row.name,
                        package.name()
                    );
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn help_parity_vim() {
    run_help_rows(Package::Vim).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn help_parity_emacs() {
    run_help_rows(Package::Emacs).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn help_parity_cua() {
    run_help_rows(Package::Cua).await;
}

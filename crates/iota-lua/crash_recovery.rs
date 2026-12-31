//! Lua-level tests for the crash-recovery policy
//! (`docs/workspaces_sessions.org`): the restore-time and edit-time offers,
//! `recover-list` / `recover-discard`, the session's `journal-tick` save and
//! the hot-exit report.
//!
//! A crash is simulated by fabricating *foreign* journals: files under
//! `<state>/journal/` written under an instance name this process never had,
//! which is exactly what a process that died leaves behind. Prompts are
//! answered through the client-request queue, and `iota.status` /
//! `iota.message` are replaced by recorders.

use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use camino::{Utf8Path, Utf8PathBuf};
use iota_core::encoding::Encoding;
use iota_core::io::{JournalHeader, JournalKind, write_journal};
use iota_core::view::ViewId;
use tokio::runtime::Handle;

use crate::client_request::ClientRequestEffect;
use crate::command::{CommandId, Dispatcher};
use crate::keymap::InputRouter;
use crate::runtime::LuaRuntime;
use crate::scheduler::Scheduler;
use crate::test_support::{
    TEST_CLIENT, client_requests, cmd, key, setup, ui_effects, undo, view_text,
};
use crate::ui;

/// The instance name of the process that "crashed".
const DEAD: &str = "dead0p1";
const DISK: &str = "on disk\n";
const CRASHED: &str = "typed before the crash\n";
/// 2001-09-09 in every time zone, so a prompt naming it names the journal's
/// time and not the current one.
const LONG_AGO: u64 = 1_000_000_000;

/// Pump the dispatcher until every parked command has resumed.
async fn drive_io(rt: &LuaRuntime, d: &mut Dispatcher) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while d.parked_count() > 0 {
        d.pump(rt.lua()).unwrap();
        if d.parked_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(Instant::now() < deadline, "io command never completed");
    }
}

/// Record every `iota.status` / `iota.message` as `"<kind>: <text>"`.
fn install_recorders(rt: &LuaRuntime) {
    rt.exec(
        r#"
        SAID = {}
        local function record(kind)
          return function(text) SAID[#SAID + 1] = kind .. ": " .. text end
        end
        iota.status = record("status")
        iota.message = record("message")
        iota.__announce = record("announcement")
        iota.command.define("caret_at", function(ctx)
          local at = tonumber(ctx.args[1])
          ctx.view:set_selections({ { anchor = at, head = at } })
        end)
        "#,
    )
    .unwrap();
}

fn said(rt: &LuaRuntime) -> Vec<String> {
    rt.eval("local out = SAID; SAID = {}; return out").unwrap()
}

/// The prompt among the drained client requests, if any.
fn pending_prompt(rt: &LuaRuntime) -> Option<(CommandId, String)> {
    client_requests(rt).into_iter().find_map(|e| match e {
        ClientRequestEffect::Prompt {
            command, message, ..
        } => Some((command, message)),
        _ => None,
    })
}

/// The primary cursor's head in `view`.
fn head(rt: &LuaRuntime, view: ViewId) -> usize {
    let editor = rt
        .lua()
        .app_data_ref::<iota_core::editor::Editor>()
        .unwrap();
    let view = editor.view(view).unwrap();
    let buffer = editor.buffer(view.buffer_id()).unwrap();
    let snapshot = view.snapshot(buffer);
    snapshot.cursors[snapshot.primary].head
}

/// The focused view of the last layout emitted since the previous call.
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

/// The journal file names in `dir`, sorted.
fn names(dir: &Utf8Path) -> Vec<String> {
    let Ok(entries) = fs_err::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

fn set_mtime(path: &Utf8Path, secs: u64) {
    let file = fs_err::OpenOptions::new().write(true).open(path).unwrap();
    file.file()
        .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

/// A runtime with the journal engine installed, a workspace rooted at
/// `<tmp>/proj` and a state directory beside it, the way the binary wires
/// them.
struct Fx {
    rt: LuaRuntime,
    d: Dispatcher,
    r: InputRouter,
    v: ViewId,
    _dir: tempfile::TempDir,
    root: Utf8PathBuf,
    state: Utf8PathBuf,
}

async fn fixture() -> Fx {
    let (rt, d, r, v) = setup();
    crate::journal::install(rt.lua(), Arc::new(Scheduler::new(Handle::current()))).unwrap();
    install_recorders(&rt);
    let dir = tempfile::tempdir().unwrap();
    let base = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
    let root = base.join("proj");
    fs_err::create_dir_all(&root).unwrap();
    let state = base.join("state");
    let globals = rt.lua().globals();
    globals.set("STATE", state.as_str()).unwrap();
    globals.set("ROOT", root.as_str()).unwrap();
    rt.exec("iota.paths.state = STATE; iota.workspace.current():set_root(ROOT)")
        .unwrap();
    Fx {
        rt,
        d,
        r,
        v,
        _dir: dir,
        root,
        state,
    }
}

impl Fx {
    fn journals(&self) -> Utf8PathBuf {
        self.state.join("journal")
    }

    /// A file under the workspace root.
    fn file(&self, name: &str, text: &str) -> Utf8PathBuf {
        let path = self.root.join(name);
        fs_err::write(&path, text).unwrap();
        path
    }

    fn cmd(&mut self, name: &str, args: &[&str]) {
        cmd(&mut self.r, &self.rt, &mut self.d, self.v, name, args);
    }

    async fn settle(&mut self) {
        drive_io(&self.rt, &mut self.d).await;
    }

    /// `edit` a file and let it finish; fails if it stops at a prompt.
    async fn open(&mut self, path: &Utf8Path) {
        self.cmd("edit", &[path.as_str()]);
        self.settle().await;
    }

    /// Pump until a prompt is pending, and return it.
    async fn prompt(&mut self) -> (CommandId, String) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.d.pump(self.rt.lua()).unwrap();
            if let Some(asked) = pending_prompt(&self.rt) {
                return asked;
            }
            assert!(Instant::now() < deadline, "the prompt never came");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Answer the pending prompt and let the command finish.
    async fn answer(&mut self, id: CommandId, answer: Option<&str>) {
        self.d.resolve(id, answer.map(str::to_owned));
        self.settle().await;
    }

    /// Run `name`, answer the one prompt it asks, and return the prompt text.
    async fn ask(&mut self, name: &str, args: &[&str], answer: &str) -> String {
        self.cmd(name, args);
        let (id, text) = self.prompt().await;
        self.answer(id, Some(answer)).await;
        text
    }

    /// Start recording the `path` of every `buffer-open` from here on.
    fn record_opens(&self) {
        self.rt
            .exec(
                r#"OPENED = {}
                   iota.hook.add("buffer-open", function(ev)
                     OPENED[#OPENED + 1] = ev.path
                   end, { id = "test.opened" })"#,
            )
            .unwrap();
    }

    /// The paths `buffer-open` named since [`Fx::record_opens`].
    fn opened(&self) -> Vec<String> {
        self.rt.eval("return OPENED").unwrap()
    }

    /// Whether anything is asking the client something.
    fn asks(&self) -> bool {
        pending_prompt(&self.rt).is_some()
    }

    fn global(&self, name: &str, value: &str) {
        self.rt.lua().globals().set(name, value).unwrap();
    }

    /// The text of the open buffer for `path`, if there is one.
    fn text(&self, path: &Utf8Path) -> Option<String> {
        self.global("P", path.as_str());
        self.rt
            .eval("local b = iota.buffer.find(P); return b and b:text()")
            .unwrap()
    }

    fn modified(&self, path: &Utf8Path) -> bool {
        self.global("P", path.as_str());
        self.rt
            .eval("return iota.buffer.find(P):is_modified()")
            .unwrap()
    }

    /// A journal a dead process left for `path`, with `text`.
    async fn foreign(&self, path: &Utf8Path, text: &str) -> Utf8PathBuf {
        self.foreign_by(DEAD, path, text, false).await
    }

    async fn foreign_by(
        &self,
        instance: &str,
        path: &Utf8Path,
        text: &str,
        lossy: bool,
    ) -> Utf8PathBuf {
        let file = crate::journal::file_journal_name(&self.journals(), path.as_str(), instance, 1);
        let header = JournalHeader {
            kind: JournalKind::File(path.to_owned()),
            encoding: Encoding::Utf8,
            lossy,
            identity: None,
        };
        write_journal(&file, &header, text).await.unwrap();
        file
    }

    /// A scratch buffer's journal for this fixture's workspace root.
    async fn foreign_scratch(&self, n: u64, text: &str) -> Utf8PathBuf {
        let file = crate::journal::scratch_journal_name(
            &self.journals(),
            Some(self.root.as_str()),
            DEAD,
            n,
        );
        let header = JournalHeader {
            kind: JournalKind::Scratch {
                root: Some(self.root.clone()),
            },
            encoding: Encoding::Utf8,
            lossy: false,
            identity: None,
        };
        write_journal(&file, &header, text).await.unwrap();
        file
    }

    /// Write a session file listing `paths` as the workspace's buffers.
    fn write_session(&self, paths: &[&Utf8Path]) {
        let buffers: Vec<String> = paths
            .iter()
            .map(|p| format!("{{ path = {:?} }}", p.as_str()))
            .collect();
        let table = format!(
            "{{ version = 1, root = ROOT, buffers = {{ {} }} }}",
            buffers.join(", ")
        );
        let text: String = self
            .rt
            .eval(&format!("return iota.serialize({table})"))
            .unwrap();
        let file: String = self
            .rt
            .eval("return iota.session.file(iota.workspace.current())")
            .unwrap();
        fs_err::create_dir_all(Utf8Path::new(&file).parent().unwrap()).unwrap();
        fs_err::write(file, text).unwrap();
    }

    /// Every buffer that has no file, as `M:<text>` when modified and
    /// `U:<text>` when not.
    fn scratch_buffers(&self) -> Vec<String> {
        self.rt
            .eval(
                r#"local out = {}
                   for _, b in ipairs(iota.buffers()) do
                     if not b:file_path() then
                       out[#out + 1] = (b:is_modified() and "M:" or "U:") .. b:text()
                     end
                   end
                   return out"#,
            )
            .unwrap()
    }
}

// ── The restore-time offer ─────────────────────────────────────────────────

/// A journal equal to the buffer open for its file has nothing to recover: it
/// is deleted without a question or a message.
#[tokio::test]
async fn an_equal_journal_is_deleted_silently_at_restore() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    let journal = fx.foreign(&a, DISK).await;
    said(&fx.rt);

    fx.cmd("session-restore", &[]);
    fx.settle().await;

    assert!(!fx.asks());
    assert!(!journal.exists(), "the equal journal is gone");
    assert!(said(&fx.rt).is_empty());
}

/// Two different journals are asked about in one question. `y` puts each
/// journal's text in its buffer, modified: the open one in place as one undo
/// node, and the one whose file was not open in a buffer of its own.
#[tokio::test]
async fn one_prompt_for_n_buffers_and_yes_recovers_them_all() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    fx.foreign(&a, CRASHED).await;
    fx.foreign(&b, "beta, crashed\n").await;
    said(&fx.rt);
    fx.record_opens();

    fx.cmd("session-restore", &[]);
    let (id, text) = fx.prompt().await;
    assert_eq!(text, "Recover unsaved changes in 2 buffers? (y/n) ");
    assert_eq!(
        fx.text(&a).as_deref(),
        Some(DISK),
        "nothing before the answer"
    );
    assert!(fx.text(&b).is_none());
    fx.answer(id, Some("y")).await;

    assert_eq!(fx.text(&a).as_deref(), Some(CRASHED));
    assert!(fx.modified(&a));
    assert_eq!(fx.text(&b).as_deref(), Some("beta, crashed\n"));
    assert!(fx.modified(&b));
    assert_eq!(
        said(&fx.rt),
        vec!["status: recovered unsaved changes in 2 buffers".to_owned()]
    );
    assert_eq!(
        fx.opened(),
        vec![b.to_string()],
        "the file the pass loaded is announced, as `edit` would"
    );
    assert!(undo(&fx.rt, fx.v), "the recovery is an undo node");
    assert_eq!(view_text(&fx.rt, fx.v), DISK, "undo returns the disk text");
}

/// With one journal, the prompt and the status say "buffer" in the singular.
#[tokio::test]
async fn a_single_journal_is_asked_about_in_the_singular() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    fx.foreign(&a, CRASHED).await;
    said(&fx.rt);

    let text = fx.ask("session-restore", &[], "y").await;

    assert_eq!(text, "Recover unsaved changes in 1 buffer? (y/n) ");
    assert_eq!(
        said(&fx.rt),
        vec!["status: recovered unsaved changes in 1 buffer".to_owned()]
    );
}

/// `n` changes nothing and keeps every journal; the next restore in the same
/// process does not ask about them again.
#[tokio::test]
async fn no_keeps_the_journals_and_stops_the_asking() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    let ja = fx.foreign(&a, CRASHED).await;
    let jb = fx.foreign(&b, "beta, crashed\n").await;
    said(&fx.rt);

    fx.ask("session-restore", &[], "n").await;

    assert_eq!(fx.text(&a).as_deref(), Some(DISK));
    assert!(!fx.modified(&a));
    assert!(fx.text(&b).is_none());
    assert!(ja.exists() && jb.exists(), "declining keeps the journals");
    let out = said(&fx.rt);
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(
        out[0].starts_with("message: ") && out[0].contains("recover-list"),
        "{out:?}"
    );

    fx.cmd("session-restore", &[]);
    fx.settle().await;
    assert!(!fx.asks(), "a declined journal is not offered again");
}

/// A dismissed prompt is a refusal too.
#[tokio::test]
async fn a_dismissed_prompt_declines() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    let journal = fx.foreign(&a, CRASHED).await;

    fx.cmd("session-restore", &[]);
    let (id, _) = fx.prompt().await;
    fx.answer(id, None).await;

    assert_eq!(fx.text(&a).as_deref(), Some(DISK));
    assert!(journal.exists());
    fx.cmd("session-restore", &[]);
    fx.settle().await;
    assert!(!fx.asks());
}

/// A scratch buffer's journal comes back as a scratch buffer of the
/// workspace: no path, the journal's text, modified.
#[tokio::test]
async fn a_scratch_journal_comes_back_as_a_scratch_buffer() {
    let mut fx = fixture().await;
    fx.foreign_scratch(7, "notes I never saved\n").await;
    let before = fx.scratch_buffers().len();

    let text = fx.ask("session-restore", &[], "y").await;

    assert_eq!(text, "Recover unsaved changes in 1 buffer? (y/n) ");
    let scratches = fx.scratch_buffers();
    assert_eq!(scratches.len(), before + 1);
    assert!(
        scratches.contains(&"M:notes I never saved\n".to_owned()),
        "{scratches:?}"
    );
    let in_workspace: bool = fx
        .rt
        .eval(
            r#"for _, b in ipairs(iota.buffers()) do
                 if b:text() == "notes I never saved\n" then
                   return iota.workspace.of(b) == iota.workspace.current()
                 end
               end
               return false"#,
        )
        .unwrap();
    assert!(in_workspace);
}

/// A scratch journal of another workspace's root is not offered by this
/// workspace.
#[tokio::test]
async fn another_roots_scratch_journal_is_not_offered() {
    let mut fx = fixture().await;
    let other = fx.root.join("elsewhere");
    let file = crate::journal::scratch_journal_name(&fx.journals(), Some(other.as_str()), DEAD, 3);
    let header = JournalHeader {
        kind: JournalKind::Scratch { root: Some(other) },
        encoding: Encoding::Utf8,
        lossy: false,
        identity: None,
    };
    write_journal(&file, &header, "someone else's\n")
        .await
        .unwrap();

    fx.cmd("session-restore", &[]);
    fx.settle().await;

    assert!(!fx.asks());
    assert!(file.exists());
}

/// A journal for a file that is gone comes back as a modified buffer bound to
/// the path; nothing is written until it is saved.
#[tokio::test]
async fn a_journal_for_a_missing_file_comes_back_bound_to_its_path() {
    let mut fx = fixture().await;
    let gone = fx.root.join("gone.txt");
    fx.foreign(&gone, "all that is left\n").await;

    fx.ask("session-restore", &[], "y").await;

    assert_eq!(fx.text(&gone).as_deref(), Some("all that is left\n"));
    assert!(fx.modified(&gone));
    assert!(!gone.exists(), "recovery does not create the file");
}

/// The journal's lossy flag is carried onto the recovered buffer, so a save
/// is still refused until the loss is acknowledged.
#[tokio::test]
async fn the_lossy_flag_is_carried() {
    let mut fx = fixture().await;
    let b = fx.file("b.txt", "beta\n");
    fx.foreign_by(DEAD, &b, "beta, crashed\n", true).await;

    fx.ask("session-restore", &[], "y").await;

    fx.global("P", b.as_str());
    let lossy: bool = fx
        .rt
        .eval("return iota.buffer.find(P):is_lossy_load()")
        .unwrap();
    assert!(lossy);
}

/// The pass does not depend on there being a session to restore: with
/// `session.restore = "never"` a file of the workspace is still offered.
#[tokio::test]
async fn the_pass_runs_with_session_restore_never() {
    let mut fx = fixture().await;
    fx.rt
        .exec(r#"iota.settings.set("session.restore", "never")"#)
        .unwrap();
    let b = fx.file("b.txt", "beta\n");
    fx.foreign(&b, "beta, crashed\n").await;

    fx.ask("session-restore", &[], "y").await;

    assert_eq!(fx.text(&b).as_deref(), Some("beta, crashed\n"));
}

/// A file outside the workspace root is offered when the session listed it,
/// and only then; the pass follows the session's own restore, which opened it.
#[tokio::test]
async fn a_file_the_session_listed_is_offered_though_it_lies_outside_the_root() {
    let mut fx = fixture().await;
    let outside = fx.root.parent().unwrap().join("outside.txt");
    fs_err::write(&outside, DISK).unwrap();
    let loose = fx.root.parent().unwrap().join("loose.txt");
    fs_err::write(&loose, DISK).unwrap();
    fx.foreign(&outside, CRASHED).await;
    let unlisted = fx.foreign(&loose, CRASHED).await;
    fx.write_session(&[&outside]);

    let text = fx.ask("session-restore", &[], "y").await;

    assert_eq!(text, "Recover unsaved changes in 1 buffer? (y/n) ");
    assert_eq!(fx.text(&outside).as_deref(), Some(CRASHED));
    assert!(fx.text(&loose).is_none());
    assert!(unlisted.exists());
}

/// A C-g while the prompt waits drops the command: nothing is applied and
/// every journal stays.
#[tokio::test]
async fn cancelling_while_the_prompt_waits_applies_nothing() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    let ja = fx.foreign(&a, CRASHED).await;
    let jb = fx.foreign(&b, "beta, crashed\n").await;

    fx.cmd("session-restore", &[]);
    let (id, _) = fx.prompt().await;
    fx.d.cancel_all();
    fx.d.resolve(id, Some("y".to_owned()));
    fx.d.pump(fx.rt.lua()).unwrap();

    assert_eq!(fx.d.parked_count(), 0);
    assert_eq!(fx.text(&a).as_deref(), Some(DISK));
    assert!(!fx.modified(&a));
    assert!(fx.text(&b).is_none());
    assert!(ja.exists() && jb.exists());
}

/// A buffer typed into while the prompt waited is skipped, and its journal
/// kept; the others are still recovered. The skip is reported.
#[tokio::test]
async fn a_buffer_typed_into_while_the_prompt_waits_is_skipped() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    let ja = fx.foreign(&a, CRASHED).await;
    fx.foreign(&b, "beta, crashed\n").await;
    said(&fx.rt);

    fx.cmd("session-restore", &[]);
    let (id, _) = fx.prompt().await;
    fx.r.feed_text(fx.rt.lua(), &mut fx.d, TEST_CLIENT, fx.v, "X")
        .unwrap();
    fx.answer(id, Some("y")).await;

    assert_eq!(fx.text(&a), Some(format!("X{DISK}")), "the typing survives");
    assert!(ja.exists(), "the journal is kept");
    assert_eq!(fx.text(&b).as_deref(), Some("beta, crashed\n"));
    let out = said(&fx.rt);
    assert!(
        out.iter().any(|s| s.starts_with("message: recovery: ")
            && s.contains(a.as_str())
            && s.contains("changed while asked")),
        "{out:?}"
    );
}

/// A buffer closed while the prompt waited is skipped without an error; its
/// journal is kept.
#[tokio::test]
async fn a_buffer_closed_while_the_prompt_waits_is_skipped() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    let ja = fx.foreign(&a, CRASHED).await;
    fx.foreign(&b, "beta, crashed\n").await;

    fx.cmd("session-restore", &[]);
    let (id, _) = fx.prompt().await;
    fx.rt
        .exec(&format!("iota.buffer.find({:?}):close()", a.as_str()))
        .unwrap();
    fx.answer(id, Some("y")).await;

    assert!(fx.text(&a).is_none());
    assert!(ja.exists());
    assert_eq!(fx.text(&b).as_deref(), Some("beta, crashed\n"));
}

/// A modified open buffer is left alone by the pass: its text is newer, and
/// the journal stays.
#[tokio::test]
async fn a_modified_open_buffer_is_left_alone_at_restore() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    fx.r.feed_text(fx.rt.lua(), &mut fx.d, TEST_CLIENT, fx.v, "X")
        .unwrap();
    let journal = fx.foreign(&a, CRASHED).await;

    fx.cmd("session-restore", &[]);
    fx.settle().await;

    assert!(!fx.asks());
    assert_eq!(fx.text(&a), Some(format!("X{DISK}")));
    assert!(journal.exists());
}

/// The file argument opens after the offer, so an `edit` of it is not asked
/// about twice: the restore pass takes the file's journal first.
#[tokio::test]
async fn the_file_argument_opens_after_the_offer() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.foreign(&a, CRASHED).await;

    fx.cmd("session-restore", &[a.as_str()]);
    let (id, text) = fx.prompt().await;
    assert_eq!(text, "Recover unsaved changes in 1 buffer? (y/n) ");
    fx.answer(id, Some("n")).await;

    assert!(
        !fx.asks(),
        "the edit does not ask about the declined journal"
    );
    assert_eq!(fx.text(&a).as_deref(), Some(DISK));
}

/// A client that left while its prompt waited is not there to answer: nothing
/// is applied, and the journals are not counted as declined, so the next
/// client to arrive is asked.
#[tokio::test]
async fn a_client_that_left_while_the_restore_prompt_waited_leaves_the_journals_alone() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    let journal = fx.foreign(&a, CRASHED).await;

    let c = fx.file("c.txt", "gamma\n");

    fx.cmd("session-restore", &[c.as_str()]);
    let (id, _) = fx.prompt().await;
    fx.rt
        .exec(&format!("iota.window.__forget_client({TEST_CLIENT})"))
        .unwrap();
    fx.answer(id, None).await;

    assert_eq!(fx.text(&a).as_deref(), Some(DISK));
    assert!(journal.exists());
    assert!(
        fx.text(&c).is_none(),
        "nothing to open the file argument into"
    );

    fx.r.feed_command(fx.rt.lua(), &mut fx.d, 5, fx.v, "session-restore", &[])
        .unwrap();
    let (id, _) = fx.prompt().await;
    fx.answer(id, Some("y")).await;
    assert_eq!(fx.text(&a).as_deref(), Some(CRASHED));
}

/// Of several journals for one file the pass offers the newest, as one
/// buffer; the older stays in `recover-list`.
#[tokio::test]
async fn restore_offers_only_the_newest_journal_of_a_file() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    let old = fx.foreign_by("dead0p1", &a, "the old crash\n", false).await;
    let new = fx.foreign_by("dead0p2", &a, "the new crash\n", false).await;
    set_mtime(&old, LONG_AGO);
    set_mtime(&new, LONG_AGO + 3600);

    let text = fx.ask("session-restore", &[], "y").await;

    assert_eq!(text, "Recover unsaved changes in 1 buffer? (y/n) ");
    assert_eq!(fx.text(&a).as_deref(), Some("the new crash\n"));
    assert!(old.exists());
}

/// A file someone opened while the prompt waited is no longer the file that
/// was checked: it is skipped and reported, and its journal is kept. It is
/// not loaded a second time into a buffer of its own.
#[tokio::test]
async fn a_file_opened_while_the_prompt_waits_is_skipped() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    fx.foreign(&a, CRASHED).await;
    let jb = fx.foreign(&b, "beta, crashed\n").await;
    said(&fx.rt);

    fx.cmd("session-restore", &[]);
    let (restore, _) = fx.prompt().await;
    fx.cmd("edit", &[b.as_str()]);
    let (edit, text) = fx.prompt().await;
    assert!(
        text.starts_with(&format!("Recover unsaved changes to {b} from ")),
        "{text}"
    );
    fx.d.resolve(edit, Some("n".to_owned()));
    fx.answer(restore, Some("y")).await;

    assert_eq!(fx.text(&a).as_deref(), Some(CRASHED));
    assert_eq!(fx.text(&b).as_deref(), Some("beta\n"));
    assert!(jb.exists());
    let copies: usize = fx
        .rt
        .eval(&format!(
            "local n = 0; for _, buf in ipairs(iota.buffers()) do if buf:file_path() == {:?} then n = n + 1 end end; return n",
            b.as_str()
        ))
        .unwrap();
    assert_eq!(copies, 1);
    let out = said(&fx.rt);
    assert!(
        out.iter().any(|s| s.starts_with("message: recovery: ")
            && s.contains(b.as_str())
            && s.contains("opened while asked")
            && s.ends_with("its journal is kept (recover-list)")),
        "{out:?}"
    );
}

/// A journal whose file cannot be loaded (a directory stands there now) is
/// kept and reported; the others are still recovered and counted.
#[tokio::test]
async fn a_journal_whose_file_cannot_be_loaded_is_kept() {
    let mut fx = fixture().await;
    let b = fx.file("b.txt", "beta\n");
    let blocked = fx.root.join("blocked");
    fs_err::create_dir_all(&blocked).unwrap();
    fx.foreign(&b, "beta, crashed\n").await;
    let jblocked = fx.foreign(&blocked, "never lands\n").await;
    said(&fx.rt);

    fx.ask("session-restore", &[], "y").await;

    assert_eq!(fx.text(&b).as_deref(), Some("beta, crashed\n"));
    assert!(fx.text(&blocked).is_none());
    assert!(jblocked.exists());
    let out = said(&fx.rt);
    assert!(
        out.contains(&"status: recovered unsaved changes in 1 buffer".to_owned()),
        "{out:?}"
    );
    assert!(
        out.iter().any(|s| s.starts_with("message: recovery: ")
            && s.contains(blocked.as_str())
            && s.ends_with("its journal is kept (recover-list)")),
        "{out:?}"
    );
}

/// A client that is already gone when the pass reaches its question is not
/// asked, and its journals are not counted as declined.
#[tokio::test]
async fn a_client_that_has_left_is_not_asked() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    let journal = fx.foreign(&a, CRASHED).await;
    fx.rt
        .exec(&format!("iota.window.__forget_client({TEST_CLIENT})"))
        .unwrap();

    fx.cmd("session-restore", &[]);
    fx.settle().await;

    assert!(!fx.asks());
    assert!(journal.exists());
    assert_eq!(fx.text(&a).as_deref(), Some(DISK));
}

// ── The edit-time offer ────────────────────────────────────────────────────

/// A fresh load of a file with a foreign journal asks, naming the journal's
/// time. `y` recovers it modified, and one undo returns the disk text.
#[tokio::test]
async fn edit_offers_a_foreign_journal_by_its_time() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let journal = fx.foreign(&a, CRASHED).await;
    set_mtime(&journal, LONG_AGO);
    said(&fx.rt);

    let text = fx.ask("edit", &[a.as_str()], "y").await;

    let prefix = format!("Recover unsaved changes to {a} from 2001-");
    assert!(text.starts_with(&prefix), "{text}");
    assert!(text.ends_with("? (y/n) "), "{text}");
    assert_eq!(fx.text(&a).as_deref(), Some(CRASHED));
    assert!(fx.modified(&a));
    assert_eq!(
        head(&fx.rt, fx.v),
        0,
        "the caret stays at the top of the file"
    );
    let out = said(&fx.rt);
    assert_eq!(
        out.last(),
        Some(&format!("status: recovered unsaved changes to {a}"))
    );
    assert!(undo(&fx.rt, fx.v));
    assert_eq!(view_text(&fx.rt, fx.v), DISK);
}

/// The caret goes where it was in the lost text, though the file on disk is too
/// short to hold that position while the question waits.
#[tokio::test]
async fn recovery_puts_the_caret_where_it_was_in_the_longer_text() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.foreign(&a, CRASHED).await;
    fx.global("P", a.as_str());
    fx.rt
        .exec("iota.session.positions.record_cursors(P, { { anchor = 15, head = 15 } })")
        .unwrap();

    fx.cmd("edit", &[a.as_str()]);
    let (id, _) = fx.prompt().await;
    assert_eq!(head(&fx.rt, fx.v), DISK.len(), "cut short by the disk text");
    fx.answer(id, Some("y")).await;

    assert_eq!(fx.text(&a).as_deref(), Some(CRASHED));
    assert_eq!(head(&fx.rt, fx.v), 15);
}

/// A caret moved since then stays where it was put.
#[tokio::test]
async fn recovery_leaves_a_caret_that_moved_while_the_question_waited() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.foreign(&a, CRASHED).await;
    fx.global("P", a.as_str());
    fx.rt
        .exec("iota.session.positions.record_cursors(P, { { anchor = 15, head = 15 } })")
        .unwrap();

    fx.cmd("edit", &[a.as_str()]);
    let (id, _) = fx.prompt().await;
    fx.cmd("caret_at", &["2"]);
    fx.answer(id, Some("y")).await;

    assert_eq!(fx.text(&a).as_deref(), Some(CRASHED));
    assert_eq!(head(&fx.rt, fx.v), 2);
}

/// After `y` a save goes through: the recovered buffer is checked against
/// the current disk, not refused as changed.
#[tokio::test]
async fn a_save_after_recovery_is_not_refused() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.foreign(&a, CRASHED).await;
    fx.ask("edit", &[a.as_str()], "y").await;

    fx.cmd("save", &[]);
    fx.settle().await;

    assert!(!fx.asks(), "no overwrite prompt");
    assert_eq!(fs_err::read_to_string(&a).unwrap(), CRASHED);
    assert!(!fx.modified(&a));
}

/// `n` keeps the file's text and the journal and says how to get it back; a
/// later `edit` of the file in this process does not ask again.
#[tokio::test]
async fn edit_no_keeps_the_journal_and_does_not_ask_again() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let journal = fx.foreign(&a, CRASHED).await;
    said(&fx.rt);

    fx.ask("edit", &[a.as_str()], "n").await;

    assert_eq!(fx.text(&a).as_deref(), Some(DISK));
    assert!(!fx.modified(&a));
    assert!(journal.exists());
    let out = said(&fx.rt);
    assert!(
        out.iter()
            .any(|s| s.starts_with("message: ") && s.contains("recover-list")),
        "{out:?}"
    );

    ui_effects(&fx.rt);
    fx.cmd("kill-buffer", &["!"]);
    // The window fell back to a fresh scratch buffer, on a new view.
    fx.v = focused_view(&fx.rt);
    fx.open(&a).await;
    assert_eq!(
        fx.text(&a).as_deref(),
        Some(DISK),
        "loaded again, not asked"
    );
}

/// A journal equal to the file just loaded is deleted without asking.
#[tokio::test]
async fn edit_deletes_an_equal_journal_silently() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let journal = fx.foreign(&a, DISK).await;
    said(&fx.rt);

    fx.open(&a).await;

    assert!(!fx.asks());
    assert!(!journal.exists());
    assert!(!said(&fx.rt).iter().any(|s| s.contains("Recover")));
}

/// Of several journals for one file the newest is offered; the older stays.
#[tokio::test]
async fn the_newest_journal_of_a_file_is_the_one_offered() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let old = fx.foreign_by("dead0p1", &a, "the old crash\n", false).await;
    let new = fx.foreign_by("dead0p2", &a, "the new crash\n", false).await;
    set_mtime(&old, LONG_AGO);
    set_mtime(&new, LONG_AGO + 3600);

    fx.ask("edit", &[a.as_str()], "y").await;

    assert_eq!(fx.text(&a).as_deref(), Some("the new crash\n"));
    assert!(old.exists(), "the older journal stays for recover-list");
}

/// A switch to a buffer that is already open is not a load: nothing is asked,
/// whatever journals appeared since.
#[tokio::test]
async fn a_switch_to_an_open_buffer_does_not_ask() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    fx.open(&b).await;
    let journal = fx.foreign(&a, CRASHED).await;

    fx.open(&a).await;

    assert!(!fx.asks());
    assert_eq!(fx.text(&a).as_deref(), Some(DISK));
    assert!(journal.exists());
}

/// Without a state directory nothing is offered and nothing fails.
#[tokio::test]
async fn edit_without_a_state_directory_does_not_ask() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.foreign(&a, CRASHED).await;
    fx.rt.exec("iota.paths.state = nil").unwrap();
    said(&fx.rt);

    fx.open(&a).await;

    assert!(!fx.asks());
    assert_eq!(fx.text(&a).as_deref(), Some(DISK));
    let out = said(&fx.rt);
    assert!(!out.iter().any(|s| s.starts_with("message:")), "{out:?}");
}

/// A buffer typed into while the prompt waits keeps what was typed; the
/// journal stays.
#[tokio::test]
async fn edit_skips_a_buffer_typed_into_while_the_prompt_waits() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let journal = fx.foreign(&a, CRASHED).await;
    said(&fx.rt);

    fx.cmd("edit", &[a.as_str()]);
    let (id, _) = fx.prompt().await;
    fx.r.feed_text(fx.rt.lua(), &mut fx.d, TEST_CLIENT, fx.v, "X")
        .unwrap();
    fx.answer(id, Some("y")).await;

    assert_eq!(fx.text(&a), Some(format!("X{DISK}")));
    assert!(journal.exists());
    assert!(
        said(&fx.rt)
            .iter()
            .any(|s| s.contains("changed while asked")),
    );
}

/// The same for the edit-time prompt: a departed client's answer applies
/// nothing and declines nothing.
#[tokio::test]
async fn a_client_that_left_while_the_edit_prompt_waited_leaves_the_journal_alone() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let journal = fx.foreign(&a, CRASHED).await;

    fx.cmd("edit", &[a.as_str()]);
    let (id, _) = fx.prompt().await;
    fx.rt
        .exec(&format!("iota.window.__forget_client({TEST_CLIENT})"))
        .unwrap();
    fx.answer(id, Some("y")).await;

    assert_eq!(fx.text(&a).as_deref(), Some(DISK));
    assert!(journal.exists());

    fx.r.feed_command(fx.rt.lua(), &mut fx.d, 5, fx.v, "session-restore", &[])
        .unwrap();
    let (id, _) = fx.prompt().await;
    fx.answer(id, Some("y")).await;
    assert_eq!(fx.text(&a).as_deref(), Some(CRASHED));
}

/// A journal that no longer fits its buffer (the buffer was rebound to
/// another file while the prompt waited) is refused by the engine. The
/// refusal is reported, and the buffer is left as it was.
#[tokio::test]
async fn edit_reports_a_journal_the_buffer_no_longer_fits() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let journal = fx.foreign(&a, CRASHED).await;
    let elsewhere = fx.root.join("elsewhere.txt");
    said(&fx.rt);

    fx.cmd("edit", &[a.as_str()]);
    let (id, _) = fx.prompt().await;
    fx.rt
        .exec(&format!(
            "iota.buffer.find({:?}):set_file_path({:?})",
            a.as_str(),
            elsewhere.as_str()
        ))
        .unwrap();
    fx.answer(id, Some("y")).await;

    assert_eq!(fx.text(&elsewhere).as_deref(), Some(DISK));
    assert!(!fx.modified(&elsewhere));
    assert!(journal.exists());
    let out = said(&fx.rt);
    assert!(
        out.iter().any(|s| s.starts_with("message: recovery: ")),
        "{out:?}"
    );
    assert!(
        !out.iter().any(|s| s.starts_with("status: recovered")),
        "{out:?}"
    );
}

// ── The public surface ─────────────────────────────────────────────────────

/// Every wrapper that parks raises in a context that cannot park, and the
/// error names the wrapper.
#[tokio::test]
async fn the_parking_wrappers_refuse_a_context_that_cannot_park() {
    let fx = fixture().await;
    let wrappers = [
        "journals()",
        "read({ file = 'x', kind = 'scratch' })",
        "recover(iota.buffers()[1], { file = 'x', kind = 'scratch' })",
        "discard({ file = 'x' })",
        "offer_file(nil, iota.buffers()[1])",
        "offer_workspace(nil, iota.workspace.current(), {})",
    ];
    for call in wrappers {
        let err = fx
            .rt
            .exec(&format!("iota.recovery.{call}"))
            .unwrap_err()
            .to_string();
        let name = call.split('(').next().unwrap();
        assert!(
            err.contains(&format!("iota.recovery.{name}: must run inside a command")),
            "{call}: {err}"
        );
    }
}

/// A command that loads a file into a buffer no window shows, recovers the
/// file's newest journal into it, then reads the buffer by position, which
/// raises unless the recovery left the buffer acknowledged.
const PROBE: &str = r#"
    iota.command.define("probe_recover", function(ctx)
      local rows = iota.recovery.journals({ path = ctx.args[1] })
      local buf = iota.buffer.load(ctx, ctx.args[1])
      local ok, err = iota.recovery.recover(buf, rows[1])
      RECOVERED = ok
      FAILED = err and err.code
      FIRST_LINE = buf:line(0)
    end)
"#;

/// `recover` reads the journal and applies it, and leaves the buffer readable
/// by position for the command that called it.
#[tokio::test]
async fn recover_applies_a_journal_and_leaves_the_buffer_readable() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.foreign(&a, CRASHED).await;
    fx.rt.exec(PROBE).unwrap();

    fx.cmd("probe_recover", &[a.as_str()]);
    fx.settle().await;

    assert!(fx.rt.eval::<bool>("return RECOVERED").unwrap());
    assert_eq!(fx.text(&a).as_deref(), Some(CRASHED));
    assert!(fx.modified(&a));
    let line: String = fx.rt.eval("return FIRST_LINE").unwrap();
    assert!(line.starts_with("typed before"), "{line}");
}

/// Recovery returns an error for a buffer edited or closed while its journal
/// is being read, without overwriting the buffer or raising.
#[tokio::test]
async fn recover_refuses_a_buffer_changed_while_the_journal_is_read() {
    for close in [false, true] {
        let mut fx = fixture().await;
        let a = fx.file("a.txt", DISK);
        fx.open(&a).await;
        fx.foreign(&a, CRASHED).await;
        fx.rt
            .exec(
                r#"iota.command.define("probe_recover", function(ctx)
                     local rows = iota.recovery.journals({ path = ctx.args[1] })
                     local ok, err = iota.recovery.recover(ctx.buffer, rows[1])
                     RECOVERED = ok
                     FAILED = err and err.code
                   end)"#,
            )
            .unwrap();

        fx.cmd("probe_recover", &[a.as_str()]);
        // The listing is done and the command is parked on the read.
        let deadline = Instant::now() + Duration::from_secs(5);
        while fx.d.pump_one(fx.rt.lua()).unwrap().is_none() {
            assert!(Instant::now() < deadline, "the listing never finished");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(fx.d.parked_count(), 1);
        if close {
            fx.rt
                .exec(&format!("iota.buffer.find({:?}):close()", a.as_str()))
                .unwrap();
        } else {
            fx.r.feed_text(fx.rt.lua(), &mut fx.d, TEST_CLIENT, fx.v, "X")
                .unwrap();
        }
        fx.settle().await;

        assert!(!fx.rt.eval::<bool>("return RECOVERED == true").unwrap());
        let code: String = fx.rt.eval("return FAILED").unwrap();
        assert_eq!(code, if close { "closed" } else { "modified" });
        if !close {
            assert_eq!(fx.text(&a), Some(format!("X{DISK}")));
        }
    }
}

// ── recover-list and recover-discard ───────────────────────────────────────

/// Three journals, newest first: a scratch, a file that exists and one whose
/// file is gone.
async fn three_journals(fx: &Fx) -> (Utf8PathBuf, Utf8PathBuf, Utf8PathBuf) {
    let b = fx.file("b.txt", "beta\n");
    let gone = fx.root.join("gone.txt");
    let scratch = fx.foreign_scratch(1, "scratch words\n").await;
    let jb = fx.foreign(&b, "beta, crashed\n").await;
    let jg = fx.foreign(&gone, "gone, crashed\n").await;
    set_mtime(&scratch, LONG_AGO + 7200);
    set_mtime(&jb, LONG_AGO + 3600);
    set_mtime(&jg, LONG_AGO);
    (b, gone, scratch)
}

/// The rows: an index, the journal's time and size, the state of the file,
/// and the path — or `[scratch]` — last.
#[tokio::test]
async fn recover_list_shows_every_foreign_journal_newest_first() {
    let mut fx = fixture().await;
    let (b, gone, _) = three_journals(&fx).await;
    said(&fx.rt);
    ui_effects(&fx.rt);

    fx.cmd("recover-list", &[]);
    fx.settle().await;

    let results = focused_view(&fx.rt);
    let text = view_text(&fx.rt, results);
    let rows: Vec<&str> = text.lines().collect();
    assert_eq!(rows.len(), 3, "{text}");
    assert!(
        rows[0].starts_with("  1  2001-") && rows[0].contains("[scratch]"),
        "{text}"
    );
    assert!(
        rows[1].starts_with("  2  2001-") && rows[1].ends_with(b.as_str()),
        "{text}"
    );
    assert!(rows[1].contains("changed"), "{text}");
    assert!(
        rows[2].starts_with("  3  2001-") && rows[2].ends_with(gone.as_str()),
        "{text}"
    );
    assert!(rows[2].contains("removed"), "{text}");
    assert_eq!(said(&fx.rt), vec!["status: 3 journals".to_owned()]);
    let named = "for _, b in ipairs(iota.buffers()) do
                   if iota.buffer.is_transient(b) then return b:name() end
                 end";
    assert_eq!(fx.rt.eval::<String>(named).unwrap(), "Recovery journals");
}

/// With nothing to list there is no results window.
#[tokio::test]
async fn recover_list_with_no_journals_says_so() {
    let mut fx = fixture().await;
    said(&fx.rt);
    ui_effects(&fx.rt);

    fx.cmd("recover-list", &[]);
    fx.settle().await;

    assert_eq!(
        said(&fx.rt),
        vec!["status: no journals to recover".to_owned()]
    );
    assert!(
        !ui_effects(&fx.rt)
            .iter()
            .any(|e| matches!(e, ui::UiEffect::Layout { .. })),
        "no window was opened"
    );
}

/// `<cr>` on a file row opens that file in the window the list came from and
/// recovers the journal into it.
#[tokio::test]
async fn enter_on_a_file_row_recovers_it() {
    let mut fx = fixture().await;
    let (b, _, _) = three_journals(&fx).await;
    ui_effects(&fx.rt);
    fx.cmd("recover-list", &[]);
    fx.settle().await;
    fx.record_opens();
    let results = focused_view(&fx.rt);
    let text = view_text(&fx.rt, results);
    let second_row = text.lines().next().unwrap().len() + 1;
    cmd(
        &mut fx.r,
        &fx.rt,
        &mut fx.d,
        results,
        "caret_at",
        &[&second_row.to_string()],
    );
    said(&fx.rt);

    key(&mut fx.r, &fx.rt, &mut fx.d, results, "<cr>");
    fx.settle().await;

    assert_eq!(fx.text(&b).as_deref(), Some("beta, crashed\n"));
    assert!(fx.modified(&b));
    assert_eq!(fx.opened(), vec![b.to_string()]);
    assert_eq!(
        said(&fx.rt).last(),
        Some(&format!("status: recovered unsaved changes to {b}"))
    );
    let shown = focused_view(&fx.rt);
    assert_eq!(
        view_text(&fx.rt, shown),
        "beta, crashed\n",
        "shown in the origin window"
    );
}

/// `<cr>` on a scratch row makes a scratch buffer of the acting workspace.
#[tokio::test]
async fn enter_on_a_scratch_row_recovers_a_scratch_buffer() {
    let mut fx = fixture().await;
    three_journals(&fx).await;
    ui_effects(&fx.rt);
    fx.cmd("recover-list", &[]);
    fx.settle().await;
    let results = focused_view(&fx.rt);
    said(&fx.rt);

    key(&mut fx.r, &fx.rt, &mut fx.d, results, "<cr>");
    fx.settle().await;

    let scratches = fx.scratch_buffers();
    assert!(
        scratches.contains(&"M:scratch words\n".to_owned()),
        "{scratches:?}"
    );
    let shown = focused_view(&fx.rt);
    assert_eq!(view_text(&fx.rt, shown), "scratch words\n");
}

/// `<cr>` on a file whose buffer has unsaved changes refuses rather than
/// replacing them.
#[tokio::test]
async fn enter_refuses_a_buffer_with_unsaved_changes() {
    let mut fx = fixture().await;
    let b = fx.file("b.txt", "beta\n");
    fx.open(&b).await;
    three_journals(&fx).await;
    fx.r.feed_text(fx.rt.lua(), &mut fx.d, TEST_CLIENT, fx.v, "X")
        .unwrap();
    ui_effects(&fx.rt);
    fx.cmd("recover-list", &[]);
    fx.settle().await;
    let results = focused_view(&fx.rt);
    let second_row = view_text(&fx.rt, results).lines().next().unwrap().len() + 1;
    cmd(
        &mut fx.r,
        &fx.rt,
        &mut fx.d,
        results,
        "caret_at",
        &[&second_row.to_string()],
    );
    said(&fx.rt);

    key(&mut fx.r, &fx.rt, &mut fx.d, results, "<cr>");
    fx.settle().await;

    assert_eq!(fx.text(&b), Some("Xbeta\n".to_owned()));
    let out = said(&fx.rt);
    assert!(
        out.iter()
            .any(|s| s.contains("has unsaved changes") && s.contains(b.as_str())),
        "{out:?}"
    );
}

/// `recover-discard <path>` deletes all of that file's foreign journals and
/// no others.
#[tokio::test]
async fn recover_discard_deletes_a_files_journals() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    let a1 = fx.foreign_by("dead0p1", &a, "one\n", false).await;
    let a2 = fx.foreign_by("dead0p2", &a, "two\n", false).await;
    let jb = fx.foreign(&b, "beta, crashed\n").await;
    said(&fx.rt);

    fx.cmd("recover-discard", &[a.as_str()]);
    fx.settle().await;

    assert!(!a1.exists() && !a2.exists());
    assert!(jb.exists(), "another file's journal stays");
    assert_eq!(
        said(&fx.rt),
        vec![format!("status: discarded 2 journals for {a}")]
    );
}

/// With no argument it means the current buffer's file.
#[tokio::test]
async fn recover_discard_defaults_to_the_current_buffer() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&b).await;
    let ja = fx.foreign(&a, CRASHED).await;
    let jb = fx.foreign(&b, "beta, crashed\n").await;
    said(&fx.rt);

    fx.cmd("recover-discard", &[]);
    fx.settle().await;

    assert!(!jb.exists());
    assert!(ja.exists());
    assert_eq!(
        said(&fx.rt),
        vec![format!("status: discarded 1 journal for {b}")]
    );
}

/// A buffer with no file and no argument has nothing to discard.
#[tokio::test]
async fn recover_discard_needs_a_path() {
    let mut fx = fixture().await;
    said(&fx.rt);

    fx.cmd("recover-discard", &[]);
    fx.settle().await;

    let out = said(&fx.rt);
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(
        out[0].starts_with("message: recover-discard: this buffer has no file"),
        "{out:?}"
    );
}

// ── Which buffers are journaled ────────────────────────────────────────────

/// Drive the journal the way the server does — the per-segment sweep, then
/// the drain at each doorbell and the spawned work after it — until `done`.
async fn journal_until(fx: &mut Fx, done: impl Fn(&Fx) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        crate::journal::note_edits(fx.rt.lua());
        crate::journal::drain(fx.rt.lua());
        fx.d.drain_spawns(fx.rt.lua());
        fx.d.pump(fx.rt.lua()).unwrap();
        if done(fx) {
            return;
        }
        assert!(Instant::now() < deadline, "the journal never got there");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn quick_timing(fx: &Fx) {
    crate::journal::set_timing(
        fx.rt.lua(),
        Duration::from_millis(20),
        Duration::from_millis(100),
    );
}

/// Type into the open buffer for `path` through the buffer API.
fn touch(fx: &Fx, path: &Utf8Path) {
    fx.global("P", path.as_str());
    fx.rt
        .exec("local b = iota.buffer.find(P); b:sync(); b:insert(0, 'X')")
        .unwrap();
}

/// This process's journal of the open buffer for `path`.
fn own_journal(fx: &Fx, path: &Utf8Path) -> Utf8PathBuf {
    let instance = crate::journal::instance(fx.rt.lua()).unwrap();
    fx.global("P", path.as_str());
    let n: u64 = fx.rt.eval("return iota.buffer.find(P):id()").unwrap();
    crate::journal::file_journal_name(&fx.journals(), path.as_str(), &instance, n)
}

/// The setting turns journaling off for one buffer and leaves another's on.
#[tokio::test]
async fn the_setting_keeps_one_buffer_out_of_the_journal() {
    let mut fx = fixture().await;
    quick_timing(&fx);
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    fx.open(&b).await;
    fx.global("P", b.as_str());
    fx.rt
        .exec(r#"iota.settings.set("recovery.journal", false, { buffer = iota.buffer.find(P) })"#)
        .unwrap();
    touch(&fx, &a);
    touch(&fx, &b);
    let (ja, jb) = (own_journal(&fx, &a), own_journal(&fx, &b));

    journal_until(&mut fx, |_| ja.exists()).await;
    // Both buffers were asked about at the same tick; the second has had time
    // to be written by now if it was going to be.
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(!jb.exists(), "{:?}", names(&fx.journals()));
}

/// A results buffer is always modified but never holds the user's work, so it
/// is not journaled, while a buffer that does hold work gets its journal.
#[tokio::test]
async fn a_results_buffer_is_never_journaled() {
    let mut fx = fixture().await;
    quick_timing(&fx);
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    fx.cmd("list-buffers", &[]);
    fx.settle().await;
    touch(&fx, &a);
    let ja = own_journal(&fx, &a);

    journal_until(&mut fx, |_| ja.exists()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(
        names(&fx.journals()),
        vec![ja.file_name().unwrap().to_owned()],
        "only the file's journal exists"
    );
}

// ── The session tick ───────────────────────────────────────────────────────

fn session_file(fx: &Fx) -> Utf8PathBuf {
    let file: String = fx
        .rt
        .eval("return iota.session.file(iota.workspace.current())")
        .unwrap();
    Utf8PathBuf::from(file)
}

/// What the hook does when Rust fires it: outside any coroutine, followed by
/// the spawned work the server dispatches after the segment.
async fn tick(fx: &mut Fx) {
    fx.rt.exec(r#"iota.hook.run("journal-tick", {})"#).unwrap();
    fx.d.drain_spawns(fx.rt.lua());
    fx.settle().await;
}

/// A tick saves a session that changed and leaves a clean one alone.
#[tokio::test]
async fn the_tick_saves_a_dirty_session_and_not_a_clean_one() {
    let mut fx = fixture().await;
    fx.rt.exec("assert(not iota.session.is_dirty())").unwrap();

    tick(&mut fx).await;
    assert!(
        !session_file(&fx).exists(),
        "a clean session is not written"
    );

    fx.rt.exec("iota.session.__touch()").unwrap();
    tick(&mut fx).await;

    assert!(session_file(&fx).exists());
    assert!(
        !fx.rt
            .eval::<bool>("return iota.session.is_dirty()")
            .unwrap()
    );
}

/// After a failed write the ticks stop trying, and the failure is reported
/// once.
#[tokio::test]
async fn the_tick_stops_after_a_failed_write() {
    let mut fx = fixture().await;
    // A file where the `sessions` directory belongs makes every write fail.
    fs_err::create_dir_all(&fx.state).unwrap();
    fs_err::write(fx.state.join("sessions"), "in the way").unwrap();
    fx.rt.exec("iota.session.__touch()").unwrap();
    said(&fx.rt);

    tick(&mut fx).await;
    let first = said(&fx.rt);
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(
        first[0].starts_with("announcement: session: not saved: "),
        "{first:?}"
    );

    fx.rt.exec("iota.session.__touch()").unwrap();
    tick(&mut fx).await;
    assert!(
        said(&fx.rt).is_empty(),
        "no second attempt, no second report"
    );
    assert!(
        fx.rt
            .eval::<bool>("return iota.session.is_dirty()")
            .unwrap()
    );
}

/// A write still landing is retried at the next tick without a message.
#[tokio::test]
async fn a_write_in_flight_is_retried_quietly() {
    let mut fx = fixture().await;
    let file = session_file(&fx);
    fx.global("SESSION_FILE", file.as_str());
    // Staged and never resumed: the one-writer marker for the file stays.
    fx.rt
        .exec("assert(iota.fs.__stage_put(SESSION_FILE, 'x'))")
        .unwrap();
    fx.rt.exec("iota.session.__touch()").unwrap();
    said(&fx.rt);

    tick(&mut fx).await;

    assert!(said(&fx.rt).is_empty());
    assert!(
        fx.rt
            .eval::<bool>("return iota.session.is_dirty()")
            .unwrap(),
        "still dirty, so the next tick tries again"
    );
}

/// A layout change alone — no edit anywhere — starts the tick clock: a split
/// is enough for the session file to be written.
#[tokio::test]
async fn a_layout_change_alone_arms_the_tick() {
    let mut fx = fixture().await;
    quick_timing(&fx);
    let file = session_file(&fx);
    assert!(!file.exists());

    fx.cmd("vsplit", &[]);
    journal_until(&mut fx, |_| file.exists()).await;

    assert!(file.exists());
}

// ── Hot exit ───────────────────────────────────────────────────────────────

/// Quitting with unsaved changes reports that they are kept, using the
/// singular for one buffer.
#[tokio::test]
async fn quitting_with_unsaved_changes_reports_them_kept() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    fx.open(&b).await;
    said(&fx.rt);

    fx.cmd("quit", &[]);
    fx.settle().await;
    assert!(
        !said(&fx.rt).iter().any(|s| s.contains("kept for recovery")),
        "nothing unsaved, nothing said"
    );

    touch(&fx, &a);
    fx.cmd("quit", &[]);
    fx.settle().await;
    assert!(said(&fx.rt).contains(&"message: 1 unsaved buffer kept for recovery".to_owned()));

    touch(&fx, &b);
    fx.cmd("quit", &[]);
    fx.settle().await;
    assert!(said(&fx.rt).contains(&"message: 2 unsaved buffers kept for recovery".to_owned()));
}

/// Only what the journal keeps is counted: not a buffer with the setting off,
/// not a results buffer, and nothing at all without a state directory.
#[tokio::test]
async fn the_hot_exit_report_counts_only_journaled_buffers() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    fx.open(&b).await;
    fx.cmd("list-buffers", &[]);
    fx.settle().await;
    touch(&fx, &a);
    touch(&fx, &b);
    fx.global("P", b.as_str());
    fx.rt
        .exec(r#"iota.settings.set("recovery.journal", false, { buffer = iota.buffer.find(P) })"#)
        .unwrap();
    said(&fx.rt);

    fx.cmd("quit!", &[]);
    fx.settle().await;
    assert!(said(&fx.rt).contains(&"message: 1 unsaved buffer kept for recovery".to_owned()));

    fx.rt.exec("iota.paths.state = nil").unwrap();
    fx.cmd("quit!", &[]);
    fx.settle().await;
    assert!(!said(&fx.rt).iter().any(|s| s.contains("kept for recovery")));
}

/// A scratch buffer typed into and emptied again is modified, but holds
/// nothing a journal would keep, so it is not counted.
#[tokio::test]
async fn an_emptied_scratch_buffer_is_not_counted_as_kept() {
    let mut fx = fixture().await;
    fx.rt
        .exec(
            r#"local b = iota.create_buffer("")
               b:sync(); b:insert(0, "x"); b:sync(); b:delete(0, 1)
               assert(b:is_modified() and b:len_bytes() == 0)"#,
        )
        .unwrap();
    said(&fx.rt);

    fx.cmd("quit", &[]);
    fx.settle().await;

    assert!(!said(&fx.rt).iter().any(|s| s.contains("kept for recovery")));
}

/// A buffer over the journal's cap is not journaled, so it is not counted as
/// kept either.
#[tokio::test]
async fn a_buffer_over_the_cap_is_not_counted_as_kept() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", "a\n");
    let b = fx.file("b.txt", DISK);
    fx.open(&a).await;
    fx.open(&b).await;
    touch(&fx, &a);
    touch(&fx, &b);
    crate::journal::set_cap(fx.rt.lua(), 8);
    said(&fx.rt);

    fx.cmd("quit!", &[]);
    fx.settle().await;

    assert!(said(&fx.rt).contains(&"message: 1 unsaved buffer kept for recovery".to_owned()));
}

const ONE_LOST: &str = "1 unsaved buffer will be lost, not kept for recovery; quit anyway? (y/n) ";

/// Whether a quit or a shutdown went through since the last call.
fn left(fx: &Fx) -> bool {
    ui_effects(&fx.rt)
        .iter()
        .any(|e| matches!(e, ui::UiEffect::Quit | ui::UiEffect::Shutdown))
}

/// `quit` with the open buffer for `path` about to be lost: the question names
/// one buffer, and only yes leaves.
async fn assert_quit_asks(fx: &mut Fx, why: &str) {
    left(fx);
    said(&fx.rt);
    assert_eq!(fx.ask("quit", &[], "n").await, ONE_LOST, "{why}");
    assert!(!left(fx), "{why}: declining stays");
    assert_eq!(said(&fx.rt), vec!["message: quit: cancelled"], "{why}");
    fx.cmd("quit", &[]);
    let (id, _) = fx.prompt().await;
    fx.answer(id, None).await;
    assert!(!left(fx), "{why}: a dismissed prompt stays");
    fx.ask("quit", &[], "y").await;
    assert!(left(fx), "{why}: yes leaves");
}

async fn assert_quit_is_silent(fx: &mut Fx, why: &str) {
    left(fx);
    fx.cmd("quit", &[]);
    fx.settle().await;
    assert!(left(fx), "{why}");
}

/// Every reason the journal does not hold a buffer makes a quit ask first.
#[tokio::test]
async fn quitting_asks_about_text_the_journal_would_not_keep() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    assert_quit_is_silent(&mut fx, "nothing unsaved").await;
    touch(&fx, &a);
    assert_quit_is_silent(&mut fx, "the journal keeps it").await;

    fx.rt
        .exec(r#"iota.settings.set("recovery.journal", false)"#)
        .unwrap();
    assert_quit_asks(&mut fx, "the setting is off").await;
    fx.rt
        .exec(r#"iota.settings.set("recovery.journal", true)"#)
        .unwrap();

    crate::journal::set_cap(fx.rt.lua(), 2);
    assert_quit_asks(&mut fx, "over the cap").await;
    crate::journal::set_cap(fx.rt.lua(), 1024);

    fx.rt.exec("iota.paths.state = nil").unwrap();
    assert_quit_asks(&mut fx, "no state directory").await;
    fx.rt.exec("iota.paths.state = STATE").unwrap();
    assert_quit_is_silent(&mut fx, "kept again").await;

    fx.rt
        .exec(r#"iota.buffer.find(P):set_file_path(ROOT .. "/a\tb.txt")"#)
        .unwrap();
    assert_quit_asks(&mut fx, "a path the header cannot carry").await;
}

/// A state directory nothing can be written to is found out at the quit, even
/// when no journal write has been tried yet.
#[tokio::test]
async fn quitting_asks_when_the_state_directory_cannot_be_written() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    fs_err::create_dir_all(&fx.state).unwrap();
    fs_err::write(fx.journals(), "in the way").unwrap();
    touch(&fx, &a);

    assert_quit_asks(&mut fx, "nothing can be written").await;
}

/// The forced forms never ask, and neither does a quit nobody can answer.
#[tokio::test]
async fn a_forced_quit_does_not_ask() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    touch(&fx, &a);
    fx.rt.exec("iota.paths.state = nil").unwrap();

    for name in ["quit!", "shutdown!"] {
        left(&fx);
        fx.cmd(name, &[]);
        fx.settle().await;
        assert!(left(&fx), "{name}");
    }
    fx.rt.exec("iota.quit()").unwrap();
    assert!(left(&fx), "outside a command");
}

/// Quit does not ask about buffers that hold no work: an emptied scratch and
/// a results buffer.
#[tokio::test]
async fn quitting_does_not_ask_about_buffers_that_hold_no_work() {
    let mut fx = fixture().await;
    fx.rt.exec("iota.paths.state = nil").unwrap();
    fx.rt
        .exec(
            r#"local b = iota.create_buffer("")
               b:sync(); b:insert(0, "x"); b:sync(); b:delete(0, 1)"#,
        )
        .unwrap();
    fx.cmd("list-buffers", &[]);
    fx.settle().await;

    assert_quit_is_silent(&mut fx, "no work").await;
}

/// A client leaving a server that keeps running loses nothing, whereas
/// stopping that server does lose work.
#[tokio::test]
async fn only_the_end_of_the_server_asks() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    touch(&fx, &a);
    fx.rt.exec("iota.paths.state = nil").unwrap();

    ui::set_attached(fx.rt.lua(), true, 1);
    assert_quit_is_silent(&mut fx, "a daemon outlives its last client").await;
    ui::set_attached(fx.rt.lua(), false, 2);
    assert_quit_is_silent(&mut fx, "another client remains").await;
    ui::set_attached(fx.rt.lua(), false, 1);
    assert_quit_asks(&mut fx, "the last client").await;

    ui::set_attached(fx.rt.lua(), true, 2);
    left(&fx);
    let asked = fx.ask("shutdown", &[], "n").await;
    assert!(asked.contains("shut down anyway?"), "{asked}");
    assert!(!left(&fx));
    fx.ask("shutdown", &[], "y").await;
    assert!(left(&fx));
}

/// More text put at risk while the question waits is asked about again.
#[tokio::test]
async fn a_buffer_modified_while_asked_is_asked_about_too() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    fx.open(&b).await;
    touch(&fx, &a);
    fx.rt.exec("iota.paths.state = nil").unwrap();
    left(&fx);

    fx.cmd("quit", &[]);
    let (id, first) = fx.prompt().await;
    assert_eq!(first, ONE_LOST);
    touch(&fx, &b);
    fx.d.resolve(id, Some("y".to_owned()));
    let (id, second) = fx.prompt().await;
    assert!(
        second.starts_with("2 unsaved buffers will be lost"),
        "{second}"
    );
    fx.answer(id, Some("n")).await;
    assert!(!left(&fx));
}

/// After journaling is turned back on, the quit writes the journal it
/// reports, even with no edit since.
#[tokio::test]
async fn a_quit_after_journaling_came_back_on_writes_the_journal_it_reports() {
    let mut fx = fixture().await;
    quick_timing(&fx);
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    fx.rt
        .exec(r#"iota.settings.set("recovery.journal", false)"#)
        .unwrap();
    touch(&fx, &a);
    fx.rt
        .exec(r#"TICKED = 0; iota.hook.add("journal-tick", function() TICKED = TICKED + 1 end)"#)
        .unwrap();
    journal_until(&mut fx, |fx| {
        fx.rt.eval::<i64>("return TICKED").unwrap() > 0
    })
    .await;
    let journal = own_journal(&fx, &a);
    assert!(!journal.exists());

    // Longer than this test, so that the setting's own tick writes nothing.
    crate::journal::set_timing(
        fx.rt.lua(),
        Duration::from_secs(60),
        Duration::from_secs(60),
    );
    fx.rt
        .exec(r#"iota.settings.set("recovery.journal", true)"#)
        .unwrap();
    said(&fx.rt);
    fx.cmd("quit", &[]);
    fx.settle().await;

    assert!(said(&fx.rt).contains(&"message: 1 unsaved buffer kept for recovery".to_owned()));
    assert_eq!(journal_texts(&fx.journals()), vec![format!("X{DISK}")]);
}

/// Changing the setting takes effect at a tick, with no edit needed.
#[tokio::test]
async fn turning_journaling_on_or_off_takes_effect_without_an_edit() {
    let mut fx = fixture().await;
    quick_timing(&fx);
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    touch(&fx, &a);
    let journal = own_journal(&fx, &a);
    journal_until(&mut fx, |_| journal.exists()).await;

    fx.rt
        .exec(r#"iota.settings.set("recovery.journal", false)"#)
        .unwrap();
    journal_until(&mut fx, |_| !journal.exists()).await;
    fx.rt
        .exec(r#"iota.settings.set("recovery.journal", true)"#)
        .unwrap();
    journal_until(&mut fx, |_| journal.exists()).await;
}

/// Another server on the workspace recovered this one's journal and removed
/// it: the quit writes it again before reporting the text as kept.
#[tokio::test]
async fn a_quit_writes_a_journal_that_vanished_again() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    touch(&fx, &a);
    fx.cmd("quit", &[]);
    fx.settle().await;
    let journal = own_journal(&fx, &a);
    fs_err::remove_file(&journal).unwrap();
    said(&fx.rt);

    fx.cmd("quit", &[]);
    fx.settle().await;

    assert!(said(&fx.rt).contains(&"message: 1 unsaved buffer kept for recovery".to_owned()));
    assert!(journal.exists());
}

/// The state directory accepts an empty file but not the journal. Only the
/// write itself can detect that, so the quit acts on the result of the write.
#[tokio::test]
async fn a_quit_whose_journal_write_fails_asks() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    touch(&fx, &a);
    // The rename onto a directory fails; the directory around it is writable.
    fs_err::create_dir_all(own_journal(&fx, &a)).unwrap();
    assert!(
        fx.rt
            .eval::<bool>("return iota.recovery.__writable()")
            .unwrap()
    );

    assert_quit_asks(&mut fx, "the write fails").await;
}

/// A write that never lands holds the quit up for a bounded time, during
/// which other commands run and what is typed is counted too.
#[tokio::test]
async fn a_quit_waits_a_bounded_time_and_the_editor_stays_live() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    fx.open(&b).await;
    touch(&fx, &a);
    crate::journal::set_flush_wait(fx.rt.lua(), Duration::from_millis(200));
    // A job that never ends holds the path of `a`'s journal.
    let staging = crate::io_effects::handle(fx.rt.lua()).unwrap();
    assert!(crate::io_effects::claim_path(
        &staging,
        &own_journal(&fx, &a)
    ));

    left(&fx);
    fx.cmd("quit", &[]);
    fx.d.pump(fx.rt.lua()).unwrap();
    assert_eq!(fx.d.parked_count(), 1, "waiting");
    assert!(!fx.asks());
    fx.cmd("caret_at", &["1"]);
    assert_eq!(head(&fx.rt, fx.v), 1, "another command ran meanwhile");
    touch(&fx, &b);

    let (id, asked) = fx.prompt().await;
    assert_eq!(asked, ONE_LOST, "`a` is stuck, `b` was journaled");
    assert_eq!(journal_texts(&fx.journals()), vec!["Xbeta\n"]);
    fx.answer(id, Some("n")).await;
    assert!(!left(&fx));
}

/// What is typed between the answer and the end of the server is flushed by
/// the exit itself.
#[tokio::test]
async fn edits_after_the_question_are_flushed_at_the_exit() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    fx.open(&a).await;
    touch(&fx, &a);
    fx.cmd("quit", &[]);
    fx.settle().await;
    touch(&fx, &a);

    crate::journal::note_edits(fx.rt.lua());
    hot_exit(&fx).await;

    assert_eq!(journal_texts(&fx.journals()), vec![format!("XX{DISK}")]);
    assert_eq!(crate::journal::report_unkept(fx.rt.lua()), 0);
}

// ── Lossy text and undo ────────────────────────────────────────────────────

/// Undoing past a load that read clean text returns to the earlier lossy
/// text, and to the refusal to write that text over the file. This holds past
/// a reload and past a recovery alike.
#[tokio::test]
async fn undo_past_a_load_brings_the_lossy_refusal_back() {
    for recovered in [false, true] {
        let mut fx = fixture().await;
        let a = fx.root.join("a.txt");
        fs_err::write(&a, b"caf\xff\n").unwrap();
        if recovered {
            fx.foreign(&a, "café\n").await;
            fx.ask("edit", &[a.as_str()], "y").await;
        } else {
            fx.open(&a).await;
            fs_err::write(&a, "café\n").unwrap();
            fx.cmd("reload", &[]);
            fx.settle().await;
        }
        assert_eq!(fx.text(&a).as_deref(), Some("café\n"));
        let on_disk = fs_err::read(&a).unwrap();

        undo(&fx.rt, fx.v);
        assert_eq!(fx.text(&a).as_deref(), Some("caf\u{fffd}\n"));
        said(&fx.rt);
        fx.cmd("save", &[]);
        fx.settle().await;

        assert_eq!(fs_err::read(&a).unwrap(), on_disk, "{recovered}");
        let told = said(&fx.rt);
        assert!(told.iter().any(|s| s.contains("lossy")), "{told:?}");
    }
}

// ── A results window and the user's files ──────────────────────────────────

/// Show an empty results window and return its view.
fn empty_results(fx: &mut Fx) -> ViewId {
    fx.rt
        .exec(
            r#"iota.command.define("t-results", function(ctx)
                 iota.project.results_session(ctx)
               end)"#,
        )
        .unwrap();
    ui_effects(&fx.rt);
    fx.cmd("t-results", &[]);
    focused_view(&fx.rt)
}

/// A file opened in an empty results window is not loaded into the results
/// buffer, which the next list command empties.
#[tokio::test]
async fn a_file_opened_in_a_results_window_survives_the_next_list() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let results = empty_results(&mut fx);

    cmd(&mut fx.r, &fx.rt, &mut fx.d, results, "edit", &[a.as_str()]);
    fx.settle().await;
    touch(&fx, &a);
    let shown = focused_view(&fx.rt);
    assert_eq!(view_text(&fx.rt, shown), format!("X{DISK}"));
    cmd(&mut fx.r, &fx.rt, &mut fx.d, shown, "list-buffers", &[]);
    fx.settle().await;

    assert_eq!(fx.text(&a).as_deref(), Some("Xon disk\n"));
    said(&fx.rt);
    fx.cmd("quit", &[]);
    fx.settle().await;
    assert!(said(&fx.rt).contains(&"message: 1 unsaved buffer kept for recovery".to_owned()));
    assert_eq!(journal_texts(&fx.journals()), vec!["Xon disk\n"]);
}

/// Results saved to a file are treated as that file from then on: they are
/// counted and journaled, the next list leaves them alone, and they lose the
/// results keys.
#[tokio::test]
async fn results_saved_to_a_file_are_that_file() {
    let mut fx = fixture().await;
    let out = fx.root.join("out.txt");
    ui_effects(&fx.rt);
    fx.cmd("list-buffers", &[]);
    fx.settle().await;
    let results = focused_view(&fx.rt);
    cmd(
        &mut fx.r,
        &fx.rt,
        &mut fx.d,
        results,
        "save",
        &[out.as_str()],
    );
    fx.settle().await;
    let saved = fs_err::read_to_string(&out).unwrap();
    fx.global("P", out.as_str());
    let modes: String = fx
        .rt
        .eval("return table.concat(iota.mode.active(iota.buffer.find(P)), ' ')")
        .unwrap();
    assert!(!modes.contains("search-results"), "{modes}");
    let client = TEST_CLIENT;
    assert!(
        !fx.rt
            .eval::<bool>(&format!("return iota.project.__has_session({client})"))
            .unwrap()
    );
    touch(&fx, &out);

    cmd(&mut fx.r, &fx.rt, &mut fx.d, results, "list-buffers", &[]);
    fx.settle().await;

    assert_eq!(fx.text(&out), Some(format!("X{saved}")));
    said(&fx.rt);
    fx.cmd("quit", &[]);
    fx.settle().await;
    assert!(said(&fx.rt).contains(&"message: 1 unsaved buffer kept for recovery".to_owned()));
    assert_eq!(journal_texts(&fx.journals()), vec![format!("X{saved}")]);
}

/// A path given to a results buffer by a script, with no save to announce it,
/// protects the buffer all the same.
#[tokio::test]
async fn a_results_buffer_bound_to_a_path_is_never_transient() {
    let mut fx = fixture().await;
    let out = fx.root.join("out.txt");
    ui_effects(&fx.rt);
    fx.cmd("list-buffers", &[]);
    fx.settle().await;
    let results = focused_view(&fx.rt);
    let listed = view_text(&fx.rt, results);
    fx.global("P", out.as_str());
    fx.rt
        .exec(
            r#"for _, b in ipairs(iota.buffers()) do
                 if iota.buffer.is_transient(b) then
                   b:set_file_path(P)
                   assert(not iota.buffer.is_transient(b))
                 end
               end"#,
        )
        .unwrap();

    cmd(&mut fx.r, &fx.rt, &mut fx.d, results, "list-buffers", &[]);
    fx.settle().await;

    assert_eq!(fx.text(&out), Some(listed.clone()));
    said(&fx.rt);
    fx.cmd("quit", &[]);
    fx.settle().await;
    assert!(said(&fx.rt).contains(&"message: 1 unsaved buffer kept for recovery".to_owned()));
    assert_eq!(journal_texts(&fx.journals()), vec![listed]);
}

// ── A refused session file ─────────────────────────────────────────────────

/// A session file this iota cannot read survives the run's own saves: the
/// first one sets it aside, later ones replace the new file as usual.
#[tokio::test]
async fn a_refused_session_file_is_set_aside_by_the_next_save() {
    for text in [&b"return { version = 99 }\n"[..], b"not lua (", b"\xff\xfe"] {
        let mut fx = fixture().await;
        let file = session_file(&fx);
        let aside = Utf8PathBuf::from(format!("{file}.bak"));
        fs_err::create_dir_all(file.parent().unwrap()).unwrap();
        fs_err::write(&file, text).unwrap();
        said(&fx.rt);

        fx.cmd("session-restore", &[]);
        fx.settle().await;
        let told = said(&fx.rt);
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(
            told[0].contains("in place") && told[0].contains(".bak"),
            "{told:?}"
        );
        assert_eq!(fs_err::read(&file).unwrap(), text, "left where it was");
        assert!(!aside.exists());

        for _ in 0..2 {
            fx.rt.exec("iota.session.__touch()").unwrap();
            tick(&mut fx).await;
            assert!(said(&fx.rt).is_empty());
            assert_eq!(fs_err::read(&aside).unwrap(), text);
            assert!(
                fs_err::read_to_string(&file)
                    .unwrap()
                    .contains("version = 1")
            );
        }
        assert_eq!(names(file.parent().unwrap()).len(), 2, "one set aside");
    }
}

// ── One journal, one buffer ────────────────────────────────────────────────

/// Every journal's text in the directory.
fn journal_texts(dir: &Utf8Path) -> Vec<String> {
    names(dir)
        .into_iter()
        .filter(|n| n.ends_with(".journal"))
        .filter_map(|n| fs_err::read_to_string(dir.join(n)).ok())
        .map(|t| {
            t.split_once('\n')
                .map(|(_, b)| b.to_owned())
                .unwrap_or_default()
        })
        .collect()
}

/// The exit's two journal rounds, as `ServeLoop::run` runs them. The jobs
/// run on this test's own runtime, so the wait for them awaits rather than
/// blocking in `drain_writes`.
async fn hot_exit(fx: &Fx) {
    async fn landed(fx: &Fx) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while crate::io_effects::pending_writes(fx.rt.lua()) > 0 {
            assert!(Instant::now() < deadline, "a journal job never landed");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    crate::journal::flush(fx.rt.lua());
    landed(fx).await;
    crate::journal::flush(fx.rt.lua());
    landed(fx).await;
}

/// `<cr>` twice on one scratch row of `recover-list`: the second recovery is
/// refused while the first buffer depends on that journal, and the first
/// buffer's text is still journaled after the exit, under its own name, with
/// the recovered file retired.
#[tokio::test]
async fn a_journal_recovered_twice_is_refused_the_second_time() {
    let mut fx = fixture().await;
    let foreign = fx.foreign_scratch(1, "scratch words\n").await;
    ui_effects(&fx.rt);
    fx.cmd("recover-list", &[]);
    fx.settle().await;
    let results = focused_view(&fx.rt);

    key(&mut fx.r, &fx.rt, &mut fx.d, results, "<cr>");
    fx.settle().await;
    said(&fx.rt);
    key(&mut fx.r, &fx.rt, &mut fx.d, results, "<cr>");
    fx.settle().await;

    let refused = format!("message: recover-list: {foreign} was already recovered");
    assert!(said(&fx.rt).contains(&refused));
    let scratches = fx.scratch_buffers();
    assert_eq!(
        scratches
            .iter()
            .filter(|s| *s == "M:scratch words\n")
            .count(),
        1,
        "{scratches:?}"
    );

    hot_exit(&fx).await;

    assert_eq!(journal_texts(&fx.journals()), vec!["scratch words\n"]);
    assert!(!foreign.exists(), "the recovered journal was retired");
}

/// Two buffers bound to one path (`reload <path>` of an open file, a save-as
/// onto one, `set_file_path`) keep a journal each.
#[tokio::test]
async fn two_buffers_on_one_path_keep_a_journal_each() {
    let mut fx = fixture().await;
    quick_timing(&fx);
    let a = fx.file("a.txt", "alpha\n");
    let b = fx.file("b.txt", "beta\n");
    fx.open(&a).await;
    fx.open(&b).await;
    fx.global("A", a.as_str());
    fx.global("B", b.as_str());
    fx.rt
        .exec(
            r#"local ba, bb = iota.buffer.find(A), iota.buffer.find(B)
               ba:set_file_path(B)
               ba:sync(); ba:insert(0, "one ")
               bb:sync(); bb:insert(0, "two ")"#,
        )
        .unwrap();
    let dir = fx.journals();
    journal_until(&mut fx, |_| {
        let t = journal_texts(&dir);
        t.contains(&"one alpha\n".to_owned()) && t.contains(&"two beta\n".to_owned())
    })
    .await;
}

/// A journal discarded while its recovery prompt waits: `y` still recovers
/// the text it read, and the exit journals it again, so the recovered and
/// unsaved text still exists on disk.
#[tokio::test]
async fn a_journal_discarded_while_asked_is_journaled_again_after_the_recovery() {
    let mut fx = fixture().await;
    let a = fx.file("a.txt", DISK);
    let journal = fx.foreign(&a, CRASHED).await;
    fx.cmd("edit", &[a.as_str()]);
    let (id, _) = fx.prompt().await;
    // Another command runs while the prompt waits.
    fx.cmd("recover-discard", &[a.as_str()]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while journal.exists() {
        fx.d.pump(fx.rt.lua()).unwrap();
        assert!(Instant::now() < deadline, "discard never landed");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    fx.answer(id, Some("y")).await;
    assert_eq!(fx.text(&a).as_deref(), Some(CRASHED));
    assert!(fx.modified(&a));

    crate::journal::note_edits(fx.rt.lua());
    hot_exit(&fx).await;

    assert_eq!(journal_texts(&fx.journals()), vec![CRASHED]);
    assert!(own_journal(&fx, &a).exists());
}

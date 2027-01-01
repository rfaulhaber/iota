//! Lua-level tests for switching between workspaces and for the sessions of all
//! of them (`docs/workspaces_sessions.org`): each keeps its own windows, and
//! each is saved and restored.
//!
//! A restart is a second runtime over the same directories. Layouts are compared
//! as text: `v(a.txt*,b.txt@3)` is two windows side by side, the first focused and
//! the second with its caret at byte 3, and `-` is a window without a file.

use std::sync::Arc;
use std::time::{Duration, Instant};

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
use crate::test_support::{TEST_CLIENT, client_requests, cmd, key, setup, view_text};
use crate::view::ViewHandle;

const HELPERS: &str = r#"
    SAID = {}
    local function record(text) SAID[#SAID + 1] = text end
    iota.status, iota.message, iota.__announce = record, record, record

    local function shape(node)
      if node.dir then
        local parts = {}
        for i, child in ipairs(node.children) do parts[i] = shape(child) end
        return node.dir .. "(" .. table.concat(parts, ",") .. ")"
      end
      local at = node.cursors and node.cursors[1].head or 0
      return (node.path and node.path:match("[^/\\]+$") or "-")
        .. (at > 0 and "@" .. at or "") .. (node.focused and "*" or "")
    end
    function SHOWN(client) return shape(iota.window.save({ client = client }, { cursors = true })) end
    function WS(name) return assert(iota.workspace.resolve(name)) end
    function SAVED(name)
      local file = io.open(iota.session.file(WS(name)))
      if not file then return "no file" end
      local data = assert(iota.deserialize(file:read("a")))
      file:close()
      return data.layout and shape(data.layout) or "no layout"
    end

    iota.command.define("caret_at", function(ctx)
      local at = tonumber(ctx.args[1])
      ctx.view:set_selections({ { anchor = at, head = at } })
    end)
    iota.command.define("quit_hook", function(ctx)
      iota.hook.run("before-quit", { kind = "quit", client = ctx.client })
    end)
    iota.command.define("detach_hook", function(ctx)
      iota.hook.run("client-detach", { client = ctx.client })
    end)
"#;

struct Fx {
    rt: LuaRuntime,
    d: Dispatcher,
    r: InputRouter,
    base: Utf8PathBuf,
}

/// Projects `a` (the default workspace) and `b` under `base`, which also holds
/// the state directory, in a runtime that has not opened anything.
fn start(base: &Utf8Path) -> Fx {
    let (rt, d, r, v) = setup();
    crate::journal::install(rt.lua(), Arc::new(Scheduler::new(Handle::current()))).unwrap();
    rt.exec(HELPERS).unwrap();
    for name in ["a", "b", "c"] {
        fs_err::create_dir_all(base.join(name).join(".git")).unwrap();
    }
    let globals = rt.lua().globals();
    globals.set("STATE", base.join("state").as_str()).unwrap();
    globals.set("BASE", base.as_str()).unwrap();
    rt.exec("iota.paths.state = STATE; iota.workspace.current():set_root(BASE .. '/a')")
        .unwrap();
    rt.lua()
        .globals()
        .get::<mlua::Table>("iota")
        .unwrap()
        .get::<mlua::Table>("window")
        .unwrap()
        .get::<mlua::Function>("__seed")
        .unwrap()
        .call::<()>((TEST_CLIENT, ViewHandle::new(v)))
        .unwrap();
    Fx {
        rt,
        d,
        r,
        base: base.to_owned(),
    }
}

fn base() -> (tempfile::TempDir, Utf8PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let base = Utf8PathBuf::from_path_buf(fs_err::canonicalize(dir.path()).unwrap()).unwrap();
    (dir, base)
}

impl Fx {
    /// The view of `client`'s focused window.
    fn focus_of(&self, client: u64) -> ViewId {
        self.rt
            .eval::<mlua::AnyUserData>(&format!("return iota.window.__focus_of({client})"))
            .unwrap()
            .borrow::<ViewHandle>()
            .unwrap()
            .view_id()
    }

    /// Start `name` in the focused window without waiting for it.
    fn begin(&mut self, name: &str, args: &[&str]) {
        let v = self.focus_of(TEST_CLIENT);
        cmd(&mut self.r, &self.rt, &mut self.d, v, name, args);
    }

    async fn run(&mut self, name: &str, args: &[&str]) {
        self.begin(name, args);
        self.settle().await;
    }

    async fn settle(&mut self) {
        self.d.drain_spawns(self.rt.lua());
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.d.parked_count() > 0 {
            self.d.pump(self.rt.lua()).unwrap();
            self.d.drain_spawns(self.rt.lua());
            if self.d.parked_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(Instant::now() < deadline, "a command never completed");
        }
    }

    /// `edit` a file of ten letters, such as `a/one.txt`, creating it.
    async fn edit(&mut self, name: &str) {
        let path = self.base.join(name);
        fs_err::write(&path, "abcdefghij\n").unwrap();
        self.run("edit", &[path.as_str()]).await;
    }

    async fn open(&mut self, project: &str) {
        let root = self.base.join(project);
        self.run("workspace-open", &[root.as_str()]).await;
    }

    /// What the journal's timer does when it fires.
    async fn tick(&mut self) {
        self.exec(r#"iota.hook.run("journal-tick", {})"#);
        self.settle().await;
    }

    async fn prompt(&mut self) -> (CommandId, String) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.d.pump(self.rt.lua()).unwrap();
            let asked = client_requests(&self.rt).into_iter().find_map(|e| match e {
                ClientRequestEffect::Prompt {
                    command, message, ..
                } => Some((command, message)),
                _ => None,
            });
            if let Some(asked) = asked {
                return asked;
            }
            assert!(Instant::now() < deadline, "the prompt never came");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn exec(&self, lua: &str) {
        self.rt.exec(lua).unwrap();
    }

    fn text(&self, lua: &str) -> String {
        self.rt.eval(&format!("return {lua}")).unwrap()
    }

    fn shown(&self) -> String {
        self.text(&format!("SHOWN({TEST_CLIENT})"))
    }

    fn saved(&self, workspace: &str) -> String {
        self.text(&format!("SAVED('{workspace}')"))
    }

    fn acting(&self) -> String {
        self.text("iota.window.__acting_workspace():name()")
    }

    fn said(&self) -> Vec<String> {
        self.rt
            .eval("local out = SAID; SAID = {}; return out")
            .unwrap()
    }
}

/// Leaves `b` with two windows in its saved session, as an earlier run would.
async fn with_b_saved(base: &Utf8Path) {
    let mut fx = start(base);
    fx.open("b").await;
    fx.edit("b/one.txt").await;
    fx.run("vsplit", &[]).await;
    fx.edit("b/two.txt").await;
    fx.run("caret_at", &["4"]).await;
    fx.run("session-save", &[]).await;
    assert_eq!(fx.saved("b"), "v(two.txt@4*,one.txt)");
}

// ── Switching ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn each_workspace_keeps_its_own_windows() {
    let (_dir, base) = base();
    let mut fx = start(&base);
    fx.edit("a/one.txt").await;
    fx.run("caret_at", &["3"]).await;
    fx.run("vsplit", &[]).await;
    fx.edit("a/two.txt").await;
    fx.run("split", &[]).await;
    fx.run("caret_at", &["7"]).await;
    let in_a = "v(h(two.txt@7*,two.txt),one.txt@3)";
    assert_eq!(fx.shown(), in_a);

    fx.open("b").await;
    assert_eq!(fx.shown(), "-*", "a project with no session is one window");
    assert_eq!(fx.acting(), "b");
    fx.edit("b/b.txt").await;
    fx.run("vsplit", &[]).await;

    fx.open("a").await;
    assert_eq!(fx.shown(), in_a);
    assert_eq!(fx.acting(), "a");
    fx.open("b").await;
    assert_eq!(fx.shown(), "v(b.txt*,b.txt)");
}

/// The first file loads into the empty buffer already on screen, so no layout
/// was ever sent for it.
#[tokio::test]
async fn the_first_window_comes_back_though_its_layout_never_changed() {
    let (_dir, base) = base();
    let mut fx = start(&base);
    fx.edit("a/one.txt").await;
    fx.open("b").await;
    fx.open("a").await;
    assert_eq!(fx.shown(), "one.txt*");
}

#[tokio::test]
async fn a_window_comes_back_where_the_text_it_was_on_has_moved() {
    let (_dir, base) = base();
    let mut fx = start(&base);
    fx.edit("a/one.txt").await;
    fx.run("caret_at", &["5"]).await;
    fx.open("b").await;
    fx.exec(r#"iota.buffer.find(BASE .. "/a/one.txt"):insert(0, "xyz")"#);
    fx.open("a").await;
    assert_eq!(fx.shown(), "one.txt@8*");
}

#[tokio::test]
async fn a_window_keeps_its_jump_list_across_a_switch() {
    let (_dir, base) = base();
    let mut fx = start(&base);
    fx.edit("a/one.txt").await;
    fx.edit("a/two.txt").await;
    fx.open("b").await;
    fx.open("a").await;
    fx.run("jump-back", &[]).await;
    assert_eq!(fx.shown(), "one.txt*");
}

/// One window opened on another project's file is not that project's layout.
#[tokio::test]
async fn a_passing_visit_does_not_replace_a_projects_windows() {
    let (_dir, base) = base();
    with_b_saved(&base).await;
    let mut fx = start(&base);
    fx.open("b").await;
    fx.run("split", &[]).await;
    fx.run("caret_at", &["2"]).await;
    fx.open("a").await;
    fx.edit("a/one.txt").await;
    fx.run("vsplit", &[]).await;
    fx.edit("b/two.txt").await;
    assert_eq!(fx.shown(), "v(two.txt@2*,one.txt)", "b's file, a's windows");
    assert_eq!(fx.acting(), "a");
    fx.run("quit_hook", &[]).await;
    assert_eq!(fx.saved("a"), "v(two.txt@2*,one.txt)");
    assert_eq!(fx.saved("b"), "v(h(two.txt@2*,two.txt@4),one.txt)");

    fx.open("b").await;
    assert_eq!(fx.shown(), "v(h(two.txt@2*,two.txt@4),one.txt)");
}

#[tokio::test]
async fn workspace_list_switches_and_its_window_does_not_come_back() {
    let (_dir, base) = base();
    let mut fx = start(&base);
    fx.edit("a/one.txt").await;
    fx.open("b").await;
    fx.edit("b/b.txt").await;
    fx.open("a").await;
    fx.run("workspace-list", &[]).await;
    let results = fx.focus_of(TEST_CLIENT);
    assert!(view_text(&fx.rt, results).contains("  1 * a"), "control");
    fx.run("caret_at", &["0"]).await;
    fx.exec(
        r#"iota.command.define("second_row", function(ctx)
             local at = ctx.buffer:line_to_byte(1)
             ctx.view:set_selections({ { anchor = at, head = at } })
           end)"#,
    );
    fx.run("second_row", &[]).await;
    key(&mut fx.r, &fx.rt, &mut fx.d, results, "<cr>");
    fx.settle().await;
    assert_eq!(fx.shown(), "b.txt*");
    fx.open("a").await;
    assert_eq!(fx.shown(), "one.txt*");
}

/// The second client gets the windows the first has in the project.
#[tokio::test]
async fn another_client_opens_a_project_with_its_latest_windows() {
    let (_dir, base) = base();
    with_b_saved(&base).await;
    let mut fx = start(&base);
    fx.open("b").await;
    fx.exec(
        r#"iota.window.__seed(7, iota.open_view(iota.create_buffer("")))
           iota.command.define("open_as_7", function(ctx)
             iota.workspace.switch({ client = 7, view = iota.window.__focus_of(7) }, WS("b"))
           end)"#,
    );
    fx.run("open_as_7", &[]).await;
    assert_eq!(fx.text("SHOWN(7)"), "v(two.txt@4*,one.txt)");
    assert_eq!(
        fx.shown(),
        "v(two.txt@4*,one.txt)",
        "the first is as it was"
    );
}

#[tokio::test]
async fn closing_a_workspace_brings_the_previous_windows_back() {
    let (_dir, base) = base();
    let mut fx = start(&base);
    fx.edit("a/one.txt").await;
    fx.run("vsplit", &[]).await;
    fx.open("c").await;
    fx.edit("c/c.txt").await;
    fx.open("b").await;
    fx.edit("b/b.txt").await;
    fx.run("split", &[]).await;

    fx.run("workspace-close", &[]).await;
    assert_eq!(fx.shown(), "c.txt*", "the one before, not the default");
    fx.run("workspace-close", &[]).await;
    assert_eq!(fx.shown(), "v(one.txt*,one.txt)");
    assert_eq!(fx.text("tostring(#iota.workspace.list())"), "1");
    fx.run("quit_hook", &[]).await;
    assert_eq!(fx.saved("a"), "v(one.txt*,one.txt)");
}

// ── Restoring ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn opening_a_workspace_restores_its_session_once() {
    let (_dir, base) = base();
    with_b_saved(&base).await;
    let mut fx = start(&base);
    fx.edit("a/one.txt").await;
    fx.said();

    fx.open("b").await;
    assert_eq!(fx.shown(), "v(two.txt@4*,one.txt)");
    assert_eq!(
        fx.said(),
        [format!("opened b: {} (2 buffers)", base.join("b"))]
    );
    fx.exec("iota.window.close_others({ client = 0 })");
    fx.open("a").await;
    fx.open("b").await;
    assert_eq!(fx.shown(), "two.txt@4*", "the window closed stays closed");
}

#[tokio::test]
async fn a_missing_file_is_counted_when_a_workspace_opens() {
    let (_dir, base) = base();
    with_b_saved(&base).await;
    fs_err::remove_file(base.join("b/two.txt")).unwrap();
    let mut fx = start(&base);
    fx.open("b").await;
    assert_eq!(fx.shown(), "one.txt*");
    assert_eq!(
        fx.said(),
        [format!(
            "opened b: {} (1 buffer), 1 missing",
            base.join("b")
        )]
    );
}

#[tokio::test]
async fn closing_and_opening_a_workspace_restores_it_again() {
    let (_dir, base) = base();
    with_b_saved(&base).await;
    let mut fx = start(&base);
    fx.open("b").await;
    fx.run("workspace-close", &[]).await;
    assert_eq!(fx.acting(), "a");
    fx.open("b").await;
    assert_eq!(fx.shown(), "v(two.txt@4*,one.txt)");
}

/// A file opened before its project was is in the default workspace. Its
/// project's session lists it, and must go on listing it.
#[tokio::test]
async fn restoring_takes_over_a_file_that_was_open_already() {
    let (_dir, base) = base();
    with_b_saved(&base).await;
    let mut fx = start(&base);
    fx.edit("b/one.txt").await;
    assert_eq!(fx.acting(), "a", "control");
    fx.open("b").await;
    assert_eq!(
        fx.text("iota.workspace.of(iota.buffer.find(BASE .. '/b/one.txt')):name()"),
        "b"
    );
    fx.open("a").await;
    assert_eq!(fx.shown(), "one.txt*", "where it was open stays as it was");
}

#[tokio::test]
async fn canceling_an_open_leaves_the_windows_and_a_second_try_restores() {
    let (_dir, base) = base();
    with_b_saved(&base).await;
    let mut fx = start(&base);
    fx.edit("a/one.txt").await;
    let root = base.join("b");
    fx.begin("workspace-open", &[root.as_str()]);
    assert_eq!(fx.d.parked_count(), 1, "parked on the session");
    fx.d.cancel_all();
    fx.settle().await;
    assert_eq!(fx.shown(), "one.txt*");

    // Meanwhile nothing may replace the session that was not loaded.
    fx.exec("iota.session.__touch(WS('b'))");
    fx.tick().await;
    fx.run("quit_hook", &[]).await;
    assert_eq!(fx.saved("b"), "v(two.txt@4*,one.txt)");

    fx.open("b").await;
    assert_eq!(fx.shown(), "v(two.txt@4*,one.txt)");
}

#[tokio::test]
async fn a_client_that_leaves_during_an_open_leaves_nothing_behind() {
    let (_dir, base) = base();
    with_b_saved(&base).await;
    let mut fx = start(&base);
    let root = base.join("b");
    fx.begin("workspace-open", &[root.as_str()]);
    fx.exec("iota.window.__forget_client(0)");
    fx.settle().await;
    assert_eq!(fx.text("tostring(#WS('b'):buffers())"), "0");
}

#[tokio::test]
async fn the_restore_setting_applies_to_a_workspace_that_opens() {
    for (answer, shown, saved_after) in [
        (Some("y"), "v(two.txt@4*,one.txt)", "v(two.txt@4*,one.txt)"),
        // Declined: what is open now takes the session over.
        (Some("n"), "-*", "new.txt*"),
        // Dismissed: no decision, so the saved session stays.
        (None, "-*", "v(two.txt@4*,one.txt)"),
    ] {
        let (_dir, base) = base();
        with_b_saved(&base).await;
        let mut fx = start(&base);
        fx.exec(r#"iota.settings.set("session.restore", "prompt")"#);
        let root = base.join("b");
        fx.begin("workspace-open", &[root.as_str()]);
        let (id, text) = fx.prompt().await;
        assert_eq!(text, "Restore session? (y/n) ");
        fx.d.resolve(id, answer.map(str::to_owned));
        fx.settle().await;
        assert_eq!(fx.shown(), shown, "{answer:?}");
        if answer != Some("y") {
            fx.edit("b/new.txt").await;
        }
        fx.run("quit_hook", &[]).await;
        assert_eq!(fx.saved("b"), saved_after, "{answer:?}");
    }

    let (_dir, base) = base();
    with_b_saved(&base).await;
    let mut fx = start(&base);
    fx.exec(r#"iota.settings.set("session.restore", "never")"#);
    fx.open("b").await;
    assert_eq!(fx.shown(), "-*");
    fx.edit("b/new.txt").await;
    fx.run("quit_hook", &[]).await;
    assert_eq!(fx.saved("b"), "new.txt*");
}

#[tokio::test]
async fn unsaved_changes_are_offered_back_when_their_project_opens() {
    let (_dir, base) = base();
    with_b_saved(&base).await;
    let mut fx = start(&base);
    let path = base.join("b/two.txt");
    let journal =
        crate::journal::file_journal_name(&base.join("state/journal"), path.as_str(), "dead0p1", 1);
    let header = JournalHeader {
        kind: JournalKind::File(path.clone()),
        encoding: Encoding::Utf8,
        lossy: false,
        identity: None,
    };
    write_journal(&journal, &header, "typed before the crash\n")
        .await
        .unwrap();

    let root = base.join("b");
    fx.begin("workspace-open", &[root.as_str()]);
    let (id, text) = fx.prompt().await;
    assert!(
        text.starts_with("Recover unsaved changes in 1 buffer"),
        "{text}"
    );
    assert_eq!(fx.shown(), "v(two.txt@4*,one.txt)", "its windows are up");
    fx.d.resolve(id, Some("y".to_owned()));
    fx.settle().await;
    let view = fx.focus_of(TEST_CLIENT);
    assert_eq!(view_text(&fx.rt, view), "typed before the crash\n");
}

// ── Saving ─────────────────────────────────────────────────────────────────

/// Quit, or a disconnect, from the second project and start again.
#[tokio::test]
async fn every_workspace_is_saved_at_the_end() {
    for hook in ["quit_hook", "detach_hook"] {
        let (_dir, base) = base();
        let mut fx = start(&base);
        fx.edit("a/one.txt").await;
        fx.run("split", &[]).await;
        fx.open("b").await;
        fx.edit("b/b.txt").await;
        fx.run("vsplit", &[]).await;
        fx.run("caret_at", &["6"]).await;
        fx.run(hook, &[]).await;

        let mut fx = start(&base);
        fx.run("session-restore", &[]).await;
        assert_eq!(fx.shown(), "h(one.txt*,one.txt)", "{hook}");
        fx.open("b").await;
        assert_eq!(fx.shown(), "v(b.txt@6*,b.txt)", "{hook}");
    }
}

#[tokio::test]
async fn the_timer_writes_only_the_workspace_that_changed() {
    let (_dir, base) = base();
    let mut fx = start(&base);
    fx.edit("a/one.txt").await;
    fx.open("b").await;
    fx.edit("b/b.txt").await;
    fx.tick().await;
    assert_eq!(
        (fx.saved("a"), fx.saved("b")),
        ("one.txt*".into(), "b.txt*".into())
    );
    fx.exec(
        r#"WRITTEN = {}
           local write = iota.fs.write
           iota.fs.write = function(file, ...)
             WRITTEN[#WRITTEN + 1] = file:match("([^/\\]+)%-%x+%.lua$")
             return write(file, ...)
           end"#,
    );
    fx.run("vsplit", &[]).await;
    fx.tick().await;
    fx.exec(r#"iota.history.ring("command"):push("typed in b")"#);
    fx.tick().await;
    assert_eq!(fx.text("table.concat(WRITTEN, ' ')"), "b b");
}

#[tokio::test]
async fn a_failed_write_in_one_workspace_does_not_stop_another() {
    let (_dir, base) = base();
    let mut fx = start(&base);
    fx.edit("a/one.txt").await;
    fx.open("b").await;
    fx.edit("b/b.txt").await;
    fx.exec(
        r#"TRIED = 0
           local write, broken = iota.fs.write, iota.session.file(WS("a"))
           iota.fs.write = function(file, ...)
             if file ~= broken then return write(file, ...) end
             TRIED = TRIED + 1
             return nil, { code = "fs_write", message = "disk on fire" }
           end"#,
    );
    fx.said();
    fx.tick().await;
    assert_eq!(fx.said(), ["session: not saved: disk on fire"]);
    assert_eq!(fx.saved("b"), "b.txt*");

    fx.run("vsplit", &[]).await;
    fx.tick().await;
    assert_eq!(fx.saved("b"), "v(b.txt*,b.txt)", "b goes on being saved");
    assert_eq!(fx.text("tostring(TRIED)"), "1", "and a is not tried again");
    fx.run("quit_hook", &[]).await;
    assert_eq!(fx.text("tostring(TRIED)"), "2", "until the end");
}

/// A workspace that Lua code made, with a file opened in it, while its real
/// session sits in the state directory.
#[tokio::test]
async fn no_automatic_save_replaces_a_session_that_was_not_restored() {
    for occasion in ["tick", "quit_hook", "detach_hook", "workspace-close"] {
        let (_dir, base) = base();
        with_b_saved(&base).await;
        let before = "v(two.txt@4*,one.txt)";
        let mut fx = start(&base);
        fx.exec("iota.workspace.open(BASE .. '/b')");
        fx.edit("b/other.txt").await;
        assert_eq!(fx.text("tostring(#WS('b'):buffers())"), "1", "control");
        match occasion {
            "tick" => fx.tick().await,
            name => fx.run(name, &[]).await,
        }
        fx.exec("iota.workspace.open(BASE .. '/b')");
        assert_eq!(fx.saved("b"), before, "{occasion}");
    }
}

#[tokio::test]
async fn a_restore_refused_for_open_files_says_so_and_session_save_takes_over() {
    let (_dir, base) = base();
    with_b_saved(&base).await;
    let mut fx = start(&base);
    fx.exec("iota.workspace.open(BASE .. '/b')");
    fx.edit("b/other.txt").await;
    fx.said();
    fx.open("b").await;
    assert_eq!(
        fx.said(),
        [
            "session: not restored: files are already open; the saved one is kept until session-save"
                .to_owned(),
            format!("opened b: {} (1 buffer)", base.join("b")),
        ]
    );
    fx.tick().await;
    assert_eq!(fx.saved("b"), "v(two.txt@4*,one.txt)");

    fx.run("session-save", &[]).await;
    assert_eq!(fx.saved("b"), "other.txt*");
    fx.run("vsplit", &[]).await;
    fx.tick().await;
    assert_eq!(
        fx.saved("b"),
        "v(other.txt*,other.txt)",
        "its own from then on"
    );
    fx.said();
    fx.run("session-restore", &[]).await;
    assert!(fx.said().is_empty(), "and there is nothing to report");
}

// ── session.autosave ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_workspace_can_opt_out_of_automatic_saves() {
    for occasion in ["tick", "quit_hook", "detach_hook"] {
        let (_dir, base) = base();
        let mut fx = start(&base);
        fx.edit("a/one.txt").await;
        fx.open("b").await;
        fx.edit("b/b.txt").await;
        fx.run("set-workspace-option", &["session.autosave", "false"])
            .await;
        match occasion {
            "tick" => fx.tick().await,
            name => fx.run(name, &[]).await,
        }
        assert_eq!(
            (fx.saved("a"), fx.saved("b")),
            ("one.txt*".into(), "no file".into()),
            "{occasion}"
        );
    }
}

/// Off everywhere, a session is what `session-save` last wrote, and it opens
/// like that every time.
#[tokio::test]
async fn without_autosave_a_session_stays_as_session_save_left_it() {
    let (_dir, base) = base();
    with_b_saved(&base).await;
    let mut fx = start(&base);
    fx.exec(r#"iota.settings.set("session.autosave", false)"#);
    fx.edit("a/one.txt").await;
    for _ in 0..2 {
        fx.open("b").await;
        assert_eq!(fx.shown(), "v(two.txt@4*,one.txt)");
        fx.edit("b/three.txt").await;
        fx.tick().await;
        fx.run("quit_hook", &[]).await;
        fx.run("workspace-close", &[]).await;
    }
    assert_eq!(fx.saved("a"), "no file");

    fx.open("b").await;
    fx.edit("b/three.txt").await;
    fx.run("session-save", &[]).await;
    assert_eq!(fx.saved("b"), "v(three.txt*,one.txt)");
}

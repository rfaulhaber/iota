//! How a buffer's text is to be drawn (docs/display.org DV-18, DV-19): the
//! view hints its settings resolve to, cached for the renderer.
//!
//! The settings live in Lua (`runtime/core/display.lua`), and a window asks
//! for its hints every time it draws. So each buffer's answer is kept with the
//! [epoch](DisplayState::epoch) it was given at, and Lua is called only once
//! that has moved. [`touch`] moves it, and has to run after everything that can
//! change a resolved value: a setting set or defined, a mode defined, a
//! change to a buffer's active modes, a buffer joining another workspace.

use std::collections::HashMap;

use iota_core::buffer::{Buffer, BufferId};
use iota_core::editor::Editor;
use mlua::{Function, Lua, Table};

use crate::buffer::BufferHandle;

/// How a buffer's windows are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hints {
    /// Whether the gutter shows line numbers.
    pub line_numbers: bool,
    /// Whether a line wider than the window goes on in another row. Never on
    /// a cell grid, whatever the setting says.
    pub wrap: bool,
    /// Whether every character sits at the cell its column gives it.
    pub cell_grid: bool,
}

impl Default for Hints {
    fn default() -> Self {
        Self {
            line_numbers: true,
            wrap: false,
            cell_grid: false,
        }
    }
}

#[derive(Default)]
struct DisplayState {
    /// Moved by everything that can change what a setting resolves to.
    epoch: u64,
    /// Each buffer's hints as its settings gave them, with the epoch they
    /// were resolved at.
    resolved: HashMap<BufferId, (u64, Hints)>,
}

fn with_state<R>(lua: &Lua, f: impl FnOnce(&mut DisplayState) -> R) -> R {
    if let Some(mut state) = lua.app_data_mut::<DisplayState>() {
        return f(&mut state);
    }
    let mut state = DisplayState::default();
    let result = f(&mut state);
    lua.set_app_data(state);
    result
}

/// Set up the state and `iota.display.__touch`. The core modules that call it
/// load after this.
pub(crate) fn install(lua: &Lua) -> mlua::Result<()> {
    lua.set_app_data(DisplayState::default());
    let display = lua.create_table()?;
    display.set(
        "__touch",
        lua.create_function(|lua, ()| {
            touch(lua);
            Ok(())
        })?,
    )?;
    let iota: Table = lua.globals().get("iota")?;
    iota.set("display", display)
}

/// Make every buffer resolve its settings again when it is next drawn.
pub(crate) fn touch(lua: &Lua) {
    with_state(lua, |state| state.epoch += 1);
}

/// Drop what is kept for a closed buffer.
pub(crate) fn forget(lua: &Lua, id: BufferId) {
    with_state(lua, |state| state.resolved.remove(&id));
}

/// How the windows on buffer `id` are drawn. This may call Lua, so no app data
/// may be borrowed.
pub fn hints(lua: &Lua, id: BufferId) -> Hints {
    let (epoch, known) = with_state(lua, |state| (state.epoch, state.resolved.get(&id).copied()));
    let settled = match known {
        Some((at, hints)) if at == epoch => hints,
        _ => {
            // A failure is kept like an answer: a window draws many times a
            // second, and only a change can mend it.
            let hints = resolve(lua, id).unwrap_or_else(|err| {
                log::warn!("display: the settings of a buffer did not resolve: {err}");
                Hints::default()
            });
            with_state(lua, |state| state.resolved.insert(id, (epoch, hints)));
            hints
        }
    };
    let cell_grid = lua
        .app_data_ref::<Editor>()
        .and_then(|editor| editor.buffer(id).map(Buffer::cell_grid))
        .unwrap_or_default();
    Hints {
        wrap: settled.wrap && !cell_grid,
        cell_grid,
        ..settled
    }
}

fn resolve(lua: &Lua, id: BufferId) -> mlua::Result<Hints> {
    let iota: Table = lua.globals().get("iota")?;
    let display: Table = iota.get("display")?;
    let resolve: Function = display.get("__resolve")?;
    let (line_numbers, wrap) = resolve.call(BufferHandle::new(id))?;
    Ok(Hints {
        line_numbers,
        wrap,
        ..Hints::default()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use camino::{Utf8Path, Utf8PathBuf};

    use super::*;
    use crate::runtime::LuaRuntime;
    use crate::test_support::setup;

    /// A runtime with an open buffer, `BUF` in Lua.
    fn runtime() -> (LuaRuntime, BufferId) {
        let (rt, _dispatcher, _router, view) = setup();
        rt.exec("BUF = iota.buffers()[1]").unwrap();
        let id = {
            let editor = rt.lua().app_data_ref::<Editor>().unwrap();
            editor.view(view).unwrap().buffer_id()
        };
        (rt, id)
    }

    /// `(line_numbers, wrap)` as a window of `id` would draw them.
    fn drawn(rt: &LuaRuntime, id: BufferId) -> (bool, bool) {
        let hints = hints(rt.lua(), id);
        (hints.line_numbers, hints.wrap)
    }

    const DEFAULT: (bool, bool) = (true, false);
    const BOTH: (bool, bool) = (false, true);

    /// Give both settings the value that is not their default, at the scope
    /// `opts` names.
    fn set_both(rt: &LuaRuntime, opts: &str) {
        rt.exec(&format!(
            r#"iota.settings.set("display.line_numbers", false, {opts})
               iota.settings.set("display.wrap", true, {opts})"#
        ))
        .unwrap();
    }

    /// Take the values at that scope away again.
    fn unset_both(rt: &LuaRuntime, opts: &str) {
        rt.exec(&format!(
            r#"iota.settings.set("display.line_numbers", nil, {opts})
               iota.settings.set("display.wrap", nil, {opts})"#
        ))
        .unwrap();
    }

    /// Open `path` in `BUF` as far as the modes are concerned.
    fn detect_modes(rt: &LuaRuntime, path: &str) {
        rt.exec(&format!(
            r#"iota.hook.run("buffer-open",
                 {{ view = BUF:views()[1], buffer = BUF, path = "{path}" }})"#
        ))
        .unwrap();
    }

    const PROSE_MODE: &str = r#"iota.mode.define("prose", {
        activate = { extensions = { "prose" } },
        settings = { ["display.wrap"] = true },
    })"#;

    #[tokio::test]
    async fn a_global_value_reaches_the_buffer() {
        let (rt, id) = runtime();
        assert_eq!(drawn(&rt, id), DEFAULT);
        set_both(&rt, "{}");
        assert_eq!(drawn(&rt, id), BOTH);
        unset_both(&rt, "{}");
        assert_eq!(drawn(&rt, id), DEFAULT);
    }

    #[tokio::test]
    async fn a_workspace_value_reaches_the_buffer() {
        let (rt, id) = runtime();
        let scope = r#"{ scope = "workspace", buffer = BUF }"#;
        assert_eq!(drawn(&rt, id), DEFAULT);
        set_both(&rt, scope);
        assert_eq!(drawn(&rt, id), BOTH);
        unset_both(&rt, scope);
        assert_eq!(drawn(&rt, id), DEFAULT);
    }

    #[tokio::test]
    async fn a_buffer_value_reaches_that_buffer_alone() {
        let (rt, id) = runtime();
        let other = rt
            .lua()
            .app_data_mut::<Editor>()
            .unwrap()
            .create_buffer_from_text("other");
        assert_eq!((drawn(&rt, id), drawn(&rt, other)), (DEFAULT, DEFAULT));
        set_both(&rt, "{ buffer = BUF }");
        assert_eq!((drawn(&rt, id), drawn(&rt, other)), (BOTH, DEFAULT));
        unset_both(&rt, "{ buffer = BUF }");
        assert_eq!((drawn(&rt, id), drawn(&rt, other)), (DEFAULT, DEFAULT));
    }

    #[tokio::test]
    async fn a_mode_carries_its_values_in_and_out() {
        let (rt, id) = runtime();
        rt.exec(PROSE_MODE).unwrap();
        assert_eq!(drawn(&rt, id), DEFAULT);
        detect_modes(&rt, "a.prose");
        assert_eq!(drawn(&rt, id), (true, true));
        detect_modes(&rt, "a.txt");
        assert_eq!(drawn(&rt, id), DEFAULT);
    }

    #[tokio::test]
    async fn redefining_an_active_mode_changes_its_values() {
        let (rt, id) = runtime();
        rt.exec(PROSE_MODE).unwrap();
        detect_modes(&rt, "a.prose");
        assert_eq!(drawn(&rt, id), (true, true));
        rt.exec(
            r#"iota.mode.define("prose", {
                 activate = { extensions = { "prose" } },
                 settings = { ["display.line_numbers"] = false },
               })"#,
        )
        .unwrap();
        assert_eq!(drawn(&rt, id), (false, false));
    }

    #[tokio::test]
    async fn a_mode_activated_beside_others_brings_its_values() {
        let (rt, id) = runtime();
        rt.exec(
            r#"iota.mode.define("completion", {
                 category = "completion",
                 settings = { ["display.wrap"] = true },
               })"#,
        )
        .unwrap();
        assert_eq!(drawn(&rt, id), DEFAULT);
        rt.exec(
            r#"BUF:insert(0, "word wo")
               local view = BUF:views()[1]
               view:set_selections({ { anchor = 7, head = 7 } })
               iota.completion.trigger(view)"#,
        )
        .unwrap();
        assert_eq!(drawn(&rt, id), (true, true));
    }

    #[tokio::test]
    async fn a_buffer_takes_the_values_of_the_workspace_it_joins() {
        let (rt, id) = runtime();
        rt.exec(r#"ELSEWHERE = iota.workspace.create("/elsewhere")"#)
            .unwrap();
        set_both(&rt, r#"{ scope = "workspace", workspace = ELSEWHERE }"#);
        assert_eq!(drawn(&rt, id), DEFAULT);
        rt.exec("ELSEWHERE:adopt(BUF)").unwrap();
        assert_eq!(drawn(&rt, id), BOTH);
        rt.exec("iota.workspace.current():adopt(BUF)").unwrap();
        assert_eq!(drawn(&rt, id), DEFAULT);
    }

    #[tokio::test]
    async fn a_fresh_buffer_resolves_on_its_own() {
        let (rt, id) = runtime();
        set_both(&rt, "{ buffer = BUF }");
        assert_eq!(drawn(&rt, id), BOTH);
        let fresh = rt
            .lua()
            .app_data_mut::<Editor>()
            .unwrap()
            .create_buffer_from_text("fresh");
        assert_eq!(drawn(&rt, fresh), DEFAULT);
        set_both(&rt, "{}");
        let fresh = rt
            .lua()
            .app_data_mut::<Editor>()
            .unwrap()
            .create_buffer_from_text("fresh");
        assert_eq!(drawn(&rt, fresh), BOTH);
    }

    #[tokio::test]
    async fn another_default_reaches_the_buffer() {
        let (rt, id) = runtime();
        assert_eq!(drawn(&rt, id), DEFAULT);
        rt.exec(
            r#"iota.settings.define({ name = "display.wrap", type = "boolean", default = true })"#,
        )
        .unwrap();
        assert_eq!(drawn(&rt, id), (true, true));
    }

    #[tokio::test]
    async fn set_option_reaches_the_buffer() {
        let (rt, mut dispatcher, mut router, view) = setup();
        let id = {
            let editor = rt.lua().app_data_ref::<Editor>().unwrap();
            editor.view(view).unwrap().buffer_id()
        };
        crate::test_support::cmd(
            &mut router,
            &rt,
            &mut dispatcher,
            view,
            "set-option",
            &["display.line_numbers", "false"],
        );
        assert_eq!(drawn(&rt, id), (false, false));
    }

    #[tokio::test]
    async fn the_cell_grid_is_the_buffers_own() {
        let (rt, id) = runtime();
        assert!(!hints(rt.lua(), id).cell_grid);
        rt.exec("BUF:set_cell_grid(true)").unwrap();
        assert!(hints(rt.lua(), id).cell_grid);
        rt.exec("BUF:set_cell_grid(false)").unwrap();
        assert!(!hints(rt.lua(), id).cell_grid);
    }

    #[tokio::test]
    async fn a_cell_grid_does_not_wrap() {
        let (rt, id) = runtime();
        set_both(&rt, "{}");
        assert_eq!(drawn(&rt, id), BOTH);
        rt.exec("BUF:set_cell_grid(true)").unwrap();
        assert_eq!(drawn(&rt, id), (false, false));
        rt.exec("BUF:set_cell_grid(false)").unwrap();
        assert_eq!(drawn(&rt, id), BOTH);
    }

    /// Replace `iota.settings.get` with one that counts its calls.
    fn count_lookups(rt: &LuaRuntime) {
        rt.exec(
            "LOOKUPS = 0
             local get = iota.settings.get
             iota.settings.get = function(...)
               LOOKUPS = LOOKUPS + 1
               return get(...)
             end",
        )
        .unwrap();
    }

    fn lookups(rt: &LuaRuntime) -> usize {
        rt.eval("return LOOKUPS").unwrap()
    }

    #[tokio::test]
    async fn an_unchanged_counter_calls_no_lua() {
        let (rt, id) = runtime();
        count_lookups(&rt);
        hints(rt.lua(), id);
        let first = lookups(&rt);
        assert!(first > 0, "the first call resolves");
        hints(rt.lua(), id);
        hints(rt.lua(), id);
        assert_eq!(lookups(&rt), first);
        rt.exec(r#"iota.settings.set("tab_width", 4)"#).unwrap();
        hints(rt.lua(), id);
        assert!(lookups(&rt) > first, "a setting may have changed");
    }

    #[tokio::test]
    async fn a_resolver_that_raises_gives_the_defaults() {
        let (rt, id) = runtime();
        set_both(&rt, "{}");
        assert_eq!(drawn(&rt, id), BOTH);
        rt.exec("BUF:set_cell_grid(true)").unwrap();
        rt.exec(
            r#"iota.mode.define("broken", {
                 activate = { extensions = { "broken" } },
                 settings = setmetatable({}, { __index = function() error("no") end }),
               })"#,
        )
        .unwrap();
        count_lookups(&rt);
        detect_modes(&rt, "a.broken");
        assert_eq!(drawn(&rt, id), DEFAULT);
        assert!(hints(rt.lua(), id).cell_grid, "which no setting decides");
        rt.exec("BUF:set_cell_grid(false)").unwrap();
        let first = lookups(&rt);
        assert_eq!(drawn(&rt, id), DEFAULT);
        assert_eq!(lookups(&rt), first, "a failure is not tried again");

        rt.exec(r#"iota.mode.define("broken", { activate = { extensions = { "broken" } } })"#)
            .unwrap();
        assert_eq!(drawn(&rt, id), BOTH, "until something changed");
    }

    #[tokio::test]
    async fn a_closed_buffer_is_forgotten() {
        let (rt, id) = runtime();
        hints(rt.lua(), id);
        rt.exec("BUF:close()").unwrap();
        let state = rt.lua().app_data_ref::<DisplayState>().unwrap();
        assert!(!state.resolved.contains_key(&id));
    }

    /// The lines of `source` that assign to an entry of `iota.mode.__active`.
    fn active_mode_writes(source: &str) -> Vec<&str> {
        let writes = |line: &str| {
            line.split("mode.__active[").skip(1).any(|rest| {
                rest.split(']').skip(1).any(|after| {
                    let after = after.trim_start();
                    after.starts_with('=') && !after.starts_with("==")
                })
            })
        };
        source.lines().filter(|line| writes(line)).collect()
    }

    /// A buffer's active modes decide its settings, so whoever changes them
    /// has to move the epoch, which `iota.mode.__set_active` does.
    #[test]
    fn only_the_mode_module_writes_the_active_modes() {
        fn walk(dir: &Utf8Path, out: &mut Vec<Utf8PathBuf>) {
            for entry in fs_err::read_dir(dir).unwrap() {
                let path = Utf8PathBuf::try_from(entry.unwrap().path()).unwrap();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension() == Some("lua") {
                    out.push(path);
                }
            }
        }
        let runtime = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime");
        let mut files = Vec::new();
        walk(&runtime, &mut files);
        let writers: Vec<String> = files
            .iter()
            .filter(|path| !active_mode_writes(&fs_err::read_to_string(path).unwrap()).is_empty())
            .map(|path| path.strip_prefix(&runtime).unwrap().to_string())
            .collect();
        assert_eq!(writers, ["core/mode.lua"]);

        assert_eq!(
            active_mode_writes(
                "local a = iota.mode.__active[id] or {}\n\
                 iota.mode.__active[buf:id()] = { 'x' }\n\
                 if iota.mode.__active[id] == nil then"
            ),
            ["iota.mode.__active[buf:id()] = { 'x' }"]
        );
    }
}

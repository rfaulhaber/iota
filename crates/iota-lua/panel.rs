//! The generic anchored panel: a per-view producer store behind the one
//! wire panel (docs/documentation_and_polish.org DP-12..DP-14).
//!
//! `render::panel` asks [`winner`] for the view's panel and [`epoch`] for
//! the repaint signal. Completion keeps its own session store and panel
//! builder (`completion.rs`) and is consulted first — it is the
//! highest-priority producer by construction and a measured, gated
//! subsystem (CP-11) that this seam leaves untouched. Every other producer
//! (hover, signature help, the code-action pick, which-key) is a row of
//! this store, written from Lua through `iota.panel.show`.
//!
//! The merged epoch is `completion::epoch + store epoch`: both only ever
//! grow, so any change on either side — including a winner change when a
//! completion session closes over a live hover — moves the sum.

use std::collections::{BTreeMap, HashMap};

use iota_core::buffer::BufferId;
use iota_core::editor::Editor;
use iota_core::view::ViewId;
use mlua::{Lua, Table, UserDataRef, Value};

use crate::view::ViewHandle;

/// One row of a panel: `(text, style id)` spans.
type Row = Vec<(String, u32)>;

/// One panel as the render pass consumes it: rows of `(text, style id)`
/// spans plus a logical anchor. `iota-lua` does not depend on
/// `iota-protocol`, so the server converts this to the wire `Panel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelData {
    pub anchor: PanelDataAnchor,
    pub rows: Vec<Row>,
    pub selected: Option<u32>,
    /// The style the selected row is filled with across the panel's width.
    pub selected_style: u32,
    /// The producer's index of the first of `rows`, which are one page of
    /// what it passed.
    pub offset: usize,
}

/// The row a click landed on, in its producer's own numbering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickTarget {
    pub producer: String,
    pub row: usize,
}

/// The engine half of the wire `PanelAnchor` (CP-1/CP-10): a text
/// position (line, scalar column) or the echo area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelDataAnchor {
    Text { line: u64, col: u64 },
    EchoArea,
}

/// Append `text` to the row within the char budget, merging into the
/// previous span when the style repeats.
pub(crate) fn push_span(
    spans: &mut Vec<(String, u32)>,
    text: &str,
    style: u32,
    budget: &mut usize,
) {
    if *budget == 0 || text.is_empty() {
        return;
    }
    let clipped: String = text.chars().take(*budget).collect();
    *budget -= clipped.chars().count();
    match spans.last_mut() {
        Some((last, last_style)) if *last_style == style => last.push_str(&clipped),
        _ => spans.push((clipped, style)),
    }
}

/// The shipped producers' priorities (DP-12). Completion's 100 is implicit:
/// [`winner`] consults it before the store. A producer the table does not
/// name sits between hover and signature help unless its `show` says
/// otherwise.
fn default_priority(producer: &str) -> u8 {
    match producer {
        "pick" => 80,
        "signature" => 60,
        "hover" => 40,
        "which-key" => 20,
        _ => 50,
    }
}

/// The theme group a `panel.*` group paints as when the theme leaves it
/// out, so no theme needs a change to show the new panels (DP-12).
fn fallback_group(group: &str) -> Option<&'static str> {
    match group {
        "panel.text" => Some("completion.label"),
        "panel.selected" => Some("completion.selected"),
        "panel.detail" => Some("completion.detail"),
        "panel.key" => Some("completion.kind"),
        _ => None,
    }
}

/// What the DP-13 sweep checks a text-anchored producer against: the
/// buffer and version its rows were computed for, and the anchor line the
/// primary caret must stay on.
#[derive(Debug, Clone, Copy)]
struct Watch {
    buffer: BufferId,
    version: u64,
    line: u64,
}

struct Producer {
    priority: u8,
    data: PanelData,
    /// `None` for echo-anchored and sticky producers: those close only
    /// through `close`, `clear` or the view's destruction.
    watch: Option<Watch>,
}

#[derive(Default)]
struct ViewPanels {
    /// One live panel per producer per view, keyed by producer name.
    producers: BTreeMap<String, Producer>,
    epoch: u64,
}

impl ViewPanels {
    /// The live producer with the highest priority, by name.
    fn winner(&self) -> Option<(&String, &Producer)> {
        self.producers
            .iter()
            .max_by_key(|(_, producer)| producer.priority)
    }
}

#[derive(Default)]
pub(crate) struct PanelState {
    views: HashMap<ViewId, ViewPanels>,
}

fn with_state<R>(lua: &Lua, f: impl FnOnce(&mut PanelState) -> R) -> R {
    if let Some(mut state) = lua.app_data_mut::<PanelState>() {
        return f(&mut state);
    }
    let mut state = PanelState::default();
    let result = f(&mut state);
    lua.set_app_data(state);
    result
}

/// Install the store and the `iota.panel.__*` privates. Called from
/// `keymap::install` before `runtime/core/panel.lua` wraps them. The store
/// is created here rather than lazily so no later `set_app_data` can run
/// while a render holds an editor borrow.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    if lua.app_data_ref::<PanelState>().is_none() {
        lua.set_app_data(PanelState::default());
    }
    let iota: Table = lua.globals().get("iota")?;
    let panel: Table = match iota.get::<Option<Table>>("panel")? {
        Some(table) => table,
        None => {
            let table = lua.create_table()?;
            iota.set("panel", &table)?;
            table
        }
    };
    panel.set(
        "__show",
        lua.create_function(|lua, (view, spec): (UserDataRef<ViewHandle>, Table)| {
            let view_id = view.view_id();
            drop(view);
            show(lua, view_id, &spec)
        })?,
    )?;
    panel.set(
        "__close",
        lua.create_function(|lua, (view, producer): (UserDataRef<ViewHandle>, String)| {
            let view_id = view.view_id();
            drop(view);
            Ok(close(lua, view_id, &producer))
        })?,
    )?;
    panel.set(
        "__active",
        lua.create_function(|lua, view: UserDataRef<ViewHandle>| {
            let view_id = view.view_id();
            drop(view);
            Ok(active(lua, view_id))
        })?,
    )?;
    Ok(())
}

/// The validated `iota.panel.show` spec, before the editor is consulted.
struct Spec {
    producer: String,
    priority: u8,
    anchor: SpecAnchor,
    rows: Vec<Row>,
    selected: Option<usize>,
    selected_style: u32,
    max_height: usize,
    sticky: bool,
    version: Option<u64>,
}

enum SpecAnchor {
    Text { line: u64, col: u64 },
    Offset(usize),
    EchoArea,
}

fn bad(message: impl Into<String>) -> mlua::Error {
    mlua::Error::external(format!("panel.show: {}", message.into()))
}

/// Resolve `group` to a style id through the theme, falling back to the
/// completion group it shadows. Calls Lua, so this runs before any
/// `app_data` borrow; `cache` keeps a show's repeated groups to one call.
fn style_of(lua: &Lua, cache: &mut HashMap<String, u32>, group: &str) -> u32 {
    if let Some(&id) = cache.get(group) {
        return id;
    }
    let resolve = |group: &str| crate::highlight::style_for_group(lua, group).ok().flatten();
    let id = resolve(group)
        .or_else(|| fallback_group(group).and_then(resolve))
        .unwrap_or(0);
    cache.insert(group.to_owned(), id);
    id
}

/// `spec[field]`, a count or an index.
fn whole(spec: &Table, field: &str) -> mlua::Result<Option<usize>> {
    match spec.get::<Value>(field)? {
        Value::Nil => Ok(None),
        Value::Integer(i) if i >= 0 => Ok(Some(i as usize)),
        _ => Err(bad(format!("spec.{field} must be a non-negative integer"))),
    }
}

fn parse_spec(lua: &Lua, spec: &Table) -> mlua::Result<Spec> {
    let producer: String = spec
        .get::<Option<String>>("producer")?
        .filter(|name| !name.is_empty())
        .ok_or_else(|| bad("spec.producer must be a non-empty string"))?;
    let priority = match spec.get::<Value>("priority")? {
        Value::Nil => default_priority(&producer),
        Value::Integer(i @ 0..=255) => i as u8,
        _ => return Err(bad("spec.priority must be an integer from 0 to 255")),
    };
    let anchor = match spec.get::<Value>("anchor")? {
        Value::String(s) if s.to_string_lossy() == "echo" => SpecAnchor::EchoArea,
        Value::Table(anchor) => {
            if let Some(offset) = anchor.get::<Option<usize>>("offset")? {
                SpecAnchor::Offset(offset)
            } else {
                match (
                    anchor.get::<Option<u64>>("line")?,
                    anchor.get::<Option<u64>>("col")?,
                ) {
                    (Some(line), Some(col)) => SpecAnchor::Text { line, col },
                    _ => return Err(bad("spec.anchor needs line and col, or offset")),
                }
            }
        }
        _ => {
            return Err(bad(
                "spec.anchor must be { line, col }, { offset } or \"echo\"",
            ));
        }
    };
    let max_width = whole(spec, "max_width")?.unwrap_or(60).max(1);
    let max_height = whole(spec, "max_height")?.unwrap_or(10).max(1);
    let raw_rows: Table = spec
        .get::<Option<Table>>("rows")?
        .ok_or_else(|| bad("spec.rows must be a list"))?;
    let mut cache = HashMap::new();
    let mut rows = Vec::new();
    for row in raw_rows.sequence_values::<Value>() {
        let mut spans = Vec::new();
        let mut budget = max_width;
        match row? {
            Value::String(text) => {
                let style = style_of(lua, &mut cache, "panel.text");
                push_span(&mut spans, &text.to_string_lossy(), style, &mut budget);
            }
            Value::Table(parts) => {
                for part in parts.sequence_values::<Value>() {
                    let Value::Table(part) = part? else {
                        return Err(bad("a row span must be { text, group }"));
                    };
                    let (text, group): (Option<String>, Option<String>) =
                        (part.get(1)?, part.get(2)?);
                    let (Some(text), Some(group)) = (text, group) else {
                        return Err(bad("a row span must be { text, group }"));
                    };
                    let style = style_of(lua, &mut cache, &group);
                    push_span(&mut spans, &text, style, &mut budget);
                }
            }
            _ => return Err(bad("a row must be a string or a list of spans")),
        }
        rows.push(spans);
    }
    let selected = whole(spec, "selected")?;
    Ok(Spec {
        producer,
        priority,
        anchor,
        rows,
        selected,
        selected_style: match selected {
            Some(_) => style_of(lua, &mut cache, "panel.selected"),
            None => 0,
        },
        max_height,
        sticky: spec.get::<Option<bool>>("sticky")?.unwrap_or(false),
        version: whole(spec, "version")?.map(|version| version as u64),
    })
}

/// Scroll the rows so the selected one is on the page, the way completion
/// pages its candidates (CP-1: the client does placement only). The third
/// value is the index of the page's first row.
fn page(rows: Vec<Row>, selected: Option<usize>, height: usize) -> (Vec<Row>, Option<u32>, usize) {
    let total = rows.len();
    if total <= height {
        return (rows, selected.filter(|&s| s < total).map(|s| s as u32), 0);
    }
    let start = match selected {
        Some(s) if s >= height => s + 1 - height,
        _ => 0,
    }
    .min(total - height);
    let rows = rows.into_iter().skip(start).take(height).collect();
    let selected = selected
        .filter(|&s| s >= start && s < start + height)
        .map(|s| (s - start) as u32);
    (rows, selected, start)
}

/// `iota.panel.__show`: validate, resolve styles (Lua), resolve the anchor
/// against the editor, then store. `Ok(false)` when the view is gone — a
/// hover that landed after its window closed is not a programmer error.
fn show(lua: &Lua, view_id: ViewId, raw: &Table) -> mlua::Result<bool> {
    let spec = parse_spec(lua, raw)?;
    let (anchor, watch) = {
        let Some(editor) = lua.app_data_ref::<Editor>() else {
            return Ok(false);
        };
        let Some(view) = editor.view(view_id) else {
            return Ok(false);
        };
        let buffer_id = view.buffer_id();
        let Some(buffer) = editor.buffer(buffer_id) else {
            return Ok(false);
        };
        let anchor = match spec.anchor {
            SpecAnchor::EchoArea => PanelDataAnchor::EchoArea,
            SpecAnchor::Text { line, col } => PanelDataAnchor::Text { line, col },
            SpecAnchor::Offset(offset) => {
                // A stale offset (the buffer shrank during a park) clamps
                // rather than raises: the version watch below retires the
                // panel before it is ever painted.
                let offset = offset.min(buffer.len_bytes());
                let line = buffer.byte_to_line(offset).unwrap_or(0);
                let line_start = buffer.line_to_byte(line).unwrap_or(0);
                let col = buffer
                    .slice(line_start, offset)
                    .map(|s| s.chars().count())
                    .unwrap_or(0);
                PanelDataAnchor::Text {
                    line: line as u64,
                    col: col as u64,
                }
            }
        };
        let watch = match anchor {
            PanelDataAnchor::Text { line, .. } if !spec.sticky => Some(Watch {
                buffer: buffer_id,
                version: spec.version.unwrap_or_else(|| buffer.version()),
                line,
            }),
            _ => None,
        };
        (anchor, watch)
    };
    let (rows, selected, offset) = page(spec.rows, spec.selected, spec.max_height);
    with_state(lua, |state| {
        let panels = state.views.entry(view_id).or_default();
        panels.producers.insert(
            spec.producer,
            Producer {
                priority: spec.priority,
                data: PanelData {
                    anchor,
                    rows,
                    selected,
                    selected_style: spec.selected_style,
                    offset,
                },
                watch,
            },
        );
        panels.epoch += 1;
    });
    Ok(true)
}

/// Close `producer`'s panel on `view`; `true` when there was one. Crate-
/// visible for the router, which closes which-key's with its pending entry.
pub(crate) fn close(lua: &Lua, view_id: ViewId, producer: &str) -> bool {
    with_state(lua, |state| {
        let Some(panels) = state.views.get_mut(&view_id) else {
            return false;
        };
        if panels.producers.remove(producer).is_none() {
            return false;
        }
        panels.epoch += 1;
        true
    })
}

/// The producer whose panel the view shows: completion while its session
/// has rows, else the store's highest priority. `None` when nothing shows.
fn active(lua: &Lua, view_id: ViewId) -> Option<String> {
    if crate::completion::has_panel(lua, view_id) {
        return Some("completion".to_owned());
    }
    let state = lua.app_data_ref::<PanelState>()?;
    let panels = state.views.get(&view_id)?;
    panels.winner().map(|(name, _)| name.clone())
}

/// The panel `view` shows, if any: completion's while its session has
/// rows (its own builder, its own paging), else the store's winner.
pub fn winner(lua: &Lua, view_id: ViewId) -> Option<PanelData> {
    if let Some(data) = crate::completion::panel(lua, view_id) {
        return Some(data);
    }
    let state = lua.app_data_ref::<PanelState>()?;
    let panels = state.views.get(&view_id)?;
    panels.winner().map(|(_, producer)| producer.data.clone())
}

/// What a click on `row` of the panel `serial` names landed on (docs/display.org
/// DV-12). `None` when that panel is no longer the one `view` shows, so a click
/// never reaches a row that has since been replaced, and when no producer row is
/// there: past the page, or on completion's `(clipped)` footer.
pub fn click_target(lua: &Lua, view_id: ViewId, serial: u64, row: u32) -> Option<ClickTarget> {
    if serial != epoch(lua, view_id) {
        return None;
    }
    let row = row as usize;
    if let Some(data) = crate::completion::panel(lua, view_id) {
        return (row < crate::completion::page_rows(lua, view_id)).then(|| ClickTarget {
            producer: "completion".to_owned(),
            row: data.offset + row,
        });
    }
    let state = lua.app_data_ref::<PanelState>()?;
    let (producer, Producer { data, .. }) = state.views.get(&view_id)?.winner()?;
    (row < data.rows.len()).then(|| ClickTarget {
        producer: producer.clone(),
        row: data.offset + row,
    })
}

/// The merged panel epoch for `view`, compared by `RenderState`s to notice
/// a panel change that produced no buffer damage.
pub fn epoch(lua: &Lua, view_id: ViewId) -> u64 {
    let store = lua
        .app_data_ref::<PanelState>()
        .and_then(|state| state.views.get(&view_id).map(|panels| panels.epoch))
        .unwrap_or(0);
    crate::completion::epoch(lua, view_id) + store
}

/// The per-segment sweep (DP-13): a text-anchored, non-sticky producer
/// closes when the primary caret left its anchor line or the buffer's
/// version moved since its rows were computed. Runs before the segment's
/// render, so a panel made stale by an edit above it is never painted.
pub fn sweep(lua: &Lua) {
    let watched: Vec<(ViewId, String, Watch)> = {
        let Some(state) = lua.app_data_ref::<PanelState>() else {
            return;
        };
        state
            .views
            .iter()
            .flat_map(|(&view, panels)| {
                panels.producers.iter().filter_map(move |(name, producer)| {
                    producer.watch.map(|watch| (view, name.clone(), watch))
                })
            })
            .collect()
    };
    if watched.is_empty() {
        return;
    }
    let stale: Vec<(ViewId, String)> = {
        let Some(editor) = lua.app_data_ref::<Editor>() else {
            return;
        };
        watched
            .into_iter()
            .filter(|(view_id, _, watch)| {
                let live = editor.view(*view_id).and_then(|view| {
                    let buffer = editor.buffer(view.buffer_id())?;
                    let head = view.primary().head_offset(buffer)?;
                    let line = buffer.byte_to_line(head).ok()?;
                    Some(
                        view.buffer_id() == watch.buffer
                            && buffer.version() == watch.version
                            && line as u64 == watch.line,
                    )
                });
                !live.unwrap_or(false)
            })
            .map(|(view_id, name, _)| (view_id, name))
            .collect()
    };
    for (view_id, name) in stale {
        close(lua, view_id, &name);
    }
}

/// Drop every producer of a destroyed view (the server's
/// `forget_view_state` seam). No epoch bump: nothing renders it again.
pub fn forget_view(lua: &Lua, view_id: ViewId) {
    with_state(lua, |state| {
        state.views.remove(&view_id);
    });
}

/// The C-g sweep's panel leg: every producer on every view goes, each
/// view's epoch bumping so every client's panel erases on this tick.
pub fn clear(lua: &Lua) {
    with_state(lua, |state| {
        for panels in state.views.values_mut() {
            if !panels.producers.is_empty() {
                panels.producers.clear();
                panels.epoch += 1;
            }
        }
    });
}

/// Whether any store entry survives for `view` — the leak assertion
/// behind the view-destruction tests.
pub fn has_view_state(lua: &Lua, view_id: ViewId) -> bool {
    lua.app_data_ref::<PanelState>()
        .is_some_and(|state| state.views.contains_key(&view_id))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::sync::Arc;

    use iota_core::buffer::BufferId;
    use iota_core::editor::Editor;
    use iota_core::view::ViewId;
    use mlua::Lua;
    use tokio::runtime::Handle;

    use super::*;
    use crate::buffer::BufferHandle;
    use crate::command::Dispatcher;
    use crate::runtime::LuaRuntime;
    use crate::scheduler::Scheduler;
    use crate::ui;
    use crate::view::ViewHandle;

    /// The completion fixture's shape: the full core policy layer over one
    /// buffer in one view, exposed to Lua as `buf` / `view`.
    fn setup(text: &str) -> (LuaRuntime, BufferId, ViewId) {
        let mut editor = Editor::new();
        let id = editor.create_buffer_from_text(text);
        let view = editor.open_view(id).unwrap();
        let runtime = LuaRuntime::new(editor).unwrap();
        ui::install(runtime.lua()).unwrap();
        crate::register::install(runtime.lua()).unwrap();
        let dispatcher = Dispatcher::new(Arc::new(Scheduler::new(Handle::current())));
        dispatcher.install(runtime.lua()).unwrap();
        crate::keymap::install(runtime.lua()).unwrap();
        let globals = runtime.lua().globals();
        globals.set("buf", BufferHandle::new(id)).unwrap();
        globals.set("view", ViewHandle::new(view)).unwrap();
        (runtime, id, view)
    }

    fn winner_texts(lua: &Lua, view: ViewId) -> Vec<String> {
        winner(lua, view)
            .map(|data| {
                data.rows
                    .iter()
                    .map(|row| row.iter().map(|(text, _)| text.as_str()).collect())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn active(runtime: &LuaRuntime) -> Option<String> {
        runtime
            .lua()
            .load("return iota.panel.active(view)")
            .eval::<Option<String>>()
            .unwrap()
    }

    #[tokio::test]
    async fn two_producers_and_a_winner_change_bump_the_epoch() {
        let (runtime, _, view) = setup("hello\n");
        assert_eq!(epoch(runtime.lua(), view), 0);
        assert!(winner(runtime.lua(), view).is_none());
        assert_eq!(active(&runtime), None);

        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "hover",
                     anchor = { line = 0, col = 0 }, rows = { "h" } })"#,
            )
            .unwrap();
        let after_hover = epoch(runtime.lua(), view);
        assert!(after_hover > 0);
        assert_eq!(winner_texts(runtime.lua(), view), ["h"]);
        assert_eq!(active(&runtime).as_deref(), Some("hover"));

        // A higher-priority producer takes the panel; its arrival is a
        // change even though hover's own data is untouched.
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "signature",
                     anchor = { line = 0, col = 0 }, rows = { "s" } })"#,
            )
            .unwrap();
        let after_signature = epoch(runtime.lua(), view);
        assert!(after_signature > after_hover);
        assert_eq!(winner_texts(runtime.lua(), view), ["s"]);
        assert_eq!(active(&runtime).as_deref(), Some("signature"));

        // Closing the winner hands the panel back to hover: a winner change
        // with no data change on the survivor still moves the epoch.
        runtime
            .exec(r#"assert(iota.panel.close(view, "signature"))"#)
            .unwrap();
        let after_close = epoch(runtime.lua(), view);
        assert!(after_close > after_signature);
        assert_eq!(winner_texts(runtime.lua(), view), ["h"]);
        assert_eq!(active(&runtime).as_deref(), Some("hover"));

        // Closing what is not open is a no-op that moves nothing.
        runtime
            .exec(r#"assert(not iota.panel.close(view, "signature"))"#)
            .unwrap();
        assert_eq!(epoch(runtime.lua(), view), after_close);
    }

    #[tokio::test]
    async fn completion_wins_over_a_live_hover_and_hands_back_on_close() {
        let (runtime, _, view) = setup("hello help he");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "hover",
                     anchor = { line = 0, col = 0 }, rows = { "h" } })"#,
            )
            .unwrap();
        let hover_epoch = epoch(runtime.lua(), view);

        runtime
            .exec("assert(iota.completion.trigger(view))")
            .unwrap();
        let with_completion = epoch(runtime.lua(), view);
        assert!(
            with_completion > hover_epoch,
            "completion's open is a change"
        );
        assert_eq!(winner_texts(runtime.lua(), view), ["hello", "help"]);
        assert_eq!(active(&runtime).as_deref(), Some("completion"));

        // Completion's own epoch keeps moving the merged one: a selection
        // change is a repaint even though the store is untouched.
        runtime
            .exec("assert(iota.completion.select(view, 1))")
            .unwrap();
        let selected = epoch(runtime.lua(), view);
        assert!(selected > with_completion);

        runtime.exec("iota.completion.dismiss(view)").unwrap();
        let dismissed = epoch(runtime.lua(), view);
        assert!(dismissed > selected);
        assert_eq!(winner_texts(runtime.lua(), view), ["h"]);
        assert_eq!(active(&runtime).as_deref(), Some("hover"));
    }

    #[tokio::test]
    async fn a_text_anchored_panel_closes_when_the_caret_leaves_its_line() {
        let (runtime, _, view) = setup("ab\ncd\n");
        runtime
            .exec(
                r#"view:set_selections({ { anchor = 1, head = 1 } })
                   iota.panel.show(view, { producer = "hover",
                     anchor = { offset = 1 }, rows = { "h" } })"#,
            )
            .unwrap();
        let shown = epoch(runtime.lua(), view);
        let data = winner(runtime.lua(), view).unwrap();
        assert!(matches!(
            data.anchor,
            PanelDataAnchor::Text { line: 0, col: 1 }
        ));

        // Motion along the anchor line keeps it.
        runtime
            .exec("view:set_selections({ { anchor = 2, head = 2 } })")
            .unwrap();
        sweep(runtime.lua());
        assert_eq!(epoch(runtime.lua(), view), shown);
        assert_eq!(winner_texts(runtime.lua(), view), ["h"]);

        runtime
            .exec("view:set_selections({ { anchor = 4, head = 4 } })")
            .unwrap();
        sweep(runtime.lua());
        assert!(epoch(runtime.lua(), view) > shown);
        assert!(winner(runtime.lua(), view).is_none());
        assert_eq!(active(&runtime), None);
    }

    #[tokio::test]
    async fn a_text_anchored_panel_closes_when_the_buffer_version_moves() {
        let (runtime, _, view) = setup("ab\n");
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "signature",
                     anchor = { line = 0, col = 0 }, rows = { "s" } })"#,
            )
            .unwrap();
        let shown = epoch(runtime.lua(), view);
        sweep(runtime.lua());
        assert_eq!(epoch(runtime.lua(), view), shown, "an idle sweep is silent");

        // An edit on another line still moves the version: the anchor's
        // content is stale by definition.
        runtime.exec("buf:insert(3, 'x')").unwrap();
        sweep(runtime.lua());
        assert!(epoch(runtime.lua(), view) > shown);
        assert!(winner(runtime.lua(), view).is_none());
    }

    #[tokio::test]
    async fn a_panel_shown_against_an_older_version_never_survives_the_sweep() {
        // The parked-request case: the producer captured its anchor before
        // yielding, an edit landed meanwhile, and `show` carries the version
        // it computed against. The very next sweep — before any paint —
        // drops it.
        let (runtime, _, view) = setup("ab\n");
        runtime
            .exec(
                r#"local version = buf:version()
                   buf:insert(0, 'x')
                   iota.panel.show(view, { producer = "hover",
                     anchor = { line = 0, col = 0 }, rows = { "h" },
                     version = version })"#,
            )
            .unwrap();
        assert!(winner(runtime.lua(), view).is_some());
        sweep(runtime.lua());
        assert!(winner(runtime.lua(), view).is_none());
    }

    #[tokio::test]
    async fn a_sticky_panel_survives_the_sweep() {
        let (runtime, _, view) = setup("ab\ncd\n");
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "pick", sticky = true,
                     anchor = { line = 0, col = 0 }, rows = { "a", "b" },
                     selected = 1 })"#,
            )
            .unwrap();
        runtime
            .exec("view:set_selections({ { anchor = 4, head = 4 } }); buf:insert(0, 'x')")
            .unwrap();
        sweep(runtime.lua());
        let data = winner(runtime.lua(), view).unwrap();
        assert_eq!(data.selected, Some(1));
        assert_eq!(winner_texts(runtime.lua(), view), ["a", "b"]);
    }

    #[tokio::test]
    async fn an_echo_anchored_panel_is_not_swept() {
        let (runtime, _, view) = setup("ab\ncd\n");
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "which-key",
                     anchor = "echo", rows = { "x  exit" } })"#,
            )
            .unwrap();
        runtime
            .exec("view:set_selections({ { anchor = 4, head = 4 } }); buf:insert(0, 'x')")
            .unwrap();
        sweep(runtime.lua());
        let data = winner(runtime.lua(), view).unwrap();
        assert!(matches!(data.anchor, PanelDataAnchor::EchoArea));
    }

    #[tokio::test]
    async fn show_replaces_the_producers_previous_panel() {
        let (runtime, _, view) = setup("ab\n");
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "hover",
                     anchor = { line = 0, col = 0 }, rows = { "one" } })"#,
            )
            .unwrap();
        let first = epoch(runtime.lua(), view);
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "hover",
                     anchor = { line = 0, col = 1 }, rows = { "two" } })"#,
            )
            .unwrap();
        assert!(epoch(runtime.lua(), view) > first);
        assert_eq!(winner_texts(runtime.lua(), view), ["two"]);
        // One live panel per producer: closing it once empties the view.
        runtime
            .exec(r#"assert(iota.panel.close(view, "hover"))"#)
            .unwrap();
        assert!(winner(runtime.lua(), view).is_none());
    }

    #[tokio::test]
    async fn forget_view_drops_every_producer() {
        let (runtime, _, view) = setup("ab\n");
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "hover",
                     anchor = { line = 0, col = 0 }, rows = { "h" } })
                   iota.panel.show(view, { producer = "pick", sticky = true,
                     anchor = "echo", rows = { "p" } })"#,
            )
            .unwrap();
        assert!(has_view_state(runtime.lua(), view));
        {
            let lua = runtime.lua();
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            editor.close_view(view).unwrap();
        }
        forget_view(runtime.lua(), view);
        assert!(!has_view_state(runtime.lua(), view));
        assert!(winner(runtime.lua(), view).is_none());
    }

    #[tokio::test]
    async fn clear_drops_every_view_and_bumps_their_epochs() {
        let (runtime, id, view) = setup("ab\n");
        let view2 = {
            let lua = runtime.lua();
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            editor.open_view(id).unwrap()
        };
        runtime
            .lua()
            .globals()
            .set("view2", ViewHandle::new(view2))
            .unwrap();
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "hover",
                     anchor = { line = 0, col = 0 }, rows = { "h" } })
                   iota.panel.show(view2, { producer = "pick", sticky = true,
                     anchor = "echo", rows = { "p" } })"#,
            )
            .unwrap();
        let (e1, e2) = (epoch(runtime.lua(), view), epoch(runtime.lua(), view2));
        clear(runtime.lua());
        assert!(winner(runtime.lua(), view).is_none());
        assert!(winner(runtime.lua(), view2).is_none());
        // Every client's panel must erase on this tick's render.
        assert!(epoch(runtime.lua(), view) > e1);
        assert!(epoch(runtime.lua(), view2) > e2);
        // Idempotent and silent once empty.
        let (e1, e2) = (epoch(runtime.lua(), view), epoch(runtime.lua(), view2));
        clear(runtime.lua());
        assert_eq!(epoch(runtime.lua(), view), e1);
        assert_eq!(epoch(runtime.lua(), view2), e2);
    }

    #[tokio::test]
    async fn rows_resolve_panel_groups_with_completion_fallbacks() {
        let (runtime, _, view) = setup("ab\n");
        let style_of = |group: &str| {
            crate::highlight::style_for_group(runtime.lua(), group)
                .unwrap()
                .unwrap()
        };
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "hover",
                     anchor = { line = 0, col = 0 },
                     rows = { "plain", { { "k ", "panel.key" }, { "d", "panel.detail" } },
                              { { "sel", "panel.selected" } } } })"#,
            )
            .unwrap();
        let data = winner(runtime.lua(), view).unwrap();
        assert_eq!(
            data.rows[0],
            vec![("plain".to_owned(), style_of("panel.text"))]
        );
        assert_eq!(
            data.rows[1],
            vec![
                ("k ".to_owned(), style_of("panel.key")),
                ("d".to_owned(), style_of("panel.detail")),
            ]
        );
        assert_eq!(
            data.rows[2],
            vec![("sel".to_owned(), style_of("panel.selected"))]
        );

        // A theme that never heard of the panel groups paints them as the
        // completion groups they shadow, so no theme needs a change.
        runtime
            .exec(
                r#"iota.syntax.theme["panel.key"] = nil
                   iota.syntax.theme["panel.text"] = nil
                   iota.panel.show(view, { producer = "hover",
                     anchor = { line = 0, col = 0 },
                     rows = { { { "k", "panel.key" }, { "t", "panel.text" }, { "u", "no.such" } } } })"#,
            )
            .unwrap();
        let data = winner(runtime.lua(), view).unwrap();
        assert_eq!(
            data.rows[0],
            vec![
                ("k".to_owned(), style_of("completion.kind")),
                ("t".to_owned(), style_of("completion.label")),
                ("u".to_owned(), 0),
            ]
        );
    }

    #[tokio::test]
    async fn rows_are_clipped_to_the_geometry() {
        let (runtime, _, view) = setup("ab\n");
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "pick", sticky = true,
                     anchor = "echo", max_width = 4, max_height = 2,
                     rows = { "abcdef", { { "ab", "panel.key" }, { "cdef", "panel.text" } },
                              "three", "four" },
                     selected = 2 })"#,
            )
            .unwrap();
        let data = winner(runtime.lua(), view).unwrap();
        // Two rows of four chars; the page scrolled so the selected row is
        // visible and `selected` re-based onto the page.
        assert_eq!(winner_texts(runtime.lua(), view), ["abcd", "thre"]);
        assert_eq!(data.rows[0].len(), 2);
        assert_eq!(data.rows[0][1].0, "cd");
        assert_eq!(data.selected, Some(1));
        let selected = crate::highlight::style_for_group(runtime.lua(), "panel.selected");
        assert_eq!(Some(data.selected_style), selected.unwrap());
    }

    /// Click `row` of the panel that `serial` names, the way the server does:
    /// find the producer's row, then run `panel-click` with it. `false` when
    /// the click names no row.
    fn click(runtime: &LuaRuntime, view: ViewId, serial: u64, row: u32, col: u32) -> bool {
        let Some(target) = click_target(runtime.lua(), view, serial, row) else {
            return false;
        };
        runtime
            .exec(&format!(
                r#"iota.command.run({{ view = view, buffer = buf }}, "panel-click",
                                    {{ {:?}, "{}", "{col}" }})"#,
                target.producer, target.row
            ))
            .unwrap();
        true
    }

    fn clicks(runtime: &LuaRuntime) -> String {
        runtime
            .lua()
            .load("return table.concat(clicks, ' ')")
            .eval()
            .unwrap()
    }

    /// A panel of `rows` rows whose clicks land in the Lua list `clicks`.
    fn show_clickable(runtime: &LuaRuntime, rows: usize, selected: usize) {
        runtime
            .exec(&format!(
                r#"clicks = clicks or {{}}
                   local rows = {{}}
                   for i = 1, {rows} do rows[i] = "row " .. i end
                   iota.panel.show(view, {{ producer = "pick", sticky = true, anchor = "echo",
                     rows = rows, selected = {selected}, max_height = 10,
                     on_click = function(ctx, row, col)
                       assert(ctx.view:id() == view:id())
                       clicks[#clicks + 1] = row .. ":" .. col
                     end }})"#
            ))
            .unwrap();
    }

    #[tokio::test]
    async fn a_click_counts_from_the_producers_rows() {
        let (runtime, _, view) = setup("ab\n");
        show_clickable(&runtime, 12, 11);
        assert_eq!(winner(runtime.lua(), view).unwrap().offset, 2);
        let serial = epoch(runtime.lua(), view);
        assert!(click(&runtime, view, serial, 0, 4));
        assert!(click(&runtime, view, serial, 9, 0));
        assert_eq!(clicks(&runtime), "2:4 11:0");
        // Ten rows are on screen; an eleventh is not there to be clicked.
        assert_eq!(click_target(runtime.lua(), view, serial, 10), None);
    }

    #[tokio::test]
    async fn a_replaced_panel_ignores_the_old_serial() {
        let (runtime, _, view) = setup("ab\n");
        assert_eq!(click_target(runtime.lua(), view, 0, 0), None, "no panel");
        show_clickable(&runtime, 2, 0);
        let old = epoch(runtime.lua(), view);
        show_clickable(&runtime, 2, 0);
        assert_eq!(click_target(runtime.lua(), view, old, 0), None);
        assert_eq!(
            click_target(runtime.lua(), view, epoch(runtime.lua(), view), 1),
            Some(ClickTarget {
                producer: "pick".to_owned(),
                row: 1
            })
        );
    }

    #[tokio::test]
    async fn show_without_on_click_forgets_the_previous_one() {
        let (runtime, _, view) = setup("ab\n");
        show_clickable(&runtime, 2, 0);
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "pick", sticky = true,
                     anchor = "echo", rows = { "other" } })"#,
            )
            .unwrap();
        // The row is there; nobody asked to hear about it.
        assert!(click(&runtime, view, epoch(runtime.lua(), view), 0, 0));
        assert_eq!(clicks(&runtime), "");
    }

    #[tokio::test]
    async fn a_click_handler_never_outlives_its_panel() {
        let (runtime, id, view) = setup("ab\n");
        let run_by_hand = r#"iota.command.run({ view = view, buffer = buf }, "panel-click",
                                              { "pick", "0", "0" })"#;
        let handler_kept = || {
            runtime
                .lua()
                .load(
                    "local of_view = iota.panel.__on_click[view:id()]
                     return of_view ~= nil and of_view.pick ~= nil",
                )
                .eval::<bool>()
                .unwrap()
        };

        // `clear` empties the store without a word to Lua, so the handler
        // stays behind, but it answers to no one.
        show_clickable(&runtime, 2, 0);
        clear(runtime.lua());
        runtime.exec(run_by_hand).unwrap();
        assert_eq!(clicks(&runtime), "");

        // So does the sweep of a panel whose buffer moved on, even while
        // another producer's panel shows.
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "pick", anchor = { line = 0, col = 0 },
                     rows = { "p" }, on_click = function() clicks[#clicks + 1] = "swept" end })
                   iota.panel.show(view, { producer = "which-key", anchor = "echo",
                     rows = { "k" } })
                   buf:insert(0, "x")"#,
            )
            .unwrap();
        sweep(runtime.lua());
        assert_eq!(active(&runtime).as_deref(), Some("which-key"));
        runtime.exec(run_by_hand).unwrap();
        assert!(click(&runtime, view, epoch(runtime.lua(), view), 0, 0));
        assert_eq!(clicks(&runtime), "");

        show_clickable(&runtime, 2, 0);
        assert!(handler_kept());
        runtime.exec(r#"iota.panel.close(view, "pick")"#).unwrap();
        assert!(!handler_kept(), "close drops the handler");

        show_clickable(&runtime, 2, 0);
        forget_view(runtime.lua(), view);
        crate::view::notify_view_closed(runtime.lua(), view);
        assert!(!handler_kept(), "so does the view's end");

        // A show the store refuses leaves the panel it did not replace, and
        // that panel's handler, alone.
        let view2 = {
            let lua = runtime.lua();
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            editor.open_view(id).unwrap()
        };
        runtime
            .lua()
            .globals()
            .set("view", ViewHandle::new(view2))
            .unwrap();
        show_clickable(&runtime, 2, 0);
        runtime
            .exec(
                r#"assert(not pcall(iota.panel.show, view, { producer = "pick", anchor = "echo",
                     rows = { "p" }, priority = "high" }))"#,
            )
            .unwrap();
        assert!(click(&runtime, view2, epoch(runtime.lua(), view2), 1, 3));
        assert_eq!(clicks(&runtime), "1:3");
    }

    #[tokio::test]
    async fn settings_supply_the_default_geometry() {
        let (runtime, _, view) = setup("ab\n");
        runtime
            .exec(
                r#"iota.settings.set("panel.max_height", 1)
                   iota.settings.set("panel.max_width", 2)
                   iota.panel.show(view, { producer = "hover",
                     anchor = { line = 0, col = 0 }, rows = { "abc", "def" } })"#,
            )
            .unwrap();
        assert_eq!(winner_texts(runtime.lua(), view), ["ab"]);
    }

    #[tokio::test]
    async fn show_raises_on_a_malformed_spec() {
        let (runtime, _, _view) = setup("ab\n");
        for (spec, needle) in [
            (r#"{ anchor = "echo", rows = { "r" } }"#, "producer"),
            (
                r#"{ producer = "completion", anchor = "echo", rows = { "r" } }"#,
                "\"completion\" is the completion popup's",
            ),
            (r#"{ producer = "x", rows = { "r" } }"#, "anchor"),
            (
                r#"{ producer = "x", anchor = { line = -1, col = 0 }, rows = { "r" } }"#,
                "anchor",
            ),
            (
                r#"{ producer = "x", anchor = "nowhere", rows = { "r" } }"#,
                "anchor",
            ),
            (
                r#"{ producer = "x", anchor = { line = 0 }, rows = { "r" } }"#,
                "anchor",
            ),
            (r#"{ producer = "x", anchor = "echo" }"#, "rows"),
            (r#"{ producer = "x", anchor = "echo", rows = {} }"#, "rows"),
            (
                r#"{ producer = "x", anchor = "echo", rows = { 7 } }"#,
                "row",
            ),
            (
                r#"{ producer = "x", anchor = "echo", rows = { { { "t" } } } }"#,
                "span",
            ),
            (
                r#"{ producer = "x", anchor = "echo", rows = { "r" }, selected = -1 }"#,
                "selected",
            ),
            (
                r#"{ producer = "x", anchor = "echo", rows = { "r" }, on_click = "f" }"#,
                "on_click",
            ),
            (
                r#"{ producer = "x", anchor = "echo", rows = { "r" }, max_height = -1 }"#,
                "spec.max_height must be a non-negative integer",
            ),
            (
                r#"{ producer = "x", anchor = "echo", rows = { "r" }, max_height = 2.5 }"#,
                "spec.max_height must be a non-negative integer",
            ),
            (
                r#"{ producer = "x", anchor = "echo", rows = { "r" }, max_width = 2.5 }"#,
                "spec.max_width must be a non-negative integer",
            ),
            (
                r#"{ producer = "x", anchor = "echo", rows = { "r" }, version = -1 }"#,
                "spec.version must be a non-negative integer",
            ),
            (
                r#"{ producer = "x", anchor = "echo", rows = { "r" }, priority = -1 }"#,
                "spec.priority must be an integer from 0 to 255",
            ),
            (
                r#"{ producer = "x", anchor = "echo", rows = { "r" }, priority = 50.5 }"#,
                "spec.priority must be an integer from 0 to 255",
            ),
            (
                r#"{ producer = "x", anchor = "echo", rows = { "r" }, priority = 256 }"#,
                "spec.priority must be an integer from 0 to 255",
            ),
        ] {
            let message = runtime
                .lua()
                .load(format!(
                    "local ok, err = pcall(iota.panel.show, view, {spec}); assert(not ok); return tostring(err)"
                ))
                .eval::<String>()
                .unwrap();
            assert!(message.contains(needle), "{spec}: {message}");
        }
    }
}

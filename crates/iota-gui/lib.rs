//! `iota-gui`: the GUI client (design in `docs/gui.org`). A winit window
//! painted by wgpu + glyphon, rendering the client-side read model and
//! forwarding raw input. The server implements all editor semantics, so
//! vim/base/emacs packages work unchanged. The same read model feeds an
//! AccessKit tree: the visible lines per layout window with the primary caret
//! as the text selection, pushed on applied state changes. The tree covers only
//! the viewport, which is all the client knows.
//!
//! This crate depends only on `iota-client` and `iota-protocol` (plus the
//! rendering stack), never on `iota-core`. The root binary hands us a
//! connected [`Client`].
//!
//! Unlike the TUI's poll loop, nothing here blocks on the transport: a
//! forwarder thread consumes the client's inbound receiver and posts each
//! server message to the event loop as a user event, where it is applied and
//! answered on the loop thread. The render the server emits per input arrives
//! as an ordinary wake, so there is no `tick()` on any GUI path. Redraws are
//! event-driven: a server message applied, client-local chrome changing, a
//! live animation, or the window system asking. Animation frames pace
//! themselves: paint requests the next redraw while the scroll interpolator
//! is live, and `Fifo` presentation sets the cadence. Discrete deadlines
//! (message timeout, caret blink) use `ControlFlow::WaitUntil`. A quiescent
//! editor paints nothing.

mod access;
mod anim;
mod clipboard;
mod gfx;
mod grid;
mod key;
mod metrics;
mod paint;
mod prompt;
mod stats;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iota_client::gutter::{fill_of, has_line_numbers, sign_cell, view_label};
use iota_client::layout::{Geometry, RowRef, is_cell_grid, unwrapped};
use iota_client::{Client, ClientError, ViewState};
use iota_protocol::{
    ClientResponse, CursorShape, FromServer, KeyEvent, Modifiers, Panel, PanelAnchor, PanelRow,
    Rgb, ServerNotification, ServerRequest, Style, StyleId, StyledSpan, ViewHint, ViewId,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

use anim::{PaintedLines, ScrollAnim};
use gfx::Gfx;
use grid::{Laid, Shaped};
use paint::{LineBox, LineCache};
use prompt::{PromptOutcome, PromptOverlay};
use stats::FrameStats;

/// The application ID a Linux desktop knows the window by: the Wayland
/// `app_id` and the X11 `WM_CLASS` class. The desktop entry and icon under
/// `assets/linux/` are named after it, which is how a launcher or a task
/// switcher finds them.
pub const APP_ID: &str = "io.github.rfaulhaber.iota";

/// How long a non-empty `client.message()` stays on screen before the client
/// clears it (TUI parity). It is transient chrome, not standing status.
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(5);

/// Status bar background (client chrome: the style table is the *editor*
/// theme, and the chrome around it is client policy).
const STATUS_BG: Rgb = Rgb {
    r: 0x2E,
    g: 0x34,
    b: 0x40,
};

/// Background of the boxes this client paints over the text (chrome, like
/// [`STATUS_BG`]): the prompt overlay and the panels. It is the default theme's
/// panel background, so a panel row without one, such as an empty line in a
/// hover, does not stand out as a band of another shade.
const PROMPT_BG: Rgb = Rgb {
    r: 0x3E,
    g: 0x44,
    b: 0x52,
};

/// The border of those boxes.
const PROMPT_BORDER: Rgb = Rgb {
    r: 0x6A,
    g: 0x74,
    b: 0x88,
};

/// The focused window's per-window status row in a split. This is the GUI's
/// analog of the TUI's reversed video: it stands apart from the unfocused
/// rows, which reuse [`STATUS_BG`].
const WIN_STATUS_FOCUSED_BG: Rgb = Rgb {
    r: 0x4C,
    g: 0x6A,
    b: 0x92,
};

/// The line numbers beside the text: the tone of the boxes' borders, dimmer
/// than any text so that they recede behind it (the TUI's dark gray).
const GUTTER_FG: glyphon::Color =
    glyphon::Color::rgb(PROMPT_BORDER.r, PROMPT_BORDER.g, PROMPT_BORDER.b);

/// Client-local presentation knobs: set by flags, never editor state — the
/// server has no business knowing the font.
#[derive(Debug, Clone)]
pub struct Options {
    /// Font family name; `None` = the system monospace font.
    pub font_family: Option<String>,
    /// Font size in logical pixels, finite and positive; the binary clamps the
    /// flag.
    pub font_size: f32,
    /// Client-side animation. `false` disables every presentation change
    /// driven by the client's own clock: scroll snaps, blink is suppressed,
    /// and repaints happen only on state changes and deadlines.
    pub animate: bool,
    /// Cells per tab stop, 1..=16; the binary clamps the flag. The shaper
    /// expands each tab to its next stop, so the caret, clicks and the
    /// accessibility geometry follow with no extra work.
    pub tab_width: u16,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            font_family: None,
            font_size: 16.0,
            animate: true,
            tab_width: 8,
        }
    }
}

/// Something the GUI could not start or continue from.
#[derive(Debug, thiserror::Error)]
pub enum GuiError {
    #[error("event loop: {0}")]
    EventLoop(#[from] winit::error::EventLoopError),
    #[error("window creation failed: {0}")]
    Window(#[from] winit::error::OsError),
    #[error("surface creation failed: {0}")]
    CreateSurface(#[from] wgpu::CreateSurfaceError),
    #[error("no suitable GPU adapter: {0}")]
    Adapter(#[from] wgpu::RequestAdapterError),
    #[error("GPU device request failed: {0}")]
    Device(#[from] wgpu::RequestDeviceError),
    #[error("surface is incompatible with the adapter")]
    SurfaceConfig,
    #[error("font family {0:?} resolved no glyphs — is a monospace font installed?")]
    NoFont(String),
    #[error("text renderer: {0}")]
    Prepare(#[from] glyphon::PrepareError),
    #[error("text renderer: {0}")]
    Render(#[from] glyphon::RenderError),
    #[error("client: {0}")]
    Client(#[from] ClientError),
}

/// What is posted to the event loop: the forwarder thread's server messages
/// and the AccessKit adapter's events.
enum UserEvent {
    /// A server message, to be applied to the client cache on the loop thread.
    Server(Box<FromServer>),
    /// The transport's inbound channel closed: the server is gone.
    Disconnected,
    /// An AccessKit adapter event: initial-tree request, action request, or
    /// deactivation, marshaled onto the loop thread.
    Access(accesskit_winit::Event),
}

impl From<accesskit_winit::Event> for UserEvent {
    fn from(event: accesskit_winit::Event) -> Self {
        UserEvent::Access(event)
    }
}

/// Run the GUI against `client` until the user quits (window close or a
/// server `Shutdown`) or the connection drops. All blocking client setup
/// (connect, mirror, the initial `edit`) must have happened before this call:
/// from here on, every inbound message flows through the forwarder.
pub fn run(client: &mut Client, options: Options) -> Result<(), GuiError> {
    // System clipboard: registered before the forwarder starts so the
    // handlers are in place for every request. On failure (headless session,
    // no platform clipboard) the client's decline defaults apply, which is the
    // same behavior as a client with no clipboard at all.
    if let Err(err) = clipboard::install(client) {
        log::warn!("system clipboard unavailable: {err}");
    }

    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;

    // The wake hook. The thread parks on the transport's inbound channel and
    // posts each message to the loop; it exits when the channel closes
    // (server gone) or the posting fails (loop gone). Detached: it parks only
    // on the channel, which drops with the client after `run`.
    let inbound = client.inbound_receiver();
    let proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        while let Ok(message) = inbound.recv() {
            if proxy
                .send_event(UserEvent::Server(Box::new(message)))
                .is_err()
            {
                return;
            }
        }
        let _ = proxy.send_event(UserEvent::Disconnected);
    });

    let mut app = App {
        client,
        options,
        proxy: event_loop.create_proxy(),
        window: None,
        gfx: None,
        access: None,
        line_cache: LineCache::new(),
        number_cache: LineCache::new(),
        sign_cache: LineCache::new(),
        status_cache: None,
        label_cache: HashMap::new(),
        known_styles: HashSet::new(),
        modifiers: Modifiers::NONE,
        cursor_px: None,
        scroll_accum: 0.0,
        wheel_view: None,
        preedit: None,
        preedit_shaped: None,
        prompts: VecDeque::new(),
        close_asked: None,
        ime_rect: None,
        last_message: String::new(),
        message_shown: None,
        last_title: String::from("iota"),
        unsettled: None,
        scroll_anims: HashMap::new(),
        hscroll: HashMap::new(),
        panels: Vec::new(),
        last_frame: None,
        focused: true,
        blink_epoch: Instant::now(),
        blink_painted_phase: 0,
        last_primary_pos: None,
        stats: FrameStats::from_env(),
        result: Ok(()),
    };
    event_loop.run_app(&mut app)?;
    app.stats.log_summary();
    let result = app.result;
    // Best-effort (TUI parity): lets the server reclaim the session
    // immediately instead of waiting on socket EOF.
    let _ = client.goodbye();
    result
}

/// IME composition state: client-local, never sent to the server; the
/// composed string commits via `TextInput`. Rendered by splicing into the
/// caret line — or the prompt input, when one is up — at paint time.
struct Preedit {
    text: String,
    /// winit's byte-offset caret within the composition: `Some((begin, end))`
    /// with `begin != end` marking the converter's active segment; `None`
    /// asks for a hidden caret.
    cursor: Option<(usize, usize)>,
}

/// The primary caret's line reshaped with the composition spliced in, cached
/// between events. It is dropped on any IME event, any applied server message,
/// and font/scale changes (the inputs it was built from, with the width it
/// wraps at), and never per animation frame.
struct PreeditShaped {
    line: u64,
    wrap: Option<u32>,
    spliced: paint::SplicedLine,
    buffer: Shaped,
}

/// One frame's prompt-overlay layout: shaped in paint's first pass, painted
/// in the second (quads into the over-text range, glyphs through the overlay
/// text renderer, above those quads).
struct PromptPaint {
    msg: glyphon::Buffer,
    input: glyphon::Buffer,
    /// The input with the live composition spliced in. Its spans have the
    /// preedit backdrop/underline styling for the quad pass.
    spliced: paint::SplicedLine,
    /// Caret x within the input buffer; `None` = hidden (platform request).
    caret_x: Option<f32>,
    box_x: f32,
    box_y: f32,
    box_w: f32,
    box_h: f32,
    /// Absolute x of the input buffer's origin, scrolled to keep the caret
    /// in view.
    input_x: f32,
    msg_y: f32,
    input_y: f32,
}

struct App<'a> {
    client: &'a mut Client,
    options: Options,
    /// For the AccessKit adapter: its events go through the user-event queue
    /// like the forwarded server messages.
    proxy: winit::event_loop::EventLoopProxy<UserEvent>,
    window: Option<Arc<Window>>,
    gfx: Option<Gfx>,
    /// The AccessKit adapter. Constructed with the window, before it is first
    /// visible (an upstream hard requirement), and pushed a full tree via
    /// `update_if_active` after every applied state change. A session with no
    /// assistive technology never invokes the closure.
    access: Option<accesskit_winit::Adapter>,
    line_cache: LineCache<Shaped>,
    /// Shaped line numbers, which depend on nothing but their line.
    number_cache: LineCache<glyphon::Buffer>,
    /// Shaped gutter signs, each keyed by its one span.
    sign_cache: LineCache<Shaped>,
    /// The shaped status-bar line, keyed by its text.
    status_cache: Option<(String, glyphon::Buffer)>,
    /// Shaped per-window status labels, keyed by layout window id, each
    /// holding the label text it was shaped from.
    label_cache: HashMap<u64, (String, glyphon::Buffer)>,
    /// Every style id the server has announced. This distinguishes a palette
    /// *redefinition* (which must clear the shaped cache, since colors are
    /// baked in at shape time) from the ordinary new-id extension (which
    /// invalidates nothing).
    known_styles: HashSet<StyleId>,
    modifiers: Modifiers,
    /// Last pointer position, physical px (winit reports moves and clicks
    /// separately).
    cursor_px: Option<(f64, f64)>,
    scroll_accum: f32,
    /// The view the wheel accumulator belongs to: a hover move to a different
    /// window discards the fractional carry.
    wheel_view: Option<ViewId>,
    preedit: Option<Preedit>,
    preedit_shaped: Option<PreeditShaped>,
    /// Intercepted `Prompt` requests awaiting the user: FIFO, and the front
    /// one receives keyboard and IME input while any are queued.
    prompts: VecDeque<PromptOverlay>,
    /// When the window system's close request went to the server, until it asks
    /// something or the user goes on typing.
    close_asked: Option<Instant>,
    /// The IME cursor area last sent to the window system, deduplicated so
    /// animation frames don't spam the compositor.
    ime_rect: Option<(i32, i32, u32, u32)>,
    last_message: String,
    message_shown: Option<Instant>,
    /// The OS window title last set: the focused view's label — deduplicated,
    /// `set_title` is the expensive call.
    last_title: String,
    /// Where the windows were before the messages applied since they last
    /// settled, `None` when they have. Without animation it is empty, because
    /// nothing asks how far a window went.
    unsettled: Option<HashMap<ViewId, WindowBefore>>,
    /// Smooth-scroll interpolators, one per view, fed by movement of the first
    /// row observed across applied server messages and turns of the wheel, and
    /// ticked once per painted frame. Keyed by view, not window: two windows
    /// showing one view share a first row, so they share an offset.
    scroll_anims: HashMap<ViewId, ScrollAnim>,
    /// Horizontal scroll per view in physical pixels: client geometry the
    /// server never learns, settled on the primary caret each frame
    /// (`paint::settle_px`) and read back by click mapping and the
    /// accessibility tree. Snaps rather than animates.
    hscroll: HashMap<ViewId, f32>,
    /// The panels of the frame on screen, which the mouse meets before the
    /// text (docs/display.org).
    panels: Vec<paint::PaintedPanel>,
    /// When the previous animation frame painted — the dt clock. `None`
    /// outside animation so the first frame after idle ticks with dt 0.
    last_frame: Option<Instant>,
    focused: bool,
    /// When the caret blink phase last reset (primary cursor moved, focus
    /// gained); even 500 ms phases since then are visible.
    blink_epoch: Instant,
    /// The phase index the last paint drew, so `about_to_wait` repaints
    /// exactly when the current phase differs.
    blink_painted_phase: u64,
    /// Primary cursor position after the last applied message. Movement
    /// resets the blink phase (covers local echo and mirror moves alike).
    last_primary_pos: Option<(u64, u64)>,
    stats: FrameStats,
    result: Result<(), GuiError>,
}

/// Shape `line` for `win` into the cache if its current span vector isn't
/// already there, in the colors it has on `fill` ([`paint::fill_behind`]). A
/// free function over disjoint `App` fields so callers can hold the client and
/// cache borrows side by side.
fn ensure_shaped(
    cache: &mut LineCache<Shaped>,
    gfx: &mut Gfx,
    client: &Client,
    win: &paint::WinRect,
    line: u64,
    spans: &[StyledSpan],
    fill: Option<StyleId>,
) {
    if !cache.is_painted(win.view, win.wrap, line, spans, fill) {
        let font = &mut gfx.grid_font();
        let shaped = shape_for(font, client, win, spans, fill, |id| client.style(id));
        cache.insert(win.view, win.wrap, line, (spans.to_vec(), fill), shaped);
    }
}

/// The style behind the text of `line`, if `spans` in it are colored by it.
fn fill_behind(
    client: &Client,
    view: &ViewState,
    line: u64,
    spans: &[StyledSpan],
) -> Option<StyleId> {
    let hints = view.line_hints.get(&line)?;
    paint::fill_behind(hints, spans, |id| client.style(id))
}

/// Shape `spans` the way `win` shows its lines: in one run that breaks where the
/// window ends, or cluster by cluster when its text is a cell grid. Dim text
/// takes its color from the style `fill` it stands on.
fn shape_for(
    font: &mut grid::GridFont,
    client: &Client,
    win: &paint::WinRect,
    spans: &[StyledSpan],
    fill: Option<StyleId>,
    style_of: impl Fn(StyleId) -> Style,
) -> Shaped {
    let fill = fill.map(|id| client.style(id));
    let style_of = |id| paint::on_fill(style_of(id), fill.as_ref());
    if client.view(win.view).is_some_and(is_cell_grid) {
        return Shaped::Grid(grid::lay_grid(font, spans, style_of));
    }
    Shaped::Text(paint::shape_line(
        font.font_system,
        font.family,
        font.font_size,
        font.m.line_h,
        font.tab_width,
        win.wrap.map(|width| width as f32),
        spans,
        style_of,
    ))
}

/// `panel` as it is painted in `win`, its rows shaped in the colors they have on
/// their fills. `anchor_at` is that of [`paint::PaintedPanel::lay_out`].
fn lay_panel(
    font: &mut grid::GridFont,
    client: &Client,
    panel: &Panel,
    win: &paint::WinRect,
    anchor_at: impl FnOnce(u64, u64) -> Option<(usize, f32)>,
) -> Option<paint::PaintedPanel> {
    let m = font.m;
    let shape = |row: &PanelRow| {
        let behind = paint::behind_row(&row.hints, |id| client.style(id));
        paint::shape_line(
            font.font_system,
            font.family,
            font.font_size,
            m.line_h,
            font.tab_width,
            None,
            &row.spans,
            |id| paint::on_fill(client.style(id), Some(&behind)),
        )
    };
    paint::PaintedPanel::lay_out(panel, win, m, anchor_at, shape)
}

/// Whether `message` changes what a line shaped before it looks like though its
/// spans stay the same: it gives one of the `known` styles other colors, or lays
/// a view out in cells or no longer.
fn outdates_lines(client: &Client, known: &HashSet<StyleId>, message: &ServerNotification) -> bool {
    match message {
        ServerNotification::StyleTable(update) => update
            .entries
            .iter()
            .any(|(id, style)| known.contains(id) && client.style(*id) != *style),
        ServerNotification::ViewInfo(info) => client
            .view(info.view)
            .is_some_and(|view| is_cell_grid(view) != info.hints.contains(&ViewHint::CellGrid)),
        _ => false,
    }
}

/// The number of `line` shaped into `cache`, unless it is there already.
fn ensure_number(
    cache: &mut LineCache<glyphon::Buffer>,
    gfx: &mut Gfx,
    win: &paint::WinRect,
    line: u64,
) {
    if cache.get(win.view, win.wrap, line, &[]).is_none() {
        let number = paint::shape_plain(
            &mut gfx.font_system,
            gfx.family.as_deref(),
            gfx.font_size,
            gfx.metrics.line_h,
            gfx.tab_width,
            &(line + 1).to_string(),
            GUTTER_FG,
        );
        cache.insert(win.view, win.wrap, line, (Vec::new(), None), number);
    }
}

/// The row a byte of a line is on in a window that wraps, given the line's
/// number and its spans. A byte past the end of the line is on its last row.
type RowAt<'a> = &'a dyn Fn(&paint::WinRect, u64, &[StyledSpan], usize) -> u32;

/// What answers a [`RowAt`]: the lines as they are painted, each shaped when it
/// is first asked about.
struct Shaper<'a> {
    client: &'a Client,
    gfx: &'a mut Gfx,
    cache: &'a mut LineCache<Shaped>,
    /// The focused window's line with the composition in it, which can take more
    /// rows than the line alone.
    composition: Option<&'a PreeditShaped>,
}

impl Shaper<'_> {
    fn row_at(
        &mut self,
        win: &paint::WinRect,
        line: u64,
        spans: &[StyledSpan],
        byte: usize,
    ) -> u32 {
        let composed = self.composition.filter(|shaped| shaped.is_in(win, line));
        if let Some(shaped) = composed {
            return shaped.row_of(byte);
        }
        let view = self.client.view(win.view);
        let fill = view.and_then(|view| fill_behind(self.client, view, line, spans));
        ensure_shaped(self.cache, self.gfx, self.client, win, line, spans, fill);
        let shaped = self.cache.get(win.view, win.wrap, line, spans);
        shaped.map_or(0, |buffer| paint::row_of_byte(buffer, byte) as u32)
    }
}

impl PreeditShaped {
    /// Whether this is what `win` shows for `line`.
    fn is_in(&self, win: &paint::WinRect, line: u64) -> bool {
        win.focused && self.line == line
    }

    /// The row a byte of the line without the composition is on.
    fn row_of(&self, byte: usize) -> u32 {
        paint::row_of_byte(&self.buffer, self.spliced.map_byte(byte)) as u32
    }
}

/// How many rows `line` takes in `win`, if `lines` has it.
fn row_count(
    win: &paint::WinRect,
    lines: PaintedLines,
    line: u64,
    row_at: RowAt<'_>,
) -> Option<u32> {
    let spans = lines.spans(line)?;
    Some(match win.wrap {
        Some(_) => row_at(win, line, spans, usize::MAX) + 1,
        None => 1,
    })
}

/// The layout's windows in pixels, over the views `client` has for them.
fn client_win_rects(
    client: &Client,
    m: metrics::CellMetrics,
    width: f32,
    layout_h: f32,
) -> Vec<paint::WinRect> {
    paint::layout_win_rects(
        client.layout(),
        client.primary_view().map(|(id, _)| id),
        m,
        width,
        layout_h,
        |view| client.view(view).map(|state| (state, client.top_row(view))),
    )
}

/// Do `act` with what the window of `wins` showing `view` looks like laid out:
/// the smaller one's height and width when two do, because they have one
/// position. Nothing for a view that is not shown, or that the server has not
/// rendered.
fn lay_out<R>(
    client: &Client,
    wins: &[paint::WinRect],
    view: ViewId,
    m: metrics::CellMetrics,
    row_at: RowAt<'_>,
    act: impl FnOnce(&Geometry) -> R,
) -> Option<R> {
    let rows = paint::rows_of(wins, view, m)?;
    let state = client.view(view)?;
    let shown = wins.iter().filter(|win| win.view == view);
    let win = shown.min_by_key(|win| win.wrap)?;
    if win.wrap.is_none() {
        return Some(unwrapped(state, rows, act));
    }
    let held = PaintedLines {
        view: state,
        anim: None,
    };
    let caret = state.primary_cursor().map(|caret| {
        let byte = paint::byte_of_char_column(&state.line_text(caret.line), caret.column);
        let spans = held.spans(caret.line);
        let row = spans.map_or(0, |spans| row_at(win, caret.line, spans, byte));
        (caret.line, row)
    });
    Some(act(&Geometry {
        rows,
        row_count: &|line| row_count(win, held, line, row_at),
        caret,
        reports: true,
    }))
}

/// Fit the window of `wins` showing `view` to its text, and tell the server
/// where it is if that is due.
///
/// How wide the gutter is depends on the line the window ends up at, and in a
/// view that wraps the other way round too. So the way there is tried first, and
/// gone with the gutter of the place it leads to. Once is enough: a wider gutter
/// means more rows and leads no less far down, and a window that moves up goes
/// to the caret's line at any width.
fn settle(
    client: &Client,
    wins: &[paint::WinRect],
    view: ViewId,
    m: metrics::CellMetrics,
    row_at: RowAt<'_>,
) -> Result<(), ClientError> {
    let leads_to = lay_out(client, wins, view, m, row_at, |g| {
        let mut layout = client.layout_of(view)?;
        layout.settle(g);
        g.reports.then(|| layout.first())
    });
    let there: Vec<paint::WinRect> = wins
        .iter()
        .filter(|win| win.view == view)
        .map(|win| win.showing(client.view(view).zip(leads_to.flatten()), m))
        .collect();
    let settled = lay_out(client, &there, view, m, row_at, |g| client.settle(view, g));
    settled.transpose().map(|_| ())
}

/// A window as it was before something moved it, to tell how far.
struct WindowBefore {
    /// The first row. An edit may move the window along with its text; this is
    /// the row under its new number then.
    first: RowRef,
    /// Whether there was such an edit.
    carried: bool,
}

/// The windows of `wins` as they are, by view.
fn windows_now(client: &Client, wins: &[paint::WinRect]) -> HashMap<ViewId, WindowBefore> {
    let shown = wins.iter().filter(|win| client.view(win.view).is_some());
    let now = shown.map(|win| {
        let before = WindowBefore {
            first: win.first,
            carried: false,
        };
        (win.view, before)
    });
    now.collect()
}

/// How many rows high the windows of `wins` showing `view` are: the smaller one,
/// which is what the server sends lines for, and the larger one, which is how far
/// an animation reaches.
fn heights(wins: &[paint::WinRect], view: ViewId, line_h: f32) -> (u64, u64) {
    let shown = wins.iter().filter(|win| win.view == view);
    let rows = shown.map(|win| (win.text_h / line_h) as u64);
    let ends = rows.fold(None, |ends: Option<(u64, u64)>, rows| {
        let (low, high) = ends.unwrap_or((rows, rows));
        Some((low.min(rows), high.max(rows)))
    });
    ends.unwrap_or_default()
}

/// Bring `before` up to `message`, which is about to be applied and may be one of
/// several since: number the first row of a window anew that an edit moves along
/// with its text. The lines a snapshot drops go to the animation of their view,
/// which may start when the windows have settled.
fn before_message(
    client: &Client,
    anims: &mut HashMap<ViewId, ScrollAnim>,
    before: &mut HashMap<ViewId, WindowBefore>,
    wins: &[paint::WinRect],
    line_h: f32,
    message: &FromServer,
) {
    let (view_id, version, place) = match message {
        FromServer::Notification(ServerNotification::ViewSnapshot(snapshot)) => {
            (snapshot.view, snapshot.version, snapshot.place)
        }
        FromServer::Notification(ServerNotification::ViewDelta(delta)) => {
            (delta.view, delta.version, delta.place)
        }
        _ => return,
    };
    let (Some(view), Some(window)) = (client.view(view_id), before.get_mut(&view_id)) else {
        return;
    };
    let mut carried = 0;
    if version != view.version && place.placement == view.place.placement {
        window.carried = true;
        // A window that wraps is already where its turns of the wheel lead, and
        // so is the server once it has seen them.
        let layout = client.layout_of(view_id);
        let from = match layout.filter(|layout| layout.answered_by(&place)) {
            Some(_) => client.top_row(view_id).line,
            None => view.place.top_line,
        };
        carried = lines_between(from, place.top_line);
        window.first.line = window.first.line.saturating_add_signed(carried);
    }
    if let FromServer::Notification(ServerNotification::ViewSnapshot(snapshot)) = message {
        let (sent, reach) = heights(wins, view_id, line_h);
        let anim = anims.entry(view_id).or_insert_with(ScrollAnim::new);
        anim.keep(view, snapshot, carried, sent, reach);
    }
}

/// How far down line `to` is from line `from`.
fn lines_between(from: u64, to: u64) -> i64 {
    (i128::from(to) - i128::from(from)).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// Set every window of `wins` that was scrolled since `before` sliding.
///
/// An edit that did not make the server move the window moved the text along
/// with it: the first line has another number and is the same line, so a slide
/// on its way goes on as it was. A turn of the wheel answered by the same
/// render cannot be told from the edit, and is not animated either.
///
/// A window that follows its caret goes by [`ScrollAnim::followed`], so that the
/// caret does not trail behind the edge for as long as a key is held. `now` is the
/// time.
fn slide_windows(
    client: &Client,
    anims: &mut HashMap<ViewId, ScrollAnim>,
    before: &HashMap<ViewId, WindowBefore>,
    wins: &[paint::WinRect],
    line_h: f32,
    row_at: RowAt<'_>,
    now: Instant,
) {
    for (view_id, window) in before {
        let anim = anims.entry(*view_id).or_insert_with(ScrollAnim::new);
        let win = wins.iter().find(|win| win.view == *view_id);
        if let (Some(win), Some(view)) = (win, client.view(*view_id)) {
            let count = |line| {
                let lines = PaintedLines {
                    view,
                    anim: Some(&*anim),
                };
                match win.wrap {
                    Some(_) => row_count(win, lines, line, row_at),
                    None => Some(1),
                }
            };
            let (sent, reach) = heights(wins, *view_id, line_h);
            let rows_to_first = |from| anim::rows_between(from, win.first, reach, count);
            let delta = rows_to_first(window.first);
            let above = window.carried.then(|| rows_to_first(RowRef::default()));
            let layout = client.layout_of(*view_id);
            if layout.is_some_and(|layout| layout.follows()) {
                anim.followed(delta, line_h, sent, reach, now);
            } else {
                anim.scrolled(delta, line_h, reach);
            }
            if let Some(above) = above {
                anim.limit(above as f32 * line_h);
            }
        }
        if !anim.active() {
            anim.forget();
        }
    }
}

/// The lines in sight in `win`, each where its rows are. Mid-animation they
/// extend past the window's edges; a line nobody has is left out and paints as
/// background.
fn lines_in_sight(
    client: &Client,
    win: &paint::WinRect,
    lines: PaintedLines,
    offset: f32,
    line_h: f32,
    row_at: RowAt<'_>,
) -> Vec<LineBox> {
    if win.wrap.is_none() {
        return paint::visible_range(offset, line_h, win.text_h)
            .filter_map(|i| {
                let line = win.first.line.checked_add_signed(i)?;
                lines.spans(line)?;
                let y = win.y + i as f32 * line_h + offset;
                Some(LineBox { line, y, rows: 1 })
            })
            .collect();
    }
    let count = |line| row_count(win, lines, line, row_at);
    let down_to_edge = ((win.text_h - offset) / line_h).ceil().max(1.0) as u32;
    let shown = wrapped_rows(client, win, lines, down_to_edge, row_at);
    let mut boxes: Vec<LineBox> = Vec::new();
    if let Some(first) = shown.first() {
        let (mut line, mut y) = (first.line, win.y + offset - first.row as f32 * line_h);
        while y > win.y
            && let Some(above) = line.checked_sub(1)
            && let Some(rows) = count(above)
        {
            line = above;
            y -= rows as f32 * line_h;
            boxes.push(LineBox { line, y, rows });
        }
        boxes.reverse();
    }
    for (i, at) in shown.iter().enumerate() {
        if i == 0 || at.row == 0 {
            let y = win.y + offset + (i as f32 - at.row as f32) * line_h;
            let rows = count(at.line).unwrap_or(1);
            boxes.push(LineBox {
                line: at.line,
                y,
                rows,
            });
        }
    }
    boxes.retain(|at| at.y + at.height(line_h) > win.y);
    boxes
}

/// The first `rows` rows of `lines` from the top of `win`, which wraps.
fn wrapped_rows(
    client: &Client,
    win: &paint::WinRect,
    lines: PaintedLines,
    rows: u32,
    row_at: RowAt<'_>,
) -> Vec<RowRef> {
    let geometry = Geometry {
        rows,
        row_count: &|line| row_count(win, lines, line, row_at),
        caret: None,
        reports: true,
    };
    let layout = client.layout_of(win.view);
    layout.map_or_else(Vec::new, |layout| layout.visible(&geometry))
}

/// What each row of `win` shows at rest, one cut off at the bottom too. Past the
/// end of the text the lines are counted on, one to a row.
fn rows_at_rest(
    client: &Client,
    win: &paint::WinRect,
    view: &ViewState,
    m: metrics::CellMetrics,
    row_at: RowAt<'_>,
) -> Vec<RowRef> {
    let rows = (win.text_h / m.line_h - 0.01).ceil().max(0.0) as u32;
    let held = PaintedLines { view, anim: None };
    let mut shown = match win.wrap {
        Some(_) => wrapped_rows(client, win, held, rows, row_at),
        None => Vec::new(),
    };
    let next = shown.last().map_or(win.first.line, |last| last.line + 1);
    let past_end = (next..).map(|line| RowRef { line, row: 0 });
    shown.extend(past_end.take((rows as usize).saturating_sub(shown.len())));
    shown
}

/// The line and char column under pixel `(px, py)` of `win`, which shows `rows`
/// and whose text is scrolled `left` px: `column_at` maps a row and a px from its
/// start to a column. The gutter and a row past the buffer's cached end are
/// column 0 (TUI parity — the server clamps), except that the gutter beside a
/// row further down a line is that row's start. A status row is nowhere.
fn text_cell(
    win: &paint::WinRect,
    view: &ViewState,
    rows: &[RowRef],
    left: f32,
    (px, py): (f32, f32),
    line_h: f32,
    column_at: impl FnOnce(RowRef, &[StyledSpan], f32) -> u64,
) -> Option<(u64, u64)> {
    let down = py - win.y;
    if down >= win.text_h {
        return None;
    }
    let at = *rows.get((down / line_h) as usize)?;
    let column = match view.lines.get(&at.line) {
        Some(spans) if px >= win.text_x() => column_at(at, spans, px - win.origin_x(left)),
        Some(spans) if at.row > 0 => column_at(at, spans, 0.0),
        _ => 0,
    };
    Some((at.line, column))
}

/// How far the text of `win` is scrolled sideways, by what was settled for its
/// view: a view that wraps is not.
fn left_of(win: &paint::WinRect, hscroll: &HashMap<ViewId, f32>) -> f32 {
    let settled = hscroll.get(&win.view).filter(|_| win.wrap.is_none());
    settled.copied().unwrap_or(0.0)
}

/// How far `win`'s text is scrolled once it has settled on the primary caret
/// of `view`, from `current`. `extent_of` gives the px x and advance at a
/// byte of a line, if that has been shaped; otherwise nothing moves.
fn settled_left(
    win: &paint::WinRect,
    view: &ViewState,
    current: f32,
    extent_of: impl FnOnce(u64, &[StyledSpan], usize) -> Option<(f32, f32)>,
) -> f32 {
    let caret = view.primary_cursor().and_then(|cursor| {
        let spans = view.lines.get(&cursor.line)?;
        let text = view.line_text(cursor.line);
        let byte = paint::byte_of_char_column(&text, cursor.column);
        extent_of(cursor.line, spans, byte)
    });
    caret.map_or(current, |(x, advance)| {
        paint::settle_px(current, x, advance, win.text_w())
    })
}

/// What an assistive technology is told of `win`: its shaped `lines`, scrolled
/// `left_px`, and its panel unless a prompt covers it. `lay` says where that is
/// painted, if it is.
fn access_win(
    client: &Client,
    win: &paint::WinRect,
    view: &ViewState,
    left_px: f32,
    lines: Vec<access::AccessLine>,
    panels_show: bool,
    lay: impl FnOnce(&Panel) -> Option<paint::PaintedPanel>,
) -> access::AccessWin {
    let cursor = view.primary_cursor().filter(|_| win.focused);
    let panel = client.panel(win.view).filter(|_| panels_show);
    let painted = panel.and_then(|panel| Some((panel, lay(panel)?)));
    access::AccessWin {
        key: win.id.unwrap_or(access::FALLBACK_WIN),
        label: view_label(view).into_owned(),
        rect: win.text_rect(),
        left_px,
        focused: win.focused,
        cursor: cursor.map(|cursor| (cursor.line, cursor.column)),
        lines,
        panel: painted.map(|(panel, painted)| access::AccessPanel {
            rect: painted.rect,
            rows: panel
                .rows
                .iter()
                .map(|row| row.spans.iter().map(|s| s.text.as_str()).collect())
                .collect(),
            selected: panel.selected.map(|row| row as usize),
        }),
    }
}

/// Where a panel's anchor, a line and a char column, is in `win`, which shows
/// `rows`: the row on screen, and the px from the text's left edge when it is
/// scrolled `left`. By the shaped line in `cache`, or in cells when the line is
/// not at hand.
fn anchor_cell(
    win: &paint::WinRect,
    view: &ViewState,
    rows: &[RowRef],
    cache: &LineCache<Shaped>,
    left: f32,
    cell_w: f32,
    (line, col): (u64, u64),
) -> Option<(usize, f32)> {
    let spans = view.lines.get(&line);
    let shaped = spans.and_then(|spans| cache.get(win.view, win.wrap, line, spans));
    let (row, x) = shaped.map_or((0, col as f32 * cell_w), |buffer| {
        let byte = paint::byte_of_char_column(&view.line_text(line), col);
        paint::x_of_byte(buffer, byte)
    });
    let row = RowRef {
        line,
        row: row as u32,
    };
    let on_screen = rows.iter().position(|&shown| shown == row)?;
    Some((on_screen, x - left))
}

/// The style of the text at `byte` of a line, the default one past its end.
fn style_at(spans: &[StyledSpan], byte: usize, style_of: impl Fn(StyleId) -> Style) -> Style {
    let mut end = 0;
    let at = spans.iter().find(|span| {
        end += span.text.len();
        byte < end
    });
    at.map_or_else(Style::default, |span| style_of(span.style))
}

/// Background and decoration quads for one shaped line's spans — the style
/// lookup is a parameter so document lines resolve through the server's
/// palette and a composition-spliced line through its own side table. `fill` is
/// the style the line is filled in, whose colors its text can take. `origin` is
/// the pixel position of the line's first row: its x shifts buffer-relative
/// extents to the window's origin; the prompt path passes x 0 and offsets
/// later, after its own scroll.
#[allow(clippy::too_many_arguments)]
fn line_span_quads<'a>(
    spans: &[StyledSpan],
    style_of: impl Fn(StyleId) -> Style,
    fill: Option<&Style>,
    line: impl Into<Laid<'a>>,
    origin: (f32, f32),
    line_h: f32,
    under: &mut Vec<gfx::Quad>,
    over: &mut Vec<gfx::Quad>,
) {
    let (x_off, y) = origin;
    let line = line.into();
    let mut byte = 0usize;
    for span in spans {
        let len = span.text.len();
        let style = style_of(span.style);
        let (bg, _) = paint::resolve(&style);
        if bg.is_some() || style.underline.is_some() || style.strikethrough {
            for (row, x0, x1) in paint::span_extents(line, byte, len) {
                let (x0, x1) = (x0 + x_off, x1 + x_off);
                let y = y + row as f32 * line_h;
                if let Some(bg) = bg {
                    under.push(paint::solid(x0, y, x1 - x0, line_h, bg));
                }
                paint::decoration_quads(&style, fill, (x0, x1), y, line_h, over);
            }
        }
        byte += len;
    }
}

/// Answer a left press at pixel `at` when one of the painted `panels` is under
/// it (docs/display.org); `None` leaves the press to the text. Only a plain
/// press is reported, but a panel keeps every other one from the text too.
fn press_panel(
    client: &Client,
    panels: &[paint::PaintedPanel],
    modifiers: Modifiers,
    (px, py): (f32, f32),
) -> Option<Result<(), ClientError>> {
    let panel = paint::panel_at(panels, px, py)?;
    let cell = panel
        .cell_at(px, py)
        .filter(|_| modifiers == Modifiers::NONE);
    Some(cell.map_or(Ok(()), |(row, col)| {
        client.panel_click(
            panel.view,
            panel.serial,
            row as u32,
            u32::try_from(col).unwrap_or(u32::MAX),
        )
    }))
}

/// How long the server has to answer a close request. A further request after
/// that closes the window without it.
const CLOSE_PATIENCE: Duration = Duration::from_secs(2);

/// What a close request from the window system does.
#[derive(Debug, PartialEq, Eq)]
enum Close {
    /// Hand it to the server, which leaves or asks about unsaved text first.
    Ask,
    /// Nothing: the server has just been asked, and this may be the second
    /// half of a double click.
    Wait,
    /// Leave now, since the server does not answer.
    Leave,
}

fn on_close(asked: Option<Instant>, now: Instant) -> Close {
    match asked {
        None => Close::Ask,
        Some(asked) if now.duration_since(asked) < CLOSE_PATIENCE => Close::Wait,
        Some(_) => Close::Leave,
    }
}

impl App<'_> {
    /// Cancel every open prompt, so that the commands awaiting them resolve
    /// instead of being lost with the connection.
    fn cancel_prompts(&mut self) {
        while let Some(front) = self.prompts.pop_front() {
            let _ = self
                .client
                .respond(front.id, ClientResponse::Prompt { answer: None });
        }
    }

    /// Record a fatal error and end the loop; `run` returns it.
    fn fail(&mut self, event_loop: &ActiveEventLoop, err: GuiError) {
        log::error!("gui: {err}");
        if self.result.is_ok() {
            self.result = Err(err);
        }
        event_loop.exit();
    }

    /// A failed send to the server means the connection is gone, so end the
    /// loop. This is not an error: server-initiated shutdown races input we
    /// already sent.
    fn check_send(&mut self, event_loop: &ActiveEventLoop, result: Result<(), ClientError>) {
        if result.is_err() {
            log::info!("server connection closed");
            event_loop.exit();
        }
    }

    /// Report the drawable grid to the server: cell-quantized, status row
    /// excluded. Too-small windows report nothing (the server's last-known
    /// size stands).
    fn report_size(&mut self, event_loop: &ActiveEventLoop) {
        let Some(gfx) = self.gfx.as_ref() else { return };
        let grid = gfx
            .metrics
            .grid(gfx.config.width as f32, gfx.config.height as f32);
        if let Some((cols, rows)) = grid {
            log::debug!(
                "resize cols={cols} rows={rows} px={}x{}",
                gfx.config.width,
                gfx.config.height
            );
            let result = self.client.resize(cols, rows);
            self.check_send(event_loop, result);
        }
    }

    fn request_redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Whether the caret should be blinking right now: server-requested
    /// (`CursorStyle.blink`), animation enabled, and window focused.
    fn blink_active(&self) -> bool {
        self.options.animate
            && self.focused
            && self
                .client
                .primary_view()
                .and_then(|(id, _)| self.client.cursor_style(id))
                .is_some_and(|style| style.blink)
    }

    /// The layout's window rects in pixels. Paint, click, and wheel all
    /// resolve windows through this one call, so the three can never
    /// disagree. Empty before the first view exists.
    fn win_rects(&self) -> Vec<paint::WinRect> {
        let Some(gfx) = self.gfx.as_ref() else {
            return Vec::new();
        };
        let m = gfx.metrics;
        let height = gfx.config.height as f32;
        let layout_h = m.text_rows(height) as f32 * m.line_h;
        client_win_rects(self.client, m, gfx.config.width as f32, layout_h)
    }

    /// Do `act` with the windows and the rows their lines take, which only the
    /// font can tell. Nothing before there is a surface.
    fn with_rows<R>(
        &mut self,
        act: impl FnOnce(&Client, &[paint::WinRect], metrics::CellMetrics, RowAt<'_>) -> R,
    ) -> Option<R> {
        let wins = self.win_rects();
        let gfx = self.gfx.as_mut()?;
        let (client, m, no_prompt) = (&*self.client, gfx.metrics, self.prompts.is_empty());
        let shaper = RefCell::new(Shaper {
            client,
            gfx,
            cache: &mut self.line_cache,
            composition: self.preedit_shaped.as_ref().filter(|_| no_prompt),
        });
        Some(act(client, &wins, m, &|win, line, spans, byte| {
            shaper.borrow_mut().row_at(win, line, spans, byte)
        }))
    }

    /// Settle the windows after the messages applied since they last were, once
    /// for all of them: fitting text to a window is most of the work of a
    /// message, and only what the next frame shows is worth it. Whatever reads
    /// where a window is scrolled to comes after this.
    fn catch_up(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(before) = self.unsettled.take() {
            self.settle_windows(event_loop);
            self.slide(&before);
            self.push_access_tree();
        }
    }

    /// Fit every window to the text it is about to show (docs/display.org),
    /// before anything reads where it is scrolled to. Never waits for the
    /// server: the window is painted with what is here.
    fn settle_windows(&mut self, event_loop: &ActiveEventLoop) {
        self.shape_composition();
        let settled = self.with_rows(|client, wins, m, row_at| {
            wins.iter()
                .try_for_each(|win| settle(client, wins, win.view, m, row_at))
        });
        self.check_send(event_loop, settled.unwrap_or(Ok(())));
    }

    /// Set the windows that were scrolled since `before` sliding.
    fn slide(&mut self, before: &HashMap<ViewId, WindowBefore>) {
        if !self.options.animate {
            return;
        }
        let mut anims = std::mem::take(&mut self.scroll_anims);
        let was_active = anims.values().any(ScrollAnim::active);
        let now = Instant::now();
        self.with_rows(|client, wins, m, row_at| {
            slide_windows(client, &mut anims, before, wins, m.line_h, row_at, now);
            // Views that left the layout (window closed, view replaced) drop
            // their interpolator — and a view *new* to the layout starts at
            // rest (no before entry), so fresh splits never slide in stale.
            let live: HashSet<ViewId> = wins.iter().map(|win| win.view).collect();
            anims.retain(|view, _| live.contains(view));
        });
        if !was_active && anims.values().any(ScrollAnim::active) {
            self.last_frame = None;
        }
        self.scroll_anims = anims;
    }

    /// Composition: the caret line reshapes with the preedit spliced in at the
    /// caret byte. Events invalidate it (IME events, applied messages, and
    /// scale changes drop it), so it is rebuilt at most once per event, never
    /// per animation frame. With a prompt up the composition targets the
    /// prompt input instead.
    fn shape_composition(&mut self) {
        if self.preedit.is_none() || !self.prompts.is_empty() {
            return;
        }
        let focused = self.win_rects().into_iter().find(|win| win.focused);
        if let Some(preedit) = &self.preedit
            && let Some(gfx) = self.gfx.as_mut()
            && let Some(win) = focused
            && let Some(view) = self.client.view(win.view)
            && let Some(cursor) = view.primary_cursor()
            && self
                .preedit_shaped
                .as_ref()
                .is_none_or(|shaped| (shaped.line, shaped.wrap) != (cursor.line, win.wrap))
        {
            let text = view.line_text(cursor.line);
            let caret_byte = paint::byte_of_char_column(&text, cursor.column);
            let spans = view.lines.get(&cursor.line).map_or(&[][..], Vec::as_slice);
            let spliced = paint::splice_preedit(
                spans,
                |id| self.client.style(id),
                caret_byte,
                &preedit.text,
                preedit.cursor,
            );
            let hints = view.line_hints.get(&cursor.line).map_or(&[][..], |h| h);
            let fill = paint::fill_behind(hints, &spliced.spans, |id| spliced.style(id));
            let font = &mut gfx.grid_font();
            let style_of = |id| spliced.style(id);
            let buffer = shape_for(font, self.client, &win, &spliced.spans, fill, style_of);
            self.preedit_shaped = Some(PreeditShaped {
                line: cursor.line,
                wrap: win.wrap,
                spliced,
                buffer,
            });
        }
    }

    /// Click-to-caret, across splits: pixel → window → (line, char column)
    /// through the clicked line's shaped layout, then the wire's `Mouse`
    /// message naming the clicked window's view — focus-follows-click stays
    /// server-side Lua policy. Clicks on any status row are swallowed. A panel
    /// over the text takes the press first.
    fn click(&mut self, event_loop: &ActiveEventLoop) {
        // Modal prompt: document clicks are ignored. Composition: the spliced
        // layout's columns don't map to document columns, and winit has no
        // portable way to end a composition from the app.
        if !self.prompts.is_empty() || self.preedit.is_some() {
            return;
        }
        let Some((px, py)) = self.cursor_px else {
            return;
        };
        let at = (px as f32, py as f32);
        if let Some(result) = press_panel(self.client, &self.panels, self.modifiers, at) {
            self.check_send(event_loop, result);
            return;
        }
        let wins = self.win_rects();
        let Some(win) = paint::win_at(&wins, px as f32, py as f32).copied() else {
            return;
        };
        let rows = self.with_rows(|client, _, m, row_at| {
            let view = client.view(win.view);
            view.map(|view| rows_at_rest(client, &win, view, m, row_at))
        });
        let Some(gfx) = self.gfx.as_mut() else { return };
        let client: &Client = self.client;
        let cache = &mut self.line_cache;
        let Some((view, rows)) = client.view(win.view).zip(rows.flatten()) else {
            return;
        };
        let left = left_of(&win, &self.hscroll);
        let line_h = gfx.metrics.line_h;
        let column_at = |at: RowRef, spans: &[StyledSpan], x| {
            let fill = fill_behind(client, view, at.line, spans);
            ensure_shaped(cache, gfx, client, &win, at.line, spans, fill);
            let text = view.line_text(at.line);
            cache
                .get(win.view, win.wrap, at.line, spans)
                .map(|buffer| paint::char_column_at_x(buffer, &text, at.row as usize, x))
                .unwrap_or(0)
        };
        let Some((line, col)) = text_cell(&win, view, &rows, left, at, line_h, column_at) else {
            return;
        };
        let result = client.click(win.view, line, u32::try_from(col).unwrap_or(u32::MAX));
        self.check_send(event_loop, result);
    }

    /// Wheel scroll: accumulate fractional deltas, move the viewport by whole
    /// rows (smooth scrolling is client animation over row-quantized states).
    /// They are painted when their lines arrive, or at once in a view that
    /// wraps, which holds some already. A turn sideways does nothing.
    /// Hover-routed: the wheel scrolls the window under the pointer — falling
    /// back to the focused view when no layout is cached or the pointer sits
    /// outside every window. Focus never changes (hover ≠ click). Over a panel
    /// it scrolls nothing: the text under the pointer is covered.
    fn wheel(&mut self, event_loop: &ActiveEventLoop, delta: MouseScrollDelta) {
        let Some(line_h) = self.gfx.as_ref().map(|gfx| gfx.metrics.line_h) else {
            return;
        };
        if self
            .cursor_px
            .is_some_and(|(px, py)| paint::panel_at(&self.panels, px as f32, py as f32).is_some())
        {
            return;
        }
        let wins = self.win_rects();
        let hovered = self
            .cursor_px
            .and_then(|(px, py)| paint::win_at(&wins, px as f32, py as f32))
            .map(|win| win.view);
        let Some(target) = hovered.or_else(|| self.client.primary_view().map(|(id, _)| id)) else {
            return;
        };
        // The fractional carry belongs to the window that accumulated it.
        if self.wheel_view != Some(target) {
            self.scroll_accum = 0.0;
            self.wheel_view = Some(target);
        }
        let lines = match delta {
            MouseScrollDelta::LineDelta(_, y) => -y,
            MouseScrollDelta::PixelDelta(pos) => -(pos.y as f32) / line_h,
        };
        self.scroll_accum += lines;
        let whole = self.scroll_accum.trunc();
        if whole != 0.0 {
            self.scroll_accum -= whole;
            let (top, before) = (self.client.top_row(target), windows_now(self.client, &wins));
            let sent = self.with_rows(|client, wins, m, row_at| {
                lay_out(client, wins, target, m, row_at, |g| {
                    client.wheel(target, whole as i64, g)
                })
            });
            self.check_send(event_loop, sent.flatten().transpose().map(|_| ()));
            if self.client.top_row(target) != top {
                self.slide(&before);
                self.push_access_tree();
                self.request_redraw();
            }
        }
    }

    /// Feed one key to the front prompt (modal routing): `Pending` repaints;
    /// accept and cancel answer the server and dismiss.
    fn prompt_key(&mut self, event_loop: &ActiveEventLoop, key: &KeyEvent) {
        let Some(front) = self.prompts.front_mut() else {
            return;
        };
        let answer = match front.input.apply(key) {
            PromptOutcome::Pending => {
                self.push_access_tree();
                self.request_redraw();
                return;
            }
            PromptOutcome::Accept(text) => Some(text),
            PromptOutcome::Cancel => None,
        };
        let id = front.id;
        self.prompts.pop_front();
        // A composition targeting the prompt is discarded with it.
        self.preedit = None;
        self.preedit_shaped = None;
        let result = self.client.respond(id, ClientResponse::Prompt { answer });
        self.check_send(event_loop, result);
        self.push_access_tree();
        self.request_redraw();
    }

    /// Apply one forwarded server message and the client-side policy that
    /// goes with it: palette-redefinition cache clears, the message timer,
    /// shutdown, animation triggers, and the redraw the message implies.
    fn apply_server_message(&mut self, event_loop: &ActiveEventLoop, message: FromServer) {
        // Prompts are answered by the overlay, not `apply_message`'s decline
        // default, so intercept them before it auto-answers.
        if let FromServer::Request {
            id,
            request: ServerRequest::Prompt { message, default },
        } = message
        {
            self.close_asked = None;
            self.prompts
                .push_back(PromptOverlay::new(id, message, default.as_deref()));
            self.catch_up(event_loop);
            self.push_access_tree();
            self.request_redraw();
            return;
        }

        if let FromServer::Notification(message) = &message {
            if outdates_lines(self.client, &self.known_styles, message) {
                self.line_cache.clear();
                self.sign_cache.clear();
            }
            if let ServerNotification::StyleTable(update) = message {
                self.known_styles
                    .extend(update.entries.iter().map(|(id, _)| *id));
            }
        }

        // Scroll interpolation, per view: note where every window is before
        // applying, diff when they settle — any scroll (delta scroll, snapshot
        // re-sync, a mirror's scroll, in any window) feeds that view's
        // interpolator through this one observation point.
        let wins = if self.options.animate {
            self.win_rects()
        } else {
            Vec::new()
        };
        let now = || windows_now(self.client, &wins);
        let before = self.unsettled.get_or_insert_with(now);
        if let Some(line_h) = self.gfx.as_ref().map(|gfx| gfx.metrics.line_h) {
            let anims = &mut self.scroll_anims;
            before_message(self.client, anims, before, &wins, line_h, &message);
        }

        if let Err(err) = self.client.apply_message(message) {
            self.check_send(event_loop, Err(err));
            return;
        }
        if !self.client.is_running() {
            event_loop.exit();
            return;
        }
        // Applied state may have moved the caret line or its spans out from
        // under a live composition, which is spliced in again.
        self.preedit_shaped = None;

        // Window title: the focused view's label, deduped — `set_title` is
        // the expensive call, the derivation is a compare.
        let focused = self.client.primary_view();
        let title = focused.map(|(_, view)| format!("{} — iota", view_label(view)));
        if let Some(title) = title
            && title != self.last_title
            && let Some(window) = &self.window
        {
            window.set_title(&title);
            self.last_title = title;
        }

        // Blink phase: the caret is solid right after it moves.
        let cursor_now = self
            .client
            .primary_view()
            .and_then(|(_, view)| view.primary_cursor())
            .map(|cursor| (cursor.line, cursor.column));
        if cursor_now != self.last_primary_pos {
            self.last_primary_pos = cursor_now;
            self.blink_epoch = Instant::now();
        }

        let message_text = self.client.message();
        if message_text != self.last_message {
            self.last_message = message_text.to_owned();
            self.message_shown = (!message_text.is_empty()).then(Instant::now);
        }

        self.request_redraw();
    }

    /// Push a full AccessKit tree from the read model: visible cached lines
    /// per layout window, the primary caret as the text selection, status and
    /// prompt chrome. Applying a message triggers the push, not painting, so
    /// an off-view Wayland window, which gets no frames, still has a current
    /// tree. All assembly is inside `update_if_active`, so it costs nothing
    /// until an assistive technology activates. Shaped buffers are ensured
    /// into the same cache paint uses (one layout for paint, hit-test, caret,
    /// and the AT). Geometry is the settled grid; animation offsets never
    /// reach the AT.
    fn push_access_tree(&mut self) {
        let Some(adapter) = self.access.as_mut() else {
            return;
        };
        let Some(gfx) = self.gfx.as_mut() else {
            return;
        };
        let client: &Client = self.client;
        let cache = &mut self.line_cache;
        let prompts = &self.prompts;
        let composition = self.preedit_shaped.as_ref();
        let m = gfx.metrics;
        let width = gfx.config.width as f32;
        let height = gfx.config.height as f32;
        adapter.update_if_active(|| {
            let status_y = m.text_rows(height) as f32 * m.line_h;
            let wins = client_win_rects(client, m, width, status_y);
            let mut access_wins: Vec<access::AccessWin> = Vec::new();
            for win in &wins {
                let Some(view) = client.view(win.view) else {
                    continue;
                };
                let held = PaintedLines { view, anim: None };
                let (rows, in_sight) = {
                    let shaper = RefCell::new(Shaper {
                        client,
                        gfx,
                        cache,
                        composition: composition.filter(|_| prompts.is_empty()),
                    });
                    let row_at = |win: &paint::WinRect, line, spans: &[StyledSpan], byte| {
                        shaper.borrow_mut().row_at(win, line, spans, byte)
                    };
                    (
                        rows_at_rest(client, win, view, m, &row_at),
                        lines_in_sight(client, win, held, 0.0, m.line_h, &row_at),
                    )
                };
                let mut lines: Vec<access::AccessLine> = Vec::new();
                for LineBox { line, y, .. } in in_sight {
                    let spans = held.spans(line).unwrap_or_default();
                    let fill = fill_behind(client, view, line, spans);
                    ensure_shaped(cache, gfx, client, win, line, spans, fill);
                    let Some(buffer) = cache.get(win.view, win.wrap, line, spans) else {
                        continue;
                    };
                    let text = view.line_text(line);
                    let chars = paint::char_geometry(buffer, &text);
                    lines.push(access::AccessLine {
                        line,
                        y,
                        text,
                        chars,
                    });
                }
                let left = left_of(win, &self.hscroll);
                let no_prompt = prompts.is_empty();
                let anchor_at =
                    |line, col| anchor_cell(win, view, &rows, cache, left, m.cell_w, (line, col));
                let font = &mut gfx.grid_font();
                let lay = |panel: &Panel| lay_panel(font, client, panel, win, anchor_at);
                access_wins.push(access_win(client, win, view, left, lines, no_prompt, lay));
            }
            let status = if client.message().is_empty() {
                client.status()
            } else {
                client.message()
            };
            log::trace!(
                "access push: wins={} status={status:?} prompt={}",
                access_wins.len(),
                prompts.len(),
            );
            let prompt = prompts.front().map(|front| {
                let text = front.input.text();
                let shaped = paint::shape_plain(
                    &mut gfx.font_system,
                    gfx.family.as_deref(),
                    gfx.font_size,
                    m.line_h,
                    gfx.tab_width,
                    text,
                    gfx::DEFAULT_FG,
                );
                let chars = paint::char_geometry(&shaped, text);
                let cursor = text[..front.input.cursor().min(text.len())].chars().count();
                access::AccessPrompt {
                    message: front.message.clone(),
                    text: text.to_owned(),
                    cursor,
                    chars,
                }
            });
            access::build_tree(&access_wins, status, prompt.as_ref(), m.line_h)
        });
    }

    fn paint(&mut self) -> Result<(), GuiError> {
        // Settling can have changed the width the caret's line wraps at.
        self.shape_composition();
        let Some(gfx) = self.gfx.as_mut() else {
            return Ok(());
        };
        let client: &Client = self.client;
        let cache = &mut self.line_cache;
        let numbers = &mut self.number_cache;
        let signs = &mut self.sign_cache;

        // The animation clock: tick every live interpolator by the time since
        // the previous frame, clamped so a stall slows the animation instead
        // of making it jump; the first frame after idle ticks with dt 0.
        let frame_start = Instant::now();
        let dt = self.last_frame.map_or(Duration::ZERO, |prev| {
            (frame_start - prev).min(anim::MAX_FRAME_DT)
        });
        let mut animating = false;
        for anim in self.scroll_anims.values_mut() {
            animating |= anim.tick(dt);
        }
        self.last_frame = animating.then_some(frame_start);

        let width = gfx.config.width as f32;
        let height = gfx.config.height as f32;
        let m = gfx.metrics;
        let rows = m.text_rows(height);
        let status_y = rows as f32 * m.line_h;

        // The layout's windows in pixels — one full-area window until the
        // first `LayoutUpdate`. Nothing to paint before the first view.
        let wins = client_win_rects(client, m, width, status_y);
        if wins.is_empty() {
            return Ok(());
        }
        let offsets: Vec<f32> = wins
            .iter()
            .map(|win| {
                self.scroll_anims
                    .get(&win.view)
                    .map_or(0.0, ScrollAnim::offset)
            })
            .collect();

        // Pass 1: shape everything this frame needs (mutates the caches).
        let anims = &self.scroll_anims;
        let painted_lines = |view_id: ViewId| {
            client.view(view_id).map(|view| PaintedLines {
                view,
                anim: anims.get(&view_id),
            })
        };
        // The live composition stands in for its line, unless it is a prompt's.
        let comp: Option<(&PreeditShaped, &Preedit)> = if self.prompts.is_empty() {
            self.preedit_shaped.as_ref().zip(self.preedit.as_ref())
        } else {
            None
        };
        let mut visible: Vec<Vec<LineBox>> = Vec::with_capacity(wins.len());
        // What each row of a window shows at rest, for its panel.
        let mut at_rest: Vec<Vec<RowRef>> = Vec::with_capacity(wins.len());
        {
            let shaper = RefCell::new(Shaper {
                client,
                gfx,
                cache,
                composition: comp.map(|(shaped, _)| shaped),
            });
            let row_at = |win: &paint::WinRect, line, spans: &[StyledSpan], byte| {
                shaper.borrow_mut().row_at(win, line, spans, byte)
            };
            for (win, offset) in wins.iter().zip(&offsets) {
                let lines = painted_lines(win.view);
                visible.push(lines.map_or_else(Vec::new, |lines| {
                    lines_in_sight(client, win, lines, *offset, m.line_h, &row_at)
                }));
                let anchored = lines.filter(|_| client.panel(win.view).is_some());
                at_rest.push(anchored.map_or_else(Vec::new, |lines| {
                    rows_at_rest(client, win, lines.view, m, &row_at)
                }));
            }
        }
        for (win, win_visible) in wins.iter().zip(&visible) {
            let Some(lines) = painted_lines(win.view) else {
                continue;
            };
            for at in win_visible {
                let spans = lines.spans(at.line).unwrap_or_default();
                let style_of = |id| client.style(id);
                let fill = paint::fill_behind(lines.hints(at.line), spans, style_of);
                ensure_shaped(cache, gfx, client, win, at.line, spans, fill);
                if win.gutter_w > 0.0 {
                    if has_line_numbers(lines.view) {
                        ensure_number(numbers, gfx, win, at.line);
                    }
                    if let Some(sign) = sign_cell(lines.hints(at.line)) {
                        ensure_shaped(signs, gfx, client, win, at.line, &[sign], None);
                    }
                }
            }
        }
        // Per-window status labels: only real splits have them. They are
        // reshaped when the label text changes and dropped with the window.
        for win in &wins {
            let (Some(win_id), Some(view)) = (win.id, client.view(win.view)) else {
                continue;
            };
            if win.text_h >= win.h {
                continue;
            }
            let label = view_label(view);
            if self
                .label_cache
                .get(&win_id)
                .is_none_or(|(cached, _)| *cached != label)
            {
                let buffer = paint::shape_plain(
                    &mut gfx.font_system,
                    gfx.family.as_deref(),
                    gfx.font_size,
                    m.line_h,
                    gfx.tab_width,
                    &label,
                    gfx::DEFAULT_FG,
                );
                self.label_cache
                    .insert(win_id, (label.into_owned(), buffer));
            }
        }
        let live_ids: HashSet<u64> = wins.iter().filter_map(|win| win.id).collect();
        self.label_cache.retain(|id, _| live_ids.contains(id));
        // The status bar shows `message` when set (errors), else `status` (the
        // TUI's policy). Reshaped only when the text changes.
        let status_text = if client.message().is_empty() {
            client.status()
        } else {
            client.message()
        };
        if self
            .status_cache
            .as_ref()
            .is_none_or(|(cached, _)| cached != status_text)
        {
            let buffer = paint::shape_plain(
                &mut gfx.font_system,
                gfx.family.as_deref(),
                gfx.font_size,
                m.line_h,
                gfx.tab_width,
                status_text,
                gfx::DEFAULT_FG,
            );
            self.status_cache = Some((status_text.to_owned(), buffer));
        }
        // The front prompt's overlay layout: reshaped every paint (it is two
        // short lines, and frames are event-driven while it is up). The live
        // composition splices into the input at its caret through the same
        // splice helper the document path uses.
        let prompt_paint: Option<PromptPaint> = self.prompts.front().map(|front| {
            let (preedit_text, preedit_cursor) = match &self.preedit {
                Some(preedit) => (preedit.text.as_str(), preedit.cursor),
                // No composition: the "caret" is the splice point itself.
                None => ("", Some((0, 0))),
            };
            let base = Style {
                fg: Some(Rgb {
                    r: 0xE8,
                    g: 0xEC,
                    b: 0xF4,
                }),
                ..Style::default()
            };
            let input_spans = [StyledSpan {
                text: front.input.text().to_owned(),
                style: StyleId(0),
            }];
            let spliced = paint::splice_preedit(
                &input_spans,
                |_| base,
                front.input.cursor(),
                preedit_text,
                preedit_cursor,
            );
            let input = paint::shape_line(
                &mut gfx.font_system,
                gfx.family.as_deref(),
                gfx.font_size,
                m.line_h,
                gfx.tab_width,
                None,
                &spliced.spans,
                |id| spliced.style(id),
            );
            let msg = paint::shape_plain(
                &mut gfx.font_system,
                gfx.family.as_deref(),
                gfx.font_size,
                m.line_h,
                gfx.tab_width,
                &front.message,
                gfx::DEFAULT_FG,
            );
            let caret_x = paint::preedit_caret_byte(&spliced, preedit_text, preedit_cursor)
                .map(|byte| paint::x_of_byte(&input, byte).1);
            let msg_w = paint::line_width(&msg);
            let input_w = paint::line_width(&input);
            let pad_y = m.line_h * 0.5;
            let max_w = (width - 2.0 * m.cell_w).max(m.cell_w * 8.0).min(width);
            let min_w = (m.cell_w * 24.0).min(max_w);
            let box_w = (msg_w.max(input_w + m.cell_w) + 2.0 * m.cell_w).clamp(min_w, max_w);
            let box_h = 2.0 * m.line_h + 2.0 * pad_y;
            let box_x = ((width - box_w) * 0.5).max(0.0);
            let box_y = (height * 0.25).min((height - box_h).max(0.0));
            let msg_y = box_y + pad_y;
            let input_y = msg_y + m.line_h;
            // Scroll the input left once the caret outgrows the box, so the
            // caret (and the composition around it) stays visible.
            let inner_w = box_w - 2.0 * m.cell_w;
            let scroll = caret_x.map_or(0.0, |x| (x + m.cell_w - inner_w).max(0.0));
            let input_x = box_x + m.cell_w - scroll;
            PromptPaint {
                msg,
                input,
                spliced,
                caret_x,
                box_x,
                box_y,
                box_w,
                box_h,
                input_x,
                msg_y,
                input_y,
            }
        });

        // Horizontal scroll: each window's scroll settles on its primary
        // caret before anything paints, so the line origins, the carets, the
        // glyph areas and the click mapping all read one value this frame.
        // Lines were shaped in pass 1; a caret on a line outside the viewport
        // leaves the scroll where it was. A view that wraps has nothing to
        // scroll to.
        let hscroll = &mut self.hscroll;
        let lefts: Vec<f32> = wins
            .iter()
            .map(|win| {
                let current = left_of(win, hscroll);
                let extent_of = |line, spans: &[StyledSpan], byte| {
                    let buffer = cache.get(win.view, win.wrap, line, spans)?;
                    let advance = paint::advance_at_byte(buffer, byte).unwrap_or(m.cell_w);
                    Some((paint::x_of_byte(buffer, byte).1, advance))
                };
                let settled = client
                    .view(win.view)
                    .filter(|_| win.wrap.is_none())
                    .map_or(current, |view| settled_left(win, view, current, extent_of));
                hscroll.insert(win.view, settled);
                settled
            })
            .collect();
        let live_views: HashSet<ViewId> = wins.iter().map(|win| win.view).collect();
        hscroll.retain(|view, _| live_views.contains(view));

        // Floating panels (docs/display.org), placed against the settled
        // grid: text gliding through a scroll animation arrives under its
        // panel. A prompt is modal, so there are none while it is up. Reshaped
        // every paint, like the prompt: a page of short rows, and frames are
        // event-driven.
        let mut panels: Vec<paint::PaintedPanel> = Vec::new();
        let mut panel_quads: Vec<gfx::Quad> = Vec::new();
        let no_prompt = self.prompts.is_empty();
        for (wi, win) in wins.iter().enumerate().filter(|_| no_prompt) {
            let (Some(view), Some(panel)) = (client.view(win.view), client.panel(win.view)) else {
                continue;
            };
            // Mid-animation the anchor's line may not be on screen yet.
            if let PanelAnchor::Text { line, .. } = panel.anchor
                && let Some(spans) = view.lines.get(&line)
            {
                let fill = fill_behind(client, view, line, spans);
                ensure_shaped(cache, gfx, client, win, line, spans, fill);
            }
            let (rows, left) = (&at_rest[wi], lefts[wi]);
            let anchor_at =
                |line, col| anchor_cell(win, view, rows, cache, left, m.cell_w, (line, col));
            let font = &mut gfx.grid_font();
            let Some(panel) = lay_panel(font, client, panel, win, anchor_at) else {
                continue;
            };
            panel_quads.extend(paint::panel_quads(&panel, &panel.extents(), |id| {
                client.style(id)
            }));
            panels.push(panel);
        }

        // Pass 2: build quads and text areas over the (now immutable) caches.
        let mut under: Vec<gfx::Quad> = Vec::new();
        let mut over: Vec<gfx::Quad> = Vec::new();

        // Carets: shape from the server's per-view `CursorStyle`, position
        // through the shaped layout. Block paints under the glyphs
        // (legibility), bar/underline over. Blink skips the caret quads in
        // the hidden phase; an unfocused OS window pauses blink and halves
        // the caret alpha instead. Only the layout-focused window paints
        // carets at all.
        let cursor_style = client
            .primary_view()
            .and_then(|(id, _)| client.cursor_style(id));
        let shape = cursor_style.map_or(CursorShape::Block, |style| style.shape);
        let blink = self.options.animate && self.focused && cursor_style.is_some_and(|s| s.blink);
        let blink_elapsed = self.blink_epoch.elapsed();
        let caret_visible = !blink || anim::blink_visible(blink_elapsed);
        if blink {
            self.blink_painted_phase = anim::blink_phase(blink_elapsed);
        }
        let mut primary_caret: Option<(f32, f32, f32)> = None;
        // A block caret hides its glyph (light block, light glyph), so the
        // covered cluster is repainted in the background color on top. This is
        // the terminal's reverse-video cursor, done with paint.
        let mut caret_overlays: Vec<((f32, f32), Shaped, glyphon::TextBounds)> = Vec::new();

        for (wi, win) in wins.iter().enumerate() {
            let Some(lines) = painted_lines(win.view) else {
                continue;
            };
            let view = lines.view;
            let offset = offsets[wi];
            // Where the line's column 0 sits: the gutter's edge less the
            // scroll. Quads clip to the text's rect below; glyphs to their
            // text bounds.
            let origin_x = win.origin_x(lefts[wi]);
            let text_bottom = win.y + win.text_h;
            let hinted = visible[wi].iter().map(|at| (*at, lines.hints(at.line)));
            let fill_style = |line| fill_of(lines.hints(line)).map(|id| client.style(id));
            under.extend(paint::fill_quads(
                win,
                hinted,
                |id| client.style(id),
                m.line_h,
            ));
            let mut w_under: Vec<gfx::Quad> = Vec::new();
            let mut w_over: Vec<gfx::Quad> = Vec::new();

            for at in &visible[wi] {
                let fill = fill_style(at.line);
                // The composition line's quads come from the spliced spans and
                // their side table. That includes the preedit backdrop and
                // underline, which are ordinary span styling there.
                if let Some((shaped, _)) = comp
                    && shaped.is_in(win, at.line)
                {
                    line_span_quads(
                        &shaped.spliced.spans,
                        |id| shaped.spliced.style(id),
                        fill.as_ref(),
                        &shaped.buffer,
                        (origin_x, at.y),
                        m.line_h,
                        &mut w_under,
                        &mut w_over,
                    );
                    continue;
                }
                let Some(spans) = lines.spans(at.line) else {
                    continue;
                };
                let Some(buffer) = cache.get(win.view, win.wrap, at.line, spans) else {
                    continue;
                };
                line_span_quads(
                    spans,
                    |id| client.style(id),
                    fill.as_ref(),
                    buffer,
                    (origin_x, at.y),
                    m.line_h,
                    &mut w_under,
                    &mut w_over,
                );
            }

            if win.focused {
                for cursor in &view.cursors {
                    let in_sight = &visible[wi];
                    let line_y = match in_sight.binary_search_by_key(&cursor.line, |at| at.line) {
                        Ok(at) => in_sight[at].y,
                        // A line that has not arrived still has its row, unless
                        // the lines above it could be any number of rows.
                        Err(_) if win.wrap.is_none() => {
                            let row = i128::from(cursor.line) - i128::from(win.first.line);
                            win.y + row as f32 * m.line_h + offset
                        }
                        Err(_) => continue,
                    };
                    let text = view.line_text(cursor.line);
                    let byte = paint::byte_of_char_column(&text, cursor.column);
                    // Composition line: positions resolve through the spliced
                    // layout. The primary caret *is* the composition caret: a
                    // solid bar at the preedit cursor, with shape and blink
                    // suppressed. Block cluster overlays are skipped (the
                    // spliced text is not the document text). Secondary carets
                    // shift past the splice point.
                    let composed = comp.filter(|(shaped, _)| shaped.is_in(win, cursor.line));
                    let spans = view.lines.get(&cursor.line);
                    let (at, shape, shown) = if let Some((shaped, preedit)) = composed {
                        let (byte, shape, shown) = if cursor.primary {
                            let caret = paint::preedit_caret_byte(
                                &shaped.spliced,
                                &preedit.text,
                                preedit.cursor,
                            );
                            let start = shaped.spliced.preedit_start;
                            (caret.unwrap_or(start), CursorShape::Bar, caret.is_some())
                        } else {
                            (shaped.spliced.map_byte(byte), shape, caret_visible)
                        };
                        (Some((&shaped.buffer, byte)), shape, shown)
                    } else {
                        let line =
                            spans.and_then(|s| cache.get(win.view, win.wrap, cursor.line, s));
                        (line.map(|line| (line, byte)), shape, caret_visible)
                    };
                    let (row, x, advance) =
                        paint::caret_extent(win, lefts[wi], shape, at, cursor.column, m);
                    // Mid-animation a caret can sit on a row above the
                    // viewport top, partially visible at the edge.
                    let y = line_y + row as f32 * m.line_h;
                    if y + m.line_h <= win.y || y >= text_bottom {
                        continue;
                    }
                    if cursor.primary {
                        primary_caret = Some((x, y, advance));
                    }
                    if !shown {
                        continue;
                    }
                    let alpha = if cursor.primary { 0.9 } else { 0.5 };
                    let alpha = if self.focused || (cursor.primary && composed.is_some()) {
                        alpha
                    } else {
                        alpha * 0.5
                    };
                    let style = at.map_or_else(Style::default, |(_, byte)| match composed {
                        Some((shaped, _)) => {
                            let spliced = &shaped.spliced;
                            style_at(&spliced.spans, byte, |id| spliced.style(id))
                        }
                        None => style_at(spans.map_or(&[], |s| s), byte, |id| client.style(id)),
                    });
                    let (color, glyph_color) =
                        paint::caret_colors(&style, fill_style(cursor.line).as_ref());
                    let quad = paint::caret_quad(shape, x, y, advance, m.line_h, color, alpha);
                    match shape {
                        CursorShape::Block => {
                            w_under.push(quad);
                            let covered = at.filter(|_| composed.is_none());
                            if let Some((line, byte)) = covered
                                && let Some((start, end, glyph_x)) =
                                    paint::cluster_under_caret(line, byte, x - origin_x)
                            {
                                let glyph = &text[start..end];
                                let overlay = match line {
                                    Shaped::Text(_) => Shaped::Text(paint::shape_plain(
                                        &mut gfx.font_system,
                                        gfx.family.as_deref(),
                                        gfx.font_size,
                                        m.line_h,
                                        gfx.tab_width,
                                        glyph,
                                        paint::glyph_color(glyph_color),
                                    )),
                                    Shaped::Grid(_) => Shaped::Grid(grid::lay_covered(
                                        &mut gfx.grid_font(),
                                        glyph,
                                        &style,
                                        glyph_color,
                                    )),
                                };
                                let left = origin_x + glyph_x;
                                let bounds = win.caret_bounds((x, y), advance, m.line_h);
                                caret_overlays.push(((left, y), overlay, bounds));
                            }
                        }
                        CursorShape::Bar | CursorShape::Underline => w_over.push(quad),
                    }
                }
            }

            // Window content clips to the window's text rect: quads riding
            // an animation offset must not bleed into a neighboring split or
            // any status row, nor scrolled ones into the gutter (glyphs are
            // clipped by their `TextBounds`).
            under.extend(w_under.into_iter().filter_map(|q| win.clip_to_text(q)));
            over.extend(w_over.into_iter().filter_map(|q| win.clip_to_text(q)));

            let mut g_under: Vec<gfx::Quad> = Vec::new();
            let mut g_over: Vec<gfx::Quad> = Vec::new();
            if win.gutter_w > 0.0 {
                for at in &visible[wi] {
                    if let Some(sign) = sign_cell(lines.hints(at.line)) {
                        let style = client.style(sign.style);
                        paint::sign_quads(win, at.y, m, &style, &mut g_under, &mut g_over);
                    }
                }
            }
            under.extend(g_under.into_iter().filter_map(|q| win.clip_to_gutter(q)));
            over.extend(g_over.into_iter().filter_map(|q| win.clip_to_gutter(q)));

            // Per-window status row: only real splits have one; the focused
            // window's is set off (the TUI's reversed video, done with
            // color).
            if win.text_h < win.h {
                let bg = if win.focused {
                    WIN_STATUS_FOCUSED_BG
                } else {
                    STATUS_BG
                };
                under.push(paint::solid(
                    win.x,
                    text_bottom,
                    win.edge - win.x,
                    win.h - win.text_h,
                    bg,
                ));
            }
        }

        // Status bar: the reserved bottom row (chrome the server never paints).
        under.push(paint::solid(
            0.0,
            status_y,
            width,
            height - status_y,
            STATUS_BG,
        ));

        // Panels: after everything already in `over`, so they cover the
        // carets and decorations beneath, and in the over-text range, so they
        // cover the glyphs. Their own rows render in the overlay text pass,
        // above these quads.
        over.append(&mut panel_quads);

        // Prompt overlay quads: pushed after everything already in `over`, so
        // the modal draws above carets and decorations; its glyphs render in
        // the overlay text pass, above these quads. A dim backdrop makes the
        // modal claim on input visible.
        if let Some(pp) = &prompt_paint {
            over.push(gfx::Quad {
                pos: [0.0, 0.0],
                size: [width, height],
                color: [0.0, 0.0, 0.0, 0.35],
            });
            over.push(paint::solid(
                pp.box_x - 1.0,
                pp.box_y - 1.0,
                pp.box_w + 2.0,
                pp.box_h + 2.0,
                PROMPT_BORDER,
            ));
            over.push(paint::solid(
                pp.box_x, pp.box_y, pp.box_w, pp.box_h, PROMPT_BG,
            ));
            let inner_left = pp.box_x + m.cell_w;
            let inner_right = pp.box_x + pp.box_w - m.cell_w;
            // The input row's own quads — the composition backdrop/underline
            // from the spliced spans, then the caret bar — offset to the
            // (possibly scrolled) input origin and clipped to the box.
            let mut input_under: Vec<gfx::Quad> = Vec::new();
            let mut input_over: Vec<gfx::Quad> = Vec::new();
            line_span_quads(
                &pp.spliced.spans,
                |id| pp.spliced.style(id),
                None,
                &pp.input,
                (0.0, pp.input_y),
                m.line_h,
                &mut input_under,
                &mut input_over,
            );
            if let Some(caret_x) = pp.caret_x {
                input_over.push(paint::caret_quad(
                    CursorShape::Bar,
                    caret_x,
                    pp.input_y,
                    m.cell_w,
                    m.line_h,
                    paint::default_color(None),
                    0.95,
                ));
            }
            for mut quad in input_under.into_iter().chain(input_over) {
                quad.pos[0] += pp.input_x;
                if let Some(clipped) = paint::clip_quad_h(quad, inner_left, inner_right) {
                    over.push(clipped);
                }
            }
        }

        let mut text_areas: Vec<glyphon::TextArea> = Vec::new();
        let chrome_bounds = |y: f32| glyphon::TextBounds {
            left: 0,
            top: y as i32,
            right: width as i32,
            bottom: ((y + m.line_h).min(height)) as i32,
        };
        // Document glyphs clip to their window's text rect. An edge line
        // sliding through mid-animation must not paint into a neighbor or a
        // status row, and a line longer than a vertical split is trimmed at
        // the split boundary. Chrome itself clips at the window edge.
        for (wi, win) in wins.iter().enumerate() {
            let Some(lines) = painted_lines(win.view) else {
                continue;
            };
            let origin_x = win.origin_x(lefts[wi]);
            let win_right = win.x + win.w;
            let text_bottom = win.y + win.text_h;
            // The gutter's glyphs stand on their lines' first rows, so the
            // numbers move with the text through a scroll animation and stay put
            // when it scrolls sideways.
            let sign_x = win.text_x() - m.cell_w;
            let gutter_rows = visible[wi]
                .iter()
                .filter(|at| win.gutter_w > 0.0 && at.y + m.line_h > win.y);
            for &LineBox { line, y, .. } in gutter_rows {
                if let Some(number) = numbers.get(win.view, win.wrap, line, &[])
                    && let Some(left) = paint::number_x(win, m, paint::line_width(number))
                {
                    text_areas.push(glyphon::TextArea {
                        buffer: number,
                        left,
                        top: y,
                        scale: 1.0,
                        bounds: win.row_bounds(win.x, sign_x.ceil(), y, m.line_h),
                        default_color: GUTTER_FG,
                        custom_glyphs: &[],
                    });
                }
                let sign = sign_cell(lines.hints(line));
                if let Some(sign) =
                    sign.and_then(|sign| signs.get(win.view, win.wrap, line, &[sign]))
                {
                    let bounds = win.row_bounds(sign_x, win.text_x().round(), y, m.line_h);
                    sign.draw((sign_x, y), bounds, gfx::DEFAULT_FG, &mut text_areas);
                }
            }
            for at in &visible[wi] {
                let line = if let Some((shaped, _)) = comp
                    && shaped.is_in(win, at.line)
                {
                    Some(&shaped.buffer)
                } else {
                    lines
                        .spans(at.line)
                        .and_then(|s| cache.get(win.view, win.wrap, at.line, s))
                };
                let Some(line) = line else {
                    continue;
                };
                let fill = fill_of(lines.hints(at.line)).map(|id| client.style(id));
                line.draw(
                    (origin_x, at.y),
                    win.text_bounds(at.y, at.height(m.line_h)),
                    paint::glyph_color(paint::default_color(fill.as_ref())),
                    &mut text_areas,
                );
            }
            // The window's status label, over its row quad.
            if win.text_h < win.h
                && let Some(win_id) = win.id
                && let Some((_, buffer)) = self.label_cache.get(&win_id)
            {
                text_areas.push(glyphon::TextArea {
                    buffer,
                    left: win.x + m.cell_w * 0.5,
                    top: text_bottom,
                    scale: 1.0,
                    bounds: glyphon::TextBounds {
                        left: win.x as i32,
                        top: text_bottom as i32,
                        right: win_right as i32,
                        bottom: (win.y + win.h) as i32,
                    },
                    default_color: gfx::DEFAULT_FG,
                    custom_glyphs: &[],
                });
            }
        }
        for (at, glyph, bounds) in &caret_overlays {
            glyph.draw(*at, *bounds, gfx::BG_SRGB, &mut text_areas);
        }
        if let Some((_, buffer)) = &self.status_cache {
            text_areas.push(glyphon::TextArea {
                buffer,
                left: m.cell_w * 0.5,
                top: status_y,
                scale: 1.0,
                bounds: chrome_bounds(status_y),
                default_color: gfx::DEFAULT_FG,
                custom_glyphs: &[],
            });
        }
        // Overlay glyphs: the panels' rows and the prompt's message and input
        // rows render through the second text renderer, above the over-text
        // quads that painted their boxes.
        let mut overlay_areas: Vec<glyphon::TextArea> = Vec::new();
        for panel in &panels {
            let [x, y, w, _] = panel.rect;
            for (r, (row, buffer)) in panel.rows.iter().zip(&panel.buffers).enumerate() {
                let top = y + r as f32 * m.line_h;
                let fill = fill_of(&row.hints).map(|id| client.style(id));
                overlay_areas.push(glyphon::TextArea {
                    buffer,
                    left: panel.text_x,
                    top,
                    scale: 1.0,
                    bounds: glyphon::TextBounds {
                        left: x as i32,
                        top: top as i32,
                        right: (x + w).ceil() as i32,
                        bottom: (top + m.line_h) as i32,
                    },
                    default_color: paint::glyph_color(paint::default_color(fill.as_ref())),
                    custom_glyphs: &[],
                });
            }
        }
        if let Some(pp) = &prompt_paint {
            let inner_left = pp.box_x + m.cell_w;
            let inner_right = pp.box_x + pp.box_w - m.cell_w;
            let box_bounds = |y: f32| glyphon::TextBounds {
                left: inner_left as i32,
                top: y as i32,
                right: inner_right as i32,
                bottom: (y + m.line_h) as i32,
            };
            overlay_areas.push(glyphon::TextArea {
                buffer: &pp.msg,
                left: inner_left,
                top: pp.msg_y,
                scale: 1.0,
                bounds: box_bounds(pp.msg_y),
                default_color: gfx::DEFAULT_FG,
                custom_glyphs: &[],
            });
            overlay_areas.push(glyphon::TextArea {
                buffer: &pp.input,
                left: pp.input_x,
                top: pp.input_y,
                scale: 1.0,
                bounds: box_bounds(pp.input_y),
                default_color: gfx::DEFAULT_FG,
                custom_glyphs: &[],
            });
        }

        // Candidate-window positioning: the composition caret's rect — the
        // prompt input's when one is up, else the document caret's — sent
        // only when it changes, so animation frames don't spam the window
        // system. Sent outside composition too: the IME needs the rect
        // *before* the first preedit to open in the right place.
        let ime_target = match &prompt_paint {
            Some(pp) => Some(match pp.caret_x {
                Some(caret_x) => (pp.input_x + caret_x, pp.input_y, m.cell_w),
                None => (pp.box_x + m.cell_w, pp.input_y, m.cell_w),
            }),
            None => primary_caret,
        };
        if let Some((x, y, w)) = ime_target {
            let rect = paint::ime_area(x, y, w, m.line_h);
            if self.ime_rect != Some(rect)
                && let Some(window) = &self.window
            {
                self.ime_rect = Some(rect);
                window.set_ime_cursor_area(
                    PhysicalPosition::new(rect.0, rect.1),
                    PhysicalSize::new(rect.2, rect.3),
                );
            }
        }

        let split = under.len();
        let mut quads = under;
        quads.append(&mut over);
        gfx.quads
            .upload(&gfx.device, &gfx.queue, &quads, width, height);
        gfx.viewport.update(
            &gfx.queue,
            glyphon::Resolution {
                width: gfx.config.width,
                height: gfx.config.height,
            },
        );
        gfx.text_renderer.prepare(
            &gfx.device,
            &gfx.queue,
            &mut gfx.font_system,
            &mut gfx.atlas,
            &gfx.viewport,
            text_areas,
            &mut gfx.swash_cache,
        )?;
        gfx.overlay_text.prepare(
            &gfx.device,
            &gfx.queue,
            &mut gfx.font_system,
            &mut gfx.atlas,
            &gfx.viewport,
            overlay_areas,
            &mut gfx.swash_cache,
        )?;
        let prep_done = Instant::now();

        let frame = match gfx.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => frame,
            // A suboptimal acquire is a *success* with a usable texture; the
            // swapchain only mismatches some surface property. A surface can
            // report it on every frame, so treating it as a failure freezes
            // the window at its last presented frame while the loop keeps
            // running. Present as-is: the config already tracks the latest
            // size, so an immediate reconfigure could churn the swapchain
            // every frame without clearing the report; resizes reconfigure
            // separately.
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                log::trace!("suboptimal surface acquire; presenting anyway");
                frame
            }
            // The window is hidden, for as long as the user leaves it so. Asking
            // again would spin; `WindowEvent::Occluded(false)` redraws. Only
            // wgpu's Metal backend reports this, from the same window state
            // that winit's event comes from.
            wgpu::CurrentSurfaceTexture::Occluded => {
                log::debug!("surface acquire: the window is hidden, frame skipped");
                return Ok(());
            }
            // Transient: skip, but ask for another redraw. This one was
            // content-driven, so waiting for the window system to volunteer
            // a frame would leave applied state off-screen.
            state @ wgpu::CurrentSurfaceTexture::Timeout => {
                log::debug!("surface acquire {state:?}: frame skipped");
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                return Ok(());
            }
            // The surface needs reconfiguring before another acquire can
            // succeed; without this, an Outdated report that no winit resize
            // accompanies would never clear. niri with NVIDIA sends such a
            // report when it tiles a new window.
            state @ (wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost) => {
                log::debug!("surface acquire {state:?}: reconfiguring, frame skipped");
                gfx.reconfigure();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                return Ok(());
            }
            // A programming error caught by validation: log an error, but do
            // not re-request, which would busy-spin on a permanent failure.
            // The next applied state change requests a redraw on its own.
            wgpu::CurrentSurfaceTexture::Validation => {
                log::error!("surface acquire validation error: frame skipped");
                return Ok(());
            }
        };
        let acquired = Instant::now();
        let target = frame.texture.create_view(&Default::default());
        let mut encoder = gfx.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(gfx::BG),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                ..Default::default()
            });
            pass.set_pipeline(&gfx.quads.pipeline);
            pass.set_bind_group(0, &gfx.quads.bind_group, &[]);
            pass.set_vertex_buffer(0, gfx.quads.instances.slice(..));
            pass.draw(0..4, 0..split as u32);
            gfx.text_renderer
                .render(&gfx.atlas, &gfx.viewport, &mut pass)?;
            // glyphon's render binds its own pipeline and vertex buffer and
            // restores nothing, so the quad state must be re-set for every
            // quad draw that follows a text draw. Without this, the over-text
            // range draws a slice of glyphon's glyph vertices instead, and
            // that can show nothing at all, so the mistake is easy to miss.
            pass.set_pipeline(&gfx.quads.pipeline);
            pass.set_bind_group(0, &gfx.quads.bind_group, &[]);
            pass.set_vertex_buffer(0, gfx.quads.instances.slice(..));
            pass.draw(0..4, split as u32..quads.len() as u32);
            gfx.overlay_text
                .render(&gfx.atlas, &gfx.viewport, &mut pass)?;
        }
        gfx.queue.submit([encoder.finish()]);
        gfx.queue.present(frame);

        self.stats.record(
            frame_start,
            prep_done - frame_start,
            acquired - prep_done,
            animating,
        );
        // Redraw-after-present: while the interpolator is live, the next
        // frame is requested here and `Fifo` backpressure on the surface paces
        // it. No timer cadence.
        if animating && let Some(window) = &self.window {
            window.request_redraw();
        }

        let anchors: Vec<(ViewId, Option<u32>, u64)> = wins
            .iter()
            .map(|win| (win.view, win.wrap, win.first.line))
            .collect();
        numbers.evict_distant(&anchors, rows);
        for cache in [cache, signs] {
            cache.evict_distant(&anchors, rows);
        }
        gfx.clusters.trim();
        self.panels = panels;
        Ok(())
    }
}

impl ApplicationHandler<UserEvent> for App<'_> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        // Created hidden: the AccessKit adapter must exist before the
        // window is first visible (upstream panics otherwise).
        let attributes = Window::default_attributes()
            .with_title("iota")
            .with_inner_size(LogicalSize::new(1200.0, 800.0))
            .with_visible(false);
        // Winit keeps one name for both backends, so setting it through the
        // Wayland trait covers X11 too.
        #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
        let attributes = winit::platform::wayland::WindowAttributesExtWayland::with_name(
            attributes, APP_ID, "iota",
        );
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(err) => return self.fail(event_loop, err.into()),
        };
        let adapter = accesskit_winit::Adapter::with_event_loop_proxy(
            event_loop,
            &window,
            self.proxy.clone(),
        );
        window.set_ime_allowed(true);
        match Gfx::new(
            window.clone(),
            self.options.font_family.clone(),
            self.options.font_size,
            self.options.tab_width,
        ) {
            Ok(gfx) => self.gfx = Some(gfx),
            Err(err) => return self.fail(event_loop, err),
        }
        self.access = Some(adapter);
        window.set_visible(true);
        self.window = Some(window);
        self.report_size(event_loop);
        self.request_redraw();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        self.catch_up(event_loop);
        // The AccessKit adapter must see every window event before the app
        // handles it (its documented contract; it tracks focus and window
        // geometry for the AT-SPI side from these).
        if let (Some(adapter), Some(window)) = (self.access.as_mut(), self.window.as_ref()) {
            adapter.process_event(window, &event);
        }
        match event {
            WindowEvent::CloseRequested => {
                let now = Instant::now();
                match on_close(self.close_asked, now) {
                    Close::Ask => {
                        self.cancel_prompts();
                        self.close_asked = Some(now);
                        let result = self.client.execute_command("client-close", Vec::new());
                        self.check_send(event_loop, result);
                        self.push_access_tree();
                        self.request_redraw();
                    }
                    Close::Wait => {}
                    Close::Leave => {
                        log::warn!("the server did not answer; closing the window without it");
                        self.cancel_prompts();
                        event_loop.exit();
                    }
                }
            }
            WindowEvent::Resized(size) => {
                if let Some(gfx) = self.gfx.as_mut() {
                    gfx.resize(size.width, size.height);
                }
                // The shaped lines stay: those that wrap are kept by width, and
                // settling shapes them for the one the window has. Live scroll
                // animations snap: their offsets were computed against the
                // old geometry.
                self.scroll_anims.clear();
                self.last_frame = None;
                self.report_size(event_loop);
                self.settle_windows(event_loop);
                self.push_access_tree();
                self.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                // Re-derive physical font size and metrics, reconfigure the
                // surface from the window's actual inner size *now*, then drop
                // everything shaped or positioned at the old scale. The
                // reconfigure cannot wait for the follow-up `Resized`, which
                // isn't ordered ahead of the grid re-report below, and
                // reporting the old physical size against the new metrics
                // computes a wrong grid.
                let size = self.window.as_ref().map(|window| window.inner_size());
                if let Some(gfx) = self.gfx.as_mut() {
                    if let Err(err) = gfx.rescale(scale_factor as f32) {
                        return self.fail(event_loop, err);
                    }
                    if let Some(size) = size {
                        gfx.resize(size.width, size.height);
                    }
                }
                self.line_cache.clear();
                self.number_cache.clear();
                self.sign_cache.clear();
                self.status_cache = None;
                self.label_cache.clear();
                self.preedit_shaped = None;
                self.ime_rect = None;
                self.scroll_anims.clear();
                self.last_frame = None;
                self.report_size(event_loop);
                self.settle_windows(event_loop);
                self.push_access_tree();
                self.request_redraw();
            }
            WindowEvent::Occluded(false) => {
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                if focused {
                    // The caret comes back solid; blink restarts from here.
                    self.blink_epoch = Instant::now();
                }
                self.request_redraw();
            }
            WindowEvent::ModifiersChanged(mods) => {
                let state = mods.state();
                self.modifiers = Modifiers {
                    ctrl: state.control_key(),
                    alt: state.alt_key(),
                    shift: state.shift_key(),
                    meta: state.super_key(),
                };
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                // Quit is a server command like everything else: C-q reaches
                // the package keymap, the server replies `Shutdown`, and the
                // forwarded message ends the loop. No local intercept.
                log::trace!(
                    "key {:?} {:?} synthetic={is_synthetic}",
                    event.logical_key,
                    event.state,
                );
                if event.state == ElementState::Pressed
                    && let Some(protocol_key) = key::to_protocol(&event.logical_key, self.modifiers)
                {
                    self.close_asked = None;
                    // Modal routing: a live prompt takes the keyboard.
                    if self.prompts.is_empty() {
                        let result = self.client.send_key(protocol_key);
                        self.check_send(event_loop, result);
                    } else {
                        self.prompt_key(event_loop, &protocol_key);
                    }
                }
            }
            WindowEvent::Ime(ime) => match ime {
                Ime::Preedit(text, cursor) => {
                    log::trace!("ime preedit {text:?} cursor={cursor:?}");
                    self.preedit = (!text.is_empty()).then_some(Preedit { text, cursor });
                    self.preedit_shaped = None;
                    // The composition can take another row, and its caret with it.
                    self.settle_windows(event_loop);
                    self.request_redraw();
                }
                Ime::Commit(text) => {
                    log::trace!("ime commit {text:?}");
                    // The composed string commits through the existing
                    // TextInput path; the server never learns a composition
                    // existed. A live prompt takes the commit, as it does the
                    // keyboard.
                    self.preedit = None;
                    self.preedit_shaped = None;
                    self.close_asked = None;
                    match self.prompts.front_mut() {
                        Some(front) => {
                            front.input.insert(&text);
                            // Prompt-local state change: no server echo will
                            // arrive to refresh the tree.
                            self.push_access_tree();
                        }
                        None => {
                            let result = self.client.send_text(text);
                            self.check_send(event_loop, result);
                        }
                    }
                    self.request_redraw();
                }
                Ime::Disabled => {
                    log::trace!("ime disabled");
                    // The platform ended the composition (focus moved, IME
                    // switched off): drop the uncommitted preedit.
                    self.preedit = None;
                    self.preedit_shaped = None;
                    self.request_redraw();
                }
                Ime::Enabled => log::trace!("ime enabled"),
            },
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_px = Some((position.x, position.y));
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => self.click(event_loop),
            WindowEvent::MouseWheel { delta, .. } => self.wheel(event_loop, delta),
            WindowEvent::RedrawRequested => {
                self.settle_windows(event_loop);
                if let Err(err) = self.paint() {
                    self.fail(event_loop, err);
                }
            }
            _ => {}
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Server(message) => {
                log::trace!("server message forwarded to loop");
                self.apply_server_message(event_loop, *message);
            }
            UserEvent::Disconnected => {
                log::info!("server connection closed");
                event_loop.exit();
            }
            UserEvent::Access(event) => match event.window_event {
                accesskit_winit::WindowEvent::InitialTreeRequested => {
                    log::debug!("access: initial tree requested");
                    self.catch_up(event_loop);
                    self.push_access_tree();
                }
                accesskit_winit::WindowEvent::ActionRequested(request) => {
                    // The tree is read-only. Ignoring unsupported actions
                    // follows the trait's own contract.
                    log::trace!("access action ignored: {request:?}");
                }
                accesskit_winit::WindowEvent::AccessibilityDeactivated => {
                    log::debug!("access: deactivated");
                }
            },
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.catch_up(event_loop);

        // The discrete deadlines, message timeout and blink flips, merge into
        // one `WaitUntil`, so the loop sleeps to the nearest deadline, or
        // forever when nothing is timed. An expired deadline is detected by
        // state comparison, never by which timer fired, so spurious wakes are
        // harmless. Continuous animation frames are *not* scheduled here;
        // redraw-after-present paces those.
        let mut next: Option<Instant> = None;

        match self.message_shown {
            Some(since) if since.elapsed() >= MESSAGE_TIMEOUT => {
                self.message_shown = None;
                self.last_message.clear();
                self.client.clear_message();
                // The status label changed back from the message text.
                self.push_access_tree();
                self.request_redraw();
            }
            Some(since) => next = Some(since + MESSAGE_TIMEOUT),
            None => {}
        }

        if self.blink_active() {
            let elapsed = self.blink_epoch.elapsed();
            if anim::blink_phase(elapsed) != self.blink_painted_phase {
                self.request_redraw();
            } else {
                let flip = Instant::now() + anim::blink_next_flip(elapsed);
                next = Some(next.map_or(flip, |deadline| deadline.min(flip)));
            }
        }

        event_loop.set_control_flow(match next {
            Some(deadline) => ControlFlow::WaitUntil(deadline),
            None => ControlFlow::Wait,
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use iota_client::gallery;
    use iota_protocol::{
        ClientNotification, FromClient, HelloResult, MouseKind, PROTOCOL_VERSION, Place, RequestId,
        ServerResponse, ServerTransport, StyleTableUpdate, ViewInfo, in_process,
    };

    const M: metrics::CellMetrics = metrics::CellMetrics {
        cell_w: 10.0,
        line_h: 20.0,
    };

    /// A client showing the gallery with line numbers, and the server end,
    /// which holds nothing the client has sent since.
    fn gallery_client() -> (Client, ServerTransport) {
        client_showing(gallery::numbered_messages())
    }

    fn client_showing(messages: Vec<ServerNotification>) -> (Client, ServerTransport) {
        let (client_t, server_t) = in_process();
        server_t
            .send(FromServer::Response {
                id: RequestId(0),
                result: Ok(ServerResponse::Hello(HelloResult {
                    server_name: "test".to_owned(),
                    version: PROTOCOL_VERSION,
                })),
            })
            .unwrap();
        for message in messages {
            server_t.send(FromServer::Notification(message)).unwrap();
        }
        let mut client = Client::connect(client_t, "test").unwrap();
        client.drain().unwrap();
        // The handshake's `Hello`.
        server_t.try_recv().unwrap();
        (client, server_t)
    }

    /// What answers a [`RowAt`] where nothing wraps.
    fn one_row(_: &paint::WinRect, _: u64, _: &[StyledSpan], _: usize) -> u32 {
        0
    }

    /// The gallery's window, in cells of 10 by 20 px.
    fn gallery_win(client: &Client) -> paint::WinRect {
        client_win_rects(client, M, 800.0, 240.0)[0]
    }

    /// The gallery's panel as a frame paints it, its rows shaped by `shape`.
    fn painted(
        client: &Client,
        shape: impl FnMut(&PanelRow) -> glyphon::Buffer,
    ) -> paint::PaintedPanel {
        let win = gallery_win(client);
        let panel = client.panel(gallery::VIEW).unwrap();
        paint::PaintedPanel::lay_out(panel, &win, M, in_cells, shape).unwrap()
    }

    /// Every line at one row and every column in one cell, from line 0 on.
    fn in_cells(line: u64, col: u64) -> Option<(usize, f32)> {
        Some((line as usize, col as f32 * M.cell_w))
    }

    /// A row nothing has been shaped for: every click on it is past its text.
    fn unshaped(_: &PanelRow) -> glyphon::Buffer {
        glyphon::Buffer::new_empty(glyphon::Metrics::new(16.0, M.line_h))
    }

    fn sent(server: &ServerTransport) -> Option<(ViewId, u64, u32, u32)> {
        match server.try_recv().unwrap()? {
            FromClient::Notification(ClientNotification::PanelClick {
                view,
                serial,
                row,
                col,
                kind: MouseKind::Press(iota_protocol::MouseButton::Left),
                modifiers: Modifiers::NONE,
            }) => Some((view, serial, row, col)),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_close_request_is_asked_once_and_forced_only_when_unanswered() {
        let asked = Instant::now();
        let after = |ms| on_close(Some(asked), asked + Duration::from_millis(ms));
        assert_eq!(on_close(None, asked), Close::Ask);
        assert_eq!(after(200), Close::Wait, "a double click");
        assert_eq!(after(2000), Close::Leave);
    }

    #[test]
    fn a_cell_grid_and_a_changed_color_outdate_shaped_lines() {
        let (client, _server) = gallery_client();
        let known = HashSet::from([StyleId(1)]);
        let outdates = |message| outdates_lines(&client, &known, &message);
        let info = |view, hints: &[ViewHint]| {
            outdates(ServerNotification::ViewInfo(ViewInfo {
                view,
                path: None,
                name: None,
                hints: hints.to_vec(),
            }))
        };
        assert!(info(gallery::VIEW, &[ViewHint::CellGrid]));
        assert!(!info(gallery::VIEW, &[ViewHint::NoLineNumbers]));
        assert!(!info(ViewId(9), &[ViewHint::CellGrid]), "nothing shaped");
        let table = |id, style| {
            let entries = vec![(StyleId(id), style)];
            outdates(ServerNotification::StyleTable(StyleTableUpdate { entries }))
        };
        assert!(table(1, Style::default()));
        assert!(!table(1, client.style(StyleId(1))));
        assert!(!table(99, client.style(StyleId(1))), "not one of them yet");
    }

    #[test]
    fn a_click_in_the_gutter_is_column_zero() {
        let (client, _server) = gallery_client();
        let win = gallery_win(&client);
        assert_eq!(win.gutter_w, 40.0);
        let view = client.view(gallery::VIEW).unwrap();
        let rows = rows_at_rest(&client, &win, view, M, &one_row);
        let cell = |left, at| {
            let mono = |_, _: &[StyledSpan], x: f32| (x / M.cell_w) as u64;
            text_cell(&win, view, &rows, left, at, M.line_h, mono)
        };
        for left in [0.0, 200.0] {
            assert_eq!(cell(left, (0.0, 50.0)), Some((2, 0)));
            assert_eq!(cell(left, (39.9, 50.0)), Some((2, 0)));
        }
        assert_eq!(cell(0.0, (40.0, 50.0)), Some((2, 0)));
        assert_eq!(cell(0.0, (55.0, 50.0)), Some((2, 1)));
        assert_eq!(cell(200.0, (40.0, 50.0)), Some((2, 20)));
        // Below the window's text there is its status row or nothing.
        assert_eq!(cell(0.0, (55.0, 240.0)), None);
    }

    /// The window is not laid out for lines it does not have: its text, a click
    /// in it and its panel stay where they are until the answer comes.
    #[test]
    fn a_turn_of_the_wheel_moves_the_window_when_it_is_answered() {
        let (mut client, server) = gallery_client();
        let turn = |client: &Client| {
            let wins = [gallery_win(client)];
            lay_out(client, &wins, gallery::VIEW, M, &one_row, |g| {
                client.wheel(gallery::VIEW, 2, g)
            })
            .unwrap()
            .unwrap();
        };
        let at_top = |client: &Client| {
            let (win, view) = (gallery_win(client), client.view(gallery::VIEW).unwrap());
            let panel = client.panel(gallery::VIEW).unwrap();
            let rows = rows_at_rest(client, &win, view, M, &one_row);
            let click = text_cell(&win, view, &rows, 0.0, (0.0, 0.0), M.line_h, |_, _, _| 0);
            let cache = LineCache::new();
            let at = |line, col| anchor_cell(&win, view, &rows, &cache, 0.0, 10.0, (line, col));
            (
                win.first.line,
                click.unwrap().0,
                paint::PaintedPanel::lay_out(panel, &win, M, at, unshaped).is_some(),
            )
        };
        turn(&client);
        turn(&client);
        assert_eq!(at_top(&client), (0, 0, true));

        let mut serials = Vec::new();
        while let Some(message) = server.try_recv().unwrap() {
            let FromClient::Notification(ClientNotification::ViewportMoved {
                serial,
                first_line,
                line_count,
                by_user: true,
                ..
            }) = message
            else {
                panic!("unexpected {message:?}");
            };
            serials.push((serial, first_line, line_count));
        }
        assert_eq!(serials[0], (1, 2, 10));
        assert_eq!((serials[1].0, serials[1].1), (2, 4));

        let mut answer = gallery::numbered_messages()
            .into_iter()
            .find_map(|message| match message {
                ServerNotification::ViewSnapshot(snapshot) => Some(snapshot),
                _ => None,
            })
            .unwrap();
        (answer.place.top_line, answer.place.report) = (4, 2);
        let answer = ServerNotification::ViewSnapshot(answer);
        client
            .apply_message(FromServer::Notification(answer))
            .unwrap();
        assert_eq!(at_top(&client), (4, 4, false));
    }

    /// What answers a [`RowAt`] for a [`Slide`]: where lines wrap, every third
    /// has one row, the next one two and the one after three, a byte on each and
    /// the rest on the last.
    fn up_to_three(win: &paint::WinRect, line: u64, _: &[StyledSpan], byte: usize) -> u32 {
        match win.wrap {
            Some(_) => (byte as u64).min(line % 3) as u32,
            None => 0,
        }
    }

    /// The gallery's view on a long text, every line filled, as the messages of
    /// a server scroll it.
    struct Slide {
        client: Client,
        server: ServerTransport,
        anims: HashMap<ViewId, ScrollAnim>,
        now: Instant,
        /// How many lines the server sends: fewer than the window has room for
        /// at the end of the text.
        lines: u64,
        /// The caret's line, at its last row, once the window follows it.
        caret: Option<u64>,
    }

    /// [`gallery_client`] with wrapping on.
    fn wrapped_gallery() -> (Client, ServerTransport) {
        let mut messages = gallery::numbered_messages();
        messages.push(ServerNotification::ViewInfo(iota_protocol::ViewInfo {
            view: gallery::VIEW,
            path: None,
            name: None,
            hints: vec![iota_protocol::ViewHint::Wrap],
        }));
        client_showing(messages)
    }

    /// The last place the client reported a window at since this was asked, with
    /// the serial.
    fn reported(server: &ServerTransport) -> Option<(u64, u64)> {
        let mut last = None;
        while let Some(message) = server.try_recv().unwrap() {
            let FromClient::Notification(ClientNotification::ViewportMoved {
                serial,
                first_line,
                ..
            }) = message
            else {
                panic!("unexpected {message:?}");
            };
            last = Some((serial, first_line));
        }
        last
    }

    impl Slide {
        /// At rest on line 40, twelve lines high.
        fn new() -> Self {
            let mut slide = Self::over(gallery_client());
            slide.show(5, 40);
            slide.anims.clear();
            slide
        }

        /// The same where lines wrap, with the server's answer to where the
        /// window is.
        fn wrapped() -> Self {
            let mut slide = Self::over(wrapped_gallery());
            slide.show(5, 40);
            slide.answer_reports();
            slide.anims.clear();
            slide
        }

        fn over((client, server): (Client, ServerTransport)) -> Self {
            Slide {
                client,
                server,
                anims: HashMap::new(),
                now: Instant::now(),
                lines: 12,
                caret: None,
            }
        }

        /// Where the last render put the window.
        fn place(&self) -> Place {
            self.client.view(gallery::VIEW).unwrap().place
        }

        /// A render of `version` from line `top` on that says nothing of why it
        /// is there: a scroll, or the text moved.
        fn show(&mut self, version: u64, top: u64) {
            let mut place = self.place();
            (place.top_line, place.lines) = (top, 100);
            self.render(version, place);
        }

        /// A snapshot of `version` at `place`, applied as the window applies
        /// one.
        fn render(&mut self, version: u64, place: Place) {
            self.arrive(&[(version, place)]);
        }

        /// Snapshots likewise that are all there before the next frame.
        fn arrive(&mut self, snapshots: &[(u64, Place)]) {
            let wins = [gallery_win(&self.client)];
            let mut before = windows_now(&self.client, &wins);
            for &(version, place) in snapshots {
                let message = self.snapshot(version, place);
                let wins = [gallery_win(&self.client)];
                let (client, anims) = (&mut self.client, &mut self.anims);
                before_message(client, anims, &mut before, &wins, M.line_h, &message);
                client.apply_message(message).unwrap();
            }
            let (client, anims) = (&self.client, &mut self.anims);
            let wins = [gallery_win(client)];
            settle(client, &wins, gallery::VIEW, M, &up_to_three).unwrap();
            let wins = [gallery_win(client)];
            slide_windows(
                client,
                anims,
                &before,
                &wins,
                M.line_h,
                &up_to_three,
                self.now,
            );
        }

        fn snapshot(&self, version: u64, place: Place) -> FromServer {
            let top = place.top_line;
            let line = |line: u64| iota_protocol::LineUpdate {
                line,
                spans: vec![StyledSpan {
                    text: format!("line {line} of {version}"),
                    style: StyleId(0),
                }],
                hints: vec![iota_protocol::LineHint::Fill(StyleId(1))],
            };
            let lines = match gallery_win(&self.client).wrap {
                Some(_) => top.saturating_sub(self.lines)..top + 2 * self.lines,
                None => top..top + self.lines,
            };
            let caret = self.caret.map(|line| iota_protocol::CursorMarker {
                line,
                column: 2,
                primary: true,
            });
            let snapshot = iota_protocol::ViewSnapshot {
                view: gallery::VIEW,
                version,
                place,
                lines: lines.map(line).collect(),
                cursors: caret.into_iter().collect(),
            };
            FromServer::Notification(ServerNotification::ViewSnapshot(snapshot))
        }

        fn lines(&self) -> PaintedLines<'_> {
            PaintedLines {
                view: self.client.view(gallery::VIEW).unwrap(),
                anim: self.anims.get(&gallery::VIEW),
            }
        }

        /// The server's answer to [`Slide::turn`], of `version` from `top` on.
        fn answer(&mut self, version: u64, top: u64) {
            let mut place = self.place();
            place.top_line = top;
            place.report += 1;
            self.render(version, place);
        }

        /// Answer what the client reports until it has nothing more to say.
        fn answer_reports(&mut self) {
            while let Some((report, top_line)) = reported(&self.server) {
                let mut place = self.place();
                (place.report, place.top_line) = (report, top_line);
                let version = self.client.view(gallery::VIEW).unwrap().version;
                self.render(version, place);
            }
        }

        /// A turn of the wheel by `rows`, as the window handles one.
        fn wheel(&mut self, rows: i64) {
            let wins = [gallery_win(&self.client)];
            let before = windows_now(&self.client, &wins);
            self.turn(rows);
            let (client, anims) = (&self.client, &mut self.anims);
            let wins = [gallery_win(client)];
            slide_windows(
                client,
                anims,
                &before,
                &wins,
                M.line_h,
                &up_to_three,
                self.now,
            );
        }

        /// A render of `version` with the caret on `line`, for which the server
        /// moves the window by the shortest way.
        fn follow(&mut self, version: u64, line: u64) {
            self.caret = Some(line);
            let mut place = self.place();
            place.following = true;
            let top = place.top_line.clamp(line.saturating_sub(11), line);
            if top != place.top_line {
                (place.top_line, place.placement) = (top, place.placement + 1);
            }
            self.render(version, place);
        }

        /// Where the next frame has the caret's row: from the window's top, if
        /// it is in the window.
        fn caret_y(&self) -> Option<f32> {
            let caret = self.caret.unwrap();
            let at = self.boxes().into_iter().find(|at| at.line == caret)?;
            let y = at.row_y(at.rows as usize - 1, M.line_h);
            (0.0..=220.0).contains(&y).then_some(y)
        }

        /// A turn of the wheel by `rows`, which the server has yet to answer.
        fn turn(&self, rows: i64) {
            let wins = [gallery_win(&self.client)];
            lay_out(&self.client, &wins, gallery::VIEW, M, &up_to_three, |g| {
                self.client.wheel(gallery::VIEW, rows, g)
            })
            .unwrap()
            .unwrap();
        }

        /// The first row of the next frame, which shows every line of a window
        /// that is at rest.
        fn at_rest(&self) -> u64 {
            let rows = self.rows();
            assert_eq!((rows.len(), rows[0].1), (12, 0.0), "{rows:?}");
            rows[0].0
        }

        /// The lines of the next frame, those partly in it too.
        fn boxes(&self) -> Vec<LineBox> {
            let win = gallery_win(&self.client);
            let offset = self.lines().anim.map_or(0.0, ScrollAnim::offset);
            let (lines, rows) = (self.lines(), &up_to_three);
            lines_in_sight(&self.client, &win, lines, offset, M.line_h, rows)
        }

        /// Those lines, and where the first row of each is.
        fn rows(&self) -> Vec<(u64, f32)> {
            self.boxes().iter().map(|at| (at.line, at.y)).collect()
        }

        /// The lines of the next frame, which has no blank row.
        fn painted(&self) -> std::ops::RangeInclusive<u64> {
            let boxes = self.boxes();
            let bottom = |at: &LineBox| at.y + at.height(M.line_h);
            let (first, last) = (&boxes[0], &boxes[boxes.len() - 1]);
            assert!(first.y <= 0.0 && bottom(last) >= 240.0, "{boxes:?}");
            assert!(bottom(first) > 0.0 && last.y <= 240.0, "{boxes:?}");
            for pair in boxes.windows(2) {
                assert_eq!(pair[1].line, pair[0].line + 1, "{boxes:?}");
                assert!((pair[1].y - bottom(&pair[0])).abs() < 0.01, "{boxes:?}");
            }
            for at in &boxes {
                assert!(!self.lines().hints(at.line).is_empty());
            }
            first.line..=last.line
        }

        fn tick(&mut self, ms: u64) {
            self.now += Duration::from_millis(ms);
            for anim in self.anims.values_mut() {
                anim.tick(Duration::from_millis(ms));
            }
        }
    }

    #[test]
    fn a_window_that_is_scrolled_faster_than_it_slides_has_no_blank_row() {
        for step in [3_i64, -3] {
            let mut slide = Slide::new();
            for turn in 1..=4 {
                slide.show(5, 40_u64.saturating_add_signed(turn * step));
            }
            assert_eq!(slide.painted(), 40..=51, "still where it was");
            // Four more on the way: the lines of the first are out of reach.
            slide.tick(20);
            for turn in 5..=8 {
                slide.show(5, 40_u64.saturating_add_signed(turn * step));
                slide.painted();
                slide.tick(5);
            }
            slide.painted();
            slide.tick(5_000);
            let top = 40_u64.saturating_add_signed(8 * step);
            assert_eq!(slide.painted(), top..=top + 11);
        }
    }

    #[test]
    fn lines_that_slide_out_are_only_painted() {
        let mut slide = Slide::new();
        slide.show(5, 46);
        assert_eq!(slide.painted(), 40..=51);
        let view = slide.client.view(gallery::VIEW).unwrap();
        assert_eq!(view.line_text(40), "");
        assert!(view.lines.keys().copied().eq(46..58));
        assert_eq!(view.line_hints.len(), 12);
        let count = iota_client::layout::unwrapped_rows(view);
        assert!((30..70).all(|line| count(line) == Some(1)));
        let win = gallery_win(&slide.client);
        let rows = rows_at_rest(&slide.client, &win, view, M, &one_row);
        let click = text_cell(&win, view, &rows, 0.0, (0.0, 0.0), M.line_h, |_, _, _| 0);
        assert_eq!(click, Some((46, 0)));
    }

    /// The lines an edit above a window pushed down have other numbers and are
    /// where they were.
    #[test]
    fn an_edit_above_a_window_does_not_slide_it() {
        let mut slide = Slide::new();
        slide.show(6, 43);
        assert_eq!(slide.at_rest(), 43);
        slide.show(7, 41);
        assert_eq!(slide.at_rest(), 41);

        // Its turn of the wheel is still to be answered, and counts from there.
        slide.turn(3);
        slide.show(8, 43);
        assert_eq!(slide.at_rest(), 43);
        slide.answer(8, 44);
        assert_eq!(slide.painted(), 43..=54);
    }

    /// How far the text moved is anyone's guess when one render brings the turn
    /// of the wheel and an edit.
    #[test]
    fn a_scroll_answered_together_with_an_edit_is_a_cut() {
        let mut slide = Slide::new();
        slide.turn(3);
        slide.answer(6, 48);
        assert_eq!(slide.at_rest(), 48);
    }

    /// The rows on screen when an edit arrives stay where they are, whether it
    /// was above them, below or in sight, and the slide runs out from there.
    #[test]
    fn a_slide_runs_on_through_an_edit() {
        for top in [46, 34] {
            for moved in [0_i64, 2, -2] {
                let mut slide = Slide::new();
                slide.show(5, top);
                slide.tick(16);
                let (shown, before) = (slide.painted(), slide.rows());
                let edited = top.saturating_add_signed(moved);
                slide.show(6, edited);
                assert_eq!(slide.painted().count(), shown.count());
                for (was, is) in before.iter().zip(slide.rows()) {
                    let line = was.0.saturating_add_signed(moved);
                    assert_eq!((line, was.1), is, "to {top}, by {moved}");
                }
                slide.tick(16);
                slide.show(7, edited);
                slide.painted();
                slide.tick(5_000);
                assert_eq!(slide.at_rest(), edited);
            }
        }
    }

    /// There is no row above the first line for a slide to show.
    #[test]
    fn a_slide_ends_where_the_text_above_was_deleted() {
        let mut slide = Slide::new();
        slide.show(5, 46);
        slide.show(6, 2);
        assert_eq!(slide.painted(), 0..=11);
        slide.show(7, 0);
        assert_eq!(slide.at_rest(), 0);
    }

    /// A key is held that moves the caret over the edge row by row, or adds a
    /// line there each time. In a wrapped view a line is up to three rows.
    #[test]
    fn a_caret_that_steps_over_the_edge_is_in_sight_at_once() {
        for mut slide in [Slide::new(), Slide::wrapped()] {
            for (from, step) in [(51, 1), (62, -1)] {
                slide.follow(5, from);
                slide.answer_reports();
                slide.tick(5_000);
                for press in 1..=30_i64 {
                    let line = from.saturating_add_signed(press * step);
                    slide.follow(5 + press as u64 % 2, line);
                    assert!(slide.caret_y().is_some(), "{press} by {step}");
                    slide.painted();
                    slide.answer_reports();
                    assert!(slide.caret_y().is_some(), "{press} by {step}");
                    slide.painted();
                    slide.tick(33);
                }
            }
        }
    }

    /// The wheel ends the following before the server has heard of it.
    #[test]
    fn a_turn_of_the_wheel_slides_a_window_that_followed_its_caret() {
        let mut slide = Slide::wrapped();
        slide.follow(5, 60);
        slide.answer_reports();
        slide.tick(5_000);
        for turn in 1..=3 {
            slide.wheel(1);
            let offset = slide.anims[&gallery::VIEW].offset();
            assert_eq!(offset, turn as f32 * M.line_h);
        }
    }

    /// Half a page at a time, each once the one before has come to rest.
    #[test]
    fn a_window_slides_a_page_after_its_caret_and_no_further() {
        for mut slide in [Slide::new(), Slide::wrapped()] {
            let wrapped = gallery_win(&slide.client).wrap.is_some();
            let offset = |slide: &Slide| slide.anims[&gallery::VIEW].offset();
            for (from, step) in [(51, 6), (111, -6)] {
                slide.follow(5, from);
                slide.answer_reports();
                slide.tick(5_000);
                for press in 1..=8_i64 {
                    let was = slide.client.top_row(gallery::VIEW);
                    let line = from.saturating_add_signed(press * step);
                    slide.follow(5, line);
                    let is = slide.client.top_row(gallery::VIEW);
                    let rows = match wrapped {
                        true => rows_above(is) - rows_above(was),
                        false => is.line as i64 - was.line as i64,
                    };
                    let row = |rows: i64| rows as f32 * M.line_h;
                    match rows.unsigned_abs() {
                        4..=12 => assert_eq!(offset(&slide), row(rows), "{press} by {step}"),
                        _ => assert_eq!(offset(&slide), 0.0, "{press} by {step}"),
                    }
                    slide.painted();
                    slide.answer_reports();
                    slide.painted();
                    let begun = offset(&slide);
                    slide.tick(33);
                    slide.painted();
                    let left = offset(&slide);
                    assert!(left * begun >= 0.0 && left.abs() <= begun.abs());
                    slide.tick(367);
                    assert_eq!(offset(&slide), 0.0);
                }
                slide.tick(5_000);
                assert!(slide.caret_y().is_some());
            }
        }
    }

    /// A key is held that moves the window by a page, half of one, or over
    /// paragraphs higher than a step. The first press may slide.
    #[test]
    fn a_held_page_key_hides_the_caret_for_no_longer_than_a_slide() {
        for step in [12, 6, 4, -12, -6, -4] {
            for mut slide in [Slide::new(), Slide::wrapped()] {
                let from = if step > 0 { 51 } else { 500 };
                slide.follow(5, from);
                slide.answer_reports();
                slide.tick(5_000);
                let mut hidden = 0;
                for press in 1..=33_i64 {
                    slide.follow(5, from.saturating_add_signed(press * step));
                    slide.answer_reports();
                    for _ in 0..3 {
                        slide.painted();
                        hidden += if slide.caret_y().is_some() { 0 } else { 10 };
                        slide.tick(10);
                    }
                }
                assert!(hidden <= 310, "{hidden} ms by {step}");
                assert!(slide.caret_y().is_some());
                // The next press after a rest slides again.
                slide.tick(400);
                slide.follow(5, from.saturating_add_signed(34 * step));
                let wraps = gallery_win(&slide.client).wrap.is_some();
                let slides = slide.anims[&gallery::VIEW].active();
                // Twelve lines of one to three rows are more than a window.
                assert_eq!(slides, !wraps || step.abs() < 12, "by {step}");
            }
        }
    }

    /// Where windows end up does not depend on how many messages a frame shows.
    #[test]
    fn messages_that_arrive_together_slide_a_window_like_one_by_one() {
        // The versions and first lines of renders that say nothing of why.
        let cases: [&[(u64, u64)]; 7] = [
            &[(5, 43), (5, 46)],
            &[(5, 46), (5, 43), (5, 37)],
            &[(5, 46), (6, 49)],
            &[(6, 43), (6, 46), (7, 44)],
            &[(6, 38), (7, 41), (7, 46), (8, 45)],
            &[(5, 50), (6, 4)],
            &[(5, 48), (6, 2), (6, 6)],
        ];
        for case in cases {
            for sliding in [0, 4] {
                let start = || {
                    let mut slide = Slide::new();
                    slide.show(5, 40 - sliding);
                    slide.anims.clear();
                    slide.show(5, 40);
                    slide
                };
                let (mut together, mut one_by_one) = (start(), start());
                let mut place = one_by_one.place();
                let snapshots: Vec<(u64, Place)> = case
                    .iter()
                    .map(|&(version, top)| {
                        place.placement += u64::from(version == 5);
                        place.top_line = top;
                        (version, place)
                    })
                    .collect();
                for &(version, place) in &snapshots {
                    one_by_one.render(version, place);
                }
                together.arrive(&snapshots);
                assert_eq!(together.boxes(), one_by_one.boxes(), "{case:?}, {sliding}");
                together.painted();
            }
        }
    }

    /// The text of a wrapped window that was scrolled stays where it is when the
    /// answer and an edit above it arrive together.
    #[test]
    fn an_answer_and_an_edit_that_arrive_together_do_not_shift_a_wrapped_window() {
        let mut slide = Slide::wrapped();
        slide.wheel(5);
        let was = slide.boxes();
        let (report, top) = reported(&slide.server).unwrap();
        let mut place = slide.place();
        (place.report, place.top_line) = (report, top);
        let mut edited = place;
        edited.top_line += 3;
        slide.arrive(&[(5, place), (6, edited)]);
        for (was, is) in was.iter().zip(slide.boxes()) {
            assert_eq!((was.line + 3, was.y), (is.line, is.y));
        }
        slide.painted();
    }

    /// The rows before `at` in the text of a [`Slide`] that wraps.
    fn rows_above(at: RowRef) -> i64 {
        (0..at.line).map(|line| line as i64 % 3 + 1).sum::<i64>() + i64::from(at.row)
    }

    #[test]
    fn a_wrapped_window_slides_by_rows_without_a_blank_one() {
        for step in [1, -1, 3, -3, 11, -11] {
            let mut slide = Slide::wrapped();
            let start = rows_above(slide.client.top_row(gallery::VIEW));
            for turn in 1..=9 {
                let was = slide.boxes();
                slide.wheel(step);
                let offset = slide.anims[&gallery::VIEW].offset();
                assert!(offset != 0.0);
                // The screen does not move until the slide does, but for one
                // that is a whole window behind.
                if offset.abs() < 240.0 {
                    for (was, is) in was.iter().zip(slide.boxes()) {
                        assert_eq!(was.line, is.line, "turn {turn} by {step}");
                        assert!((was.y - is.y).abs() < 0.01, "turn {turn} by {step}");
                    }
                }
                slide.painted();
                slide.tick(5);
                slide.painted();
                // The answer changes nothing on the screen.
                let was = slide.boxes();
                slide.answer_reports();
                assert_eq!(slide.boxes(), was, "turn {turn} by {step}");
                slide.painted();
                slide.tick(11);
                slide.painted();
            }
            slide.tick(5_000);
            slide.painted();
            let top = slide.client.top_row(gallery::VIEW);
            // The longest way up ends at the start of the text.
            assert_eq!(rows_above(top), (start + 9 * step).max(0));
            assert_eq!(slide.boxes()[0].y, top.row as f32 * -M.line_h);
        }
    }

    /// It pushes the text and the window down together.
    #[test]
    fn an_edit_above_a_wrapped_window_does_not_slide_it() {
        let mut slide = Slide::wrapped();
        let was = slide.boxes();
        slide.show(6, 43);
        slide.answer_reports();
        assert!(!slide.anims[&gallery::VIEW].active());
        assert_eq!((was[0].line, slide.boxes()[0].line), (40, 43));
        slide.painted();
    }

    /// The text on screen stays where it is when an edit above it and a turn of
    /// the wheel cross, whether the render with the edit has seen the turn or not.
    #[test]
    fn an_edit_does_not_shift_a_wrapped_window_that_was_scrolled() {
        for seen in [true, false] {
            let mut slide = Slide::wrapped();
            slide.wheel(3);
            slide.tick(5_000);
            let was = slide.boxes();
            let (report, top) = reported(&slide.server).unwrap();
            let mut place = slide.place();
            if seen {
                (place.report, place.top_line) = (report, top);
            }
            // Three lines are inserted, which take as many rows as any three.
            place.top_line += 3;
            slide.render(6, place);
            let still = |slide: &Slide| {
                for (was, is) in was.iter().zip(slide.boxes()) {
                    assert_eq!((was.line + 3, was.rows), (is.line, is.rows), "seen: {seen}");
                    assert!((was.y - is.y).abs() < 0.01, "seen: {seen}");
                }
                slide.painted();
            };
            still(&slide);
            (place.report, place.top_line) = (report, top + 3);
            slide.render(6, place);
            still(&slide);
            assert!(!slide.anims[&gallery::VIEW].active(), "seen: {seen}");
        }
    }

    /// Clicks and panels go by the rows at rest, which are the painted ones.
    #[test]
    fn a_wrapped_window_is_painted_where_it_is_clicked() {
        let mut slide = Slide::wrapped();
        for turn in 0..9 {
            let win = gallery_win(&slide.client);
            let view = slide.client.view(gallery::VIEW).unwrap();
            let rows = rows_at_rest(&slide.client, &win, view, M, &up_to_three);
            let mut painted = Vec::new();
            for at in slide.boxes() {
                for row in 0..at.rows {
                    let y = at.row_y(row as usize, M.line_h);
                    if (0.0..240.0).contains(&y) {
                        assert_eq!(y, painted.len() as f32 * M.line_h, "turn {turn}");
                        painted.push(RowRef { line: at.line, row });
                    }
                }
            }
            assert_eq!(rows, painted, "turn {turn}");
            slide.wheel(1);
            slide.answer_reports();
            slide.tick(5_000);
        }
    }

    #[test]
    fn the_gutter_beside_a_wrapped_row_is_its_start() {
        let slide = Slide::wrapped();
        let win = gallery_win(&slide.client);
        let view = slide.client.view(gallery::VIEW).unwrap();
        let rows = rows_at_rest(&slide.client, &win, view, M, &up_to_three);
        // Lines 40 and 41 have two rows and three.
        let at = |line, row| RowRef { line, row };
        assert_eq!(rows[..4], [at(40, 0), at(40, 1), at(41, 0), at(41, 1)]);
        let cell = |x, y| {
            let column = |at: RowRef, _: &[StyledSpan], x: f32| {
                u64::from(at.row) * 100 + (x / M.cell_w) as u64
            };
            text_cell(&win, view, &rows, 0.0, (x, y), M.line_h, column)
        };
        assert_eq!(cell(65.0, 30.0), Some((40, 102)));
        assert_eq!(cell(65.0, 50.0), Some((41, 2)));
        assert_eq!(cell(5.0, 30.0), Some((40, 100)));
        assert_eq!(cell(5.0, 10.0), Some((40, 0)));
        // Nothing scrolls a view sideways whose lines all fit.
        let scrolled = HashMap::from([(gallery::VIEW, 200.0)]);
        assert_eq!(left_of(&win, &scrolled), 0.0);
        assert_eq!(left_of(&gallery_win(&gallery_client().0), &scrolled), 200.0);
    }

    /// A client showing one window of ten rows on `lines`, where the caret can
    /// be moved.
    struct Caret {
        client: Client,
        server: ServerTransport,
        lines: std::ops::Range<u64>,
    }

    impl Caret {
        fn over(lines: std::ops::Range<u64>) -> Self {
            let (client, server) = wrapped_gallery();
            Caret {
                client,
                server,
                lines,
            }
        }

        fn win(&self) -> paint::WinRect {
            client_win_rects(&self.client, M, 800.0, 200.0)[0]
        }

        /// Move the caret, as the window handles the server's renders of it:
        /// with the lines around the one on top, which it keeps in sight.
        fn put(&mut self, line: u64, column: u64, row_at: RowAt<'_>) {
            let view = self.client.view(gallery::VIEW).unwrap();
            let (version, mut place) = (view.version, view.place);
            place.following = true;
            if line.abs_diff(place.top_line) > 10 {
                (place.top_line, place.placement) = (line, place.placement + 1);
            }
            for answers in 0.. {
                assert!(answers < 4, "the client has always more to say");
                let from = place.top_line.saturating_sub(10).max(self.lines.start);
                let to = (place.top_line + 20).min(self.lines.end);
                let snapshot = iota_protocol::ViewSnapshot {
                    view: gallery::VIEW,
                    version,
                    place,
                    lines: (from..to)
                        .map(|line| iota_protocol::LineUpdate {
                            line,
                            spans: vec![StyledSpan {
                                text: "x".repeat(250),
                                style: StyleId(0),
                            }],
                            hints: Vec::new(),
                        })
                        .collect(),
                    cursors: vec![iota_protocol::CursorMarker {
                        line,
                        column,
                        primary: true,
                    }],
                };
                let message = ServerNotification::ViewSnapshot(snapshot);
                self.client
                    .apply_message(FromServer::Notification(message))
                    .unwrap();
                settle(&self.client, &[self.win()], gallery::VIEW, M, row_at).unwrap();
                // Every render can be the next frame.
                self.row(row_at);
                match reported(&self.server) {
                    Some((report, top_line)) => {
                        (place.report, place.top_line) = (report, top_line);
                    }
                    None => break,
                }
            }
        }

        /// The row on screen the caret is on, in a window without a blank row.
        fn row(&self, row_at: RowAt<'_>) -> usize {
            let (win, view) = (self.win(), self.client.view(gallery::VIEW).unwrap());
            let caret = view.primary_cursor().unwrap();
            let lines = PaintedLines { view, anim: None };
            let boxes = lines_in_sight(&self.client, &win, lines, 0.0, M.line_h, row_at);
            let last = &boxes[boxes.len() - 1];
            assert!(boxes[0].y <= 0.0 && last.y + last.height(M.line_h) >= 200.0);
            let at = boxes.iter().find(|at| at.line == caret.line).unwrap();
            let byte = caret.column as usize;
            let row = row_at(&win, caret.line, &view.lines[&caret.line], byte);
            let y = at.row_y(row as usize, M.line_h);
            assert!((0.0..200.0).contains(&y), "{caret:?} at {y}");
            (y / M.line_h) as usize
        }
    }

    #[test]
    fn a_wrapped_line_taller_than_the_window_keeps_its_caret_in_sight() {
        // 200 rows of the one line, of a character each.
        let row_at: RowAt = &|_, _, _, byte| byte.min(199) as u32;
        let mut caret = Caret::over(0..1);
        for (column, row) in [
            (0, 0),
            (9, 9),
            (10, 9),
            (11, 9),
            (5, 3),
            (1, 0),
            (199, 9),
            (250, 9),
            (100, 0),
        ] {
            caret.put(0, column, row_at);
            assert_eq!(caret.row(row_at), row, "column {column}");
        }
        // It can be read from end to end with the wheel, a row at a time.
        let wheel = |rows| {
            let wins = [caret.win()];
            lay_out(&caret.client, &wins, gallery::VIEW, M, row_at, |g| {
                caret.client.wheel(gallery::VIEW, rows, g)
            })
            .unwrap()
            .unwrap();
            caret.client.top_row(gallery::VIEW).row
        };
        assert_eq!(wheel(1), 101);
        assert_eq!(wheel(-101), 0);
        assert_eq!(wheel(150), 150);
    }

    /// At line 1000 the numbers take another cell from the text, and the lines
    /// here one more row then.
    #[test]
    fn a_wrapped_window_settles_where_its_gutter_changes_width() {
        let row_at: RowAt = &|win, _, _, byte| {
            let columns = win.wrap.unwrap() as usize / 10;
            (byte.min(227) / columns) as u32
        };
        let mut caret = Caret::over(0..1_100);
        let rows = |caret: &Caret| {
            let (win, view) = (caret.win(), caret.client.view(gallery::VIEW).unwrap());
            let lines = PaintedLines { view, anim: None };
            row_count(&win, lines, view.primary_cursor().unwrap().line, row_at)
        };
        let mut seen = HashSet::new();
        for line in (970..1_010).chain((970..1_010).rev()) {
            caret.put(line, 227, row_at);
            caret.row(row_at);
            seen.insert(rows(&caret));
            // It is at rest: settling again moves nothing.
            let (top, win) = (caret.client.top_row(gallery::VIEW), caret.win());
            settle(&caret.client, &[win], gallery::VIEW, M, row_at).unwrap();
            assert_eq!(caret.client.top_row(gallery::VIEW), top, "line {line}");
            assert_eq!(caret.win(), win, "line {line}");
            assert_eq!(reported(&caret.server), None, "line {line}");
        }
        assert_eq!(seen, HashSet::from([Some(3), Some(4)]));
    }

    /// Of two windows on one view the lower one decides what the server sends,
    /// and the higher one how far a slide shows.
    #[test]
    fn a_slide_reaches_as_far_as_the_higher_window() {
        let (mut client, _server) = gallery_client();
        let half = |id, y, height| iota_protocol::Window {
            id: iota_protocol::WindowId(id),
            view: gallery::VIEW,
            x: 0,
            y,
            width: 80,
            height,
        };
        let layout = iota_protocol::Layout {
            windows: vec![half(1, 0, 8), half(2, 8, 20)],
            focused: gallery::VIEW,
        };
        client
            .apply_message(FromServer::Notification(ServerNotification::LayoutUpdate(
                layout,
            )))
            .unwrap();
        let wins = client_win_rects(&client, M, 800.0, 560.0);
        assert_eq!(heights(&wins, gallery::VIEW, M.line_h), (7, 19));
        // One position, laid out for the lower and the narrower of them.
        let rows = lay_out(&client, &wins, gallery::VIEW, M, &one_row, |g| g.rows);
        assert_eq!(rows, Some(7));
    }

    #[test]
    fn a_background_across_a_wrapped_break_is_two_rectangles() {
        let mut fonts = gfx::load_font_system();
        if fonts.db().is_empty() {
            return; // no fonts to shape with on this host
        }
        let bg = iota_protocol::Rgb { r: 9, g: 0, b: 0 };
        let style_of = |id: StyleId| Style {
            bg: (id.0 == 1).then_some(bg),
            underline: (id.0 == 1).then_some(iota_protocol::UnderlineKind::Line),
            ..Style::default()
        };
        let span = |text: &str, style| StyledSpan {
            text: text.to_owned(),
            style: StyleId(style),
        };
        let spans = [span("one ", 0), span("two three", 1), span(" four", 0)];
        let shape = |width, spans: &[StyledSpan], fonts: &mut _| {
            paint::shape_line(fonts, None, 16.0, 20.0, 8, width, spans, style_of)
        };
        let whole = shape(None, &[span("one two", 0)], &mut fonts);
        let width = paint::line_width(&whole);
        let shaped = shape(Some(width + 1.0), &spans, &mut fonts);
        let (mut under, mut over) = (Vec::new(), Vec::new());
        let at = (40.0, 100.0);
        line_span_quads(
            &spans, style_of, None, &shaped, at, 20.0, &mut under, &mut over,
        );
        let (_, two) = paint::x_of_byte(&shaped, 4);
        let [first, second] = &under[..] else {
            panic!("expected two rectangles, got {}", under.len());
        };
        assert_eq!(first.pos, [40.0 + two, 100.0]);
        assert!((first.pos[0] + first.size[0] - 40.0 - width).abs() < 0.01);
        assert_eq!(second.pos, [40.0, 120.0]);
        assert!(second.size[0] > first.size[0]);
        assert_eq!((first.size[1], second.size[1]), (20.0, 20.0));
        // The underline is broken with it, under each row.
        assert_eq!(over.len(), 2);
        assert!((100.0..120.0).contains(&over[0].pos[1]));
        assert!((120.0..140.0).contains(&over[1].pos[1]));
    }

    /// The gallery in a window too narrow for it: its panel opens below the row
    /// the word it belongs to is on.
    #[test]
    fn a_panel_in_a_wrapped_line_is_at_its_words_row() {
        let mut fonts = gfx::load_font_system();
        if fonts.db().is_empty() {
            return; // no fonts to shape with on this host
        }
        let (client, _server) = client_showing(gallery::messages());
        let mut shape = |width, spans: &[StyledSpan]| {
            let style = |id| client.style(id);
            paint::shape_line(&mut fonts, None, 16.0, M.line_h, 8, width, spans, style)
        };
        let digit = StyledSpan {
            text: "0".to_owned(),
            style: StyleId(0),
        };
        let m = metrics::CellMetrics {
            cell_w: paint::line_width(&shape(None, &[digit])),
            line_h: M.line_h,
        };
        // A cell for the signs and 19 of text: "A panel opens below", "this
        // word and".
        let win = client_win_rects(&client, m, 20.0 * m.cell_w, 240.0)[0];
        let view = client.view(gallery::VIEW).unwrap();
        let mut cache = LineCache::new();
        for (&line, spans) in &view.lines {
            let shaped = shape(win.wrap.map(|width| width as f32), spans);
            cache.insert(
                win.view,
                win.wrap,
                line,
                (spans.clone(), None),
                Shaped::Text(shaped),
            );
        }
        let row_at = |win: &paint::WinRect, line, spans: &[StyledSpan], byte| {
            let shaped = cache.get(win.view, win.wrap, line, spans).unwrap();
            paint::row_of_byte(shaped, byte) as u32
        };
        let rows = rows_at_rest(&client, &win, view, m, &row_at);
        let at = |line, col| anchor_cell(&win, view, &rows, &cache, 0.0, m.cell_w, (line, col));
        let (row, x) = at(2, 25).unwrap();
        assert_eq!((row, (x / m.cell_w).round()), (3, 5.0));
        let (row, x) = at(2, 0).unwrap();
        assert_eq!((row, x), (2, 0.0));
        assert_eq!(at(11, 0), None, "it is below the window");
        let panel = client.panel(gallery::VIEW).unwrap();
        let row = |row: &PanelRow| shape(None, &row.spans);
        let panel = paint::PaintedPanel::lay_out(panel, &win, m, at, row).unwrap();
        assert_eq!(panel.rect[1], 4.0 * m.line_h);
    }

    /// The composition is part of the line while it lasts: it wraps with it, and
    /// the window goes with its caret.
    #[test]
    fn a_composition_wraps_with_its_line_and_stays_in_sight() {
        let mut fonts = gfx::load_font_system();
        if fonts.db().is_empty() {
            return; // no fonts to shape with on this host
        }
        let mut caret = Caret::over(0..100);
        let one = &one_row;
        caret.put(20, 250, one);
        caret.put(29, 250, one);
        assert_eq!(caret.row(one), 9);

        let win = caret.win();
        let view = caret.client.view(gallery::VIEW).unwrap();
        let composed = |text: &str, fonts: &mut _| {
            let plain = |_| Style::default();
            let end = Some((text.len(), text.len()));
            let line = StyledSpan {
                text: "word ".repeat(10),
                style: StyleId(0),
            };
            let spliced = paint::splice_preedit(&[line], plain, 50, text, end);
            let shaped = |width| {
                let style = |id| spliced.style(id);
                paint::shape_line(fonts, None, 16.0, 20.0, 8, width, &spliced.spans, style)
            };
            let buffer = { shaped }(Some(600.0));
            PreeditShaped {
                line: 29,
                wrap: win.wrap,
                spliced,
                buffer: Shaped::Text(buffer),
            }
        };
        assert_eq!(composed("a", &mut fonts).row_of(usize::MAX), 0);
        let long = composed(&"compose ".repeat(20), &mut fonts);
        let rows = long.row_of(usize::MAX);
        assert!(rows > 1);
        // The caret is behind what is being composed.
        assert_eq!(long.row_of(50), rows);

        assert!(long.is_in(&win, 29) && !long.is_in(&win, 28));
        let row_at = |win: &paint::WinRect, line, _: &[StyledSpan], byte| {
            if long.is_in(win, line) {
                long.row_of(if byte == usize::MAX { byte } else { 50 })
            } else {
                0
            }
        };
        let top = caret.client.top_row(gallery::VIEW).line;
        settle(&caret.client, &[win], gallery::VIEW, M, &row_at).unwrap();
        let settled = caret.client.top_row(gallery::VIEW).line;
        assert_eq!(settled, top + u64::from(rows));
        let lines = PaintedLines { view, anim: None };
        let boxes = lines_in_sight(&caret.client, &caret.win(), lines, 0.0, 20.0, &row_at);
        let last = boxes.last().unwrap();
        assert_eq!((last.line, last.rows), (29, rows + 1));
        assert_eq!(last.y + last.height(20.0), 200.0);
    }

    /// What the server sent is the text; a kept line is the one it had before.
    #[test]
    fn a_line_the_view_holds_wins_over_a_kept_one() {
        let mut slide = Slide::new();
        slide.show(5, 46);
        slide.follow(6, 41);
        let text = |line| slide.lines().spans(line).unwrap()[0].text.clone();
        assert_eq!(text(41), "line 41 of 6");
        assert_eq!(text(40), "line 40 of 5");
    }

    /// Lines deleted from the end of the text are gone from the window, which a
    /// kept one would not show.
    #[test]
    fn a_window_past_the_end_shows_no_kept_line() {
        let mut slide = Slide::new();
        slide.show(5, 46);
        slide.lines = 6;
        slide.show(6, 46);
        assert_eq!(slide.rows().last().unwrap().0, 51);
        assert!(slide.lines().spans(52).is_none());
    }

    #[test]
    fn kept_lines_go_with_their_animation() {
        let mut slide = Slide::new();
        slide.show(5, 46);
        assert!(slide.lines().spans(40).is_some());
        slide.tick(5_000);
        assert!((34..46).all(|line| slide.lines().spans(line).is_none()));

        slide.show(5, 100);
        assert!((40..100).all(|line| slide.lines().spans(line).is_none()));
    }

    /// The shaped lines the cache holds for sliding rows survive its trimming.
    #[test]
    fn a_kept_line_is_shaped_once() {
        let mut slide = Slide::new();
        let mut cache = LineCache::new();
        for line in 1_000..2_000 {
            cache.insert(gallery::VIEW, None, line, (Vec::new(), None), ());
        }
        for turn in 1..=4 {
            slide.show(5, 40 + turn * 3);
        }
        let mut shaped = 0;
        for _ in 0..5 {
            for (line, _) in slide.rows() {
                let spans = slide.lines().spans(line).unwrap();
                if cache.get(gallery::VIEW, None, line, spans).is_none() {
                    cache.insert(gallery::VIEW, None, line, (spans.to_vec(), None), ());
                    shaped += 1;
                }
            }
            cache.evict_distant(&[(gallery::VIEW, None, 52)], 12);
            assert!(cache.get(gallery::VIEW, None, 1_000, &[]).is_none());
        }
        assert_eq!(shaped, 12);
    }

    /// Dim text is mixed with the fill under it, in a line of either kind and in
    /// a row of a panel, and so is shaped in that color.
    #[test]
    fn lines_and_panel_rows_are_shaped_with_their_fill() {
        let mut fonts = gfx::load_font_system();
        if fonts.db().is_empty() {
            return; // no fonts to shape with on this host
        }
        let mut clusters = grid::ClusterCache::new();
        let mut font = grid::GridFont {
            font_system: &mut fonts,
            clusters: &mut clusters,
            family: None,
            font_size: 16.0,
            m: M,
            tab_width: 8,
        };
        let (dim, fill) = (StyleId(1000), StyleId(1001));
        let dim_style = Style {
            attrs: Style::DIM,
            ..Style::default()
        };
        let fill_style = Style {
            bg: Some(Rgb { r: 255, g: 0, b: 0 }),
            ..Style::default()
        };
        let entries = vec![(dim, dim_style), (fill, fill_style)];
        let spans = [StyledSpan {
            text: "a".to_owned(),
            style: dim,
        }];
        let mixed = paint::glyph_color(paint::text_color(&dim_style, Some(&fill_style)));
        assert_ne!(
            mixed,
            paint::glyph_color(paint::text_color(&dim_style, None))
        );
        let color_in = |line: &Shaped| {
            let bounds = glyphon::TextBounds::default();
            let mut areas = Vec::new();
            line.draw((0.0, 0.0), bounds, gfx::DEFAULT_FG, &mut areas);
            let glyphs = paint::rows(areas[0].buffer)[0].glyphs.iter();
            let own = glyphs.map(|glyph| glyph.color_opt).next().unwrap();
            own.unwrap_or(areas[0].default_color)
        };

        for messages in [gallery::messages(), gallery::grid_messages()] {
            let styles = ServerNotification::StyleTable(StyleTableUpdate {
                entries: entries.clone(),
            });
            let messages = messages.into_iter().chain([styles]).collect();
            let (client, _server) = client_showing(messages);
            let win = gallery_win(&client);
            let style_of = |id| client.style(id);
            let line = shape_for(&mut font, &client, &win, &spans, Some(fill), style_of);
            assert_eq!(color_in(&line), mixed);

            let panel = Panel {
                view: gallery::VIEW,
                serial: 1,
                anchor: PanelAnchor::EchoArea,
                rows: vec![PanelRow {
                    spans: spans.to_vec(),
                    hints: vec![iota_protocol::LineHint::Fill(fill)],
                }],
                selected: None,
            };
            let painted = lay_panel(&mut font, &client, &panel, &win, in_cells).unwrap();
            let row = Shaped::Text(painted.buffers[0].clone());
            assert_eq!(color_in(&row), mixed);
        }
    }

    #[test]
    fn the_scroll_settles_on_the_width_beside_the_gutter() {
        let (client, _server) = gallery_client();
        let win = gallery_win(&client);
        let mut view = client.view(gallery::VIEW).unwrap().clone();
        let mono = |_, _: &[StyledSpan], byte: usize| Some((byte as f32 * M.cell_w, M.cell_w));
        // The text is 76 cells wide, in a window of 80.
        assert_eq!(win.text_w(), 760.0);
        let long = StyledSpan {
            text: "x".repeat(100),
            style: StyleId(0),
        };
        view.lines.insert(0, vec![long]);
        let mut at = |line, column| {
            view.cursors[0] = iota_protocol::CursorMarker {
                line,
                column,
                primary: true,
            };
            settled_left(&win, &view, 0.0, mono)
        };
        assert_eq!(at(0, 75), 0.0);
        assert_eq!(at(0, 76), 760.0 - 380.0);
        // A caret on a line that is not at hand moves nothing.
        assert_eq!(at(99, 76), 0.0);
    }

    #[test]
    fn a_reader_is_told_where_the_text_is_without_its_gutter() {
        let (client, _server) = gallery_client();
        let win = gallery_win(&client);
        let view = client.view(gallery::VIEW).unwrap();
        let lay = |panel: &Panel| paint::PaintedPanel::lay_out(panel, &win, M, in_cells, unshaped);
        let shown = access_win(&client, &win, view, 30.0, Vec::new(), true, lay);
        assert_eq!(shown.rect, (40.0, 0.0, 760.0, 240.0));
        assert_eq!(shown.left_px, 30.0);
        assert_eq!(shown.cursor, Some((2, 25)));
        let panel = shown.panel.unwrap();
        assert_eq!(panel.selected, Some(1));
        assert_eq!(panel.rect, painted(&client, unshaped).rect);
        let prompted = access_win(&client, &win, view, 30.0, Vec::new(), false, lay);
        assert!(prompted.panel.is_none());
    }

    #[test]
    fn the_gallery_has_a_name_and_only_the_signs_cell_beside_its_text() {
        let (client, _server) = client_showing(gallery::messages());
        let win = gallery_win(&client);
        assert_eq!(
            (win.gutter_w, win.text_x(), win.text_w()),
            (10.0, 10.0, 790.0)
        );
        assert_eq!(paint::number_x(&win, M, M.cell_w), None);
        let view = client.view(gallery::VIEW).unwrap();
        let shown = access_win(&client, &win, view, 0.0, Vec::new(), true, |_| None);
        assert_eq!(shown.label, "Display gallery: a/b c");
    }

    /// The gallery's cell grid, its lines laid out by the host's monospace font.
    #[test]
    fn the_galleries_cell_grid_starts_at_the_windows_edge() {
        let mut fonts = gfx::load_font_system();
        if fonts.db().is_empty() {
            return; // no fonts to shape with on this host
        }
        let (client, _server) = client_showing(gallery::grid_messages());
        let win = gallery_win(&client);
        assert_eq!((win.gutter_w, win.wrap), (0.0, None));
        let view = client.view(gallery::VIEW).unwrap();
        let mut clusters = grid::ClusterCache::new();
        let mut font = grid::GridFont {
            font_system: &mut fonts,
            clusters: &mut clusters,
            family: None,
            font_size: 16.0,
            m: M,
            tab_width: 8,
        };
        let style_of = |id| client.style(id);
        let mut lay = |line| {
            let spans = &view.lines[&line];
            Shaped::Grid(grid::lay_grid(&mut font, spans, style_of))
        };
        // The box is closed at one column, whatever is in it.
        for line in 0..4 {
            let text = view.line_text(line);
            let shaped = lay(line);
            let sides = text.char_indices().filter(|(_, c)| "│┌┬┐└┴┘".contains(*c));
            let at: Vec<f32> = sides
                .map(|(byte, _)| paint::x_of_byte(&shaped, byte).1)
                .collect();
            assert_eq!(at, [0.0, 160.0, 240.0], "line {line}");
        }

        let caret = view.primary_cursor().unwrap();
        let shaped = lay(caret.line);
        let text = view.line_text(caret.line);
        let byte = paint::byte_of_char_column(&text, caret.column);
        let at = Some((&shaped, byte));
        let caret = paint::caret_extent(&win, 0.0, CursorShape::Block, at, caret.column, M);
        assert_eq!(caret, (0, 60.0, 10.0));
        let rows = rows_at_rest(&client, &win, view, M, &one_row);
        let click = text_cell(&win, view, &rows, 0.0, (61.0, 30.0), M.line_h, |_, _, x| {
            paint::char_column_at_x(&shaped, &text, 0, x)
        });
        assert_eq!(click, Some((1, 5)));

        // The reversed fill has the text's color from edge to edge.
        let hints = view.line_hints[&4].as_slice();
        let at = LineBox {
            line: 4,
            y: 80.0,
            rows: 1,
        };
        let fill = paint::fill_quads(&win, [(at, hints)], style_of, M.line_h);
        let (_, text) = paint::resolve(&Style::default());
        let expected = paint::solid(0.0, 80.0, 800.0, 20.0, text);
        assert_eq!(
            (fill[0].pos, fill[0].size, fill[0].color),
            (expected.pos, expected.size, expected.color)
        );
    }

    #[test]
    fn a_words_background_lies_on_its_lines_fill() {
        let mut fonts = gfx::load_font_system();
        if fonts.db().is_empty() {
            return; // no fonts to shape with on this host
        }
        let (client, _server) = gallery_client();
        let win = gallery_win(&client);
        let view = client.view(gallery::VIEW).unwrap();
        let line = 9;
        let (spans, hints) = (&view.lines[&line], &view.line_hints[&line]);
        let style_of = |id| client.style(id);
        let shaped = paint::shape_line(&mut fonts, None, 16.0, M.line_h, 8, None, spans, style_of);
        let at = LineBox {
            line,
            y: 180.0,
            rows: 1,
        };
        let rows = [(at, hints.as_slice())];
        let mut under = paint::fill_quads(&win, rows, style_of, M.line_h);
        let origin = (win.origin_x(0.0), 180.0);
        let over = &mut Vec::new();
        line_span_quads(
            spans, style_of, None, &shaped, origin, M.line_h, &mut under, over,
        );
        let [fill, word] = &under[..] else {
            panic!("expected a fill and a word, got {} quads", under.len());
        };
        assert_eq!((fill.pos, fill.size), ([40.0, 180.0], [760.0, 20.0]));
        let (_, before) = paint::x_of_byte(&shaped, "An added line, where one ".len());
        assert_eq!(word.pos, [40.0 + before, 180.0]);
        assert_ne!(word.color, fill.color);
    }

    #[test]
    fn a_click_names_the_panel_that_was_painted_not_its_replacement() {
        let (mut client, server) = gallery_client();
        let panels = [painted(&client, unshaped)];
        let mut replacement = client.panel(gallery::VIEW).unwrap().clone();
        replacement.serial = 2;
        replacement.rows.truncate(1);
        client
            .apply_message(FromServer::Notification(ServerNotification::PanelUpdate(
                replacement,
            )))
            .unwrap();

        let [x, y, ..] = panels[0].rect;
        let at = (x + 1.0, y + 2.5 * M.line_h);
        press_panel(&client, &panels, Modifiers::NONE, at)
            .unwrap()
            .unwrap();
        let (_, serial, row, _) = sent(&server).unwrap();
        assert_eq!((serial, row), (1, 2));
    }

    #[test]
    fn only_a_plain_press_on_a_panel_is_sent_and_none_reaches_the_text() {
        let (client, server) = gallery_client();
        let panels = [painted(&client, unshaped)];
        let [x, y, w, _] = panels[0].rect;
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        };
        let press = |modifiers, at| press_panel(&client, &panels, modifiers, at);
        assert!(press(ctrl, (x, y)).is_some());
        assert_eq!(sent(&server), None);
        // The border around the box takes the press and is no row.
        assert!(press(Modifiers::NONE, (x, y - 1.0)).is_some());
        assert_eq!(sent(&server), None);
        assert!(press(Modifiers::NONE, (x + w + 1.0, y)).is_none());
        assert!(press(Modifiers::NONE, (x, y - 1.5)).is_none());
        assert_eq!(sent(&server), None);
    }

    #[test]
    fn a_click_on_a_wide_first_column_reports_the_second() {
        let mut fonts = gfx::load_font_system();
        if fonts.db().is_empty() {
            return; // no fonts to shape with on this host
        }
        let (client, server) = gallery_client();
        let panels = [painted(&client, |row| {
            paint::shape_line(
                &mut fonts,
                None,
                16.0,
                M.line_h,
                8,
                None,
                &row.spans,
                |id| client.style(id),
            )
        })];
        // The second row is 漢字, two spaces and "Wide, selected".
        let (_, wide) = paint::x_of_byte(&panels[0].buffers[1], "漢字  ".len());
        let [left, y, w, _] = panels[0].rect;
        let text = panels[0].text_x;
        assert_eq!(text, left + M.cell_w);
        // The padding at either end, and the first letter after the gap.
        for (x, col) in [(left, 0), (text + wide + 1.0, 4), (left + w - 1.0, 18)] {
            let at = (x, y + 1.5 * M.line_h);
            press_panel(&client, &panels, Modifiers::NONE, at)
                .unwrap()
                .unwrap();
            assert_eq!(sent(&server), Some((gallery::VIEW, 1, 1, col)), "pixel {x}");
        }
    }
}

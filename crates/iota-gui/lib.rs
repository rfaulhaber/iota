//! `iota-gui`: the GUI client (GC-1 walking skeleton; design in
//! `docs/gui.org`). A winit window painted by wgpu + glyphon, rendering the
//! client-side read model and forwarding raw input; all editor semantics live
//! on the server, so vim/base/emacs packages work unchanged. The same read
//! model feeds an AccessKit tree (GC-5): the visible lines per layout window
//! with the primary caret as the text selection, pushed on applied state
//! changes — the viewport, honestly, which is all the client knows (GU-13).
//!
//! Per Protocol Discipline (Rule 2) this crate depends only on `iota-client`
//! and `iota-protocol` (plus the rendering stack). The root binary hands us a
//! connected [`Client`].
//!
//! Unlike the TUI's poll loop, nothing here blocks on the transport: a
//! forwarder thread consumes the client's inbound receiver (GU-5) and posts
//! each server message to the event loop as a user event, where it is applied
//! and answered on the loop thread. The render the server emits per input
//! arrives as an ordinary wake — there is no `tick()` on any GUI path.
//! Redraws are event-driven (GU-8): a server message applied, client-local
//! chrome changing, a live animation, or the window system asking. Animation
//! frames self-pace — paint requests the next redraw while the scroll
//! interpolator is live and the platform's present throttling sets the
//! cadence; discrete deadlines (message timeout, caret blink) ride
//! `ControlFlow::WaitUntil`. A quiescent editor paints nothing.

mod access;
mod anim;
mod clipboard;
mod gfx;
mod key;
mod metrics;
mod paint;
mod prompt;
mod stats;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iota_client::gutter::{has_line_numbers, view_label};
use iota_client::layout::{Geometry, unwrapped};
use iota_client::{Client, ClientError, ViewState};
use iota_protocol::{
    ClientResponse, CursorShape, FromServer, KeyEvent, Modifiers, PanelAnchor, Rgb,
    ServerNotification, ServerRequest, Style, StyleId, StyledSpan, ViewId,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

use anim::{PaintedLines, ScrollAnim};
use gfx::Gfx;
use paint::LineCache;
use prompt::{PromptOutcome, PromptOverlay};
use stats::FrameStats;

/// How long a non-empty `client.message()` stays on screen before the client
/// clears it (G4-8, TUI parity) — transient chrome, not standing status.
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(5);

/// Status bar background (client chrome — the style table is the *editor*
/// theme; chrome around it is client policy, GU-10).
const STATUS_BG: Rgb = Rgb {
    r: 0x2E,
    g: 0x34,
    b: 0x40,
};

/// Background of the boxes this client paints over the text (GC-3 chrome,
/// like [`STATUS_BG`]): the prompt overlay and the panels. It is the default
/// theme's panel background, so a panel row without one, such as an empty line
/// in a hover, does not stand out as a band of another shade.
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

/// The focused window's per-window status row in a split (GC-4) — the GUI's
/// analog of the TUI's reversed video: clearly set off from the unfocused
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

/// Client-local presentation knobs (GU-10): flags/env in v1, never editor
/// state — the server has no business knowing the font.
#[derive(Debug, Clone)]
pub struct Options {
    /// Font family name; `None` = the system monospace font.
    pub font_family: Option<String>,
    /// Font size in logical pixels.
    pub font_size: f32,
    /// Client-side animation (GU-11). `false` disables every presentation
    /// change driven by the client's own clock: scroll snaps, blink is
    /// suppressed — repaints happen only on state changes and deadlines.
    pub animate: bool,
    /// Cells per tab stop (DP-15), 1..=16; the binary clamps the flag. The
    /// shaper expands each tab to its next stop, so the caret, clicks and
    /// the accessibility geometry follow for free.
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

/// What the forwarder thread posts to the event loop (GU-5) — and, since
/// GC-5, what the AccessKit adapter posts through the same door.
enum UserEvent {
    /// A server message, to be applied to the client cache on the loop thread.
    Server(Box<FromServer>),
    /// The transport's inbound channel closed: the server is gone.
    Disconnected,
    /// An AccessKit adapter event (GU-9): initial-tree request, action
    /// request, or deactivation, marshalled onto the loop thread.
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
/// from here on, every inbound message flows through the forwarder (GU-5).
pub fn run(client: &mut Client, options: Options) -> Result<(), GuiError> {
    // System clipboard (GU-10): registered before the forwarder starts so
    // the handlers are in place for every request. On failure (headless
    // session, no platform clipboard) the P4-23 decline defaults stand —
    // the same behavior as a client with no clipboard at all.
    if let Err(err) = clipboard::install(client) {
        log::warn!("system clipboard unavailable: {err}");
    }

    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;

    // GU-5: the wake hook. The thread parks on the transport's inbound
    // channel and posts each message to the loop; it exits when the channel
    // closes (server gone) or the posting fails (loop gone). Detached — its
    // park site is the channel, which drops with the client after `run`.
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
        ime_rect: None,
        last_message: String::new(),
        message_shown: None,
        last_title: String::from("iota"),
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
    // Best-effort (P4-19, TUI parity): lets the server reclaim the session
    // immediately instead of waiting on socket EOF.
    let _ = client.goodbye();
    result
}

/// IME composition state (GU-3): client-local, never sent to the server; the
/// composed string commits via `TextInput`. Rendered by splicing into the
/// caret line — or the prompt input, when one is up — at paint time (GC-3).
struct Preedit {
    text: String,
    /// winit's byte-offset caret within the composition: `Some((begin, end))`
    /// with `begin != end` marking the converter's active segment; `None`
    /// asks for a hidden caret.
    cursor: Option<(usize, usize)>,
}

/// The primary caret's line reshaped with the composition spliced in,
/// cached between events: dropped on any IME event, any applied server
/// message, and font/scale changes — the inputs it was built from — never
/// per animation frame.
struct PreeditShaped {
    line: u64,
    spliced: paint::SplicedLine,
    buffer: glyphon::Buffer,
}

/// One frame's prompt-overlay layout (GC-3): shaped in paint's first pass,
/// painted in the second (quads into the over-text range, glyphs through the
/// overlay text renderer, above those quads).
struct PromptPaint {
    msg: glyphon::Buffer,
    input: glyphon::Buffer,
    /// The input with the live composition spliced in — its spans carry the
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
    /// For the AccessKit adapter (GU-9): its events ride the user-event
    /// queue like GU-5's forwarded messages.
    proxy: winit::event_loop::EventLoopProxy<UserEvent>,
    window: Option<Arc<Window>>,
    gfx: Option<Gfx>,
    /// The AccessKit adapter (GC-5). Constructed with the window — before
    /// it is first visible, an upstream hard requirement — and pushed a
    /// full tree via `update_if_active` after every applied state change;
    /// a session with no assistive technology never invokes the closure.
    access: Option<accesskit_winit::Adapter>,
    line_cache: LineCache<glyphon::Buffer>,
    /// Shaped line numbers, which depend on nothing but their line.
    number_cache: LineCache<glyphon::Buffer>,
    /// Shaped gutter signs, each keyed by its one span.
    sign_cache: LineCache<glyphon::Buffer>,
    /// The shaped status-bar line, keyed by its text.
    status_cache: Option<(String, glyphon::Buffer)>,
    /// Shaped per-window status labels (GC-4), keyed by layout window id,
    /// each holding the label text it was shaped from.
    label_cache: HashMap<u64, (String, glyphon::Buffer)>,
    /// Every style id the server has announced — distinguishes a palette
    /// *redefinition* (must clear the shaped cache: colors bake in at shape
    /// time) from the ordinary new-id extension (invalidates nothing).
    known_styles: HashSet<StyleId>,
    modifiers: Modifiers,
    /// Last pointer position, physical px (winit reports moves and clicks
    /// separately).
    cursor_px: Option<(f64, f64)>,
    scroll_accum: f32,
    /// The view the wheel accumulator belongs to (G4-6): a hover move to a
    /// different window forfeits the fractional carry.
    wheel_view: Option<ViewId>,
    preedit: Option<Preedit>,
    preedit_shaped: Option<PreeditShaped>,
    /// Intercepted `Prompt` requests awaiting the user (GU-12): FIFO, the
    /// front one owns keyboard and IME input while any are queued.
    prompts: VecDeque<PromptOverlay>,
    /// The IME cursor area last sent to the window system, deduplicated so
    /// animation frames don't spam the compositor.
    ime_rect: Option<(i32, i32, u32, u32)>,
    last_message: String,
    message_shown: Option<Instant>,
    /// The OS window title last set (GC-4, G5-3): the focused view's
    /// label — deduplicated, `set_title` is the expensive call.
    last_title: String,
    /// Smooth-scroll interpolators (GC-2), per view since GC-4; fed by
    /// `top_line` movement observed across applied server messages, ticked
    /// once per painted frame. Keyed by view, not window: two windows
    /// showing one view share a `top_line`, so they share an offset.
    scroll_anims: HashMap<ViewId, ScrollAnim>,
    /// Horizontal scroll per view in physical pixels (DP-16): client
    /// geometry the server never learns, settled on the primary caret each
    /// frame (`paint::settle_px`) and read back by click mapping and the
    /// accessibility tree. Snaps rather than animates.
    hscroll: HashMap<ViewId, f32>,
    /// The panels of the frame on screen, which the mouse meets before the
    /// text (docs/display.org DV-12).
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
    /// Primary cursor position after the last applied message — movement
    /// resets the blink phase (covers local echo and mirror moves alike).
    last_primary_pos: Option<(u64, u64)>,
    stats: FrameStats,
    result: Result<(), GuiError>,
}

/// Shape `line` into the cache if its current span vector isn't already
/// there. A free function over disjoint `App` fields so callers can hold the
/// client and cache borrows side by side.
fn ensure_shaped(
    cache: &mut LineCache<glyphon::Buffer>,
    gfx: &mut Gfx,
    client: &Client,
    view: ViewId,
    line: u64,
    spans: &[StyledSpan],
) {
    if cache.get(view, line, spans).is_none() {
        let buffer = paint::shape_line(
            &mut gfx.font_system,
            gfx.family.as_deref(),
            gfx.font_size,
            gfx.metrics.line_h,
            gfx.tab_width,
            spans,
            |id| client.style(id),
        );
        cache.insert(view, line, spans.to_vec(), buffer);
    }
}

/// The number of `line` shaped into `cache`, unless it is there already.
fn ensure_number(cache: &mut LineCache<glyphon::Buffer>, gfx: &mut Gfx, view: ViewId, line: u64) {
    if cache.get(view, line, &[]).is_none() {
        let number = paint::shape_plain(
            &mut gfx.font_system,
            gfx.family.as_deref(),
            gfx.font_size,
            gfx.metrics.line_h,
            gfx.tab_width,
            &(line + 1).to_string(),
            GUTTER_FG,
        );
        cache.insert(view, line, Vec::new(), number);
    }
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
        |view| {
            client
                .view(view)
                .map(|state| (state, client.top_line(view)))
        },
    )
}

/// Do `act` with what the window of `wins` showing `view` looks like laid out.
/// Nothing for a view that is not shown, or that the server has not rendered.
fn lay_out(
    client: &Client,
    wins: &[paint::WinRect],
    view: ViewId,
    m: metrics::CellMetrics,
    act: impl FnOnce(&Geometry) -> Result<bool, ClientError>,
) -> Result<(), ClientError> {
    let rows = paint::rows_of(wins, view, m);
    if let (Some(rows), Some(state)) = (rows, client.view(view)) {
        unwrapped(state, rows, act)?;
    }
    Ok(())
}

/// A window as it was before a message, to tell what the message did to it.
struct WindowBefore {
    top_line: u64,
    /// The view's window height, the larger one's when two show it: how far an
    /// animation reaches.
    rows: u64,
    /// Whether the message brings an edit that moves the window along with its
    /// text.
    carried: bool,
}

/// The windows of `wins` ahead of `message`, by view. The lines a snapshot drops
/// go to the animation of their view, which may start with this message.
fn windows_before(
    client: &Client,
    anims: &mut HashMap<ViewId, ScrollAnim>,
    wins: &[paint::WinRect],
    line_h: f32,
    message: &FromServer,
) -> HashMap<ViewId, WindowBefore> {
    let mut before: HashMap<ViewId, WindowBefore> = HashMap::new();
    for win in wins {
        if client.view(win.view).is_some() {
            let rows = (win.text_h / line_h) as u64;
            let entry = before.entry(win.view).or_insert(WindowBefore {
                top_line: win.top_line,
                rows: 0,
                carried: false,
            });
            entry.rows = entry.rows.max(rows);
        }
    }
    if let FromServer::Notification(ServerNotification::ViewSnapshot(snapshot)) = message
        && let Some(view) = client.view(snapshot.view)
        && let Some(window) = before.get_mut(&snapshot.view)
    {
        window.carried =
            snapshot.version != view.version && snapshot.place.placement == view.place.placement;
        let carried = if window.carried {
            lines_between(view.place.top_line, snapshot.place.top_line)
        } else {
            0
        };
        anims
            .entry(snapshot.view)
            .or_insert_with(ScrollAnim::new)
            .keep(view, snapshot, carried, window.rows);
    }
    before
}

/// How far down line `to` is from line `from`.
fn lines_between(from: u64, to: u64) -> i64 {
    (i128::from(to) - i128::from(from)).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// Set every window that was scrolled since `before` sliding.
///
/// An edit that did not make the server move the window moved the text along
/// with it: the first line has another number and is the same line, so a slide
/// on its way goes on as it was. A turn of the wheel answered by the same
/// render cannot be told from the edit, and is not animated either.
fn slide_windows(
    client: &Client,
    anims: &mut HashMap<ViewId, ScrollAnim>,
    before: &HashMap<ViewId, WindowBefore>,
    line_h: f32,
) {
    for (view_id, window) in before {
        let anim = anims.entry(*view_id).or_insert_with(ScrollAnim::new);
        let top_line = client.top_line(*view_id);
        if window.carried {
            anim.limit(top_line as f32 * line_h);
        } else {
            let delta = lines_between(window.top_line, top_line);
            anim.scrolled(delta, line_h, window.rows);
        }
        if !anim.active() {
            anim.forget();
        }
    }
}

/// The lines in sight in `win`, each with the y of its row. Mid-animation the
/// range extends past the window's edges; a line nobody has is left out and
/// paints as background.
fn rows_in_sight(
    win: &paint::WinRect,
    lines: PaintedLines,
    offset: f32,
    line_h: f32,
) -> Vec<(u64, f32)> {
    paint::visible_range(offset, line_h, win.text_h)
        .filter_map(|i| {
            let line = win.top_line.checked_add_signed(i)?;
            lines.spans(line)?;
            Some((line, win.y + i as f32 * line_h + offset))
        })
        .collect()
}

/// The line and char column under pixel `(px, py)` of `win`, whose text is
/// scrolled `left` px: `column_at` maps a line and a px from its start to a
/// column. The gutter and a row past the buffer's cached end are column 0 (TUI
/// parity — the server clamps), and a status row is nowhere (G3-6).
fn text_cell(
    win: &paint::WinRect,
    view: &ViewState,
    left: f32,
    (px, py): (f32, f32),
    line_h: f32,
    column_at: impl FnOnce(u64, &[StyledSpan], f32) -> u64,
) -> Option<(u64, u64)> {
    let down = py - win.y;
    if down >= win.text_h {
        return None;
    }
    let line = win.top_line + (down / line_h) as u64;
    let column = match view.lines.get(&line) {
        Some(spans) if px >= win.text_x() => column_at(line, spans, px - win.origin_x(left)),
        _ => 0,
    };
    Some((line, column))
}

/// How far `win`'s text is scrolled once it has settled on the primary caret
/// of `view` (DP-16), from `current`. `extent_of` gives the px x and advance at
/// a byte of a line, if that has been shaped; otherwise nothing moves.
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
/// `left_px`, and its panel unless a prompt covers it.
fn access_win(
    client: &Client,
    win: &paint::WinRect,
    view: &ViewState,
    left_px: f32,
    lines: Vec<access::AccessLine>,
    panels_show: bool,
    m: metrics::CellMetrics,
) -> access::AccessWin {
    let cursor = view.primary_cursor().filter(|_| win.focused);
    access::AccessWin {
        key: win.id.unwrap_or(access::FALLBACK_WIN),
        label: view_label(view).into_owned(),
        rect: win.text_rect(),
        left_px,
        focused: win.focused,
        cursor: cursor.map(|cursor| (cursor.line, cursor.column)),
        lines,
        panel: client
            .panel(win.view)
            .filter(|panel| panels_show && paint::panel_shows(panel, win, m))
            .map(|panel| access::AccessPanel {
                rows: panel
                    .rows
                    .iter()
                    .map(|row| row.spans.iter().map(|s| s.text.as_str()).collect())
                    .collect(),
                selected: panel.selected.map(|row| row as usize),
            }),
    }
}

/// Background and decoration quads for one shaped line's spans — the style
/// lookup is a parameter so document lines resolve through the server's
/// palette and a composition-spliced line through its own side table (GC-3).
/// `origin` is the line's pixel position: its x shifts buffer-relative
/// extents to the window's origin (GC-4); the prompt path passes x 0 and
/// offsets later, after its own scroll.
fn line_span_quads(
    spans: &[StyledSpan],
    style_of: impl Fn(StyleId) -> Style,
    buffer: &glyphon::Buffer,
    origin: (f32, f32),
    line_h: f32,
    under: &mut Vec<gfx::Quad>,
    over: &mut Vec<gfx::Quad>,
) {
    let (x_off, y) = origin;
    let mut byte = 0usize;
    for span in spans {
        let len = span.text.len();
        let style = style_of(span.style);
        if style.bg.is_some() || style.underline.is_some() || style.strikethrough {
            let (x0, x1) = paint::span_extent(buffer, byte, len);
            let (x0, x1) = (x0 + x_off, x1 + x_off);
            if let Some(bg) = style.bg {
                under.push(paint::solid(x0, y, x1 - x0, line_h, bg));
            }
            paint::decoration_quads(&style, x0, x1, y, line_h, over);
        }
        byte += len;
    }
}

/// Answer a left press at pixel `at` when one of the painted `panels` is under
/// it (docs/display.org DV-12); `None` leaves the press to the text. Only a
/// plain press is reported, but a panel keeps every other one from the text
/// too.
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

impl App<'_> {
    /// Record a fatal error and end the loop; `run` surfaces it.
    fn fail(&mut self, event_loop: &ActiveEventLoop, err: GuiError) {
        log::error!("gui: {err}");
        if self.result.is_ok() {
            self.result = Err(err);
        }
        event_loop.exit();
    }

    /// A send to the server failed ⇒ the connection is gone; end the loop.
    /// Not an error: server-initiated shutdown races input we already sent.
    fn check_send(&mut self, event_loop: &ActiveEventLoop, result: Result<(), ClientError>) {
        if result.is_err() {
            log::info!("server connection closed");
            event_loop.exit();
        }
    }

    /// Report the drawable grid to the server (G1-5, GU-4): cell-quantized,
    /// status row excluded. Too-small windows report nothing (the server's
    /// last-known size stands).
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
    /// (`CursorStyle.blink`, GU-11), animation enabled, and window focused.
    fn blink_active(&self) -> bool {
        self.options.animate
            && self.focused
            && self
                .client
                .primary_view()
                .and_then(|(id, _)| self.client.cursor_style(id))
                .is_some_and(|style| style.blink)
    }

    /// The layout's window rects in pixels — paint, click, and wheel all
    /// resolve windows through this one call (GC-4), so the three can never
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

    /// Fit every window to the text it is about to show (docs/display.org
    /// DV-14), before anything reads where it is scrolled to. Never waits for
    /// the server: the window is painted with what is here.
    fn settle_windows(&mut self, event_loop: &ActiveEventLoop) {
        let Some(gfx) = self.gfx.as_ref() else { return };
        let client: &Client = self.client;
        let wins = self.win_rects();
        let result = wins.iter().try_for_each(|win| {
            lay_out(client, &wins, win.view, gfx.metrics, |g| {
                client.settle(win.view, g)
            })
        });
        self.check_send(event_loop, result);
    }

    /// Click-to-caret (G4-4), across splits since GC-4: pixel → window →
    /// (line, char column) through the clicked line's shaped layout
    /// (GU-4), then the wire's `Mouse` message naming the clicked window's
    /// view — focus-follows-click stays server-side Lua policy. Clicks on
    /// any status row are swallowed (G3-6). A panel over the text takes the
    /// press first.
    fn click(&mut self, event_loop: &ActiveEventLoop) {
        // Modal prompt: document clicks are ignored (GC-3). Composition:
        // the spliced layout's columns don't map to document columns, and
        // ending a composition from the app is not portable winit surface.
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
        let Some(gfx) = self.gfx.as_mut() else { return };
        let client: &Client = self.client;
        let cache = &mut self.line_cache;
        let Some(view) = client.view(win.view) else {
            return;
        };
        let left = self.hscroll.get(&win.view).copied().unwrap_or(0.0);
        let line_h = gfx.metrics.line_h;
        let column_at = |line, spans: &[StyledSpan], x| {
            ensure_shaped(cache, gfx, client, win.view, line, spans);
            cache
                .get(win.view, line, spans)
                .map(|buffer| paint::char_column_at_x(buffer, &view.line_text(line), x))
                .unwrap_or(0)
        };
        let Some((line, col)) = text_cell(&win, view, left, at, line_h, column_at) else {
            return;
        };
        let result = client.click(win.view, line, u32::try_from(col).unwrap_or(u32::MAX));
        self.check_send(event_loop, result);
    }

    /// Wheel scroll: accumulate fractional deltas, move the viewport by whole
    /// lines (GU-2: smooth scrolling is client animation over line-quantized
    /// states), which are painted when they arrive. Hover-routed since GC-4
    /// (G4-6): the wheel scrolls the window under the pointer — falling back
    /// to the focused view when no layout is cached or the pointer sits
    /// outside every window. Focus never changes (hover ≠ click). Over a panel
    /// it scrolls nothing: the text under the pointer is covered.
    fn wheel(&mut self, event_loop: &ActiveEventLoop, delta: MouseScrollDelta) {
        let Some(gfx) = self.gfx.as_ref() else { return };
        let line_h = gfx.metrics.line_h;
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
            let client: &Client = self.client;
            let result = lay_out(client, &wins, target, gfx.metrics, |g| {
                client.wheel(target, whole as i64, g)
            });
            self.check_send(event_loop, result);
        }
    }

    /// Feed one key to the front prompt (modal routing, GU-12): `Pending`
    /// repaints; accept and cancel answer the server and dismiss.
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
        // A composition targeting the prompt dies with it.
        self.preedit = None;
        self.preedit_shaped = None;
        let result = self.client.respond(id, ClientResponse::Prompt { answer });
        self.check_send(event_loop, result);
        self.push_access_tree();
        self.request_redraw();
    }

    /// Apply one forwarded server message (GU-5) and the client-side policy
    /// that hangs off it: palette-redefinition cache clears, the message
    /// timer, shutdown, animation triggers, and the redraw the message
    /// implies.
    fn apply_server_message(&mut self, event_loop: &ActiveEventLoop, message: FromServer) {
        // GU-12: prompts are answered by the overlay, not `apply_message`'s
        // P4-23 decline default — intercept before it auto-answers.
        if let FromServer::Request {
            id,
            request: ServerRequest::Prompt { message, default },
        } = message
        {
            self.prompts
                .push_back(PromptOverlay::new(id, message, default.as_deref()));
            self.push_access_tree();
            self.request_redraw();
            return;
        }

        if let FromServer::Notification(ServerNotification::StyleTable(update)) = &message {
            let redefined = update.entries.iter().any(|(id, style)| {
                self.known_styles.contains(id) && self.client.style(*id) != *style
            });
            if redefined {
                self.line_cache.clear();
                self.sign_cache.clear();
            }
            self.known_styles
                .extend(update.entries.iter().map(|(id, _)| *id));
        }

        // Scroll interpolation (GC-2, per view since GC-4): note where every
        // window is before applying, diff after — any scroll (delta scroll,
        // snapshot re-sync, a mirror's scroll, in any window) feeds that
        // view's interpolator through this one observation point.
        let mut before = HashMap::new();
        if self.options.animate
            && let Some(gfx) = self.gfx.as_ref()
        {
            let line_h = gfx.metrics.line_h;
            let wins = self.win_rects();
            before = windows_before(self.client, &mut self.scroll_anims, &wins, line_h, &message);
        }

        if let Err(err) = self.client.apply_message(message) {
            self.check_send(event_loop, Err(err));
            return;
        }
        if !self.client.is_running() {
            event_loop.exit();
            return;
        }
        self.settle_windows(event_loop);
        // Applied state may have moved the caret line or its spans out from
        // under a live composition; the spliced shape rebuilds at next paint.
        self.preedit_shaped = None;

        if self.options.animate
            && let Some(gfx) = self.gfx.as_ref()
        {
            let line_h = gfx.metrics.line_h;
            let was_active = self.scroll_anims.values().any(ScrollAnim::active);
            slide_windows(self.client, &mut self.scroll_anims, &before, line_h);
            // Views that left the layout (window closed, view replaced) drop
            // their interpolator — and a view *new* to the layout starts at
            // rest (no before entry), so fresh splits never slide in stale.
            let live: HashSet<ViewId> = self.win_rects().iter().map(|win| win.view).collect();
            self.scroll_anims.retain(|view, _| live.contains(view));
            if !was_active && self.scroll_anims.values().any(ScrollAnim::active) {
                self.last_frame = None;
            }
        }

        // Window title (GC-4, G5-3): the focused view's label, deduped —
        // `set_title` is the expensive call, the derivation is a compare.
        let focused = self.client.primary_view();
        let title = focused.map(|(_, view)| format!("{} — iota", view_label(view)));
        if let Some(title) = title
            && title != self.last_title
            && let Some(window) = &self.window
        {
            window.set_title(&title);
            self.last_title = title;
        }

        // Blink phase (GU-11): the caret is solid right after it moves.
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

        self.push_access_tree();
        self.request_redraw();
    }

    /// Push a full AccessKit tree (GC-5, GU-13) from the read model:
    /// visible cached lines per layout window, the primary caret as the
    /// text selection, status and prompt chrome. Apply-driven, not
    /// paint-driven — an off-view Wayland window gets no frames but its
    /// tree stays current — with all assembly inside `update_if_active`,
    /// so it costs nothing until an assistive technology activates.
    /// Shaped buffers are ensured into the same cache paint uses (GU-7:
    /// one layout for paint, hit-test, caret, and now the AT); geometry is
    /// the settled grid — animation offsets never reach the AT.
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
                let rows = (win.text_h / m.line_h) as u64;
                let mut lines: Vec<access::AccessLine> = Vec::new();
                for row in 0..rows {
                    let Some(line) = win.top_line.checked_add(row) else {
                        break;
                    };
                    let Some(spans) = view.lines.get(&line) else {
                        continue;
                    };
                    ensure_shaped(cache, gfx, client, win.view, line, spans);
                    let Some(buffer) = cache.get(win.view, line, spans) else {
                        continue;
                    };
                    let text = view.line_text(line);
                    let chars = paint::char_geometry(buffer, &text);
                    lines.push(access::AccessLine {
                        line,
                        y: win.y + row as f32 * m.line_h,
                        text,
                        chars,
                    });
                }
                let left = self.hscroll.get(&win.view).copied().unwrap_or(0.0);
                let no_prompt = prompts.is_empty();
                access_wins.push(access_win(client, win, view, left, lines, no_prompt, m));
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
        let Some(gfx) = self.gfx.as_mut() else {
            return Ok(());
        };
        let client: &Client = self.client;
        let cache = &mut self.line_cache;
        let numbers = &mut self.number_cache;
        let signs = &mut self.sign_cache;

        // The animation clock (GC-2): tick every live interpolator by the
        // time since the previous frame, clamped so a stall slows the
        // animation instead of teleporting it; the first frame after idle
        // ticks with dt 0.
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

        // The layout's windows in pixels (GC-4) — one full-area window until
        // the first `LayoutUpdate`. Nothing to paint before the first view.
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
        let mut visible: Vec<Vec<(u64, f32)>> = Vec::with_capacity(wins.len());
        for (win, offset) in wins.iter().zip(&offsets) {
            let Some(lines) = painted_lines(win.view) else {
                visible.push(Vec::new());
                continue;
            };
            let win_visible = rows_in_sight(win, lines, *offset, m.line_h);
            for &(line, _) in &win_visible {
                let spans = lines.spans(line).unwrap_or_default();
                ensure_shaped(cache, gfx, client, win.view, line, spans);
                if win.gutter_w > 0.0 {
                    if has_line_numbers(lines.view) {
                        ensure_number(numbers, gfx, win.view, line);
                    }
                    if let Some(sign) = paint::sign_cell(lines.hints(line)) {
                        ensure_shaped(signs, gfx, client, win.view, line, &[sign]);
                    }
                }
            }
            visible.push(win_visible);
        }
        // Per-window status labels (GC-4, G3-6): only real splits carry
        // them; reshaped when the label text changes, dropped with the
        // window.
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
        // The status bar shows `message` when set (errors), else `status` —
        // the TUI's policy, reshaped only when the text changes.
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
        // Composition (GC-3): the caret line reshapes with the preedit
        // spliced in at the caret byte. Event-invalidated — IME events,
        // applied messages, and scale changes drop it — so paint rebuilds at
        // most once per event, never per animation frame. With a prompt up
        // the composition targets the prompt input instead (below).
        if self.prompts.is_empty()
            && let Some(preedit) = &self.preedit
            && let Some((_, view)) = client.primary_view()
            && let Some(cursor) = view.primary_cursor()
            && self
                .preedit_shaped
                .as_ref()
                .is_none_or(|shaped| shaped.line != cursor.line)
        {
            let text = view.line_text(cursor.line);
            let caret_byte = paint::byte_of_char_column(&text, cursor.column);
            let spans = view.lines.get(&cursor.line).map_or(&[][..], Vec::as_slice);
            let spliced = paint::splice_preedit(
                spans,
                |id| client.style(id),
                caret_byte,
                &preedit.text,
                preedit.cursor,
            );
            let buffer = paint::shape_line(
                &mut gfx.font_system,
                gfx.family.as_deref(),
                gfx.font_size,
                m.line_h,
                gfx.tab_width,
                &spliced.spans,
                |id| spliced.style(id),
            );
            self.preedit_shaped = Some(PreeditShaped {
                line: cursor.line,
                spliced,
                buffer,
            });
        }

        // The front prompt's overlay layout (GC-3): reshaped every paint —
        // two short lines, and frames are event-driven while it is up. The
        // live composition splices into the input at its caret through the
        // same splice helper the document path uses.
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
                .map(|byte| paint::x_of_byte(&input, byte));
            let msg_w = paint::x_of_byte(&msg, usize::MAX);
            let input_w = paint::x_of_byte(&input, usize::MAX);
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
        let comp: Option<(&PreeditShaped, &Preedit)> = if self.prompts.is_empty() {
            self.preedit_shaped.as_ref().zip(self.preedit.as_ref())
        } else {
            None
        };

        // Horizontal scroll (DP-16): each window's scroll settles on its
        // primary caret before anything paints, so the line origins, the
        // carets, the glyph areas and the click mapping all read one value
        // this frame. Lines were shaped in pass 1; a caret on a line outside
        // the viewport leaves the scroll where it was.
        let hscroll = &mut self.hscroll;
        let lefts: Vec<f32> = wins
            .iter()
            .map(|win| {
                let current = hscroll.get(&win.view).copied().unwrap_or(0.0);
                let extent_of = |line, spans: &[StyledSpan], byte| {
                    let buffer = cache.get(win.view, line, spans)?;
                    let advance = paint::advance_at_byte(buffer, byte).unwrap_or(m.cell_w);
                    Some((paint::x_of_byte(buffer, byte), advance))
                };
                let settled = client
                    .view(win.view)
                    .map_or(current, |view| settled_left(win, view, current, extent_of));
                hscroll.insert(win.view, settled);
                settled
            })
            .collect();
        let live_views: HashSet<ViewId> = wins.iter().map(|win| win.view).collect();
        hscroll.retain(|view, _| live_views.contains(view));

        // Floating panels (docs/display.org DV-11), placed against the settled
        // grid: text gliding through a scroll animation arrives under its
        // panel. A prompt is modal, so there are none while it is up. Reshaped
        // every paint, like the prompt: a page of short rows, and frames are
        // event-driven.
        let mut panels: Vec<paint::PaintedPanel> = Vec::new();
        let mut panel_quads: Vec<gfx::Quad> = Vec::new();
        let no_prompt = self.prompts.is_empty();
        for (win, left) in wins.iter().zip(&lefts).filter(|_| no_prompt) {
            let (Some(view), Some(panel)) = (client.view(win.view), client.panel(win.view)) else {
                continue;
            };
            // Mid-animation the anchor's line may not be on screen yet.
            if let PanelAnchor::Text { line, .. } = panel.anchor
                && let Some(spans) = view.lines.get(&line)
            {
                ensure_shaped(cache, gfx, client, win.view, line, spans);
            }
            let anchor_x = |line, col| {
                let byte = paint::byte_of_char_column(&view.line_text(line), col);
                let x = view
                    .lines
                    .get(&line)
                    .and_then(|spans| cache.get(win.view, line, spans))
                    .map_or(col as f32 * m.cell_w, |buffer| {
                        paint::x_of_byte(buffer, byte)
                    });
                x - left
            };
            let shape = |spans: &[StyledSpan]| {
                paint::shape_line(
                    &mut gfx.font_system,
                    gfx.family.as_deref(),
                    gfx.font_size,
                    m.line_h,
                    gfx.tab_width,
                    spans,
                    |id| client.style(id),
                )
            };
            let Some(panel) = paint::PaintedPanel::lay_out(panel, win, m, anchor_x, shape) else {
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

        // Carets (P4-25): shape from the server's per-view `CursorStyle`,
        // position through the shaped layout. Block paints under the glyphs
        // (legibility), bar/underline over. Blink (GU-11) skips the caret
        // quads in the hidden phase; an unfocused OS window pauses blink and
        // halves the caret alpha instead. Only the layout-focused window
        // paints carets at all (G3-6, GC-4).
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
        // covered cluster is repainted in the background color on top — the
        // terminal's reverse-video cursor, done with paint.
        let mut caret_overlays: Vec<(f32, f32, glyphon::Buffer, glyphon::TextBounds)> = Vec::new();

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
            let hinted = visible[wi].iter().map(|(line, y)| (*y, lines.hints(*line)));
            under.extend(paint::fill_quads(
                win,
                hinted,
                |id| client.style(id),
                m.line_h,
            ));
            let mut w_under: Vec<gfx::Quad> = Vec::new();
            let mut w_over: Vec<gfx::Quad> = Vec::new();

            for (line, y) in &visible[wi] {
                // The composition line's quads come from the spliced spans
                // and their side table (GC-3) — including the preedit
                // backdrop and underline, which are just span styling there.
                if win.focused
                    && let Some((shaped, _)) = comp
                    && shaped.line == *line
                {
                    line_span_quads(
                        &shaped.spliced.spans,
                        |id| shaped.spliced.style(id),
                        &shaped.buffer,
                        (origin_x, *y),
                        m.line_h,
                        &mut w_under,
                        &mut w_over,
                    );
                    continue;
                }
                let Some(spans) = lines.spans(*line) else {
                    continue;
                };
                let Some(buffer) = cache.get(win.view, *line, spans) else {
                    continue;
                };
                line_span_quads(
                    spans,
                    |id| client.style(id),
                    buffer,
                    (origin_x, *y),
                    m.line_h,
                    &mut w_under,
                    &mut w_over,
                );
            }

            if win.focused {
                for cursor in &view.cursors {
                    // Signed row: mid-animation a caret can sit on a line
                    // above the viewport top, partially visible at the edge.
                    let row = i128::from(cursor.line) - i128::from(win.top_line);
                    let y = win.y + row as f32 * m.line_h + offset;
                    if y + m.line_h <= win.y || y >= text_bottom {
                        continue;
                    }
                    let text = view.line_text(cursor.line);
                    // Composition line (GC-3): positions resolve through the
                    // spliced layout. The primary caret *is* the composition
                    // caret — a solid bar at the preedit cursor, shape and
                    // blink suppressed; block cluster overlays are skipped
                    // (the spliced text is not the document text). Secondary
                    // carets shift past the splice point.
                    if let Some((shaped, preedit)) = comp
                        && cursor.line == shaped.line
                    {
                        let (byte, caret_shown) = if cursor.primary {
                            match paint::preedit_caret_byte(
                                &shaped.spliced,
                                &preedit.text,
                                preedit.cursor,
                            ) {
                                Some(byte) => (byte, true),
                                None => (shaped.spliced.preedit_start, false),
                            }
                        } else {
                            let byte = paint::byte_of_char_column(&text, cursor.column);
                            (shaped.spliced.map_byte(byte), caret_visible)
                        };
                        let at = Some((&shaped.buffer, byte));
                        let (x, advance) =
                            paint::caret_extent(win, lefts[wi], at, cursor.column, m.cell_w);
                        if cursor.primary {
                            primary_caret = Some((x, y, advance));
                            if caret_shown {
                                w_over.push(paint::caret_quad(
                                    CursorShape::Bar,
                                    x,
                                    y,
                                    advance,
                                    m.line_h,
                                    0.9,
                                ));
                            }
                        } else if caret_shown {
                            let alpha = if self.focused { 0.5 } else { 0.25 };
                            w_over.push(paint::caret_quad(shape, x, y, advance, m.line_h, alpha));
                        }
                        continue;
                    }
                    let byte = paint::byte_of_char_column(&text, cursor.column);
                    let at = view
                        .lines
                        .get(&cursor.line)
                        .and_then(|s| cache.get(win.view, cursor.line, s))
                        .map(|buffer| (buffer, byte));
                    let (x, advance) =
                        paint::caret_extent(win, lefts[wi], at, cursor.column, m.cell_w);
                    let cluster = at.and_then(|(buffer, _)| paint::cluster_at_byte(buffer, byte));
                    if cursor.primary {
                        primary_caret = Some((x, y, advance));
                    }
                    if !caret_visible {
                        continue;
                    }
                    let alpha = if cursor.primary { 0.9 } else { 0.5 };
                    let alpha = if self.focused { alpha } else { alpha * 0.5 };
                    let quad = paint::caret_quad(shape, x, y, advance, m.line_h, alpha);
                    match shape {
                        CursorShape::Block => {
                            w_under.push(quad);
                            if let Some((start, end)) = cluster {
                                let overlay = paint::shape_plain(
                                    &mut gfx.font_system,
                                    gfx.family.as_deref(),
                                    gfx.font_size,
                                    m.line_h,
                                    gfx.tab_width,
                                    &text[start..end],
                                    gfx::BG_SRGB,
                                );
                                let bounds = win.text_bounds(y, m.line_h);
                                caret_overlays.push((x, y, overlay, bounds));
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
                for (line, y) in &visible[wi] {
                    if let Some(sign) = paint::sign_cell(lines.hints(*line)) {
                        let style = client.style(sign.style);
                        paint::sign_quads(win, *y, m, &style, &mut g_under, &mut g_over);
                    }
                }
            }
            under.extend(g_under.into_iter().filter_map(|q| win.clip_to_gutter(q)));
            over.extend(g_over.into_iter().filter_map(|q| win.clip_to_gutter(q)));

            // Per-window status row (G3-6): only real splits have one; the
            // focused window's is set off (the TUI's reversed video, done
            // with color).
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

        // Prompt overlay quads (GC-3): pushed after everything already in
        // `over`, so the modal draws above carets and decorations; its
        // glyphs render in the overlay text pass, above these quads. A dim
        // backdrop makes the modal claim on input visible.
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
        // Document glyphs clip to their window's text rect (GC-4) — an edge
        // line sliding through mid-animation must not paint into a neighbor
        // or a status row, and a line longer than a vertical split trims at
        // the split boundary; chrome itself clips at the window edge.
        for (wi, win) in wins.iter().enumerate() {
            let Some(lines) = painted_lines(win.view) else {
                continue;
            };
            let origin_x = win.origin_x(lefts[wi]);
            let win_right = win.x + win.w;
            let text_bottom = win.y + win.text_h;
            // The gutter's glyphs stand on their lines' rows, so the numbers
            // move with the text through a scroll animation and stay put when
            // it scrolls sideways.
            let sign_x = win.text_x() - m.cell_w;
            let gutter_rows = visible[wi].iter().filter(|_| win.gutter_w > 0.0);
            for (line, y) in gutter_rows {
                if let Some(number) = numbers.get(win.view, *line, &[])
                    && let Some(left) =
                        paint::number_x(win, m, paint::x_of_byte(number, usize::MAX))
                {
                    text_areas.push(glyphon::TextArea {
                        buffer: number,
                        left,
                        top: *y,
                        scale: 1.0,
                        bounds: win.row_bounds(win.x, sign_x.ceil(), *y, m.line_h),
                        default_color: GUTTER_FG,
                        custom_glyphs: &[],
                    });
                }
                let sign = paint::sign_cell(lines.hints(*line));
                if let Some(sign) = sign.and_then(|sign| signs.get(win.view, *line, &[sign])) {
                    text_areas.push(glyphon::TextArea {
                        buffer: sign,
                        left: sign_x,
                        top: *y,
                        scale: 1.0,
                        bounds: win.row_bounds(sign_x, win.text_x().round(), *y, m.line_h),
                        default_color: gfx::DEFAULT_FG,
                        custom_glyphs: &[],
                    });
                }
            }
            for (line, y) in &visible[wi] {
                let buffer = if win.focused
                    && let Some((shaped, _)) = comp
                    && shaped.line == *line
                {
                    Some(&shaped.buffer)
                } else {
                    lines
                        .spans(*line)
                        .and_then(|s| cache.get(win.view, *line, s))
                };
                let Some(buffer) = buffer else {
                    continue;
                };
                text_areas.push(glyphon::TextArea {
                    buffer,
                    left: origin_x,
                    top: *y,
                    scale: 1.0,
                    bounds: win.text_bounds(*y, m.line_h),
                    default_color: gfx::DEFAULT_FG,
                    custom_glyphs: &[],
                });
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
        for (x, y, buffer, bounds) in &caret_overlays {
            text_areas.push(glyphon::TextArea {
                buffer,
                left: *x,
                top: *y,
                scale: 1.0,
                bounds: *bounds,
                default_color: gfx::BG_SRGB,
                custom_glyphs: &[],
            });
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
        // Overlay glyphs (GC-3): the panels' rows and the prompt's message and
        // input rows render through the second text renderer, above the
        // over-text quads that painted their boxes.
        let mut overlay_areas: Vec<glyphon::TextArea> = Vec::new();
        for panel in &panels {
            let [x, y, w, _] = panel.rect;
            for (row, buffer) in panel.buffers.iter().enumerate() {
                let top = y + row as f32 * m.line_h;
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
                    default_color: gfx::DEFAULT_FG,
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

        // Candidate-window positioning (GU-3): the composition caret's rect —
        // the prompt input's when one is up, else the document caret's —
        // sent only when it changes, so animation frames don't spam the
        // window system. Sent outside composition too: the IME needs the
        // rect *before* the first preedit to open in the right place.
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
            // A suboptimal acquire is a *success* carrying a usable texture —
            // the swapchain merely mismatches some surface property. Certain
            // compositor/driver pairs report it persistently (niri + NVIDIA
            // on Wayland), so treating it as a failure freezes the window at
            // its last presented frame while the loop stays fully live.
            // Present as-is: the config already tracks the latest size, so an
            // immediate reconfigure could churn the swapchain every frame
            // without clearing the report; resizes reconfigure separately.
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                log::trace!("suboptimal surface acquire; presenting anyway");
                frame
            }
            // Transient: skip, but ask for another redraw — this one was
            // content-driven, so waiting for the window system to volunteer
            // a frame would freeze applied state off-screen.
            state @ (wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded) => {
                log::debug!("surface acquire {state:?}: frame skipped");
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                return Ok(());
            }
            // The surface wants reconfiguring before another acquire can
            // succeed; without this, an Outdated report that no winit resize
            // accompanies would never clear.
            state @ (wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost) => {
                log::debug!("surface acquire {state:?}: reconfiguring, frame skipped");
                gfx.reconfigure();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                return Ok(());
            }
            // A programming error surfaced by validation: log loudly, but do
            // not re-request — that would busy-spin on a permanent failure.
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
            // quad draw that follows a text draw. (Found at GC-3: without
            // this, the over-text range re-drew a slice of glyphon's glyph
            // vertices — visually a no-op, which masked it since GC-1.)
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
        // Redraw-after-present (GU-8): while the interpolator is live, the
        // next frame is requested here and the *platform* paces it — Wayland
        // frame callbacks, Fifo backpressure elsewhere. No timer cadence.
        if animating && let Some(window) = &self.window {
            window.request_redraw();
        }

        let anchors: Vec<(ViewId, u64)> = wins.iter().map(|win| (win.view, win.top_line)).collect();
        for cache in [cache, numbers, signs] {
            cache.evict_distant(&anchors, rows);
        }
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
        // window is first visible (upstream panics otherwise, GC-5).
        let attributes = Window::default_attributes()
            .with_title("iota")
            .with_inner_size(LogicalSize::new(1200.0, 800.0))
            .with_visible(false);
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
        // The AccessKit adapter must see every window event before the app
        // handles it (its documented contract; it tracks focus and window
        // geometry for the AT-SPI side from these).
        if let (Some(adapter), Some(window)) = (self.access.as_mut(), self.window.as_ref()) {
            adapter.process_event(window, &event);
        }
        match event {
            WindowEvent::CloseRequested => {
                // A live prompt answers "cancelled" (best-effort) so the
                // server's awaiting command resolves instead of dying with
                // the connection.
                while let Some(front) = self.prompts.pop_front() {
                    let _ = self
                        .client
                        .respond(front.id, ClientResponse::Prompt { answer: None });
                }
                event_loop.exit()
            }
            WindowEvent::Resized(size) => {
                if let Some(gfx) = self.gfx.as_mut() {
                    gfx.resize(size.width, size.height);
                }
                // Shaped lines are width-independent (no wrap), so only the
                // grid report and the repaint follow a resize. Live scroll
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
                // Full treatment (GC-4): re-derive physical font size and
                // metrics, reconfigure the surface from the window's actual
                // inner size *now* — the follow-up `Resized` isn't ordered
                // ahead of the grid re-report below, and reporting the old
                // physical size against the new metrics computes a wrong
                // grid — then drop everything shaped or positioned at the
                // old scale.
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
                // Quit is a server command like everything else (G2-5): C-q
                // reaches the package keymap, the server replies `Shutdown`,
                // and the forwarded message ends the loop. No local intercept.
                log::trace!(
                    "key {:?} {:?} synthetic={is_synthetic}",
                    event.logical_key,
                    event.state,
                );
                if event.state == ElementState::Pressed
                    && let Some(protocol_key) = key::to_protocol(&event.logical_key, self.modifiers)
                {
                    // Modal routing (GU-12): a live prompt owns the keyboard.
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
                    self.request_redraw();
                }
                Ime::Commit(text) => {
                    log::trace!("ime commit {text:?}");
                    // GU-3: the composed string commits through the existing
                    // TextInput path; the server never learns a composition
                    // existed. A live prompt owns the commit like it owns
                    // the keyboard.
                    self.preedit = None;
                    self.preedit_shaped = None;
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
                    self.push_access_tree();
                }
                accesskit_winit::WindowEvent::ActionRequested(request) => {
                    // GU-13: read-only v1 — ignoring unsupported actions is
                    // the trait's own contract.
                    log::trace!("access action ignored: {request:?}");
                }
                accesskit_winit::WindowEvent::AccessibilityDeactivated => {
                    log::debug!("access: deactivated");
                }
            },
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // The discrete-deadline half of GU-8: message timeout (G4-8) and
        // blink flips merge into one `WaitUntil` — the loop sleeps to the
        // nearest deadline, or forever when nothing is timed. An expired
        // deadline is detected by state comparison, never by which timer
        // fired, so spurious wakes are harmless. Continuous animation frames
        // are *not* scheduled here — redraw-after-present paces those.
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
        ServerResponse, ServerTransport, in_process,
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

    /// The gallery's window, in cells of 10 by 20 px.
    fn gallery_win(client: &Client) -> paint::WinRect {
        client_win_rects(client, M, 800.0, 240.0)[0]
    }

    /// The gallery's panel as a frame paints it, its rows shaped by `shape`.
    fn painted(
        client: &Client,
        shape: impl FnMut(&[StyledSpan]) -> glyphon::Buffer,
    ) -> paint::PaintedPanel {
        let win = gallery_win(client);
        let panel = client.panel(gallery::VIEW).unwrap();
        let at = |_, col| col as f32 * M.cell_w;
        paint::PaintedPanel::lay_out(panel, &win, M, at, shape).unwrap()
    }

    /// A row nothing has been shaped for: every click on it is past its text.
    fn unshaped(_: &[StyledSpan]) -> glyphon::Buffer {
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
    fn a_click_in_the_gutter_is_column_zero() {
        let (client, _server) = gallery_client();
        let win = gallery_win(&client);
        assert_eq!(win.gutter_w, 40.0);
        let view = client.view(gallery::VIEW).unwrap();
        let cell = |left, at| {
            let mono = |_, _: &[StyledSpan], x: f32| (x / M.cell_w) as u64;
            text_cell(&win, view, left, at, M.line_h, mono)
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
            lay_out(client, &wins, gallery::VIEW, M, |g| {
                client.wheel(gallery::VIEW, 2, g)
            })
            .unwrap();
        };
        let at_top = |client: &Client| {
            let (win, view) = (gallery_win(client), client.view(gallery::VIEW).unwrap());
            let panel = client.panel(gallery::VIEW).unwrap();
            let click = text_cell(&win, view, 0.0, (0.0, 0.0), M.line_h, |_, _, _| 0);
            (
                win.top_line,
                click.unwrap().0,
                paint::panel_shows(panel, &win, M),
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
        assert_eq!(serials[0], (1, 2, 12));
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

    /// The gallery's view on a long text, every line filled, as the messages of
    /// a server scroll it.
    struct Slide {
        client: Client,
        _server: ServerTransport,
        anims: HashMap<ViewId, ScrollAnim>,
        /// How many lines the server sends: fewer than the window has room for
        /// at the end of the text.
        lines: u64,
    }

    impl Slide {
        /// At rest on line 40, twelve lines high.
        fn new() -> Self {
            let (client, server) = gallery_client();
            let mut slide = Slide {
                client,
                _server: server,
                anims: HashMap::new(),
                lines: 12,
            };
            slide.show(5, 40);
            slide.anims.clear();
            slide
        }

        /// Where the last render put the window.
        fn place(&self) -> Place {
            self.client.view(gallery::VIEW).unwrap().place
        }

        /// A render of `version` from line `top` on that says nothing of why it
        /// is there: a scroll, or the text moved.
        fn show(&mut self, version: u64, top: u64) {
            let mut place = self.place();
            place.top_line = top;
            self.render(version, place);
        }

        /// A snapshot of `version` at `place`, applied as the window applies
        /// one.
        fn render(&mut self, version: u64, place: Place) {
            let top = place.top_line;
            let line = |line: u64| iota_protocol::LineUpdate {
                line,
                spans: vec![StyledSpan {
                    text: format!("line {line} of {version}"),
                    style: StyleId(0),
                }],
                hints: vec![iota_protocol::LineHint::Fill(StyleId(1))],
            };
            let snapshot = iota_protocol::ViewSnapshot {
                view: gallery::VIEW,
                version,
                place,
                lines: (top..top + self.lines).map(line).collect(),
                cursors: Vec::new(),
            };
            let message = FromServer::Notification(ServerNotification::ViewSnapshot(snapshot));
            let wins = [gallery_win(&self.client)];
            let (client, anims) = (&mut self.client, &mut self.anims);
            let before = windows_before(client, anims, &wins, M.line_h, &message);
            client.apply_message(message).unwrap();
            slide_windows(client, anims, &before, M.line_h);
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

        /// A render of `version` that moved the window to `top` for the caret.
        fn follow(&mut self, version: u64, top: u64) {
            let mut place = self.place();
            place.top_line = top;
            place.placement += 1;
            self.render(version, place);
        }

        /// A turn of the wheel by `rows`, which the server has yet to answer.
        fn turn(&self, rows: i64) {
            let wins = [gallery_win(&self.client)];
            lay_out(&self.client, &wins, gallery::VIEW, M, |g| {
                self.client.wheel(gallery::VIEW, rows, g)
            })
            .unwrap();
        }

        /// The first row of the next frame, which shows every line of a window
        /// that is at rest.
        fn at_rest(&self) -> u64 {
            let rows = self.rows();
            assert_eq!((rows.len(), rows[0].1), (12, 0.0), "{rows:?}");
            rows[0].0
        }

        /// The rows of the next frame.
        fn rows(&self) -> Vec<(u64, f32)> {
            let win = gallery_win(&self.client);
            let offset = self.lines().anim.map_or(0.0, ScrollAnim::offset);
            rows_in_sight(&win, self.lines(), offset, M.line_h)
        }

        /// The lines of the next frame, which has no blank row.
        fn painted(&self) -> std::ops::RangeInclusive<u64> {
            let rows = self.rows();
            let (first, last) = (rows[0], rows[rows.len() - 1]);
            assert!(first.1 <= 0.0 && last.1 + M.line_h >= 240.0, "{rows:?}");
            for pair in rows.windows(2) {
                assert_eq!(pair[1].0, pair[0].0 + 1, "{rows:?}");
            }
            for &(line, _) in &rows {
                assert!(!self.lines().hints(line).is_empty());
            }
            first.0..=last.0
        }

        fn tick(&mut self, ms: u64) {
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
        let count = iota_client::layout::unwrapped_rows(view, 12);
        assert!((30..70).all(|line| count(line) == Some(1)));
        let win = gallery_win(&slide.client);
        let click = text_cell(&win, view, 0.0, (0.0, 0.0), M.line_h, |_, _, _| 0);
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

    /// A window that has to show the caret slides after it, whether the caret
    /// moved over the text or a new line pushed it out of the window.
    #[test]
    fn a_window_that_follows_its_own_edits_slides() {
        for pause in [5, 33, 80] {
            let mut slide = Slide::new();
            for enter in 1..=10 {
                let was = slide.rows()[0];
                slide.follow(5 + enter, 40 + enter);
                let is = slide.rows()[0];
                assert!(
                    was.0 == is.0 && (was.1 - is.1).abs() < 0.01,
                    "{was:?}, {is:?}"
                );
                assert!(slide.anims[&gallery::VIEW].offset() >= M.line_h);
                slide.painted();
                slide.tick(pause);
                slide.painted();
            }
            slide.tick(5_000);
            assert_eq!(slide.at_rest(), 50);
        }
    }

    /// What the server sent is the text; a kept line is the one it had before.
    #[test]
    fn a_line_the_view_holds_wins_over_a_kept_one() {
        let mut slide = Slide::new();
        slide.show(5, 46);
        slide.follow(6, 43);
        let text = |line| slide.lines().spans(line).unwrap()[0].text.clone();
        assert_eq!(text(43), "line 43 of 6");
        assert_eq!(text(42), "line 42 of 5");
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
            cache.insert(gallery::VIEW, line, Vec::new(), ());
        }
        for turn in 1..=4 {
            slide.show(5, 40 + turn * 3);
        }
        let mut shaped = 0;
        for _ in 0..5 {
            for (line, _) in slide.rows() {
                let spans = slide.lines().spans(line).unwrap();
                if cache.get(gallery::VIEW, line, spans).is_none() {
                    cache.insert(gallery::VIEW, line, spans.to_vec(), ());
                    shaped += 1;
                }
            }
            cache.evict_distant(&[(gallery::VIEW, 52)], 12);
            assert!(cache.get(gallery::VIEW, 1_000, &[]).is_none());
        }
        assert_eq!(shaped, 12);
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
        let shown = access_win(&client, &win, view, 30.0, Vec::new(), true, M);
        assert_eq!(shown.rect, (40.0, 0.0, 760.0, 240.0));
        assert_eq!(shown.left_px, 30.0);
        assert_eq!(shown.cursor, Some((2, 25)));
        assert_eq!(shown.panel.unwrap().selected, Some(1));
        let prompted = access_win(&client, &win, view, 30.0, Vec::new(), false, M);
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
        let shown = access_win(&client, &win, view, 0.0, Vec::new(), true, M);
        assert_eq!(shown.label, "Display gallery: a/b c");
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
        let shaped = paint::shape_line(&mut fonts, None, 16.0, M.line_h, 8, spans, style_of);
        let rows = [(180.0, hints.as_slice())];
        let mut under = paint::fill_quads(&win, rows, style_of, M.line_h);
        let origin = (win.origin_x(0.0), 180.0);
        let over = &mut Vec::new();
        line_span_quads(spans, style_of, &shaped, origin, M.line_h, &mut under, over);
        let [fill, word] = &under[..] else {
            panic!("expected a fill and a word, got {} quads", under.len());
        };
        assert_eq!((fill.pos, fill.size), ([40.0, 180.0], [760.0, 20.0]));
        let before = paint::x_of_byte(&shaped, "An added line, where one ".len());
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
        let panels = [painted(&client, |spans| {
            paint::shape_line(&mut fonts, None, 16.0, M.line_h, 8, spans, |id| {
                client.style(id)
            })
        })];
        // The second row is 漢字, two spaces and "Wide, selected".
        let wide = paint::x_of_byte(&panels[0].buffers[1], "漢字  ".len());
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

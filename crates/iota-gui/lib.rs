//! `iota-gui`: the GUI client (GC-1 walking skeleton; design in
//! `docs/gui.md`). A winit window painted by wgpu + glyphon, rendering the
//! client-side read model and forwarding raw input; all editor semantics live
//! on the server, so vim/base/emacs packages work unchanged.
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

mod anim;
mod clipboard;
mod gfx;
mod key;
mod metrics;
mod paint;
mod prompt;
mod stats;

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iota_client::{Client, ClientError};
use iota_protocol::{
    ClientResponse, CursorShape, FromServer, KeyEvent, Modifiers, Rgb, ServerNotification,
    ServerRequest, Style, StyleId, StyledSpan,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

use anim::ScrollAnim;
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

/// Prompt overlay box background (GC-3 chrome, like [`STATUS_BG`]).
const PROMPT_BG: Rgb = Rgb {
    r: 0x3B,
    g: 0x42,
    b: 0x52,
};

/// Prompt overlay border.
const PROMPT_BORDER: Rgb = Rgb {
    r: 0x6A,
    g: 0x74,
    b: 0x88,
};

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
}

impl Default for Options {
    fn default() -> Self {
        Options {
            font_family: None,
            font_size: 16.0,
            animate: true,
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

/// What the forwarder thread posts to the event loop (GU-5).
enum UserEvent {
    /// A server message, to be applied to the client cache on the loop thread.
    Server(Box<FromServer>),
    /// The transport's inbound channel closed: the server is gone.
    Disconnected,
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
        window: None,
        gfx: None,
        line_cache: LineCache::new(),
        status_cache: None,
        known_styles: HashSet::new(),
        modifiers: Modifiers::NONE,
        cursor_px: None,
        scroll_accum: 0.0,
        preedit: None,
        preedit_shaped: None,
        prompts: VecDeque::new(),
        ime_rect: None,
        last_message: String::new(),
        message_shown: None,
        scroll_anim: ScrollAnim::new(),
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
    window: Option<Arc<Window>>,
    gfx: Option<Gfx>,
    line_cache: LineCache<glyphon::Buffer>,
    /// The shaped status-bar line, keyed by its text.
    status_cache: Option<(String, glyphon::Buffer)>,
    /// Every style id the server has announced — distinguishes a palette
    /// *redefinition* (must clear the shaped cache: colors bake in at shape
    /// time) from the ordinary new-id extension (invalidates nothing).
    known_styles: HashSet<StyleId>,
    modifiers: Modifiers,
    /// Last pointer position, physical px (winit reports moves and clicks
    /// separately).
    cursor_px: Option<(f64, f64)>,
    scroll_accum: f32,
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
    /// Smooth-scroll interpolator (GC-2); fed by `top_line` movement observed
    /// across applied server messages, ticked once per painted frame.
    scroll_anim: ScrollAnim,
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
    line: u64,
    spans: &[StyledSpan],
) {
    if cache.get(line, spans).is_none() {
        let buffer = paint::shape_line(
            &mut gfx.font_system,
            gfx.family.as_deref(),
            gfx.font_size,
            gfx.metrics.line_h,
            spans,
            |id| client.style(id),
        );
        cache.insert(line, spans.to_vec(), buffer);
    }
}

/// Background and decoration quads for one shaped line's spans — the style
/// lookup is a parameter so document lines resolve through the server's
/// palette and a composition-spliced line through its own side table (GC-3).
fn line_span_quads(
    spans: &[StyledSpan],
    style_of: impl Fn(StyleId) -> Style,
    buffer: &glyphon::Buffer,
    y: f32,
    line_h: f32,
    under: &mut Vec<gfx::Quad>,
    over: &mut Vec<gfx::Quad>,
) {
    let mut byte = 0usize;
    for span in spans {
        let len = span.text.len();
        let style = style_of(span.style);
        if style.bg.is_some() || style.underline.is_some() || style.strikethrough {
            let (x0, x1) = paint::span_extent(buffer, byte, len);
            if let Some(bg) = style.bg {
                under.push(paint::solid(x0, y, x1 - x0, line_h, bg));
            }
            paint::decoration_quads(&style, x0, x1, y, line_h, over);
        }
        byte += len;
    }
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

    /// Click-to-caret (G4-4): pixel → (text row, char column) through the
    /// clicked line's shaped layout (GU-4), then the wire's `Mouse` message.
    /// Clicks on the status bar are ignored; a row past the buffer's cached
    /// end sends column 0 (TUI parity — the server clamps).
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
        let Some(gfx) = self.gfx.as_mut() else { return };
        let client: &Client = self.client;
        let cache = &mut self.line_cache;
        let Some((view_id, view)) = client.primary_view() else {
            return;
        };
        let m = gfx.metrics;
        let row = (py as f32 / m.line_h) as u64;
        if row >= m.text_rows(gfx.config.height as f32) {
            return;
        }
        let line = view.top_line + row;
        let col = match view.lines.get(&line) {
            Some(spans) => {
                ensure_shaped(cache, gfx, client, line, spans);
                cache
                    .get(line, spans)
                    .map(|buffer| paint::char_column_at_x(buffer, &view.line_text(line), px as f32))
                    .unwrap_or(0)
            }
            None => 0,
        };
        let result = client.click(
            view_id,
            u32::try_from(row).unwrap_or(u32::MAX),
            u32::try_from(col).unwrap_or(u32::MAX),
        );
        self.check_send(event_loop, result);
    }

    /// Wheel scroll: accumulate fractional deltas, move the viewport by whole
    /// lines (GU-2: smooth scrolling is client animation over line-quantized
    /// states — the animation itself is GC-2).
    fn wheel(&mut self, event_loop: &ActiveEventLoop, delta: MouseScrollDelta) {
        let Some(gfx) = self.gfx.as_ref() else { return };
        let lines = match delta {
            MouseScrollDelta::LineDelta(_, y) => -y,
            MouseScrollDelta::PixelDelta(pos) => -(pos.y as f32) / gfx.metrics.line_h,
        };
        self.scroll_accum += lines;
        let whole = self.scroll_accum.trunc();
        if whole != 0.0 {
            self.scroll_accum -= whole;
            if let Some((view_id, view)) = self.client.primary_view() {
                let top = view.top_line.saturating_add_signed(whole as i64);
                let result = self.client.viewport_moved(view_id, top);
                self.check_send(event_loop, result);
            }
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
            self.request_redraw();
            return;
        }

        if let FromServer::Notification(ServerNotification::StyleTable(update)) = &message {
            let redefined = update.entries.iter().any(|(id, style)| {
                self.known_styles.contains(id) && self.client.style(*id) != *style
            });
            if redefined {
                self.line_cache.clear();
            }
            self.known_styles
                .extend(update.entries.iter().map(|(id, _)| *id));
        }

        let before = self
            .client
            .primary_view()
            .map(|(id, view)| (id, view.top_line));

        if let Err(err) = self.client.apply_message(message) {
            self.check_send(event_loop, Err(err));
            return;
        }
        if !self.client.is_running() {
            event_loop.exit();
            return;
        }
        // Applied state may have moved the caret line or its spans out from
        // under a live composition; the spliced shape rebuilds at next paint.
        self.preedit_shaped = None;

        // Scroll interpolation (GC-2): any `top_line` movement of the primary
        // view — delta scroll, snapshot re-sync, a mirror's scroll — feeds the
        // animation through this one observation point.
        if self.options.animate
            && let (Some((id0, top0)), Some((id1, top1))) = (
                before,
                self.client
                    .primary_view()
                    .map(|(id, view)| (id, view.top_line)),
            )
            && id0 == id1
            && top0 != top1
            && let Some(gfx) = self.gfx.as_ref()
        {
            let delta = (i128::from(top1) - i128::from(top0))
                .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
            let was_active = self.scroll_anim.active();
            self.scroll_anim.scrolled(
                delta,
                gfx.metrics.line_h,
                gfx.metrics.text_rows(gfx.config.height as f32),
            );
            if !was_active {
                self.last_frame = None;
            }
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

        self.request_redraw();
    }

    fn paint(&mut self) -> Result<(), GuiError> {
        let Some(gfx) = self.gfx.as_mut() else {
            return Ok(());
        };
        let client: &Client = self.client;
        let cache = &mut self.line_cache;
        let Some((view_id, view)) = client.primary_view() else {
            return Ok(());
        };

        // The animation clock (GC-2): tick the interpolator by the time since
        // the previous frame, clamped so a stall slows the animation instead
        // of teleporting it; the first frame after idle ticks with dt 0.
        let frame_start = Instant::now();
        let dt = self.last_frame.map_or(Duration::ZERO, |prev| {
            (frame_start - prev).min(anim::MAX_FRAME_DT)
        });
        let animating = self.scroll_anim.tick(dt);
        self.last_frame = animating.then_some(frame_start);
        let offset = self.scroll_anim.offset();

        let width = gfx.config.width as f32;
        let height = gfx.config.height as f32;
        let m = gfx.metrics;
        let rows = m.text_rows(height);
        let status_y = rows as f32 * m.line_h;
        let top = view.top_line;

        // Pass 1: shape everything this frame needs (mutates the caches).
        // Mid-animation the row range extends past the grid edges; lines that
        // scrolled out a frame ago are still in the sparse cache, and a
        // genuinely absent line paints as background while passing through.
        let mut visible: Vec<(u64, f32)> = Vec::new();
        for i in paint::visible_range(offset, m.line_h, status_y) {
            let Some(line) = top.checked_add_signed(i) else {
                continue;
            };
            if let Some(spans) = view.lines.get(&line) {
                ensure_shaped(cache, gfx, client, line, spans);
                visible.push((line, i as f32 * m.line_h + offset));
            }
        }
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
                &spliced.spans,
                |id| spliced.style(id),
            );
            let msg = paint::shape_plain(
                &mut gfx.font_system,
                gfx.family.as_deref(),
                gfx.font_size,
                m.line_h,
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

        // Pass 2: build quads and text areas over the (now immutable) caches.
        let mut under: Vec<gfx::Quad> = Vec::new();
        let mut over: Vec<gfx::Quad> = Vec::new();

        for (line, y) in &visible {
            // The composition line's quads come from the spliced spans and
            // their side table (GC-3) — including the preedit backdrop and
            // underline, which are just span styling there.
            if let Some((shaped, _)) = comp
                && shaped.line == *line
            {
                line_span_quads(
                    &shaped.spliced.spans,
                    |id| shaped.spliced.style(id),
                    &shaped.buffer,
                    *y,
                    m.line_h,
                    &mut under,
                    &mut over,
                );
                continue;
            }
            let Some(spans) = view.lines.get(line) else {
                continue;
            };
            let Some(buffer) = cache.get(*line, spans) else {
                continue;
            };
            line_span_quads(
                spans,
                |id| client.style(id),
                buffer,
                *y,
                m.line_h,
                &mut under,
                &mut over,
            );
        }

        // Carets (P4-25): shape from the server's per-view `CursorStyle`,
        // position through the shaped layout. Block paints under the glyphs
        // (legibility), bar/underline over. Blink (GU-11) skips the caret
        // quads in the hidden phase; an unfocused window pauses blink and
        // halves the caret alpha instead.
        let cursor_style = client.cursor_style(view_id);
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
        let mut caret_overlays: Vec<(f32, f32, glyphon::Buffer)> = Vec::new();
        for cursor in &view.cursors {
            // Signed row: mid-animation a caret can sit on a line above the
            // viewport top, partially visible at the edge.
            let row = i128::from(cursor.line) - i128::from(top);
            let y = row as f32 * m.line_h + offset;
            if y + m.line_h <= 0.0 || y >= status_y {
                continue;
            }
            let text = view.line_text(cursor.line);
            // Composition line (GC-3): positions resolve through the spliced
            // layout. The primary caret *is* the composition caret — a solid
            // bar at the preedit cursor, shape and blink suppressed; block
            // cluster overlays are skipped (the spliced text is not the
            // document text). Secondary carets shift past the splice point.
            if let Some((shaped, preedit)) = comp
                && cursor.line == shaped.line
            {
                let (byte, caret_shown) = if cursor.primary {
                    match paint::preedit_caret_byte(&shaped.spliced, &preedit.text, preedit.cursor)
                    {
                        Some(byte) => (byte, true),
                        None => (shaped.spliced.preedit_start, false),
                    }
                } else {
                    let byte = paint::byte_of_char_column(&text, cursor.column);
                    (shaped.spliced.map_byte(byte), caret_visible)
                };
                let x = paint::x_of_byte(&shaped.buffer, byte);
                let advance = paint::advance_at_byte(&shaped.buffer, byte).unwrap_or(m.cell_w);
                if cursor.primary {
                    primary_caret = Some((x, y, advance));
                    if caret_shown {
                        over.push(paint::caret_quad(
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
                    over.push(paint::caret_quad(shape, x, y, advance, m.line_h, alpha));
                }
                continue;
            }
            let byte = paint::byte_of_char_column(&text, cursor.column);
            let (x, advance, cluster) = match view
                .lines
                .get(&cursor.line)
                .and_then(|s| cache.get(cursor.line, s))
            {
                Some(buffer) => (
                    paint::x_of_byte(buffer, byte),
                    paint::advance_at_byte(buffer, byte).unwrap_or(m.cell_w),
                    paint::cluster_at_byte(buffer, byte),
                ),
                None => (cursor.column as f32 * m.cell_w, m.cell_w, None),
            };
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
                    under.push(quad);
                    if let Some((start, end)) = cluster {
                        let overlay = paint::shape_plain(
                            &mut gfx.font_system,
                            gfx.family.as_deref(),
                            gfx.font_size,
                            m.line_h,
                            &text[start..end],
                            gfx::BG_SRGB,
                        );
                        caret_overlays.push((x, y, overlay));
                    }
                }
                CursorShape::Bar | CursorShape::Underline => over.push(quad),
            }
        }

        // Everything above is document content: clip it to the text region so
        // quads riding the animation offset never bleed into the status bar
        // (glyphs are clipped by their `TextBounds` below).
        let mut under: Vec<gfx::Quad> = under
            .into_iter()
            .filter_map(|quad| paint::clip_quad(quad, status_y))
            .collect();
        let mut over: Vec<gfx::Quad> = over
            .into_iter()
            .filter_map(|quad| paint::clip_quad(quad, status_y))
            .collect();

        // Status bar: the reserved bottom row (chrome the server never paints).
        under.push(paint::solid(
            0.0,
            status_y,
            width,
            height - status_y,
            STATUS_BG,
        ));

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
                pp.input_y,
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

        let mut text_areas: Vec<glyphon::TextArea> = Vec::with_capacity(visible.len() + 2);
        // Document glyphs clip at the status bar — an edge line sliding
        // through mid-animation must not paint into the chrome; chrome itself
        // clips at the window edge.
        let doc_bounds = |y: f32| glyphon::TextBounds {
            left: 0,
            top: y as i32,
            right: width as i32,
            bottom: ((y + m.line_h).min(status_y)) as i32,
        };
        let chrome_bounds = |y: f32| glyphon::TextBounds {
            left: 0,
            top: y as i32,
            right: width as i32,
            bottom: ((y + m.line_h).min(height)) as i32,
        };
        for (line, y) in &visible {
            let buffer = if let Some((shaped, _)) = comp
                && shaped.line == *line
            {
                Some(&shaped.buffer)
            } else {
                view.lines.get(line).and_then(|s| cache.get(*line, s))
            };
            let Some(buffer) = buffer else {
                continue;
            };
            text_areas.push(glyphon::TextArea {
                buffer,
                left: 0.0,
                top: *y,
                scale: 1.0,
                bounds: doc_bounds(*y),
                default_color: gfx::DEFAULT_FG,
                custom_glyphs: &[],
            });
        }
        for (x, y, buffer) in &caret_overlays {
            text_areas.push(glyphon::TextArea {
                buffer,
                left: *x,
                top: *y,
                scale: 1.0,
                bounds: doc_bounds(*y),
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
        // Overlay glyphs (GC-3): the prompt's message and input rows render
        // through the second text renderer, above the over-text quads that
        // painted the box.
        let mut overlay_areas: Vec<glyphon::TextArea> = Vec::new();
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
            let rect = (
                x as i32,
                y as i32,
                w.max(1.0).ceil() as u32,
                m.line_h.ceil() as u32,
            );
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

        let wgpu::CurrentSurfaceTexture::Success(frame) = gfx.surface.get_current_texture() else {
            // Lost/outdated/timed-out surface: skip the frame but ask for
            // another — this redraw was content-driven, so waiting for the
            // window system to volunteer one would freeze the previous frame
            // on screen (a resize reconfigures the surface separately).
            if let Some(window) = &self.window {
                window.request_redraw();
            }
            return Ok(());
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

        cache.evict_distant(top, rows);
        Ok(())
    }
}

impl ApplicationHandler<UserEvent> for App<'_> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title("iota")
            .with_inner_size(LogicalSize::new(1200.0, 800.0));
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(err) => return self.fail(event_loop, err.into()),
        };
        window.set_ime_allowed(true);
        match Gfx::new(
            window.clone(),
            self.options.font_family.clone(),
            self.options.font_size,
        ) {
            Ok(gfx) => self.gfx = Some(gfx),
            Err(err) => return self.fail(event_loop, err),
        }
        self.window = Some(window);
        self.report_size(event_loop);
        self.request_redraw();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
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
                // grid report and the repaint follow a resize. A live scroll
                // animation snaps: its offset was computed against the old
                // geometry.
                self.scroll_anim.snap();
                self.last_frame = None;
                self.report_size(event_loop);
                self.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                // Basic handling only (full treatment is GC-4): re-derive
                // physical font size and metrics, drop everything shaped at
                // the old size.
                if let Some(gfx) = self.gfx.as_mut()
                    && let Err(err) = gfx.rescale(scale_factor as f32)
                {
                    return self.fail(event_loop, err);
                }
                self.line_cache.clear();
                self.status_cache = None;
                self.preedit_shaped = None;
                self.scroll_anim.snap();
                self.last_frame = None;
                self.report_size(event_loop);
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
                        Some(front) => front.input.insert(&text),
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

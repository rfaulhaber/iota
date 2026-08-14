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
//! chrome changing, or the window system asking.

mod gfx;
mod key;
mod metrics;
mod paint;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iota_client::{Client, ClientError};
use iota_protocol::{
    CursorShape, FromServer, Modifiers, Rgb, ServerNotification, StyleId, StyledSpan,
};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

use gfx::Gfx;
use paint::LineCache;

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

/// Preedit overlay background (GU-3): distinguishable from the document
/// without claiming a palette entry.
const PREEDIT_BG: Rgb = Rgb {
    r: 0x3A,
    g: 0x44,
    b: 0x66,
};

/// Client-local presentation knobs (GU-10): flags/env in v1, never editor
/// state — the server has no business knowing the font.
#[derive(Debug, Clone)]
pub struct Options {
    /// Font family name; `None` = the system monospace font.
    pub font_family: Option<String>,
    /// Font size in logical pixels.
    pub font_size: f32,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            font_family: None,
            font_size: 16.0,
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
        last_message: String::new(),
        message_shown: None,
        result: Ok(()),
    };
    event_loop.run_app(&mut app)?;
    let result = app.result;
    // Best-effort (P4-19, TUI parity): lets the server reclaim the session
    // immediately instead of waiting on socket EOF.
    let _ = client.goodbye();
    result
}

/// IME composition state (GU-3): client-local chrome, drawn at the caret and
/// never sent to the server; the composed string commits via `TextInput`.
struct Preedit {
    text: String,
    /// Shaped lazily at paint time; dropped on scale/font changes.
    buffer: Option<glyphon::Buffer>,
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
    last_message: String,
    message_shown: Option<Instant>,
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

    /// Click-to-caret (G4-4): pixel → (text row, char column) through the
    /// clicked line's shaped layout (GU-4), then the wire's `Mouse` message.
    /// Clicks on the status bar are ignored; a row past the buffer's cached
    /// end sends column 0 (TUI parity — the server clamps).
    fn click(&mut self, event_loop: &ActiveEventLoop) {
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

    /// Apply one forwarded server message (GU-5) and the client-side policy
    /// that hangs off it: palette-redefinition cache clears, the message
    /// timer, shutdown, and the redraw the message implies.
    fn apply_server_message(&mut self, event_loop: &ActiveEventLoop, message: FromServer) {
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

        if let Err(err) = self.client.apply_message(message) {
            self.check_send(event_loop, Err(err));
            return;
        }
        if !self.client.is_running() {
            event_loop.exit();
            return;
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

        let width = gfx.config.width as f32;
        let height = gfx.config.height as f32;
        let m = gfx.metrics;
        let rows = m.text_rows(height);
        let top = view.top_line;

        // Pass 1: shape everything this frame needs (mutates the caches).
        let mut visible: Vec<(u64, f32)> = Vec::new();
        for i in 0..rows {
            let line = top + i;
            if let Some(spans) = view.lines.get(&line) {
                ensure_shaped(cache, gfx, client, line, spans);
                visible.push((line, i as f32 * m.line_h));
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
        if let Some(preedit) = &mut self.preedit
            && preedit.buffer.is_none()
        {
            preedit.buffer = Some(paint::shape_plain(
                &mut gfx.font_system,
                gfx.family.as_deref(),
                gfx.font_size,
                m.line_h,
                &preedit.text,
                glyphon::Color::rgb(0xFF, 0xFF, 0xFF),
            ));
        }

        // Pass 2: build quads and text areas over the (now immutable) caches.
        let mut under: Vec<gfx::Quad> = Vec::new();
        let mut over: Vec<gfx::Quad> = Vec::new();

        for (line, y) in &visible {
            let Some(spans) = view.lines.get(line) else {
                continue;
            };
            let Some(buffer) = cache.get(*line, spans) else {
                continue;
            };
            let mut byte = 0usize;
            for span in spans {
                let len = span.text.len();
                let style = client.style(span.style);
                if style.bg.is_some() || style.underline.is_some() || style.strikethrough {
                    let (x0, x1) = paint::span_extent(buffer, byte, len);
                    if let Some(bg) = style.bg {
                        under.push(paint::solid(x0, *y, x1 - x0, m.line_h, bg));
                    }
                    paint::decoration_quads(&style, x0, x1, *y, m.line_h, &mut over);
                }
                byte += len;
            }
        }

        // Carets (P4-25): shape from the server's per-view `CursorStyle`,
        // position through the shaped layout. Block paints under the glyphs
        // (legibility), bar/underline over; blink is GC-2's animation clock.
        let shape = client
            .cursor_style(view_id)
            .map_or(CursorShape::Block, |style| style.shape);
        let mut primary_caret: Option<(f32, f32)> = None;
        // A block caret hides its glyph (light block, light glyph), so the
        // covered cluster is repainted in the background color on top — the
        // terminal's reverse-video cursor, done with paint.
        let mut caret_overlays: Vec<(f32, f32, glyphon::Buffer)> = Vec::new();
        for cursor in &view.cursors {
            let Some(row) = cursor.line.checked_sub(top).filter(|row| *row < rows) else {
                continue;
            };
            let y = row as f32 * m.line_h;
            let text = view.line_text(cursor.line);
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
                primary_caret = Some((x, y));
            }
            let alpha = if cursor.primary { 0.9 } else { 0.5 };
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

        // Preedit overlay (GU-3), carried at spike fidelity: backdrop +
        // marker under the composition text at the caret. Mid-line overlap
        // with following document glyphs is a known GC-3 item.
        let mut preedit_area: Option<(f32, f32, f32)> = None;
        if let (Some(preedit), Some((x, y))) = (&self.preedit, primary_caret) {
            let w = preedit
                .buffer
                .as_ref()
                .map(|buffer| paint::x_of_byte(buffer, preedit.text.len()))
                .unwrap_or(m.cell_w)
                .max(m.cell_w);
            under.push(paint::solid(x, y, w, m.line_h, PREEDIT_BG));
            over.push(paint::solid(
                x,
                y + m.line_h - 2.0,
                w,
                2.0,
                Rgb {
                    r: 0xD8,
                    g: 0xDE,
                    b: 0xE9,
                },
            ));
            preedit_area = Some((x, y, w));
        }

        // Status bar: the reserved bottom row (chrome the server never paints).
        let status_y = rows as f32 * m.line_h;
        under.push(paint::solid(
            0.0,
            status_y,
            width,
            height - status_y,
            STATUS_BG,
        ));

        let mut text_areas: Vec<glyphon::TextArea> = Vec::with_capacity(visible.len() + 2);
        let bounds_for = |y: f32| glyphon::TextBounds {
            left: 0,
            top: y as i32,
            right: width as i32,
            bottom: ((y + m.line_h).min(height)) as i32,
        };
        for (line, y) in &visible {
            let Some(buffer) = view.lines.get(line).and_then(|s| cache.get(*line, s)) else {
                continue;
            };
            text_areas.push(glyphon::TextArea {
                buffer,
                left: 0.0,
                top: *y,
                scale: 1.0,
                bounds: bounds_for(*y),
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
                bounds: bounds_for(*y),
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
                bounds: bounds_for(status_y),
                default_color: gfx::DEFAULT_FG,
                custom_glyphs: &[],
            });
        }
        if let (Some(preedit), Some((x, y, _))) = (&self.preedit, preedit_area)
            && let Some(buffer) = &preedit.buffer
        {
            text_areas.push(glyphon::TextArea {
                buffer,
                left: x,
                top: y,
                scale: 1.0,
                bounds: bounds_for(y),
                default_color: glyphon::Color::rgb(0xFF, 0xFF, 0xFF),
                custom_glyphs: &[],
            });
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
            pass.draw(0..4, split as u32..quads.len() as u32);
        }
        gfx.queue.submit([encoder.finish()]);
        gfx.queue.present(frame);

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
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(gfx) = self.gfx.as_mut() {
                    gfx.resize(size.width, size.height);
                }
                // Shaped lines are width-independent (no wrap), so only the
                // grid report and the repaint follow a resize.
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
                if let Some(preedit) = &mut self.preedit {
                    preedit.buffer = None;
                }
                self.report_size(event_loop);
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
            WindowEvent::KeyboardInput { event, .. } => {
                // Quit is a server command like everything else (G2-5): C-q
                // reaches the package keymap, the server replies `Shutdown`,
                // and the forwarded message ends the loop. No local intercept.
                if event.state == ElementState::Pressed
                    && let Some(protocol_key) = key::to_protocol(&event.logical_key, self.modifiers)
                {
                    let result = self.client.send_key(protocol_key);
                    self.check_send(event_loop, result);
                }
            }
            WindowEvent::Ime(ime) => match ime {
                Ime::Preedit(text, _cursor) => {
                    self.preedit = (!text.is_empty()).then_some(Preedit { text, buffer: None });
                    self.request_redraw();
                }
                Ime::Commit(text) => {
                    // GU-3: the composed string commits through the existing
                    // TextInput path; the server never learns a composition
                    // existed.
                    self.preedit = None;
                    let result = self.client.send_text(text);
                    self.check_send(event_loop, result);
                    self.request_redraw();
                }
                _ => {}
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
            UserEvent::Server(message) => self.apply_server_message(event_loop, *message),
            UserEvent::Disconnected => {
                log::info!("server connection closed");
                event_loop.exit();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // G4-8: clear a stale message without polling — the loop sleeps until
        // exactly the deadline, or forever when there is nothing to time out.
        match self.message_shown {
            Some(since) if since.elapsed() >= MESSAGE_TIMEOUT => {
                self.message_shown = None;
                self.last_message.clear();
                self.client.clear_message();
                self.request_redraw();
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            Some(since) => {
                event_loop.set_control_flow(ControlFlow::WaitUntil(since + MESSAGE_TIMEOUT));
            }
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

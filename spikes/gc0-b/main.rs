//! GC-0 spike B: winit + vello + parley painting a live iota daemon's
//! `ViewState`. Throwaway measurement code: the sibling of gc0-a with the
//! rendering stack swapped. The harness, benches, and output format match.

use std::sync::Arc;
use std::time::Instant;

use iota_client::Client;
use iota_protocol::{KeyCode, KeyEvent, Modifiers, Rgb};
use parley::{
    FontContext, FontFamily, FontStyle, FontWeight, Layout, LayoutContext, LineHeight,
    StyleProperty,
};
use vello::kurbo::{Affine, Rect};
use vello::peniko::color::{AlphaColor, Srgb};
use vello::peniko::{Brush, Color, Fill};
use vello::util::{RenderContext, RenderSurface};
use vello::wgpu::{self, CurrentSurfaceTexture};
use vello::{AaConfig, Renderer, RendererOptions, Scene};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, Ime, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

const FONT_SIZE: f32 = 16.0;
const LINE_HEIGHT: f32 = 20.0;
const BG: Color = Color::from_rgb8(0x1E, 0x1E, 0x2E);
const DEFAULT_FG: Color = Color::from_rgb8(0xD8, 0xDE, 0xE9);
const CARET: Color = Color::from_rgb8(0xD8, 0xDE, 0xE9);

struct Args {
    font_dir: Option<String>,
    extra_fonts: Vec<String>,
    file: Option<String>,
    bench: Option<(String, u32)>,
    no_cache: bool,
}

fn parse_args() -> Args {
    let mut args = Args {
        font_dir: None,
        extra_fonts: Vec::new(),
        file: None,
        bench: None,
        no_cache: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--font-dir" => args.font_dir = it.next(),
            "--font-file" => args.extra_fonts.extend(it.next()),
            "--file" => args.file = it.next(),
            "--no-cache" => args.no_cache = true,
            "--bench" => {
                let spec = it.next().unwrap();
                let (kind, n) = spec.split_once(':').unwrap();
                args.bench = Some((kind.to_owned(), n.parse().unwrap()));
            }
            other => panic!("unknown arg {other}"),
        }
    }
    args
}

fn socket_path() -> String {
    iota_protocol::resolve_socket_path(
        std::env::var("IOTA_SOCKET").ok().as_deref(),
        std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
        iota_protocol::current_uid(),
    )
}

fn percentile(sorted: &[u128], p: f64) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx]
}

#[derive(Default)]
struct Stats {
    roundtrip_us: Vec<u128>,
    /// Everything before surface acquire: layout building, scene building,
    /// and vello's render_to_texture (its compute+raster submission). This is
    /// the same boundary gc0-a draws before its acquire.
    paint_us: Vec<u128>,
    presented: u32,
}

impl Stats {
    fn summarize(&self, label: &str) {
        let mut rt = self.roundtrip_us.clone();
        let mut pt = self.paint_us.clone();
        rt.sort_unstable();
        pt.sort_unstable();
        println!(
            "SUMMARY {label} n={} roundtrip_us p50={} p95={} max={} prep_us n={} p50={} p95={} max={} presented={}",
            rt.len(),
            percentile(&rt, 0.5),
            percentile(&rt, 0.95),
            rt.last().copied().unwrap_or(0),
            pt.len(),
            percentile(&pt, 0.5),
            percentile(&pt, 0.95),
            pt.last().copied().unwrap_or(0),
            self.presented,
        );
    }
}

struct CachedLine {
    key: Vec<iota_protocol::StyledSpan>,
    text: String,
    layout: Layout<Brush>,
}

struct Gfx {
    context: RenderContext,
    surface: RenderSurface<'static>,
    renderer: Renderer,
    scene: Scene,
    font_cx: FontContext,
    layout_cx: LayoutContext<Brush>,
    cell_w: f32,
}

fn color(rgb: Rgb) -> Color {
    Color::from_rgb8(rgb.r, rgb.g, rgb.b)
}

struct App {
    args: Args,
    client: Client,
    window: Option<Arc<Window>>,
    gfx: Option<Gfx>,
    modifiers: Modifiers,
    line_cache: std::collections::HashMap<u64, CachedLine>,
    stats: Stats,
    bench_step: u32,
    pending_input: Option<Instant>,
    preedit: Option<String>,
    scroll_accum: f32,
}

/// Shape one logical line: concatenate span texts, then color/weight/style
/// each span's byte range. Whole-line shaping (GU-7) comes directly from
/// parley's ranged builder.
fn shape_line(
    font_cx: &mut FontContext,
    layout_cx: &mut LayoutContext<Brush>,
    client: &Client,
    spans: &[iota_protocol::StyledSpan],
    scale: f32,
) -> (String, Layout<Brush>) {
    let text: String = spans.iter().map(|span| span.text.as_str()).collect();
    let mut builder = layout_cx.ranged_builder(font_cx, &text, scale, true);
    builder.push_default(FontFamily::from("JetBrains Mono"));
    builder.push_default(StyleProperty::FontSize(FONT_SIZE));
    builder.push_default(LineHeight::Absolute(LINE_HEIGHT));
    builder.push_default(StyleProperty::Brush(Brush::Solid(DEFAULT_FG)));
    let mut offset = 0usize;
    for span in spans {
        let range = offset..offset + span.text.len();
        offset = range.end;
        let style = client.style(span.style);
        if let Some(fg) = style.fg {
            builder.push(StyleProperty::Brush(Brush::Solid(color(fg))), range.clone());
        }
        if style.bold {
            builder.push(StyleProperty::FontWeight(FontWeight::BOLD), range.clone());
        }
        if style.italic {
            builder.push(StyleProperty::FontStyle(FontStyle::Italic), range.clone());
        }
    }
    let mut layout = builder.build(&text);
    layout.break_all_lines(None);
    (text, layout)
}

/// Append a shaped line's glyph runs to the scene at `(0, y)`.
fn draw_layout(scene: &mut Scene, layout: &Layout<Brush>, y: f64) {
    let transform = Affine::translate((0.0, y));
    for line in layout.lines() {
        for item in line.items() {
            let parley::PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };
            let style = glyph_run.style();
            let mut x = glyph_run.offset();
            let baseline = glyph_run.baseline();
            let run = glyph_run.run();
            let font = run.font();
            let font_size = run.font_size();
            let synthesis = run.synthesis();
            let glyph_xform = synthesis
                .skew()
                .map(|angle| Affine::skew(angle.to_radians().tan() as f64, 0.0));
            scene
                .draw_glyphs(font)
                .brush(&style.brush)
                .hint(true)
                .transform(transform)
                .glyph_transform(glyph_xform)
                .font_size(font_size)
                .normalized_coords(run.normalized_coords())
                .draw(
                    Fill::NonZero,
                    glyph_run.glyphs().map(|glyph| {
                        let gx = x + glyph.x;
                        let gy = baseline + glyph.y;
                        x += glyph.advance;
                        vello::Glyph {
                            id: glyph.id,
                            x: gx,
                            y: gy,
                        }
                    }),
                );
        }
    }
}

impl App {
    fn translate_key(&self, event: &winit::event::KeyEvent) -> Option<KeyEvent> {
        let code = match &event.logical_key {
            Key::Named(named) => match named {
                NamedKey::Enter => KeyCode::Enter,
                NamedKey::Tab => KeyCode::Tab,
                NamedKey::Backspace => KeyCode::Backspace,
                NamedKey::Delete => KeyCode::Delete,
                NamedKey::Insert => KeyCode::Insert,
                NamedKey::Escape => KeyCode::Escape,
                NamedKey::ArrowUp => KeyCode::Up,
                NamedKey::ArrowDown => KeyCode::Down,
                NamedKey::ArrowLeft => KeyCode::Left,
                NamedKey::ArrowRight => KeyCode::Right,
                NamedKey::Home => KeyCode::Home,
                NamedKey::End => KeyCode::End,
                NamedKey::PageUp => KeyCode::PageUp,
                NamedKey::PageDown => KeyCode::PageDown,
                NamedKey::Space => KeyCode::Char(' '),
                NamedKey::F1 => KeyCode::Function(1),
                NamedKey::F2 => KeyCode::Function(2),
                NamedKey::F3 => KeyCode::Function(3),
                NamedKey::F4 => KeyCode::Function(4),
                NamedKey::F5 => KeyCode::Function(5),
                NamedKey::F6 => KeyCode::Function(6),
                NamedKey::F7 => KeyCode::Function(7),
                NamedKey::F8 => KeyCode::Function(8),
                NamedKey::F9 => KeyCode::Function(9),
                NamedKey::F10 => KeyCode::Function(10),
                NamedKey::F11 => KeyCode::Function(11),
                NamedKey::F12 => KeyCode::Function(12),
                _ => return None,
            },
            Key::Character(s) => {
                let mut chars = s.chars();
                let c = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                KeyCode::Char(c)
            }
            _ => return None,
        };
        Some(KeyEvent::new(code, self.modifiers))
    }

    fn roundtrip(&mut self, send: impl FnOnce(&Client) -> Result<(), iota_client::ClientError>) {
        self.client.drain().unwrap();
        let t0 = Instant::now();
        send(&self.client).unwrap();
        self.client.tick().unwrap();
        self.stats.roundtrip_us.push(t0.elapsed().as_micros());
        self.pending_input = Some(t0);
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn paint(&mut self) {
        let Some(gfx) = &mut self.gfx else { return };
        let t0 = Instant::now();

        let Some((_, view)) = self.client.primary_view() else {
            return;
        };
        let width = gfx.surface.config.width as f32;
        let height = gfx.surface.config.height as f32;
        let scale = self.window.as_ref().map(|w| w.scale_factor() as f32).unwrap_or(1.0);
        let cell_w = gfx.cell_w;
        let line_h = LINE_HEIGHT * scale;
        let rows = ((height / line_h) as u64).saturating_sub(1).max(1);

        if self.args.no_cache {
            self.line_cache.clear();
        }

        gfx.scene.reset();

        for i in 0..rows {
            let line_no = view.top_line + i;
            let Some(spans) = view.lines.get(&line_no) else { continue };
            let y = i as f32 * line_h;
            let stale = self
                .line_cache
                .get(&line_no)
                .map(|cached| &cached.key != spans)
                .unwrap_or(true);
            if stale {
                let (text, layout) =
                    shape_line(&mut gfx.font_cx, &mut gfx.layout_cx, &self.client, spans, scale);
                self.line_cache.insert(
                    line_no,
                    CachedLine {
                        key: spans.clone(),
                        text,
                        layout,
                    },
                );
            }
            // Span background rects.
            let mut x = 0.0f32;
            for span in spans {
                let w = span.text.chars().count() as f32 * cell_w;
                if let Some(bg) = self.client.style(span.style).bg {
                    gfx.scene.fill(
                        Fill::NonZero,
                        Affine::IDENTITY,
                        color(bg),
                        None,
                        &Rect::new(x as f64, y as f64, (x + w) as f64, (y + line_h) as f64),
                    );
                }
                x += w;
            }
            let cached = &self.line_cache[&line_no];
            draw_layout(&mut gfx.scene, &cached.layout, y as f64);
        }

        // Carets.
        for cursor in &view.cursors {
            if cursor.line < view.top_line || cursor.line >= view.top_line + rows {
                continue;
            }
            let x = cursor.column as f32 * cell_w;
            let y = (cursor.line - view.top_line) as f32 * line_h;
            let alpha = if cursor.primary { 0.9 } else { 0.5 };
            let caret: AlphaColor<Srgb> = CARET.with_alpha(alpha);
            gfx.scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                caret,
                None,
                &Rect::new(x as f64, y as f64, (x + cell_w) as f64, (y + line_h) as f64),
            );
        }

        // IME preedit overlay (GU-3): composition drawn client-side at the
        // caret; the server never sees it.
        if let Some(preedit) = self.preedit.clone() {
            if let Some(cursor) = view.cursors.iter().find(|c| c.primary).copied() {
                if cursor.line >= view.top_line && cursor.line < view.top_line + rows {
                    let x = cursor.column as f32 * cell_w;
                    let y = (cursor.line - view.top_line) as f32 * line_h;
                    let w = (preedit.chars().count() as f32 * cell_w).max(cell_w);
                    gfx.scene.fill(
                        Fill::NonZero,
                        Affine::IDENTITY,
                        Color::from_rgb8(0x2E, 0x3A, 0x59),
                        None,
                        &Rect::new(x as f64, y as f64, (x + w) as f64, (y + line_h) as f64),
                    );
                    gfx.scene.fill(
                        Fill::NonZero,
                        Affine::IDENTITY,
                        CARET,
                        None,
                        &Rect::new(
                            x as f64,
                            (y + line_h - 2.0) as f64,
                            (x + w) as f64,
                            (y + line_h) as f64,
                        ),
                    );
                    let preedit_spans = [iota_protocol::StyledSpan {
                        text: preedit,
                        style: iota_protocol::StyleId(0),
                    }];
                    let (_, layout) = shape_line(
                        &mut gfx.font_cx,
                        &mut gfx.layout_cx,
                        &self.client,
                        &preedit_spans,
                        scale,
                    );
                    draw_layout(&mut gfx.scene, &layout, y as f64);
                }
            }
        }

        let device_handle = &gfx.context.devices[gfx.surface.dev_id];
        gfx.renderer
            .render_to_texture(
                &device_handle.device,
                &device_handle.queue,
                &gfx.scene,
                &gfx.surface.target_view,
                &vello::RenderParams {
                    base_color: BG,
                    width: width as u32,
                    height: height as u32,
                    antialiasing_method: AaConfig::Area,
                },
            )
            .unwrap();

        let prep = t0.elapsed().as_micros();
        self.stats.paint_us.push(prep);

        let CurrentSurfaceTexture::Success(surface_texture) =
            gfx.surface.surface.get_current_texture()
        else {
            self.pending_input = None;
            return;
        };
        let mut encoder =
            device_handle
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("blit"),
                });
        gfx.surface.blitter.copy(
            &device_handle.device,
            &mut encoder,
            &gfx.surface.target_view,
            &surface_texture
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default()),
        );
        device_handle.queue.submit([encoder.finish()]);
        surface_texture.present();
        self.stats.presented += 1;

        if let Some(t_input) = self.pending_input.take() {
            println!(
                "frame roundtrip_us={} prep_us={} total_us={}",
                self.stats.roundtrip_us.last().copied().unwrap_or(0),
                prep,
                t_input.elapsed().as_micros(),
            );
        }
    }

    fn report_size(&mut self) {
        let Some(gfx) = &self.gfx else { return };
        let scale = self.window.as_ref().map(|w| w.scale_factor() as f32).unwrap_or(1.0);
        let cols = (gfx.surface.config.width as f32 / gfx.cell_w) as u32;
        let rows = (gfx.surface.config.height as f32 / (LINE_HEIGHT * scale)) as u32;
        println!(
            "resize cols={} rows={} px={}x{}",
            cols.max(1),
            rows.saturating_sub(1).max(1),
            gfx.surface.config.width,
            gfx.surface.config.height
        );
        self.client.resize(cols.max(1), rows.saturating_sub(1).max(1)).unwrap();
        self.client.tick().unwrap();
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gfx.is_some() {
            return;
        }
        let window = Arc::new(
            event_loop
                .create_window(
                    Window::default_attributes()
                        .with_title("iota gc0-b (vello/parley)")
                        .with_inner_size(winit::dpi::LogicalSize::new(1200.0, 800.0)),
                )
                .unwrap(),
        );
        window.set_ime_allowed(true);

        let mut context = RenderContext::new();
        let size = window.inner_size();
        let surface = pollster::block_on(context.create_surface(
            window.clone(),
            size.width.max(1),
            size.height.max(1),
            wgpu::PresentMode::Fifo,
        ))
        .unwrap();
        let renderer = Renderer::new(
            &context.devices[surface.dev_id].device,
            RendererOptions::default(),
        )
        .unwrap();
        println!(
            "gfx adapter={:?} format={:?} scale={}",
            context.devices[surface.dev_id].adapter().get_info().name,
            surface.config.format,
            window.scale_factor(),
        );

        let mut font_cx = FontContext::new();
        let mut register = |path: &std::path::Path| {
            if let Ok(data) = std::fs::read(path) {
                font_cx
                    .collection
                    .register_fonts(vello::peniko::Blob::from(data), None);
            }
        };
        if let Some(dir) = self.args.font_dir.clone() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                register(&entry.path());
            }
        }
        for file in self.args.extra_fonts.clone() {
            register(std::path::Path::new(&file));
        }
        let mut layout_cx: LayoutContext<Brush> = LayoutContext::new();

        // Cell width: advance of a reference glyph.
        let scale = window.scale_factor() as f32;
        let mut probe = layout_cx.ranged_builder(&mut font_cx, "M", scale, true);
        probe.push_default(FontFamily::from("JetBrains Mono"));
        probe.push_default(StyleProperty::FontSize(FONT_SIZE));
        let mut probe_layout: Layout<Brush> = probe.build("M");
        probe_layout.break_all_lines(None);
        let cell_w = probe_layout
            .lines()
            .next()
            .and_then(|line| {
                line.items().find_map(|item| match item {
                    parley::PositionedLayoutItem::GlyphRun(run) => Some(run.advance()),
                    _ => None,
                })
            })
            .unwrap_or(FONT_SIZE * scale * 0.6);
        println!("cell metrics cell_w={cell_w} line_h={}", LINE_HEIGHT * scale);

        self.gfx = Some(Gfx {
            context,
            surface,
            renderer,
            scene: Scene::new(),
            font_cx,
            layout_cx,
            cell_w,
        });
        self.window = Some(window);
        self.report_size();

        if let Some(file) = self.args.file.clone() {
            self.client.execute_command("edit", vec![file]).unwrap();
            self.client.tick().unwrap();
            self.client
                .execute_command("set-language", vec!["rust".to_owned()])
                .unwrap();
            self.client.tick().unwrap();
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
        if self.args.bench.is_some() {
            event_loop.set_control_flow(ControlFlow::Poll);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.stats.summarize("interactive");
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(gfx) = &mut self.gfx
                    && size.width != 0
                    && size.height != 0
                {
                    let surface = &mut gfx.surface;
                    gfx.context.resize_surface(surface, size.width, size.height);
                }
                self.line_cache.clear();
                self.report_size();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                println!("scale_factor_changed {scale_factor}");
                self.line_cache.clear();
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
                if event.state == ElementState::Pressed
                    && let Some(key) = self.translate_key(&event)
                {
                    self.roundtrip(|client| client.send_key(key));
                }
            }
            WindowEvent::Ime(ime) => match ime {
                Ime::Preedit(text, _cursor) => {
                    println!("ime preedit {text:?}");
                    self.preedit = (!text.is_empty()).then_some(text);
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
                Ime::Commit(text) => {
                    println!("ime commit {text:?}");
                    self.preedit = None;
                    self.roundtrip(|client| client.send_text(text));
                }
                other => println!("ime {other:?}"),
            },
            WindowEvent::MouseWheel { delta, .. } => {
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => -y,
                    MouseScrollDelta::PixelDelta(pos) => -(pos.y as f32) / LINE_HEIGHT,
                };
                self.scroll_accum += lines;
                let whole = self.scroll_accum.trunc();
                if whole != 0.0 {
                    self.scroll_accum -= whole;
                    if let Some((view_id, view)) = self.client.primary_view() {
                        let top = view.top_line.saturating_add_signed(whole as i64);
                        self.roundtrip(|client| client.viewport_moved(view_id, top));
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                self.paint();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some((kind, n)) = self.args.bench.clone() else {
            let _ = self.client.drain();
            if !self.client.is_running() {
                event_loop.exit();
                return;
            }
            if let Some(window) = &self.window {
                window.request_redraw();
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + std::time::Duration::from_millis(100),
            ));
            return;
        };
        if self.gfx.is_none() {
            return;
        }
        if self.bench_step >= n {
            self.stats.summarize(&format!("bench-{kind}"));
            event_loop.exit();
            return;
        }
        self.bench_step += 1;
        match kind.as_str() {
            "typing" => {
                self.roundtrip(|client| {
                    client.send_key(KeyEvent::new(KeyCode::Char('x'), Modifiers::NONE))
                });
            }
            "scroll" => {
                if let Some((view_id, view)) = self.client.primary_view() {
                    let top = view.top_line + 3;
                    self.roundtrip(|client| client.viewport_moved(view_id, top));
                }
            }
            other => panic!("unknown bench {other}"),
        }
        self.paint();
        self.pending_input = None;
    }
}

fn main() {
    let args = parse_args();
    let transport = iota_protocol::connect(&socket_path()).unwrap();
    let client = Client::connect(transport, "gc0-b").unwrap();
    println!(
        "connected to {} protocol {:?}",
        client.server_name(),
        client.protocol_version()
    );

    let event_loop = EventLoop::new().unwrap();
    let mut app = App {
        args,
        client,
        window: None,
        gfx: None,
        modifiers: Modifiers::NONE,
        line_cache: std::collections::HashMap::new(),
        stats: Stats::default(),
        bench_step: 0,
        pending_input: None,
        preedit: None,
        scroll_accum: 0.0,
    };
    event_loop.run_app(&mut app).unwrap();
}

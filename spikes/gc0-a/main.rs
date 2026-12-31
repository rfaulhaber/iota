//! GC-0 spike A: winit + wgpu + glyphon (cosmic-text) painting a live iota
//! daemon's `ViewState`. Throwaway measurement code, not `iota-gui`.
//!
//! Run against a daemon (`iota --daemon`), e.g.:
//!   gc0-a --font-dir <ttf dir> --file <path> [--bench typing:200|scroll:300]
//!
//! Prints one CSV line per measured step to stdout:
//!   kind,step,roundtrip_us,paint_us
//! and a summary block on exit.

use std::sync::Arc;
use std::time::Instant;

use iota_client::Client;
use iota_protocol::{KeyCode, KeyEvent, Modifiers, Rgb};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, Ime, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

const FONT_SIZE: f32 = 16.0;
const LINE_HEIGHT: f32 = 20.0;
// Quad colors are written to an sRGB surface from a linear-space shader, so
// they must be linearized here; glyphon does its own conversion for text.
const BG: wgpu::Color = wgpu::Color { r: 0.0130, g: 0.0130, b: 0.0273, a: 1.0 };
const DEFAULT_FG: glyphon::Color = glyphon::Color::rgb(0xD8, 0xDE, 0xE9);

fn lin(c: u8) -> f32 {
    let c = c as f32 / 255.0;
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

fn caret_color(alpha: f32) -> [f32; 4] {
    [lin(0xD8), lin(0xDE), lin(0xE9), alpha]
}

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
    /// Scene prep: shaping + span colors + glyph atlas prepare + quad upload.
    /// Presentation is excluded: under Fifo the compositor throttles it, and
    /// that pacing belongs to GC-2, not the stack comparison.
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

/// One line's shaped layout, cached against the span vector that produced it.
struct CachedLine {
    key: Vec<iota_protocol::StyledSpan>,
    buffer: glyphon::Buffer,
}

struct Gfx {
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    font_system: glyphon::FontSystem,
    swash_cache: glyphon::SwashCache,
    viewport: glyphon::Viewport,
    atlas: glyphon::TextAtlas,
    text_renderer: glyphon::TextRenderer,
    quads: QuadPipeline,
    cell_w: f32,
}

/// Instanced solid-rect pipeline: span backgrounds and the caret.
struct QuadPipeline {
    pipeline: wgpu::RenderPipeline,
    instances: wgpu::Buffer,
    capacity: u64,
    screen: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Quad {
    pos: [f32; 2],
    size: [f32; 2],
    color: [f32; 4],
}

const QUAD_SHADER: &str = r#"
struct Screen { size: vec2<f32>, _pad: vec2<f32> };
@group(0) @binding(0) var<uniform> screen: Screen;

struct VsIn {
    @builtin(vertex_index) vertex: u32,
    @location(0) pos: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) color: vec4<f32>,
};
struct VsOut { @builtin(position) clip: vec4<f32>, @location(0) color: vec4<f32> };

@vertex
fn vs_main(in: VsIn) -> VsOut {
    let corner = vec2<f32>(f32(in.vertex & 1u), f32(in.vertex >> 1u));
    let px = in.pos + corner * in.size;
    let ndc = vec2<f32>(px.x / screen.size.x * 2.0 - 1.0, 1.0 - px.y / screen.size.y * 2.0);
    var out: VsOut;
    out.clip = vec4<f32>(ndc, 0.0, 1.0);
    out.color = in.color;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return in.color;
}
"#;

impl QuadPipeline {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("quads"),
            source: wgpu::ShaderSource::Wgsl(QUAD_SHADER.into()),
        });
        let screen = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("screen"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: screen.as_entire_binding(),
            }],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&bgl)],
            ..Default::default()
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("quads"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Quad>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x4],
                })],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let instances = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("quad instances"),
            size: 4096 * std::mem::size_of::<Quad>() as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        QuadPipeline {
            pipeline,
            instances,
            capacity: 4096,
            screen,
            bind_group,
        }
    }

    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, quads: &[Quad], w: f32, h: f32) {
        let needed = quads.len() as u64 * std::mem::size_of::<Quad>() as u64;
        if quads.len() as u64 > self.capacity {
            self.capacity = (quads.len() as u64).next_power_of_two();
            self.instances = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("quad instances"),
                size: self.capacity * std::mem::size_of::<Quad>() as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
        if needed > 0 {
            queue.write_buffer(&self.instances, 0, bytemuck::cast_slice(quads));
        }
        queue.write_buffer(&self.screen, 0, bytemuck::cast_slice(&[w, h, 0.0, 0.0]));
    }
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
    preedit_buffer: Option<glyphon::Buffer>,
    scroll_accum: f32,
}

fn rgb(c: Rgb) -> glyphon::Color {
    glyphon::Color::rgb(c.r, c.g, c.b)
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

    /// Send an input and wait for the server's render to be applied. Returns
    /// the round-trip duration.
    fn roundtrip(&mut self, send: impl FnOnce(&Client) -> Result<(), iota_client::ClientError>) {
        // Drain queued pushes (background-parse deltas) first, so the tick
        // below waits for *our* render rather than consuming a stale one.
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

        // Borrow, never clone: `view.lines` holds every line the server ever
        // sent, so a per-frame clone would add O(file) copying to "paint".
        let Some((_, view)) = self.client.primary_view() else {
            return;
        };
        let width = gfx.config.width as f32;
        let height = gfx.config.height as f32;
        let scale = self.window.as_ref().map(|w| w.scale_factor() as f32).unwrap_or(1.0);
        let cell_w = gfx.cell_w;
        let line_h = LINE_HEIGHT * scale;
        let rows = ((height / line_h) as u64).saturating_sub(1).max(1);

        if self.args.no_cache {
            self.line_cache.clear();
        }

        // Shape (or reuse) every visible line.
        let mut quads: Vec<Quad> = Vec::new();
        let mut areas: Vec<(u64, f32)> = Vec::new(); // (line, y)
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
                let mut buffer = glyphon::Buffer::new(
                    &mut gfx.font_system,
                    glyphon::Metrics::new(FONT_SIZE * scale, line_h),
                );
                buffer.set_size(Some(width), Some(line_h));
                let rich: Vec<(&str, glyphon::Attrs)> = spans
                    .iter()
                    .map(|span| {
                        let style = self.client.style(span.style);
                        let mut attrs = glyphon::Attrs::new()
                            .family(glyphon::Family::Name("JetBrains Mono"))
                            .color(style.fg.map(rgb).unwrap_or(DEFAULT_FG));
                        if style.bold {
                            attrs = attrs.weight(glyphon::Weight::BOLD);
                        }
                        if style.italic {
                            attrs = attrs.style(glyphon::Style::Italic);
                        }
                        (span.text.as_str(), attrs)
                    })
                    .collect();
                buffer.set_rich_text(
                    rich,
                    &glyphon::Attrs::new().family(glyphon::Family::Name("JetBrains Mono")),
                    glyphon::Shaping::Advanced,
                    None,
                );
                buffer.shape_until_scroll(&mut gfx.font_system, false);
                self.line_cache.insert(
                    line_no,
                    CachedLine {
                        key: spans.clone(),
                        buffer,
                    },
                );
            }
            // Span background rects (selections paint as bg).
            let mut x = 0.0f32;
            for span in spans {
                let w = span.text.chars().count() as f32 * cell_w;
                if let Some(bg) = self.client.style(span.style).bg {
                    quads.push(Quad {
                        pos: [x, y],
                        size: [w, line_h],
                        color: [lin(bg.r), lin(bg.g), lin(bg.b), 1.0],
                    });
                }
                x += w;
            }
            areas.push((line_no, y));
        }

        // Carets: block rects under the glyphs, positioned by cell metrics.
        for cursor in &view.cursors {
            if cursor.line < view.top_line || cursor.line >= view.top_line + rows {
                continue;
            }
            let y = (cursor.line - view.top_line) as f32 * line_h;
            let alpha = if cursor.primary { 0.9 } else { 0.5 };
            quads.push(Quad {
                pos: [cursor.column as f32 * cell_w, y],
                size: [cell_w, line_h],
                color: caret_color(alpha),
            });
        }

        // IME preedit overlay (GU-3): composition text drawn client-side at
        // the caret, marked by an underline bar; the server never sees it.
        let mut preedit_area: Option<(f32, f32)> = None;
        if let Some(preedit) = &self.preedit {
            if let Some(cursor) = view.cursors.iter().find(|c| c.primary) {
                if cursor.line >= view.top_line && cursor.line < view.top_line + rows {
                    let x = cursor.column as f32 * cell_w;
                    let y = (cursor.line - view.top_line) as f32 * line_h;
                    let w = preedit.chars().count() as f32 * cell_w;
                    quads.push(Quad {
                        pos: [x, y],
                        size: [w.max(cell_w), line_h],
                        color: [0.2, 0.25, 0.4, 1.0],
                    });
                    quads.push(Quad {
                        pos: [x, y + line_h - 2.0],
                        size: [w.max(cell_w), 2.0],
                        color: caret_color(1.0),
                    });
                    let mut buffer = glyphon::Buffer::new(
                        &mut gfx.font_system,
                        glyphon::Metrics::new(FONT_SIZE * scale, line_h),
                    );
                    buffer.set_size(Some(width), Some(line_h));
                    buffer.set_text(
                        preedit,
                        &glyphon::Attrs::new().family(glyphon::Family::Name("JetBrains Mono")),
                        glyphon::Shaping::Advanced,
                        None,
                    );
                    buffer.shape_until_scroll(&mut gfx.font_system, false);
                    self.preedit_buffer = Some(buffer);
                    preedit_area = Some((x, y));
                }
            }
        }

        gfx.quads.upload(&gfx.device, &gfx.queue, &quads, width, height);

        let text_areas: Vec<glyphon::TextArea> = areas
            .iter()
            .map(|(line_no, y)| glyphon::TextArea {
                buffer: &self.line_cache[line_no].buffer,
                left: 0.0,
                top: *y,
                scale: 1.0,
                bounds: glyphon::TextBounds {
                    left: 0,
                    top: *y as i32,
                    right: width as i32,
                    bottom: (*y + line_h) as i32,
                },
                default_color: DEFAULT_FG,
                custom_glyphs: &[],
            })
            .collect();
        let mut text_areas = text_areas;
        if let (Some((x, y)), Some(buffer)) = (preedit_area, &self.preedit_buffer) {
            text_areas.push(glyphon::TextArea {
                buffer,
                left: x,
                top: y,
                scale: 1.0,
                bounds: glyphon::TextBounds {
                    left: 0,
                    top: 0,
                    right: width as i32,
                    bottom: height as i32,
                },
                default_color: glyphon::Color::rgb(0xFF, 0xFF, 0xFF),
                custom_glyphs: &[],
            });
        }

        gfx.viewport.update(
            &gfx.queue,
            glyphon::Resolution {
                width: gfx.config.width,
                height: gfx.config.height,
            },
        );
        gfx.text_renderer
            .prepare(
                &gfx.device,
                &gfx.queue,
                &mut gfx.font_system,
                &mut gfx.atlas,
                &gfx.viewport,
                text_areas,
                &mut gfx.swash_cache,
            )
            .unwrap();

        let prep = t0.elapsed().as_micros();
        self.stats.paint_us.push(prep);

        let wgpu::CurrentSurfaceTexture::Success(frame) = gfx.surface.get_current_texture() else {
            self.pending_input = None;
            return;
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
                        load: wgpu::LoadOp::Clear(BG),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                ..Default::default()
            });
            pass.set_pipeline(&gfx.quads.pipeline);
            pass.set_bind_group(0, &gfx.quads.bind_group, &[]);
            pass.set_vertex_buffer(0, gfx.quads.instances.slice(..));
            pass.draw(0..4, 0..quads.len() as u32);
            gfx.text_renderer
                .render(&gfx.atlas, &gfx.viewport, &mut pass)
                .unwrap();
        }
        gfx.queue.submit([encoder.finish()]);
        gfx.queue.present(frame);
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
        let cols = (gfx.config.width as f32 / gfx.cell_w) as u32;
        let rows = (gfx.config.height as f32 / (LINE_HEIGHT * scale)) as u32;
        println!(
            "resize cols={} rows={} px={}x{}",
            cols.max(1),
            rows.saturating_sub(1).max(1),
            gfx.config.width,
            gfx.config.height
        );
        self.client.resize(cols.max(1), rows.saturating_sub(1).max(1)).unwrap();
        self.client.tick().unwrap();
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let window = Arc::new(
            event_loop
                .create_window(
                    Window::default_attributes()
                        .with_title("iota gc0-a (glyphon)")
                        .with_inner_size(winit::dpi::LogicalSize::new(1200.0, 800.0)),
                )
                .unwrap(),
        );
        window.set_ime_allowed(true);

        let instance = wgpu::Instance::default();
        let surface = instance.create_surface(window.clone()).unwrap();
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .unwrap();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
        let size = window.inner_size();
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .unwrap();
        config.present_mode = wgpu::PresentMode::Fifo;
        surface.configure(&device, &config);
        println!(
            "gfx adapter={:?} backend={:?} format={:?} scale={}",
            adapter.get_info().name,
            adapter.get_info().backend,
            config.format,
            window.scale_factor(),
        );

        let mut font_system = glyphon::FontSystem::new();
        if let Some(dir) = &self.args.font_dir {
            font_system.db_mut().load_fonts_dir(dir);
        }
        for file in &self.args.extra_fonts {
            let _ = font_system.db_mut().load_font_file(file);
        }
        let swash_cache = glyphon::SwashCache::new();
        let cache = glyphon::Cache::new(&device);
        let viewport = glyphon::Viewport::new(&device, &cache);
        let mut atlas = glyphon::TextAtlas::new(&device, &queue, &cache, config.format);
        let text_renderer =
            glyphon::TextRenderer::new(&mut atlas, &device, Default::default(), None);
        let quads = QuadPipeline::new(&device, config.format);

        // Cell width: the advance of one reference glyph in the chosen font.
        let scale = window.scale_factor() as f32;
        let mut probe = glyphon::Buffer::new(
            &mut font_system,
            glyphon::Metrics::new(FONT_SIZE * scale, LINE_HEIGHT * scale),
        );
        probe.set_size(Some(100.0), Some(LINE_HEIGHT * scale));
        probe.set_text(
            "M",
            &glyphon::Attrs::new().family(glyphon::Family::Name("JetBrains Mono")),
            glyphon::Shaping::Advanced,
            None,
        );
        probe.shape_until_scroll(&mut font_system, false);
        let cell_w = probe
            .layout_runs()
            .next()
            .and_then(|run| run.glyphs.first().map(|g| g.w))
            .unwrap_or(FONT_SIZE * scale * 0.6);
        println!("cell metrics cell_w={cell_w} line_h={}", LINE_HEIGHT * scale);

        self.gfx = Some(Gfx {
            device,
            queue,
            surface,
            config,
            font_system,
            swash_cache,
            viewport,
            atlas,
            text_renderer,
            quads,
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
                if let Some(gfx) = &mut self.gfx {
                    gfx.config.width = size.width.max(1);
                    gfx.config.height = size.height.max(1);
                    gfx.surface.configure(&gfx.device, &gfx.config);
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
            // Interactive mode: poll-drain server pushes (async highlights,
            // background-parse deltas). A real client wakes the loop from the
            // transport instead (GU-5); the spike accepts a 100ms poll.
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
        // Paint synchronously inside the loop iteration so each bench step
        // measures a full input→pixels cycle before the next begins.
        self.paint();
        self.pending_input = None;
    }
}

fn main() {
    let args = parse_args();
    let transport = iota_protocol::connect(&socket_path()).unwrap();
    let client = Client::connect(transport, "gc0-a").unwrap();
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
        preedit_buffer: None,
        scroll_accum: 0.0,
    };
    event_loop.run_app(&mut app).unwrap();
}

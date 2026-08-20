//! The rendering stack (GU-6, resolved at GC-0): a wgpu surface, glyphon's
//! glyph-atlas text renderer over cosmic-text shaping, and a hand-rolled
//! instanced quad pipeline for everything that is not a glyph — span
//! backgrounds, carets, text decorations, chrome. Font loading and the
//! cell-metrics probe (GU-4) live here too.

use std::sync::Arc;

use winit::window::Window;

use crate::GuiError;
use crate::metrics::CellMetrics;

/// Window background. Quad colors are written to an sRGB surface from a
/// linear-space shader, so all quad colors are linearized via [`lin`];
/// glyphon does its own conversion for text (the GC-0 double-encoding bug).
pub(crate) const BG: wgpu::Color = wgpu::Color {
    r: 0.0130,
    g: 0.0130,
    b: 0.0273,
    a: 1.0,
};

/// Text color for spans whose style has no `fg` — palette id 0 and any id the
/// server never announced render with this rather than failing.
pub(crate) const DEFAULT_FG: glyphon::Color = glyphon::Color::rgb(0xD8, 0xDE, 0xE9);

/// [`BG`] as its sRGB bytes (glyphon colors are sRGB; keep in sync with the
/// linear values above). Used to repaint the glyph a block caret covers.
pub(crate) const BG_SRGB: glyphon::Color = glyphon::Color::rgb(0x1E, 0x1E, 0x2E);

/// sRGB byte → linear float, for quad colors (see [`BG`]).
pub(crate) fn lin(c: u8) -> f32 {
    let c = f32::from(c) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Shaping attributes for the configured family (`None` = system monospace),
/// without a color — span colors are applied per rich-text run. A free
/// function over the family field, not a `Gfx` method, so callers can hold it
/// alongside a `&mut` borrow of `Gfx.font_system`.
pub(crate) fn base_attrs(family: Option<&str>) -> glyphon::Attrs<'_> {
    let family = match family {
        Some(name) => glyphon::Family::Name(name),
        None => glyphon::Family::Monospace,
    };
    glyphon::Attrs::new().family(family)
}

/// The GPU + text stack for one window.
pub(crate) struct Gfx {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
    pub font_system: glyphon::FontSystem,
    pub swash_cache: glyphon::SwashCache,
    pub viewport: glyphon::Viewport,
    pub atlas: glyphon::TextAtlas,
    pub text_renderer: glyphon::TextRenderer,
    /// A second renderer over the same atlas for overlay chrome (the modal
    /// prompt, GC-3): its glyphs must draw *after* the over-text quads that
    /// paint the overlay's backdrop over document glyphs — one renderer
    /// draws all its areas at one z, so layering above quads needs its own.
    pub overlay_text: glyphon::TextRenderer,
    pub quads: QuadPipeline,
    /// Configured font family; `None` = system monospace (GU-10).
    pub family: Option<String>,
    /// Font size in logical pixels, as configured.
    font_size_logical: f32,
    /// Font size in physical pixels (logical × scale factor); all layout
    /// happens in physical pixels.
    pub font_size: f32,
    pub metrics: CellMetrics,
}

impl Gfx {
    pub fn new(
        window: Arc<Window>,
        family: Option<String>,
        font_size_logical: f32,
    ) -> Result<Self, GuiError> {
        let instance = wgpu::Instance::default();
        let surface = instance.create_surface(window.clone())?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        }))?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))?;
        let size = window.inner_size();
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or(GuiError::SurfaceConfig)?;
        config.present_mode = wgpu::PresentMode::Fifo;
        // One frame in flight, not wgpu's default two (GC-2): prep is
        // sub-millisecond (GC-0), so there is nothing to pipeline and the
        // extra queued frame would be pure added latency — the GU-8 rule.
        // Fifo + latency 1 also paces redraw-after-present animation at the
        // display's refresh on backends without frame callbacks.
        config.desired_maximum_frame_latency = 1;
        surface.configure(&device, &config);
        log::info!(
            "gfx adapter={:?} backend={:?} format={:?} scale={}",
            adapter.get_info().name,
            adapter.get_info().backend,
            config.format,
            window.scale_factor(),
        );

        let mut font_system = glyphon::FontSystem::new();
        let swash_cache = glyphon::SwashCache::new();
        let cache = glyphon::Cache::new(&device);
        let viewport = glyphon::Viewport::new(&device, &cache);
        let mut atlas = glyphon::TextAtlas::new(&device, &queue, &cache, config.format);
        let text_renderer =
            glyphon::TextRenderer::new(&mut atlas, &device, Default::default(), None);
        let overlay_text =
            glyphon::TextRenderer::new(&mut atlas, &device, Default::default(), None);
        let quads = QuadPipeline::new(&device, config.format);

        let font_size = font_size_logical * window.scale_factor() as f32;
        let metrics = probe_metrics(&mut font_system, family.as_deref(), font_size)?;
        log::info!(
            "cell metrics cell_w={} line_h={} font_size={font_size}",
            metrics.cell_w,
            metrics.line_h
        );

        Ok(Gfx {
            device,
            queue,
            surface,
            config,
            font_system,
            swash_cache,
            viewport,
            atlas,
            text_renderer,
            overlay_text,
            quads,
            family,
            font_size_logical,
            font_size,
            metrics,
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.config.width = width.max(1);
        self.config.height = height.max(1);
        self.surface.configure(&self.device, &self.config);
    }

    /// Re-apply the current configuration — the recovery step an `Outdated`
    /// or `Lost` acquire asks for when no winit resize accompanies it.
    pub fn reconfigure(&self) {
        self.surface.configure(&self.device, &self.config);
    }

    /// Re-derive font size and cell metrics for a new scale factor. The caller
    /// clears its shaped-line caches — everything shaped at the old size is
    /// stale.
    pub fn rescale(&mut self, scale: f32) -> Result<(), GuiError> {
        self.font_size = self.font_size_logical * scale;
        self.metrics = probe_metrics(
            &mut self.font_system,
            self.family.as_deref(),
            self.font_size,
        )?;
        Ok(())
    }
}

/// Derive [`CellMetrics`] from the font (GU-4): the cell width is the advance
/// of one reference glyph, the line height is ascent + descent + gap from the
/// face's own metrics (falling back to 1.25× the font size if the face
/// reports nothing usable), ceiled so rows land on whole pixels.
fn probe_metrics(
    font_system: &mut glyphon::FontSystem,
    family: Option<&str>,
    font_size: f32,
) -> Result<CellMetrics, GuiError> {
    use glyphon::cosmic_text::fontdb;

    let query_family = match family {
        Some(name) => fontdb::Family::Name(name),
        None => fontdb::Family::Monospace,
    };
    let line_h = font_system
        .db()
        .query(&fontdb::Query {
            families: &[query_family],
            ..Default::default()
        })
        .and_then(|id| font_system.get_font(id, fontdb::Weight::NORMAL))
        .map(|font| {
            let m = font.as_swash().metrics(&[]);
            if m.units_per_em == 0 {
                0.0
            } else {
                (m.ascent + m.descent + m.leading) * font_size / f32::from(m.units_per_em)
            }
        })
        .filter(|h| *h > 0.0)
        .unwrap_or(font_size * 1.25)
        .ceil();

    let mut probe = glyphon::Buffer::new(font_system, glyphon::Metrics::new(font_size, line_h));
    probe.set_size(None, Some(line_h));
    probe.set_text("M", &base_attrs(family), glyphon::Shaping::Advanced, None);
    probe.shape_until_scroll(font_system, false);
    let cell_w = probe
        .layout_runs()
        .next()
        .and_then(|run| run.glyphs.first().map(|g| g.w))
        .ok_or_else(|| {
            GuiError::NoFont(family.map_or_else(|| "system monospace".to_owned(), str::to_owned))
        })?;

    Ok(CellMetrics { cell_w, line_h })
}

/// Instanced solid-rect pipeline: span backgrounds, carets, decorations,
/// chrome. One instance buffer per frame; the pass draws it in two ranges —
/// under-text and over-text — so strikethrough and bar carets can sit on top
/// of glyphs while backgrounds sit beneath.
pub(crate) struct QuadPipeline {
    pub pipeline: wgpu::RenderPipeline,
    pub instances: wgpu::Buffer,
    capacity: u64,
    screen: wgpu::Buffer,
    pub bind_group: wgpu::BindGroup,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct Quad {
    pub pos: [f32; 2],
    pub size: [f32; 2],
    pub color: [f32; 4],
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

    pub fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        quads: &[Quad],
        width: f32,
        height: f32,
    ) {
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
        queue.write_buffer(
            &self.screen,
            0,
            bytemuck::cast_slice(&[width, height, 0.0, 0.0]),
        );
    }
}

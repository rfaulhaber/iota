//! The rendering stack: a wgpu surface, glyphon's glyph-atlas text renderer
//! over cosmic-text shaping, and a hand-rolled instanced quad pipeline for
//! everything that is not a glyph (span backgrounds, carets, text decorations,
//! chrome). Font loading and the cell-metrics probe are here too.

use std::sync::Arc;

use glyphon::cosmic_text::fontdb;
use glyphon::cosmic_text::skrifa::FontRef;
use glyphon::cosmic_text::skrifa::raw::TableProvider;
use winit::window::Window;

use crate::GuiError;
use crate::grid::{ClusterCache, GridFont};
use crate::metrics::CellMetrics;

/// Window background. Quad colors are written to an sRGB surface from a
/// linear-space shader, so all quad colors are linearized via [`lin`].
/// glyphon converts text colors itself, so those must not go through it.
pub(crate) const BG: wgpu::Color = wgpu::Color {
    r: 0.0130,
    g: 0.0130,
    b: 0.0273,
    a: 1.0,
};

/// Text color for spans whose style has no `fg`. Palette id 0 and any id the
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

/// The font system over the installed fonts, with the generic monospace
/// family pointed at one that is installed.
///
/// Built over our own database rather than through `glyphon::FontSystem::new`:
/// that constructor replaces the monospace default fontdb took from the
/// system's fontconfig alias with a hard-coded "Noto Sans Mono", and when that
/// family is absent cosmic-text's monospace fallback ranks faces by weight
/// and codepoint coverage alone, ignoring style, so a family's italic face
/// can win for upright text purely by load order.
pub(crate) fn load_font_system() -> glyphon::FontSystem {
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    font_system_over(db)
}

fn font_system_over(mut db: fontdb::Database) -> glyphon::FontSystem {
    let locale = sys_locale::get_locale().unwrap_or_else(|| "en-US".to_owned());
    drop_unscaled(&mut db);
    resolve_monospace(&mut db);
    glyphon::FontSystem::new_with_locale_and_db(locale, db)
}

/// Remove the faces that do not say how many units an em has, as Apple's
/// bitmap-only ones do not: they have a `bhed` table and no `head`. The shaper
/// divides every advance by that number and takes such a face where no other has
/// a character, and the text after it is then at no position at all.
fn drop_unscaled(db: &mut fontdb::Database) {
    let scaled = |data: &[u8], index| {
        let head = FontRef::from_index(data, index).and_then(|font| font.head());
        head.is_ok_and(|head| head.units_per_em() > 0)
    };
    let faces = db.faces().map(|face| (face.id, &face.post_script_name));
    let unscaled: Vec<_> = faces
        .filter(|&(id, _)| db.with_face_data(id, scaled) == Some(false))
        .map(|(id, name)| (id, name.clone()))
        .collect();
    for (id, name) in unscaled {
        log::info!("font: {name:?} has no scale and is not used");
        db.remove_face(id);
    }
}

/// Point the generic monospace family at an installed one: fontconfig's
/// choice where fontconfig exists, else the family the database already
/// names (fontdb's platform default) when any of its faces are present,
/// otherwise the first family by name with an upright, normal-weight
/// monospaced face.
fn resolve_monospace(db: &mut fontdb::Database) {
    if let Some(name) = fontconfig::monospace(|name| has_family(db, name)) {
        log::info!("font: monospace family {name:?} (fontconfig)");
        db.set_monospace_family(name);
        return;
    }
    let preferred = db.family_name(&fontdb::Family::Monospace).to_owned();
    if has_family(db, &preferred) {
        log::info!("font: monospace family {preferred:?}");
        return;
    }
    let fallback = db
        .faces()
        .filter(|face| upright_monospace(face))
        .filter_map(|face| face.families.first().map(|(name, _)| name.clone()))
        .min();
    match fallback {
        Some(name) => {
            log::warn!("font: monospace family {preferred:?} is not installed; using {name:?}");
            db.set_monospace_family(name);
        }
        None => log::warn!(
            "font: monospace family {preferred:?} is not installed and no upright monospaced face was found"
        ),
    }
}

/// Whether any installed face belongs to `name`, under any of its names.
fn has_family(db: &fontdb::Database, name: &str) -> bool {
    db.faces()
        .any(|face| face.families.iter().any(|(n, _)| n == name))
}

/// fontconfig's `monospace` aliases, read from the same files fontdb reads
/// but resolved the way fontconfig resolves them: every alias contributes in
/// configuration order, `<prefer>` families ahead of `<accept>` ahead of
/// `<default>`, and the first installed one wins. fontdb keeps only the last
/// alias, which on a stock installation is fontconfig's own unifont
/// catch-all rather than the user's or distribution's choice. `<match>`
/// edits of the family are not modeled.
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
mod fontconfig {
    use camino::Utf8PathBuf;
    use fontconfig_parser::{Alias, FontConfig};

    pub(super) fn monospace(installed: impl Fn(&str) -> bool) -> Option<String> {
        let mut config = FontConfig::default();
        match std::env::var("FONTCONFIG_FILE") {
            Ok(file) => {
                let _ = config.merge_config(file.as_str());
            }
            Err(_) => {
                let user = std::env::var("XDG_CONFIG_HOME")
                    .map(Utf8PathBuf::from)
                    .or_else(|_| {
                        std::env::var("HOME").map(|home| Utf8PathBuf::from(home).join(".config"))
                    })
                    .ok()
                    .map(|dir| dir.join("fontconfig/fonts.conf"));
                let user_read = user.is_some_and(|path| config.merge_config(path.as_str()).is_ok());
                if !user_read {
                    let _ = config.merge_config("/etc/fonts/local.conf");
                }
                let _ = config.merge_config("/etc/fonts/fonts.conf");
            }
        }
        first_installed(&config.aliases, installed)
    }

    pub(super) fn first_installed(
        aliases: &[Alias],
        installed: impl Fn(&str) -> bool,
    ) -> Option<String> {
        let monospace = || {
            aliases
                .iter()
                .filter(|alias| alias.alias.eq_ignore_ascii_case("monospace"))
        };
        monospace()
            .flat_map(|alias| &alias.prefer)
            .chain(monospace().flat_map(|alias| &alias.accept))
            .chain(monospace().flat_map(|alias| &alias.default))
            .find(|name| installed(name))
            .cloned()
    }
}

/// No fontconfig on this platform, so fontdb's own default is used.
#[cfg(not(all(unix, not(target_os = "macos"), not(target_os = "android"))))]
mod fontconfig {
    pub(super) fn monospace(_installed: impl Fn(&str) -> bool) -> Option<String> {
        None
    }
}

/// An upright, normal-weight monospaced face, excluding emoji fonts, which
/// report themselves monospaced yet cover no text (cosmic-text's own
/// heuristic).
fn upright_monospace(face: &fontdb::FaceInfo) -> bool {
    face.monospaced
        && face.style == fontdb::Style::Normal
        && face.weight == fontdb::Weight::NORMAL
        && !face.post_script_name.contains("Emoji")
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
    /// A second renderer over the same atlas for overlay chrome (panels and
    /// the modal prompt): its glyphs must draw *after* the over-text quads that
    /// paint the overlay's backdrop over document glyphs. One renderer draws
    /// all its areas at one z, so layering above quads needs a second one.
    pub overlay_text: glyphon::TextRenderer,
    pub quads: QuadPipeline,
    /// Configured font family; `None` = system monospace.
    pub family: Option<String>,
    /// Font size in logical pixels, as configured.
    font_size_logical: f32,
    /// Font size in physical pixels (logical × scale factor); all layout
    /// happens in physical pixels.
    pub font_size: f32,
    pub metrics: CellMetrics,
    /// Cells per tab stop, handed to every shaped buffer.
    pub tab_width: u16,
    /// What cell grids are drawn with, shaped at the current size.
    pub clusters: ClusterCache,
}

impl Gfx {
    pub fn new(
        window: Arc<Window>,
        family: Option<String>,
        font_size_logical: f32,
        tab_width: u16,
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
        // One frame in flight, not wgpu's default two: prep is
        // sub-millisecond, so there is nothing to pipeline and the extra queued
        // frame would only add latency. Fifo + latency 1 is also what paces
        // redraw-after-present animation at the display's refresh.
        config.desired_maximum_frame_latency = 1;
        surface.configure(&device, &config);
        log::info!(
            "gfx adapter={:?} backend={:?} format={:?} scale={}",
            adapter.get_info().name,
            adapter.get_info().backend,
            config.format,
            window.scale_factor(),
        );

        let mut font_system = load_font_system();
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
            tab_width,
            clusters: ClusterCache::new(),
        })
    }

    /// What to shape lines with, in a cell grid or not.
    pub fn grid_font(&mut self) -> GridFont<'_> {
        GridFont {
            font_system: &mut self.font_system,
            clusters: &mut self.clusters,
            family: self.family.as_deref(),
            font_size: self.font_size,
            m: self.metrics,
            tab_width: self.tab_width,
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.config.width = width.max(1);
        self.config.height = height.max(1);
        self.surface.configure(&self.device, &self.config);
    }

    /// Re-apply the current configuration, the recovery step that an `Outdated`
    /// or `Lost` acquire asks for when no winit resize accompanies it.
    pub fn reconfigure(&self) {
        self.surface.configure(&self.device, &self.config);
    }

    /// Re-derive font size and cell metrics for a new scale factor. The caller
    /// clears its shaped-line caches, since everything shaped at the old size
    /// is stale.
    pub fn rescale(&mut self, scale: f32) -> Result<(), GuiError> {
        self.font_size = self.font_size_logical * scale;
        self.clusters.clear();
        self.metrics = probe_metrics(
            &mut self.font_system,
            self.family.as_deref(),
            self.font_size,
        )?;
        Ok(())
    }
}

/// Derive [`CellMetrics`] from the font: the cell width is the advance of one
/// reference glyph, the line height is ascent + descent + gap from the face's
/// own metrics (falling back to 1.25× the font size if the face reports
/// nothing usable), ceiled so rows land on whole pixels.
fn probe_metrics(
    font_system: &mut glyphon::FontSystem,
    family: Option<&str>,
    font_size: f32,
) -> Result<CellMetrics, GuiError> {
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
/// chrome. One instance buffer per frame; the pass draws it in two ranges
/// (under-text and over-text) so strikethrough and bar carets can sit on top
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn has_upright_monospace(db: &fontdb::Database) -> bool {
        db.faces().any(upright_monospace)
    }

    /// The generic monospace family names installed faces whenever the host
    /// has any upright monospaced face at all.
    #[test]
    fn monospace_default_names_an_installed_family() {
        let font_system = load_font_system();
        let db = font_system.db();
        if !has_upright_monospace(db) {
            return;
        }
        let name = db.family_name(&fontdb::Family::Monospace).to_owned();
        assert!(
            db.faces()
                .any(|face| face.families.iter().any(|(n, _)| *n == name)),
            "monospace family {name:?} has no installed face"
        );
    }

    /// Upright text shapes with upright faces.
    #[test]
    fn system_monospace_shapes_upright() {
        let mut font_system = load_font_system();
        if !has_upright_monospace(font_system.db()) {
            return;
        }
        let mut buffer = glyphon::Buffer::new(&mut font_system, glyphon::Metrics::new(16.0, 20.0));
        buffer.set_size(None, Some(20.0));
        buffer.set_text(
            "hello world",
            &base_attrs(None),
            glyphon::Shaping::Advanced,
            None,
        );
        buffer.shape_until_scroll(&mut font_system, false);
        let faces: Vec<(String, fontdb::Style)> = buffer
            .layout_runs()
            .flat_map(|run| run.glyphs.iter())
            .map(|glyph| {
                let face = font_system.db().face(glyph.font_id).unwrap();
                (face.post_script_name.clone(), face.style)
            })
            .collect();
        assert!(!faces.is_empty(), "nothing shaped");
        assert!(
            faces
                .iter()
                .all(|(_, style)| *style == fontdb::Style::Normal),
            "upright text shaped with non-upright faces: {faces:?}"
        );
    }

    /// A preferred family that is not installed falls back to a family with
    /// an upright monospaced face.
    #[test]
    fn missing_monospace_default_falls_back_to_an_upright_family() {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        if !has_upright_monospace(&db) {
            return;
        }
        db.set_monospace_family("Iota No Such Family");
        resolve_monospace(&mut db);
        let name = db.family_name(&fontdb::Family::Monospace).to_owned();
        assert!(
            db.faces().any(
                |face| upright_monospace(face) && face.families.iter().any(|(n, _)| *n == name)
            ),
            "resolved monospace family {name:?} has no upright face"
        );
    }

    /// The bytes of a font of this host with its `head` table under the name it
    /// has in Apple's bitmap-only fonts, or `None` where no font in a file of its
    /// own has one.
    fn font_without_scale(db: &fontdb::Database) -> Option<Vec<u8>> {
        let renamed = |data: &[u8], _| {
            if data.starts_with(b"ttcf") {
                return None;
            }
            let mut data = data.to_vec();
            // The directory: 16 bytes for each table, in the order of their names.
            let tables = usize::from(u16::from_be_bytes([data[4], data[5]]));
            let directory = &mut data[12..12 + tables * 16];
            let mut records: Vec<Vec<u8>> = directory.chunks(16).map(<[u8]>::to_vec).collect();
            let mut names = records.iter_mut().map(|record| &mut record[..4]);
            names
                .find(|name| *name == b"head")?
                .copy_from_slice(b"bhed");
            records.sort();
            directory.copy_from_slice(&records.concat());
            Some(data)
        };
        let mut ids = db.faces().map(|face| face.id);
        ids.find_map(|id| db.with_face_data(id, renamed)?)
    }

    #[test]
    fn a_font_without_a_scale_is_not_used() {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        let Some(data) = font_without_scale(&db) else {
            return;
        };
        let scaled = font_system_over(db.clone()).db().len();
        db.load_font_data(data);
        let id = db.faces().last().unwrap().id;
        assert!(db.len() > scaled, "control: the database takes it");
        let font_system = font_system_over(db);
        assert!(font_system.db().face(id).is_none());
        assert_eq!(font_system.db().len(), scaled);
        assert!(scaled > 0);
    }

    /// The alias walk mirrors fontconfig's list construction.
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    mod fontconfig_order {
        use fontconfig_parser::Alias;

        use super::super::fontconfig::first_installed;

        fn alias(name: &str, prefer: &[&str], accept: &[&str], default: &[&str]) -> Alias {
            let owned = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
            Alias {
                alias: name.to_owned(),
                prefer: owned(prefer),
                accept: owned(accept),
                default: owned(default),
            }
        }

        fn installed(name: &str) -> bool {
            matches!(name, "Hack" | "Free")
        }

        #[test]
        fn earlier_alias_wins_and_missing_families_are_skipped() {
            let aliases = [
                alias("monospace", &["Missing", "Hack"], &[], &[]),
                alias("monospace", &["Free"], &[], &[]),
            ];
            assert_eq!(
                first_installed(&aliases, installed).as_deref(),
                Some("Hack")
            );
        }

        #[test]
        fn prefer_outranks_accept_outranks_default_across_aliases() {
            let aliases = [
                alias("monospace", &[], &["Free"], &[]),
                alias("monospace", &["Hack"], &[], &[]),
            ];
            assert_eq!(
                first_installed(&aliases, installed).as_deref(),
                Some("Hack")
            );
            let aliases = [
                alias("monospace", &[], &[], &["Free"]),
                alias("monospace", &[], &["Hack"], &[]),
            ];
            assert_eq!(
                first_installed(&aliases, installed).as_deref(),
                Some("Hack")
            );
        }

        #[test]
        fn other_generic_families_are_ignored() {
            let aliases = [
                alias("sans-serif", &["Hack"], &[], &[]),
                alias("Monospace", &["Free"], &[], &[]),
            ];
            assert_eq!(
                first_installed(&aliases, installed).as_deref(),
                Some("Free")
            );
        }

        #[test]
        fn nothing_installed_is_none() {
            let aliases = [alias("monospace", &["Missing"], &["Gone"], &["Absent"])];
            assert_eq!(first_installed(&aliases, installed), None);
        }
    }
}

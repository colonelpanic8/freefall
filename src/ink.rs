//! Ink is stored in video pixels, separately from the application and status layer.
use std::{
    collections::HashMap,
    f64::consts::{FRAC_PI_2, PI},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, LayoutGlyph, Metrics, Shaping,
    SwashCache, Weight, Wrap,
};
use serde_json::Value;
use tiny_skia::{
    BlendMode, Color as SkiaColor, FillRule, FilterQuality, IntRect, LineCap, LineJoin, Paint,
    Path, PathBuilder, Pixmap, PixmapPaint, Rect, Stroke, Transform,
};

mod card;
#[cfg(any(windows, test))]
pub(crate) mod dismiss;
use card::{Card, intersects};

type Point = (f64, f64);
/// Left, top, width and height of the video region a text card must stay inside.
type TextArea = (i32, i32, i32, i32);

struct TextEngine {
    font_system: FontSystem,
    swash_cache: SwashCache,
}

#[cfg(windows)]
pub(crate) fn prepare_fonts() {
    text_engine();
}

pub(crate) fn with_font_system<R>(f: impl FnOnce(&mut FontSystem) -> R) -> R {
    f(&mut text_engine().lock().unwrap().font_system)
}

fn text_engine() -> &'static Mutex<TextEngine> {
    static ENGINE: OnceLock<Mutex<TextEngine>> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let mut font_system = FontSystem::new();
        let has_sans = font_system
            .db()
            .query(&cosmic_text::fontdb::Query {
                families: &[Family::SansSerif],
                ..Default::default()
            })
            .is_some();
        if let Some(ubuntu) = eframe::egui::FontDefinitions::default()
            .font_data
            .get("Ubuntu-Light")
        {
            font_system
                .db_mut()
                .load_font_data(ubuntu.font.as_ref().as_ref().to_vec());
            if !has_sans {
                font_system.db_mut().set_sans_serif_family("Ubuntu");
            }
        }
        Mutex::new(TextEngine {
            font_system,
            swash_cache: SwashCache::new(),
        })
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Color(
    pub(crate) f64,
    pub(crate) f64,
    pub(crate) f64,
    pub(crate) f64,
);

impl Color {
    pub(crate) fn parse(name: &str) -> Self {
        let key = name.trim().to_ascii_lowercase();
        match key.as_str() {
            "red" => Self(1.0, 0.25, 0.25, 0.92),
            "green" => Self(0.20, 0.85, 0.45, 0.92),
            "blue" => Self(0.25, 0.58, 1.0, 0.92),
            "yellow" => Self(1.0, 0.85, 0.15, 0.92),
            "orange" => Self(1.0, 0.55, 0.15, 0.92),
            "purple" => Self(0.72, 0.35, 1.0, 0.92),
            "pink" => Self(1.0, 0.42, 0.72, 0.92),
            "magenta" => Self(0.95, 0.30, 0.85, 0.92),
            "white" => Self(1.0, 1.0, 1.0, 0.95),
            "black" => Self(0.08, 0.08, 0.10, 0.90),
            "gray" | "grey" => Self(0.65, 0.68, 0.72, 0.88),
            "primary" => Self(0.25, 0.75, 1.0, 0.95),
            "secondary" => Self(0.95, 0.65, 0.20, 0.90),
            hex if hex.starts_with('#')
                && matches!(hex.len(), 7 | 9)
                && hex[1..].bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                let component =
                    |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap() as f64 / 255.0;
                Self(
                    component(1),
                    component(3),
                    component(5),
                    if hex.len() == 9 { component(7) } else { 0.92 },
                )
            }
            _ => Self(0.15, 0.88, 0.95, 0.92),
        }
    }

    pub(crate) fn to_skia(self) -> SkiaColor {
        SkiaColor::from_rgba(self.0 as f32, self.1 as f32, self.2 as f32, self.3 as f32)
            .unwrap_or(SkiaColor::TRANSPARENT)
    }

    fn label_background(self) -> Self {
        let luma =
            0.2126 * self.0.powf(2.2) + 0.7152 * self.1.powf(2.2) + 0.0722 * self.2.powf(2.2);
        if luma < 0.18 {
            Self(0.97, 0.98, 1.0, 0.95)
        } else {
            Self(0.0, 0.0, 0.0, 1.0)
        }
    }

    fn to_text_color(self) -> TextColor {
        let byte = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        TextColor::rgba(byte(self.0), byte(self.1), byte(self.2), byte(self.3))
    }

    pub(crate) fn paint(self) -> Paint<'static> {
        let mut paint = Paint::default();
        paint.set_color(self.to_skia());
        paint.anti_alias = true;
        paint
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn pixmap_to_bgra_in_place(pixmap: &mut Pixmap) {
    for px in pixmap.data_mut().as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

fn blend_pixel(pixmap: &mut Pixmap, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
    if a == 0 || x < 0 || y < 0 {
        return;
    }
    let (ux, uy) = (x as u32, y as u32);
    if ux >= pixmap.width() || uy >= pixmap.height() {
        return;
    }
    let idx = ((uy * pixmap.width() + ux) * 4) as usize;
    let dst = &mut pixmap.data_mut()[idx..idx + 4];
    let sa = u32::from(a);
    let inv = 255 - sa;
    let sr = (u32::from(r) * sa + 127) / 255;
    let sg = (u32::from(g) * sa + 127) / 255;
    let sb = (u32::from(b) * sa + 127) / 255;
    dst[0] = (sr + (u32::from(dst[0]) * inv + 127) / 255).min(255) as u8;
    dst[1] = (sg + (u32::from(dst[1]) * inv + 127) / 255).min(255) as u8;
    dst[2] = (sb + (u32::from(dst[2]) * inv + 127) / 255).min(255) as u8;
    dst[3] = (sa + (u32::from(dst[3]) * inv + 127) / 255).min(255) as u8;
}

pub(crate) struct TextBlock {
    buffer: Buffer,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

impl TextBlock {
    pub(crate) fn new(text: &str, size: f64, max_width: i32) -> Result<Self> {
        Self::styled(text, size, max_width, Weight::BOLD, 1.25)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn line_count(&self) -> usize {
        self.buffer.layout_runs().count()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_weight(
        text: &str,
        size: f64,
        max_width: i32,
        weight: Weight,
    ) -> Result<Self> {
        Self::styled(text, size, max_width, weight, 1.25)
    }

    fn styled(text: &str, size: f64, max_width: i32, weight: Weight, spacing: f64) -> Result<Self> {
        ensure!(
            !text.contains('\0') && text.len() <= 64 * 1024,
            "Invalid display text"
        );
        let font_size = (size as f32).max(1.0);
        let line_height = ((size * spacing).ceil() as f32).max(font_size + 1.0);
        let mut engine = text_engine().lock().unwrap();
        let mut buffer = Buffer::new(
            &mut engine.font_system,
            Metrics::new(font_size, line_height),
        );
        let mut borrowed = buffer.borrow_with(&mut engine.font_system);
        borrowed.set_wrap(Wrap::WordOrGlyph);
        borrowed.set_size(Some(max_width.max(1) as f32), None);
        let attrs = Attrs::new().family(Family::SansSerif).weight(weight);
        borrowed.set_text(text, &attrs, Shaping::Advanced, None);
        borrowed.shape_until_scroll(false);

        let mut max_w = 0.0f32;
        let mut total_h = 0.0f32;
        for run in buffer.layout_runs() {
            max_w = max_w.max(run.line_w);
            total_h = total_h.max(run.line_top + run.line_height);
        }
        Ok(Self {
            buffer,
            width: max_w.ceil().max(1.0) as i32,
            height: total_h.ceil().max(1.0) as i32,
        })
    }

    pub(crate) fn draw(&mut self, pixmap: &mut Pixmap, ox: i32, oy: i32, color: Color) {
        let mut engine = text_engine().lock().unwrap();
        let TextEngine {
            font_system,
            swash_cache,
        } = &mut *engine;
        self.buffer.draw(
            font_system,
            swash_cache,
            color.to_text_color(),
            |x, y, w, h, c| {
                let (r, g, b, a) = c.as_rgba_tuple();
                if a == 0 {
                    return;
                }
                for dy in 0..h as i32 {
                    for dx in 0..w as i32 {
                        blend_pixel(pixmap, ox + x + dx, oy + y + dy, r, g, b, a);
                    }
                }
            },
        );
    }
}

struct ShapedLine {
    glyphs: Vec<LayoutGlyph>,
    clusters: Vec<usize>,
    baseline: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineReveal {
    None,
    UpToStart(usize),
    All,
}

// A reveal step must never split either a shaped glyph cluster or a grapheme.
// Keep byte offsets in reading order, including for RTL and mixed-direction runs.
fn logical_clusters(text: &str, glyphs: &[LayoutGlyph]) -> Vec<usize> {
    use unicode_segmentation::GraphemeCursor;

    let mut spans: Vec<_> = glyphs.iter().map(|g| (g.start, g.end, g.w)).collect();
    spans.sort_unstable_by_key(|&(start, end, _)| (start, end));
    let mut clusters = Vec::new();
    let mut covered = 0;
    for (start, end, width) in spans {
        if let Some(last) = clusters.last_mut()
            && (start < covered
                || width == 0.0
                || !GraphemeCursor::new(start, text.len(), true)
                    .is_boundary(text, 0)
                    .unwrap_or(false))
        {
            *last = start;
        } else {
            clusters.push(start);
        }
        covered = covered.max(end);
    }
    clusters
}

struct ShapedText {
    lines: Vec<ShapedLine>,
    width: f32,
    line_height: f32,
}

fn shape_lines(text: &str, size: f64, max_width: i32, animate: bool) -> Result<ShapedText> {
    let spacing = 1.36;
    let block = TextBlock::styled(text, size, max_width, Weight::MEDIUM, spacing)?;
    let font_size = (size as f32).max(1.0);
    let line_height = ((size * spacing).ceil() as f32).max(font_size + 1.0);
    let mut lines = Vec::new();
    let mut max_w = 0.0_f32;
    for run in block.buffer.layout_runs() {
        let mut glyphs = run.glyphs.to_vec();
        // Right-aligned (e.g. RTL) runs are positioned relative to the wrap limit.
        let left = glyphs
            .iter()
            .map(|g| g.x)
            .reduce(f32::min)
            .unwrap_or_default();
        for glyph in &mut glyphs {
            glyph.x -= left;
        }
        let line_w = if glyphs.is_empty() {
            run.line_w
        } else {
            glyphs.iter().map(|g| g.x + g.w).fold(0.0_f32, f32::max)
        };
        max_w = max_w.max(line_w.ceil());
        let clusters = if animate {
            logical_clusters(run.text, &glyphs)
        } else {
            Vec::new()
        };
        lines.push(ShapedLine {
            glyphs,
            clusters,
            baseline: run.line_y - run.line_top,
        });
    }
    ensure!(!lines.is_empty(), "Empty ink text");
    Ok(ShapedText {
        lines,
        width: max_w.max(1.0),
        line_height,
    })
}

struct TextLayout<'a> {
    lines: &'a [ShapedLine],
    reveals: Option<&'a [LineReveal]>,
    pad_x: f32,
    pad_y: f32,
    line_height: f32,
    box_w: f32,
    box_h: f32,
    color: Color,
}

fn rasterize_shaped_lines(
    pixmap: &mut Pixmap,
    layout: &TextLayout<'_>,
    scale: f32,
    origin: (i32, i32),
    subpixel: (f32, f32),
) {
    let mut engine = text_engine().lock().unwrap();
    let TextEngine {
        font_system,
        swash_cache,
    } = &mut *engine;
    let text_color = layout.color.to_text_color();
    let (ox, oy) = origin;
    let (dx, dy) = subpixel;
    for (index, line) in layout.lines.iter().enumerate() {
        let reveal = layout
            .reveals
            .and_then(|r| r.get(index).copied())
            .unwrap_or(LineReveal::All);
        if reveal == LineReveal::None {
            continue;
        }
        let y = layout.pad_y + index as f32 * layout.line_height + line.baseline;
        for glyph in &line.glyphs {
            if let LineReveal::UpToStart(max_start) = reveal
                && glyph.start > max_start
            {
                continue;
            }
            let physical = glyph.physical((layout.pad_x * scale + dx, y * scale + dy), scale);
            swash_cache.with_pixels(font_system, physical.cache_key, text_color, |x, y, c| {
                let (r, g, b, a) = c.as_rgba_tuple();
                blend_pixel(pixmap, ox + x + physical.x, oy + y + physical.y, r, g, b, a);
            });
        }
    }
}

fn draw_shaped_lines(
    pixmap: &mut Pixmap,
    placed: Transform,
    layout: &TextLayout<'_>,
) -> Result<()> {
    // Swash takes one uniform scale; blend directly when sx == sy to avoid an intermediate buffer.
    if (placed.sx - placed.sy).abs() <= 1e-4 {
        let scale = placed.sx;
        let ox = placed.tx.floor();
        let oy = placed.ty.floor();
        rasterize_shaped_lines(
            pixmap,
            layout,
            scale,
            (ox as i32, oy as i32),
            (placed.tx - ox, placed.ty - oy),
        );
    } else {
        let scale = placed.sx.min(placed.sy).max(1e-3);
        let w = (layout.box_w * scale).ceil().max(1.0) as u32;
        let h = (layout.box_h * scale).ceil().max(1.0) as u32;
        let mut layer = Pixmap::new(w, h).context("Failed to allocate text layer")?;
        rasterize_shaped_lines(&mut layer, layout, scale, (0, 0), (0.0, 0.0));
        let stretch = Transform::from_translate(placed.tx, placed.ty)
            .pre_scale(placed.sx / scale, placed.sy / scale);
        draw_raster(pixmap, &layer, stretch);
    }
    Ok(())
}

fn coordinate(value: &Value, last: Option<f64>) -> Result<f64> {
    let (number, relative) = if let Some(delta) = value.get("relative") {
        (delta, true)
    } else if let Some(abs) = value.get("absolute") {
        (abs, false)
    } else {
        (
            value,
            value
                .as_str()
                .is_some_and(|s| s.trim().starts_with(['+', '-'])),
        )
    };
    let mut n = number
        .as_f64()
        .or_else(|| number.as_str()?.trim().parse().ok())
        .context("Invalid ink coordinate")?;
    if relative {
        n += last.context("Relative ink needs a previous point")?;
    }
    ensure!(
        n.is_finite() && n.abs() <= 1_000_000.0,
        "Invalid ink coordinate"
    );
    Ok(n)
}

fn point(value: &Value, previous: Option<Point>) -> Result<Point> {
    let pair = |x: &Value, y: &Value| -> Result<Point> {
        Ok((
            coordinate(x, previous.map(|p| p.0))?,
            coordinate(y, previous.map(|p| p.1))?,
        ))
    };
    match value {
        Value::String(s) => {
            let (x, y) = s.split_once(',').context("Expected x,y")?;
            pair(&Value::from(x), &Value::from(y))
        }
        Value::Array(a) if a.len() == 2 => pair(&a[0], &a[1]),
        Value::Object(_) => pair(&value["x"], &value["y"]),
        _ => bail!("Invalid point"),
    }
}

fn points(values: &Value, mut last: Option<Point>) -> Result<Vec<Point>> {
    let list = values.as_array().context("Missing points")?;
    ensure!(!list.is_empty(), "Ink needs at least one point");
    list.iter()
        .map(|v| {
            let next = point(v, last)?;
            last = Some(next);
            Ok(next)
        })
        .collect()
}

pub(crate) fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.max(0.0).min(w / 2.0).min(h / 2.0);
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn arc_path(cx: f64, cy: f64, r: f64, start: f64, end: f64) -> Option<Path> {
    let sweep = end - start;
    if sweep.abs() >= 2.0 * PI - 1e-4 {
        return PathBuilder::from_circle(cx as f32, cy as f32, r as f32);
    }
    let segments = ((sweep.abs() / FRAC_PI_2).ceil() as usize).max(1);
    let step = sweep / segments as f64;
    let alpha = (4.0 / 3.0) * (step / 4.0).tan();
    let mut pb = PathBuilder::new();
    let mut a = start;
    pb.move_to((cx + r * a.cos()) as f32, (cy + r * a.sin()) as f32);
    for _ in 0..segments {
        let next = a + step;
        let (sa, ca) = a.sin_cos();
        let (sn, cn) = next.sin_cos();
        let x1 = cx + r * (ca - alpha * sa);
        let y1 = cy + r * (sa + alpha * ca);
        let x2 = cx + r * (cn + alpha * sn);
        let y2 = cy + r * (sn - alpha * cn);
        let x3 = cx + r * cn;
        let y3 = cy + r * sn;
        pb.cubic_to(
            x1 as f32, y1 as f32, x2 as f32, y2 as f32, x3 as f32, y3 as f32,
        );
        a = next;
    }
    pb.finish()
}

fn polyline(path: &[Point]) -> Result<Path> {
    let mut pb = PathBuilder::new();
    let (x0, y0) = path[0];
    pb.move_to(x0 as f32, y0 as f32);
    if path.len() == 1 {
        // Zero-length segment with round cap draws a dot, matching Cairo's line_to(x0, y0).
        pb.line_to(x0 as f32 + 0.01, y0 as f32);
    } else {
        for &(x, y) in &path[1..] {
            pb.line_to(x as f32, y as f32);
        }
    }
    pb.finish().context("Invalid ink path")
}

fn round_stroke(width: f32) -> Stroke {
    Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }
}

fn empty(surface: &Pixmap) -> bool {
    surface.pixels().iter().all(|p| p.alpha() == 0)
}

const MAX_VECTOR_ITEMS: usize = 32;
const MAX_ITEM_ERASERS: usize = 24;
const MAX_SCRATCH_PIXELS: u64 = 4_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EraseOutcome {
    Missed,
    Partial,
    Cleared,
}

#[derive(Clone)]
struct Eraser {
    path: Arc<Path>,
    width: f32,
}

impl Eraser {
    fn apply(&self, surface: &mut Pixmap, transform: Transform, anti_alias: bool) {
        let paint = Paint {
            blend_mode: BlendMode::Clear,
            anti_alias,
            ..Paint::default()
        };
        surface.stroke_path(
            &self.path,
            &paint,
            &round_stroke(self.width),
            transform,
            None,
        );
    }

    fn erase_region(&self, surface: &mut Pixmap, offset: Transform, anti_alias: bool) -> bool {
        // Clear can only reduce alpha. Compare the affected rows without copying the surface.
        let radius = self.width / 2.0 + 1.0;
        // Clip in pixel coordinates. A floating-point intersection can be an
        // empty edge, which round_out expands to a pixel outside the pixmap.
        let canvas = IntRect::from_xywh(0, 0, surface.width(), surface.height()).unwrap();
        let Some(area) = self
            .path
            .bounds()
            .outset(radius, radius)
            .and_then(|bounds| bounds.transform(offset))
            .and_then(|bounds| bounds.round_out())
            .and_then(|bounds| bounds.intersect(&canvas))
        else {
            return false;
        };
        let alpha = |image: &Pixmap| {
            let stride = image.width() as usize;
            image.pixels()[area.top() as usize * stride..area.bottom() as usize * stride]
                .chunks_exact(stride)
                .flat_map(|row| &row[area.left() as usize..area.right() as usize])
                .map(|p| u64::from(p.alpha()))
                .sum::<u64>()
        };
        let before = alpha(surface);
        self.apply(surface, offset, anti_alias);
        before != alpha(surface)
    }
}

struct PenStroke {
    path: Path,
    bounds: Rect,
    width: f32,
    color: Color,
    erasers: Vec<Eraser>,
}

impl PenStroke {
    fn new(path: Path, width: f32, color: Color) -> Self {
        let raw = path.bounds();
        let pad = width / 2.0 + 1.0;
        let left = (raw.left() - pad).floor();
        let top = (raw.top() - pad).floor();
        let right = (raw.right() + pad).ceil().max(left + 1.0);
        let bottom = (raw.bottom() + pad).ceil().max(top + 1.0);
        let bounds = Rect::from_ltrb(left, top, right, bottom).expect("non-empty stroke bounds");
        Self {
            path,
            bounds,
            width,
            color,
            erasers: Vec::new(),
        }
    }

    fn paint(
        &self,
        pixmap: &mut Pixmap,
        transform: Transform,
        canvas_w: i32,
        canvas_h: i32,
    ) -> Result<()> {
        let paint = self.color.paint();
        let stroke = round_stroke(self.width);
        if self.erasers.is_empty() {
            pixmap.stroke_path(&self.path, &paint, &stroke, transform, None);
            return Ok(());
        }
        let canvas =
            Rect::from_xywh(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32).unwrap();
        let Some(out_bounds) = self
            .bounds
            .transform(transform)
            .and_then(|r| r.intersect(&canvas))
            .and_then(|r| r.round_out())
        else {
            return Ok(());
        };
        if u64::from(out_bounds.width()) * u64::from(out_bounds.height()) <= MAX_SCRATCH_PIXELS {
            let mut scratch = Pixmap::new(out_bounds.width(), out_bounds.height())
                .context("Failed to allocate stroke buffer")?;
            let local =
                transform.post_translate(-out_bounds.left() as f32, -out_bounds.top() as f32);
            scratch.stroke_path(&self.path, &paint, &stroke, local, None);
            for eraser in &self.erasers {
                eraser.apply(&mut scratch, local, true);
            }
            pixmap.draw_pixmap(
                out_bounds.left(),
                out_bounds.top(),
                scratch.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
        } else {
            let vid_canvas = Rect::from_xywh(0.0, 0.0, canvas_w as f32, canvas_h as f32).unwrap();
            let Some(vid_bounds) = self
                .bounds
                .intersect(&vid_canvas)
                .and_then(|r| r.round_out())
            else {
                return Ok(());
            };
            let mut scratch = Pixmap::new(vid_bounds.width(), vid_bounds.height())
                .context("Failed to allocate stroke buffer")?;
            let local =
                Transform::from_translate(-vid_bounds.left() as f32, -vid_bounds.top() as f32);
            scratch.stroke_path(&self.path, &paint, &stroke, local, None);
            for eraser in &self.erasers {
                eraser.apply(&mut scratch, local, true);
            }
            draw_raster(
                pixmap,
                &scratch,
                transform.pre_translate(vid_bounds.left() as f32, vid_bounds.top() as f32),
            );
        }
        Ok(())
    }

    fn erase(
        &mut self,
        points: &[Point],
        eraser: &Eraser,
        canvas_w: i32,
        canvas_h: i32,
    ) -> Result<EraseOutcome> {
        let radius = eraser.width / 2.0 + 1.0;
        let target = self
            .bounds
            .outset(radius, radius)
            .context("Invalid eraser bounds")?;
        if !intersects(points, target) {
            return Ok(EraseOutcome::Missed);
        }
        let vid_canvas = Rect::from_xywh(0.0, 0.0, canvas_w as f32, canvas_h as f32).unwrap();
        let Some(rect) = self
            .bounds
            .intersect(&vid_canvas)
            .and_then(|r| r.round_out())
        else {
            return Ok(EraseOutcome::Missed);
        };
        let Some(mut check) = Pixmap::new(rect.width(), rect.height()) else {
            return Ok(EraseOutcome::Missed);
        };
        let offset = Transform::from_translate(-rect.left() as f32, -rect.top() as f32);
        check.stroke_path(
            &self.path,
            &self.color.paint(),
            &round_stroke(self.width),
            offset,
            None,
        );
        for existing in &self.erasers {
            existing.apply(&mut check, offset, true);
        }
        if !eraser.erase_region(&mut check, offset, true) {
            return Ok(EraseOutcome::Missed);
        }
        self.erasers.push(eraser.clone());
        if empty(&check) {
            Ok(EraseOutcome::Cleared)
        } else {
            Ok(EraseOutcome::Partial)
        }
    }
}

fn draw_raster(canvas: &mut Pixmap, layer: &Pixmap, transform: Transform) {
    let quality = if transform.is_identity() {
        FilterQuality::Nearest
    } else {
        FilterQuality::Bilinear
    };
    canvas.draw_pixmap(
        0,
        0,
        layer.as_ref(),
        &PixmapPaint {
            quality,
            ..Default::default()
        },
        transform,
        None,
    );
}

#[derive(Clone, Copy, Debug)]
pub enum Tone {
    Info,
    Warning,
    Error,
}

enum InkItem {
    Pen(PenStroke),
    Card(Card),
}

impl InkItem {
    fn paint(
        &self,
        canvas: &mut Pixmap,
        transform: Transform,
        canvas_w: i32,
        canvas_h: i32,
        now: Option<Instant>,
    ) -> Result<()> {
        match self {
            Self::Pen(stroke) => stroke.paint(canvas, transform, canvas_w, canvas_h),
            Self::Card(card) => card.paint(canvas, transform, now),
        }
    }

    fn eraser_count(&self) -> usize {
        match self {
            Self::Pen(stroke) => stroke.erasers.len(),
            Self::Card(card) => card.eraser_count(),
        }
    }
}

pub struct Ink {
    width: i32,
    height: i32,
    typewriter: bool,
    text_areas: Vec<TextArea>,
    base_raster: Option<Pixmap>,
    // Only compacted cards need separate coverage to distinguish reply erasures from pen erasures.
    base_replies: Option<Pixmap>,
    items: Vec<InkItem>,
    can_stack: bool,
    positions: HashMap<String, Point>,
    shapes: Vec<Value>,
    status: Option<(String, Tone)>,
}

/// The part of the video an overlay surface shows, in video pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub status: bool,
}

pub fn is_drawing(kind: &str) -> bool {
    let short = kind.rsplit('.').next().unwrap_or_default();
    matches!(
        short,
        "ink"
            | "clear"
            | "box"
            | "rect"
            | "fill"
            | "platter"
            | "line"
            | "circle"
            | "arc"
            | "angle"
            | "polyline"
            | "label"
            | "text1"
            | "eraser"
            | "pen"
            | "pen2"
            | "pen3"
            | "pen4"
            | "pen5"
            | "pen6"
            | "pen7"
    ) || matches!(
        kind,
        "annotation.text" | "annotations.text" | "drawing.text"
    )
}

#[cfg(target_os = "linux")]
pub(crate) fn x11_caption_text(raw: &str) -> &str {
    raw.strip_prefix("@label ").unwrap_or(raw)
}

pub fn is_reply(cmd: &Value) -> bool {
    let Some(kind) = cmd["type"].as_str() else {
        return false;
    };
    let short = kind.rsplit('.').next().unwrap_or_default();
    (short == "ink" && cmd["tool"] == "text1") || (short == "text1" && cmd["points"].is_array())
}

impl Ink {
    pub fn new(width: u32, height: u32) -> Self {
        Self::with_typewriter(width, height, false)
    }

    pub fn with_typewriter(width: u32, height: u32, typewriter: bool) -> Self {
        Self {
            width: width as i32,
            height: height as i32,
            typewriter,
            text_areas: vec![],
            base_raster: None,
            base_replies: None,
            items: vec![],
            can_stack: false,
            positions: HashMap::new(),
            shapes: vec![],
            status: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.base_raster.is_none()
            && self.items.is_empty()
            && self.shapes.is_empty()
            && self.status.is_none()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn typewriter_enabled(&self) -> bool {
        self.typewriter
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn set_typewriter(&mut self, enabled: bool) {
        if self.typewriter && !enabled {
            for item in &mut self.items {
                if let InkItem::Card(card) = item {
                    card.finish_reveal();
                }
            }
        }
        self.typewriter = enabled;
    }

    pub fn reset(&mut self) {
        let typewriter = self.typewriter;
        let text_areas = std::mem::take(&mut self.text_areas);
        *self = Self::with_typewriter(self.width as u32, self.height as u32, typewriter);
        self.text_areas = text_areas;
    }

    /// Keep each text card inside the view its anchor falls in. Without views, cards
    /// may use the whole canvas.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn set_text_areas(&mut self, views: &[View]) {
        // Whole pixels inside the view, ignoring float error at a shared edge.
        const EDGE: f32 = 0.01;
        self.text_areas = views
            .iter()
            .map(|view| {
                let left = (view.x - EDGE).ceil().max(0.0) as i32;
                let top = (view.y - EDGE).ceil().max(0.0) as i32;
                let right = (view.x + view.width + EDGE).floor() as i32;
                let bottom = (view.y + view.height + EDGE).floor() as i32;
                (
                    left,
                    top,
                    right.min(self.width) - left,
                    bottom.min(self.height) - top,
                )
            })
            .filter(|&(_, _, width, height)| width > 0 && height > 0)
            .collect();
    }

    /// The area containing `point`, or the nearest one when it falls in a layout gap.
    fn text_area(&self, (x, y): Point) -> TextArea {
        let distance = |&(left, top, width, height): &TextArea| {
            let dx = x - x.clamp(f64::from(left), f64::from(left + width));
            let dy = y - y.clamp(f64::from(top), f64::from(top + height));
            dx * dx + dy * dy
        };
        self.text_areas
            .iter()
            .copied()
            .min_by(|a, b| distance(a).total_cmp(&distance(b)))
            .unwrap_or((0, 0, self.width, self.height))
    }

    pub fn set_status(&mut self, text: String, tone: Tone) {
        self.status = (!text.trim().is_empty() && !text.contains('\0'))
            .then(|| (text.chars().take(500).collect(), tone));
    }

    pub fn apply(&mut self, cmd: &Value) -> Result<bool> {
        self.apply_inner(cmd, self.typewriter.then(Instant::now))
    }

    #[cfg(test)]
    pub(crate) fn apply_at(&mut self, cmd: &Value, now: Instant) -> Result<bool> {
        self.apply_inner(cmd, self.typewriter.then_some(now))
    }

    fn apply_inner(&mut self, cmd: &Value, now: Option<Instant>) -> Result<bool> {
        let kind = cmd["type"].as_str().context("Missing drawing type")?;
        ensure!(is_drawing(kind), "Unsupported drawing type");
        let short = kind.rsplit('.').next().unwrap_or_default();
        match short {
            "clear" => {
                self.base_raster = None;
                self.base_replies = None;
                self.items.clear();
                self.positions.clear();
                self.shapes.clear();
            }
            "ink" => return self.draw_ink(cmd, cmd["tool"].as_str().unwrap_or("pen"), now),
            "pen" | "pen2" | "pen3" | "pen4" | "pen5" | "pen6" | "pen7" | "eraser" => {
                return self.draw_ink(cmd, short, now);
            }
            "text1" if cmd["points"].is_array() => return self.draw_ink(cmd, short, now),
            _ => {
                // Validate before storing a shape that must be replayable on every redraw.
                let mut scratch =
                    Pixmap::new(1, 1).context("Failed to allocate scratch surface")?;
                self.draw_shape(&mut scratch, Transform::identity(), cmd)?;
                if !cmd["drawing_id"].is_null() {
                    self.shapes.retain(|s| s["drawing_id"] != cmd["drawing_id"]);
                }
                if self.shapes.len() >= 200 {
                    self.shapes.remove(0);
                }
                self.shapes.push(cmd.clone());
            }
        }
        self.can_stack = false;
        Ok(short == "clear")
    }

    // The ink protocol draws boxes as closed pen paths. Only infer a label
    // inside an intact rectangle, never from the bounds of an arrow, line, or
    // retraced open corner. For nested boxes, prefer the innermost containing
    // box (breaking ties by most recently drawn).
    #[cfg(target_os = "linux")]
    fn label_box(&self, x: f32, y: f32) -> Option<Rect> {
        let mut best: Option<(f32, Rect)> = None;
        for item in self.items.iter().rev() {
            let InkItem::Pen(stroke) = item else {
                continue;
            };
            let rect = stroke.path.bounds();
            let points = stroke.path.points();
            if !stroke.erasers.is_empty()
                || x <= rect.left()
                || x >= rect.right()
                || y <= rect.top()
                || y >= rect.bottom()
                || points.len() < 5
                || points.first() != points.last()
                || !points.windows(2).all(|pair| {
                    let (a, b) = (pair[0], pair[1]);
                    (a.x == b.x && (a.x == rect.left() || a.x == rect.right()))
                        || (a.y == b.y && (a.y == rect.top() || a.y == rect.bottom()))
                })
            {
                continue;
            }
            // A closed boundary path encloses |W| * width * height area.
            // Requiring |2 * signed_area| >= width * height guarantees winding
            // number |W| >= 1, rejecting retraced L/C shapes with missing sides.
            let (ox, oy) = (f64::from(rect.left()), f64::from(rect.top()));
            let twice_area: f64 = points
                .windows(2)
                .map(|pair| {
                    let (ax, ay) = (f64::from(pair[0].x) - ox, f64::from(pair[0].y) - oy);
                    let (bx, by) = (f64::from(pair[1].x) - ox, f64::from(pair[1].y) - oy);
                    ax * by - bx * ay
                })
                .sum();
            let box_area = f64::from(rect.width()) * f64::from(rect.height());
            if twice_area.abs() < box_area {
                continue;
            }
            let inset = stroke.width / 2. + 1.;
            let Some(inner) = rect.inset(inset, inset) else {
                continue;
            };
            let area = rect.width() * rect.height();
            if best.is_none_or(|(best_area, _)| area < best_area) {
                best = Some((area, inner));
            }
        }
        best.map(|(_, rect)| rect)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn caption<'a>(
        &mut self,
        cmd: &'a Value,
        layout: &crate::backend::x11::Layout,
    ) -> Result<Option<&'a str>> {
        let raw = cmd["text"].as_str().context("Missing ink text")?;
        let text = x11_caption_text(raw);
        ensure!(
            !text.trim().is_empty() && !text.contains('\0') && text.len() <= 65536,
            "Invalid ink text"
        );
        // A text reply has no spatial requirement. Missing, relative without an
        // origin, or off-screen label positions can still yield readable text.
        let Ok(path) = points(&cmd["points"], self.positions.get("text1").copied()) else {
            return Ok(Some(text));
        };
        let (x, y) = path[0];
        self.positions.insert("text1".into(), *path.last().unwrap());
        if x < 0. || y < 0. {
            return Ok(Some(text));
        }
        let cursor = crate::cursor::Cursor {
            x: x.round() as u32,
            y: y.round() as u32,
        };
        let Ok(point) = layout.position(cursor) else {
            return Ok(Some(text));
        };
        let Some(rect) = layout
            .regions
            .iter()
            .map(|o| o.rect)
            .find(|r| r.contains(point))
        else {
            return Ok(Some(text));
        };
        let scale = f64::from(layout.screen.height) / f64::from(layout.bounds.height);
        if let Some(area) = self.label_box(x as f32, y as f32) {
            // A box can straddle two displays or a gap. Center its label on
            // the part of the box visible on the output containing the point.
            let (left, top) = layout.video_point((rect.x, rect.y));
            let (right, bottom) =
                layout.video_point((rect.x + rect.width as i32, rect.y + rect.height as i32));
            let color = Color::parse(cmd["color"].as_str().unwrap_or("primary"));
            if let Some(output) =
                Rect::from_ltrb(left as f32, top as f32, right as f32, bottom as f32)
                && let Some(area) = area.intersect(&output)
                && let Some(card) = Card::diagram_label(text, color, area, scale as f32)?
            {
                self.items.push(InkItem::Card(card));
                self.can_stack = false;
                self.compact_if_needed()?;
                return Ok(None);
            }
        }
        if raw == text {
            return Ok(Some(text));
        }
        // Keep a short, intentional callout on its target output, including
        // the background padding. Longer labels become floating captions.
        let width = rect.width as i32;
        let height = rect.height as i32;
        let block = TextBlock::new(text, 17., (width - 16).min(480))?;
        if block.line_count() != 1 || block.width + 16 > width || block.height + 8 > height {
            return Ok(Some(text));
        }
        let at = layout.video_point((
            point.0.clamp(rect.x + 8, rect.x + width - block.width - 8),
            point
                .1
                .clamp(rect.y + 4, rect.y + height - block.height - 4),
        ));
        self.apply(&serde_json::json!({
            "type":"annotations.label", "text":text, "color":cmd["color"], "size": 17.0 * scale, "at":at
        }))?;
        Ok(None)
    }

    fn draw_ink(&mut self, cmd: &Value, tool: &str, now: Option<Instant>) -> Result<bool> {
        let mut cleared = false;
        ensure!(
            matches!(
                tool,
                "pen" | "pen2" | "pen3" | "pen4" | "pen5" | "pen6" | "pen7" | "text1" | "eraser"
            ),
            "Unsupported ink tool: {tool}"
        );
        let size = cmd["size"]
            .as_f64()
            .unwrap_or(if tool == "text1" { 26.0 } else { 5.0 });
        ensure!(
            size > 0.0 && size <= 2.0 * f64::from(self.width.max(self.height)),
            "Invalid ink size"
        );
        let path = points(&cmd["points"], self.positions.get(tool).copied())?;
        let color = Color::parse(cmd["color"].as_str().unwrap_or("primary"));
        if tool == "text1" {
            let text = cmd["text"].as_str().context("Missing ink text")?;
            self.add_card(path[0], size, color, text, now)?;
        } else if tool == "eraser" {
            let eraser = Eraser {
                path: Arc::new(polyline(&path)?),
                width: size as f32,
            };
            if let Some(replies) = &mut self.base_replies {
                cleared = eraser.erase_region(replies, Transform::identity(), false);
                if cleared && empty(replies) {
                    self.base_replies = None;
                }
            }
            if let Some(raster) = &mut self.base_raster {
                eraser.apply(raster, Transform::identity(), true);
                if empty(raster) {
                    self.base_raster = None;
                }
            }
            let mut keep = Vec::with_capacity(self.items.len());
            for mut item in self.items.drain(..) {
                let outcome = match &mut item {
                    InkItem::Pen(stroke) => {
                        stroke.erase(&path, &eraser, self.width, self.height)?
                    }
                    InkItem::Card(card) => {
                        let outcome = card.erase(&path, &eraser)?;
                        cleared |= card.is_reply() && outcome != EraseOutcome::Missed;
                        outcome
                    }
                };
                if outcome != EraseOutcome::Cleared {
                    keep.push(item);
                }
            }
            self.items = keep;
        } else {
            let stroke = PenStroke::new(polyline(&path)?, size as f32, color);
            self.items.push(InkItem::Pen(stroke));
        }
        self.can_stack = tool == "text1";
        self.compact_if_needed()?;
        self.positions
            .insert(tool.to_owned(), *path.last().unwrap());
        Ok(cleared)
    }

    fn surface(&self) -> Result<Pixmap> {
        Pixmap::new(self.width as u32, self.height as u32).context("Failed to allocate ink surface")
    }

    fn compact_if_needed(&mut self) -> Result<()> {
        let mut compact_end = if self.items.len() > MAX_VECTOR_ITEMS {
            self.items.len() - MAX_VECTOR_ITEMS / 2
        } else {
            0
        };
        if let Some(last_heavy) = self
            .items
            .iter()
            .rposition(|item| item.eraser_count() > MAX_ITEM_ERASERS)
        {
            compact_end = compact_end.max(last_heavy + 1);
        }
        if self.can_stack && compact_end >= self.items.len() && !self.items.is_empty() {
            compact_end = self.items.len() - 1;
        }
        if compact_end == 0 {
            return Ok(());
        }
        let mut raster = match self.base_raster.take() {
            Some(existing) => existing,
            None => self.surface()?,
        };
        if self.base_replies.is_none()
            && self.items[..compact_end]
                .iter()
                .any(|item| matches!(item, InkItem::Card(card) if card.is_reply()))
        {
            self.base_replies = Some(self.surface()?);
        }
        for item in self.items.drain(..compact_end) {
            if let (InkItem::Card(card), Some(coverage)) = (&item, &mut self.base_replies)
                && card.is_reply()
            {
                let bounds = card.bounds();
                let mask = card.coverage()?;
                coverage.draw_pixmap(
                    bounds.left() as i32,
                    bounds.top() as i32,
                    mask.as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    None,
                );
            }
            item.paint(
                &mut raster,
                Transform::identity(),
                self.width,
                self.height,
                None,
            )?;
        }
        if !empty(&raster) {
            self.base_raster = Some(raster);
        }
        Ok(())
    }

    pub fn paint(&self, pixmap: &mut Pixmap, width: i32, height: i32) -> Result<()> {
        self.paint_view(pixmap, width, height, None)
    }

    /// Paints `view` (a region in video pixels) to fill the pixmap.
    pub fn paint_view(
        &self,
        pixmap: &mut Pixmap,
        width: i32,
        height: i32,
        view: Option<View>,
    ) -> Result<()> {
        self.paint_with_time(pixmap, width, height, view, None)
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn paint_at(
        &self,
        pixmap: &mut Pixmap,
        width: i32,
        height: i32,
        view: Option<View>,
        now: Instant,
    ) -> Result<Option<Instant>> {
        let time = self.typewriter.then_some(now);
        self.paint_with_time(pixmap, width, height, view, time)?;
        Ok(self.reveal_end(now))
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn reveal_end(&self, now: Instant) -> Option<Instant> {
        if !self.typewriter {
            return None;
        }
        self.items
            .iter()
            .filter_map(|item| match item {
                InkItem::Card(card) => card.reveal_end(now),
                InkItem::Pen(_) => None,
            })
            .max()
    }

    fn view_transform(&self, width: i32, height: i32, view: Option<View>) -> (View, Transform) {
        let view = view.unwrap_or(View {
            x: 0.0,
            y: 0.0,
            width: self.width.max(1) as f32,
            height: self.height.max(1) as f32,
            status: true,
        });
        let sx = width.max(1) as f32 / view.width.max(f32::EPSILON);
        let sy = height.max(1) as f32 / view.height.max(f32::EPSILON);
        let scale = Transform::from_scale(sx, sy).pre_translate(-view.x, -view.y);
        (view, scale)
    }

    fn paint_with_time(
        &self,
        pixmap: &mut Pixmap,
        width: i32,
        height: i32,
        view: Option<View>,
        now: Option<Instant>,
    ) -> Result<()> {
        let (view, scale) = self.view_transform(width, height, view);
        for cmd in &self.shapes {
            self.draw_shape(pixmap, scale, cmd)?;
        }
        if let Some(raster) = &self.base_raster {
            draw_raster(pixmap, raster, scale);
        }
        for item in &self.items {
            item.paint(pixmap, scale, self.width, self.height, now)?;
        }
        if view.status {
            self.paint_status(pixmap, 0, 0, width)?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn paint_with_status(
        &self,
        pixmap: &mut Pixmap,
        width: i32,
        height: i32,
        (x, y, w): (i32, i32, i32),
    ) -> Result<()> {
        self.paint_view(
            pixmap,
            width,
            height,
            Some(View {
                x: 0.,
                y: 0.,
                width: self.width as f32,
                height: self.height as f32,
                status: false,
            }),
        )?;
        self.paint_status(pixmap, x, y, w)
    }

    fn paint_status(&self, pixmap: &mut Pixmap, left: i32, top: i32, width: i32) -> Result<()> {
        if let Some((text, tone)) = self.status.as_ref() {
            let mut block = TextBlock::new(text, 20.0, width - 64)?;
            let w = (block.width + 44) as f32;
            let h = (block.height + 24) as f32;
            let x = left as f32 + (width as f32 - w) / 2.0;
            let y = top as f32 + 22.0;
            if let Some(pill) = rounded_rect_path(x, y, w, h, (h / 2.0).min(24.0)) {
                let fill = Color(0.08, 0.11, 0.16, 0.90).paint();
                pixmap.fill_path(&pill, &fill, FillRule::Winding, Transform::identity(), None);
                let border = match tone {
                    Tone::Warning => "orange",
                    Tone::Error => "red",
                    Tone::Info => "cyan",
                };
                let stroke_paint = Color::parse(border).paint();
                let stroke = Stroke {
                    width: 2.5,
                    ..Default::default()
                };
                pixmap.stroke_path(&pill, &stroke_paint, &stroke, Transform::identity(), None);
            }
            block.draw(
                pixmap,
                (x + 22.0).round() as i32,
                (y + 12.0).round() as i32,
                Color(0.96, 0.98, 1.0, 1.0),
            );
        }
        Ok(())
    }

    fn draw_shape(&self, pixmap: &mut Pixmap, transform: Transform, cmd: &Value) -> Result<()> {
        let short = cmd["type"]
            .as_str()
            .unwrap_or_default()
            .rsplit('.')
            .next()
            .unwrap_or_default();
        let style = &cmd["style"];
        let color = Color::parse(
            [
                &style["color"],
                &style["stroke"],
                &style["fill"],
                &cmd["color"],
                &cmd["stroke"],
                &cmd["fill"],
                &cmd["tint"],
            ]
            .into_iter()
            .find_map(Value::as_str)
            .unwrap_or("cyan"),
        );
        let line = style["width"]
            .as_f64()
            .or_else(|| cmd["stroke_width"].as_f64())
            .or_else(|| {
                cmd["height"]
                    .is_null()
                    .then(|| cmd["width"].as_f64())
                    .flatten()
            })
            .unwrap_or(4.0)
            .clamp(2.0, 512.0) as f32;
        let label = ["label", "title", "text", "label_text"]
            .iter()
            .find_map(|k| cmd[*k].as_str());
        let stroke_paint = color.paint();
        let stroke = round_stroke(line);
        match short {
            "box" | "rect" | "fill" | "platter" => {
                let (x, y, w, h) = rectangle(cmd)?;
                let (rx, ry, rw, rh) = (
                    x.min(x + w) as f32,
                    y.min(y + h) as f32,
                    w.abs() as f32,
                    h.abs() as f32,
                );
                if let Some(rect) = Rect::from_xywh(rx, ry, rw, rh) {
                    let path = PathBuilder::from_rect(rect);
                    if matches!(short, "fill" | "platter") {
                        let fill_paint = Color(
                            color.0,
                            color.1,
                            color.2,
                            if short == "fill" { 0.25 } else { 0.72 },
                        )
                        .paint();
                        pixmap.fill_path(&path, &fill_paint, FillRule::Winding, transform, None);
                    }
                    pixmap.stroke_path(&path, &stroke_paint, &stroke, transform, None);
                    if let Some(text) = label {
                        draw_label(
                            pixmap,
                            transform,
                            self.width,
                            self.height,
                            LabelAnchor::Box {
                                rect,
                                half_stroke: line / 2.0,
                            },
                            text,
                            20.0,
                            color,
                        )?;
                    }
                }
            }
            "circle" | "arc" => {
                let (x, y) = point(cmd.get("center").unwrap_or(cmd), None)?;
                let r = cmd["radius"].as_f64().unwrap_or(30.0);
                ensure!(r > 0.0 && r <= 1_000_000.0, "Invalid radius");
                let (start, end) = if short == "circle" {
                    (0.0, 2.0 * PI)
                } else {
                    (
                        cmd["start_degrees"].as_f64().unwrap_or(0.0).to_radians(),
                        cmd["end_degrees"].as_f64().unwrap_or(180.0).to_radians(),
                    )
                };
                ensure!(
                    start.abs() <= 4.0 * PI && end.abs() <= 4.0 * PI,
                    "Invalid arc angles"
                );
                if let Some(path) = arc_path(x, y, r, start, end) {
                    pixmap.stroke_path(&path, &stroke_paint, &stroke, transform, None);
                }
            }
            "line" => {
                let endpoint = |name: &str, x: &str, y: &str| -> Result<Point> {
                    if let Some(p) = cmd.get(name) {
                        point(p, None)
                    } else {
                        Ok((coordinate(&cmd[x], None)?, coordinate(&cmd[y], None)?))
                    }
                };
                let path = polyline(&[endpoint("from", "x1", "y1")?, endpoint("to", "x2", "y2")?])?;
                pixmap.stroke_path(&path, &stroke_paint, &stroke, transform, None);
            }
            "polyline" | "angle" => {
                let path = points(cmd.get("points").unwrap_or(&cmd["ink"]["points"]), None)?;
                pixmap.stroke_path(&polyline(&path)?, &stroke_paint, &stroke, transform, None);
            }
            "label" | "text" | "text1" => {
                let anchor = cmd.get("at").or_else(|| cmd.get("origin")).unwrap_or(cmd);
                draw_label(
                    pixmap,
                    transform,
                    self.width,
                    self.height,
                    LabelAnchor::At(point(anchor, None)?),
                    label.context("Missing label")?,
                    cmd["size"].as_f64().unwrap_or(22.0).max(1.0),
                    color,
                )?;
            }
            _ => bail!("Unsupported shape: {short}"),
        }
        Ok(())
    }
}

fn shadow_depth(size: f32) -> f32 {
    (size * 0.15).round().max(1.0)
}

fn draw_background(
    pixmap: &mut Pixmap,
    transform: Transform,
    width: f32,
    height: f32,
    radius: f32,
    shadow: f32,
    fill: Color,
) {
    if let Some(bg) = rounded_rect_path(0.0, 0.0, width, height, radius) {
        for (offset, opacity) in [(1.0, 0.03), (0.75, 0.04), (0.5, 0.05), (0.25, 0.06)] {
            pixmap.fill_path(
                &bg,
                &Color(0.0, 0.0, 0.0, opacity).paint(),
                FillRule::Winding,
                transform.pre_translate(0.0, shadow * offset),
                None,
            );
        }
        pixmap.fill_path(&bg, &fill.paint(), FillRule::Winding, transform, None);
    }
}

enum LabelAnchor {
    At(Point),
    Box { rect: Rect, half_stroke: f32 },
}

#[allow(clippy::too_many_arguments)]
fn draw_label(
    pixmap: &mut Pixmap,
    transform: Transform,
    canvas_w: i32,
    canvas_h: i32,
    anchor: LabelAnchor,
    text: &str,
    size: f64,
    color: Color,
) -> Result<()> {
    LabelLayout::new(canvas_w, canvas_h, anchor, text, size)?.paint(pixmap, transform, color)
}

struct LabelLayout {
    x: f64,
    y: f64,
    scale: f64,
    width: f64,
    height: f64,
    shadow: f64,
    size: f64,
    pad_x: f64,
    pad_y: f64,
    shaped: ShapedText,
}

impl LabelLayout {
    fn new(
        canvas_w: i32,
        canvas_h: i32,
        anchor: LabelAnchor,
        text: &str,
        size: f64,
    ) -> Result<Self> {
        ensure!(!text.trim().is_empty(), "Empty ink text");
        let (w, h) = (f64::from(canvas_w), f64::from(canvas_h));
        let size = size.min(h / 2.0).min(w / 2.0).max(1.0);
        let pad_x = (size * 0.76).round().max(12.0);
        let pad_y = (size * 0.43).round().max(8.0);
        let shaped = shape_lines(text, size, (canvas_w - 2 * pad_x as i32).max(1), false)?;
        let text_height = f64::from(shaped.line_height) * shaped.lines.len() as f64;
        let width = f64::from(shaped.width) + 2.0 * pad_x;
        let height = text_height + 2.0 * pad_y;
        let shadow = f64::from(shadow_depth(size as f32));
        let chip_height = height + shadow;
        const MIN_ROOM: f64 = 20.0;
        let fit = |room_w: f64, room_h: f64| 1.0f64.min(room_h / chip_height).min(room_w / width);
        let place_at_text = |px: f64, py: f64, room: f64| {
            let scale = fit(w, room);
            let x = (px.round() - pad_x * scale).min(w - width * scale).max(0.0);
            let y = py.round().min(h - chip_height * scale).max(0.0);
            (x, y, scale)
        };
        let (x, y, scale) = match anchor {
            LabelAnchor::At((x, y)) => {
                // Keep a single label below an adjacent box. Move multiline answers up to fit.
                let room = if shaped.lines.len() == 1 {
                    h.min((h - y).max(MIN_ROOM))
                } else {
                    h
                };
                place_at_text(x, y, room)
            }
            LabelAnchor::Box { rect, half_stroke } => {
                const GAP: f64 = 1.0;
                let x = f64::from(rect.left());
                let above = f64::from(rect.top() - half_stroke).floor();
                let below = h - f64::from(rect.bottom() + half_stroke).ceil();
                let place_above = || place_at_text(x, above - chip_height - GAP, h);
                if above.max(below) < MIN_ROOM {
                    let interior = |start: f32, end: f32, limit: f64| {
                        let start = f64::from(start + half_stroke).ceil().max(0.0);
                        let end = f64::from(end - half_stroke).floor().min(limit);
                        if end - start > 2.0 * GAP {
                            (start + GAP, end - GAP)
                        } else {
                            (start, end)
                        }
                    };
                    let (left, right) = interior(rect.left(), rect.right(), w);
                    let (top, bottom) = interior(rect.top(), rect.bottom(), h);
                    if right > left && bottom > top {
                        (left, top, fit(right - left, bottom - top))
                    } else {
                        place_above()
                    }
                } else if above >= chip_height + GAP {
                    place_above()
                } else if below > above {
                    place_at_text(x, h - below + GAP, h.min(below - GAP))
                } else {
                    place_at_text(x, 0.0, above - GAP)
                }
            }
        };

        Ok(Self {
            x,
            y,
            scale,
            width,
            height,
            shadow,
            size,
            pad_x,
            pad_y,
            shaped,
        })
    }

    fn paint(self, pixmap: &mut Pixmap, transform: Transform, color: Color) -> Result<()> {
        let Self {
            x,
            y,
            scale,
            width,
            height,
            shadow,
            size,
            pad_x,
            pad_y,
            shaped,
        } = self;
        let placed = transform
            .pre_translate(x as f32, y as f32)
            .pre_scale(scale as f32, scale as f32);
        draw_background(
            pixmap,
            placed,
            width as f32,
            height as f32,
            size as f32 * 1.04,
            shadow as f32,
            color.label_background(),
        );
        draw_shaped_lines(
            pixmap,
            placed,
            &TextLayout {
                lines: &shaped.lines,
                reveals: None,
                pad_x: pad_x as f32,
                pad_y: pad_y as f32,
                line_height: shaped.line_height,
                box_w: width as f32,
                box_h: height as f32,
                color,
            },
        )?;
        Ok(())
    }
}

pub(crate) struct LabelChip {
    x: u32,
    y: u32,
    pixmap: Pixmap,
}

impl LabelChip {
    pub(crate) fn blend_rgb(&self, target: &mut image::RgbImage) {
        let width = self.pixmap.width() as usize;
        for (dy, row) in self.pixmap.pixels().chunks_exact(width).enumerate() {
            let y = self.y + dy as u32;
            if y >= target.height() {
                break;
            }
            for (dx, src) in row.iter().enumerate() {
                let x = self.x + dx as u32;
                if x >= target.width() {
                    break;
                }
                if src.alpha() == 0 {
                    continue;
                }
                let dst = target.get_pixel_mut(x, y);
                let inv = 255 - u16::from(src.alpha());
                for (channel, value) in dst.0.iter_mut().zip([src.red(), src.green(), src.blue()]) {
                    *channel =
                        value.saturating_add(((u16::from(*channel) * inv + 127) / 255) as u8);
                }
            }
        }
    }
}

pub(crate) fn render_label_chip(
    canvas_w: u32,
    canvas_h: u32,
    anchor: Point,
    text: &str,
    size: f64,
    color: &str,
) -> Result<LabelChip> {
    let layout = LabelLayout::new(
        i32::try_from(canvas_w).context("Label canvas too wide")?,
        i32::try_from(canvas_h).context("Label canvas too tall")?,
        LabelAnchor::At(anchor),
        text,
        size,
    )?;
    let x = layout.x.floor() as u32;
    let y = layout.y.floor() as u32;
    let width = (layout.x.fract() + layout.width * layout.scale).ceil() as u32;
    let height = (layout.y.fract() + (layout.height + layout.shadow) * layout.scale).ceil() as u32;
    let mut pixmap = Pixmap::new(width, height).context("Failed to allocate action label")?;
    layout.paint(
        &mut pixmap,
        Transform::from_translate(-(x as f32), -(y as f32)),
        Color::parse(color),
    )?;
    Ok(LabelChip { x, y, pixmap })
}

fn rectangle(cmd: &Value) -> Result<(f64, f64, f64, f64)> {
    if let (Some(origin), Some(size)) = (cmd.get("origin"), cmd.get("size")) {
        let (x, y) = point(origin, None)?;
        let (w, h) = if size.is_object() {
            (
                coordinate(&size["width"], None)?,
                coordinate(&size["height"], None)?,
            )
        } else {
            point(size, None)?
        };
        Ok((x, y, w, h))
    } else if let (Some(from), Some(to)) = (cmd.get("from"), cmd.get("to")) {
        let (x, y) = point(from, None)?;
        let (a, b) = point(to, Some((x, y)))?;
        Ok((x.min(a), y.min(b), (x - a).abs(), (y - b).abs()))
    } else {
        let (x, y) = point(cmd, None)?;
        let dimension = |keys: [&str; 3], default: f64| {
            keys.iter()
                .find_map(|k| cmd[*k].as_f64())
                .unwrap_or(default)
                .clamp(-1_000_000.0, 1_000_000.0)
        };
        Ok((
            x,
            y,
            dimension(["width_px", "w", "width"], 120.0),
            dimension(["height_px", "h", "height"], 60.0),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn card_count(ink: &Ink) -> usize {
        ink.items
            .iter()
            .filter(|item| matches!(item, InkItem::Card(_)))
            .count()
    }

    fn outline() -> Value {
        json!({"type":"computer.ink","tool":"pen","color":"cyan","size":6,
            "points":["156,288","464,288","464,436","156,436","156,288"]})
    }

    fn pixels(ink: &Ink) -> Result<Vec<u32>> {
        let mut pixmap = Pixmap::new(ink.width as u32, ink.height as u32)
            .context("Failed to allocate test pixmap")?;
        ink.paint(&mut pixmap, ink.width, ink.height)?;
        Ok(pixmap
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[r, g, b, a]| u32::from_be_bytes([a, r, g, b]))
            .collect())
    }

    #[test]
    fn views_paint_their_part_of_the_video_and_status_only_where_asked() -> Result<()> {
        let mut ink = Ink::new(640, 480);
        ink.apply(&outline())?;
        ink.set_status("Working".into(), Tone::Info);
        let paint = |view: View| -> Result<Pixmap> {
            let mut pixmap = Pixmap::new(640, 240).context("pixmap")?;
            ink.paint_view(&mut pixmap, 640, 240, Some(view))?;
            Ok(pixmap)
        };
        let top = View {
            x: 0.0,
            y: 0.0,
            width: 640.0,
            height: 240.0,
            status: false,
        };
        assert!(empty(&paint(top)?));
        assert!(!empty(&paint(View {
            status: true,
            ..top
        })?));

        let mut full = Pixmap::new(640, 480).context("pixmap")?;
        ink.paint(&mut full, 640, 480)?;
        let bottom = paint(View { y: 240.0, ..top })?;
        assert_eq!(bottom.data(), &full.data()[640 * 240 * 4..]);
        Ok(())
    }

    #[test]
    fn ink_coordinates_are_relative_per_tool_and_validate_before_drawing() -> Result<()> {
        assert_eq!(point(&json!("+20,-5"), Some((10.0, 12.0)))?, (30.0, 7.0));
        assert_eq!(
            point(
                &json!({"x":{"absolute":1},"y":{"relative":2}}),
                Some((3.0, 4.0))
            )?,
            (1.0, 6.0)
        );
        let mut ink = Ink::new(640, 480);
        for invalid in [
            json!([]),
            json!(["+1,+2"]),
            json!(["nan,0"]),
            json!(["3,4", "bad"]),
        ] {
            let mut cmd = outline();
            cmd["points"] = invalid;
            assert!(ink.apply(&cmd).is_err());
            assert!(ink.items.is_empty() && ink.base_raster.is_none());
        }
        ink.apply(&outline())?;
        let mut cmd = json!({"type":"computer.ink","tool":"pen2","points":["+5,+2"]});
        assert!(ink.apply(&cmd).is_err());
        cmd["tool"] = json!("pen");
        ink.apply(&cmd)?;
        assert_eq!(ink.positions["pen"], (161.0, 290.0));
        Ok(())
    }

    #[test]
    fn attached_label_leaves_the_top_stroke_intact() -> Result<()> {
        for (width, height, y, box_height, above) in [
            (360, 240, 120, 80, true),
            (360, 240, 40, 80, false),
            (1280, 720, 40, 650, true),
            (1280, 720, 30, 650, false),
            (360, 240, 22, 200, true),
        ] {
            let mut ink = Ink::new(width, height);
            let mut shape =
                json!({"type":"box","drawing_id":"box","origin":[54,y],"size":[200,box_height]});
            ink.apply(&shape)?;
            let plain = pixels(&ink)?;
            shape["label"] = json!("Skydive");
            ink.apply(&shape)?;
            let labeled = pixels(&ink)?;
            assert_ne!(labeled, plain);
            let protected = if above {
                (y - 3) * width as usize..plain.len()
            } else {
                0..(y + box_height + 3) * width as usize
            };
            assert!(
                labeled[protected.clone()] == plain[protected],
                "y={y}, height={box_height}"
            );
        }
        Ok(())
    }

    #[test]
    fn attached_label_stays_inside_a_nearly_full_height_box() -> Result<()> {
        for (width, height) in [(1100, 688), (48, 688), (200, 32)] {
            let mut ink = Ink::new(1280, height as u32 + 32);
            let mut shape =
                json!({"type":"box","drawing_id":"box","origin":[54,16],"size":[width,height]});
            ink.apply(&shape)?;
            let plain = pixels(&ink)?;
            shape["label"] = json!("Skydive");
            ink.apply(&shape)?;
            let labeled = pixels(&ink)?;
            let mut visible = false;
            for (i, (before, after)) in plain.iter().zip(&labeled).enumerate() {
                if before != after {
                    let (x, y) = (i % 1280, i / 1280);
                    assert!(
                        (56..54 + width - 2).contains(&x) && (18..16 + height - 2).contains(&y),
                        "{width}×{height} label outside the box interior at ({x}, {y})"
                    );
                    visible |= x < 128 && y < 64 && after & 0xff > 150;
                }
            }
            assert!(visible, "{width}×{height} missing label text at top left");
        }
        Ok(())
    }

    #[test]
    fn attached_label_handles_extreme_and_offscreen_boxes() -> Result<()> {
        for (cw, ch, shape) in [
            (
                200,
                120,
                json!({"type":"box","origin":[-50,-50],"size":[40,40],"label":"Offscreen"}),
            ),
            (
                200,
                120,
                json!({"type":"box","origin":[10,10],"size":[180,100],"stroke_width":512,"label":"Thick"}),
            ),
            (
                24,
                24,
                json!({"type":"box","origin":[2,2],"size":[20,20],"label":"Tiny"}),
            ),
        ] {
            let mut ink = Ink::new(cw, ch);
            ink.apply(&shape)?;
            let frame = pixels(&ink)?;
            assert!(frame.iter().any(|&p| p != 0));
        }
        Ok(())
    }

    #[test]
    fn label_preserves_box_edge_and_eraser_only_clears_ink() -> Result<()> {
        let mut ink = Ink::new(640, 480);
        ink.apply(&outline())?;
        let before = pixels(&ink)?;
        for (x, y) in [(156, 350), (464, 350), (300, 288), (300, 436)] {
            assert_ne!(before[y * 640 + x], 0);
        }
        ink.apply(&json!({"type":"computer.ink","tool":"text1","size":48,"points":["165,441"],"text":"TOTAL"}))?;
        let after = pixels(&ink)?;
        assert_eq!(&before[434 * 640..439 * 640], &after[434 * 640..439 * 640]);
        assert_ne!(before, after);
        ink.apply(&json!({"type":"computer.ink","tool":"eraser","size":500,"points":["130,330","490,330"]}))?;
        assert!(pixels(&ink)?.iter().all(|&p| p == 0));
        ink.apply(&outline())?;
        ink.apply(&json!({"type":"annotations.clear"}))?;
        assert!(ink.items.is_empty() && ink.base_raster.is_none() && ink.positions.is_empty());
        Ok(())
    }

    #[test]
    fn label_has_rounded_contrast_background_and_fading_shadow() -> Result<()> {
        for color in ["white", "black"] {
            let mut ink = Ink::new(360, 140);
            ink.apply(&json!({"type":"annotations.label","size":28,"x":45,"y":12,"text":"Skydive","color":color}))?;
            let frame = pixels(&ink)?;
            let pixel = |x: usize, y: usize| frame[y * 360 + x];
            assert_eq!(pixel(24, 12), 0);
            let fill = pixel(65, 16);
            if color == "white" {
                assert_eq!(fill, 0xff000000);
            } else {
                assert!(fill & 255 > 230);
            }
            // 39 px line plus 12 px above and below, then a 4 px shadow.
            assert!(pixel(65, 74) >> 24 > 230);
            assert!(pixel(65, 75) > pixel(65, 78));
            assert_ne!(pixel(65, 78), 0);
            assert_eq!(pixel(65, 79), 0);
        }
        Ok(())
    }

    #[test]
    fn pen_above_a_reply_is_visible_and_separates_the_next_reply() -> Result<()> {
        let mut ink = Ink::new(480, 240);
        let reply = |y| json!({"type":"text1","points":[[96,y]],"text":"hello"});
        ink.apply(&reply(40))?;
        ink.apply(&json!({"type":"pen","points":[[110,60],[110,105]],"color":"red","size":10}))?;
        let red = |frame: &[u32], y: usize| (frame[y * 480 + 110] >> 16) & 255;
        assert!(red(&pixels(&ink)?, 60) > 200);
        ink.apply(&reply(82))?;
        let frame = pixels(&ink)?;
        assert!(red(&frame, 60) > 200);
        assert!(red(&frame, 100) < 100);
        assert!(ink.base_raster.is_none());
        Ok(())
    }

    #[test]
    fn pen_and_reply_history_bounds_memory_and_preserves_z_order() -> Result<()> {
        let mut ink = Ink::new(1280, 720);
        let pen = json!({"type":"pen","points":[[110,30],[110,160]],"color":"red","size":10});
        let mut frame = Pixmap::new(1280, 720).unwrap();
        for i in 0..80 {
            ink.apply(&pen)?;
            let y = if i % 2 == 0 { 40 } else { 100 };
            ink.apply(&json!({"type":"text1","points":[[96,y]],"text":"hello"}))?;
            assert!(
                ink.items.len() <= MAX_VECTOR_ITEMS,
                "pair {i}: {} items",
                ink.items.len()
            );
            frame.fill(SkiaColor::TRANSPARENT);
            ink.paint(&mut frame, 1280, 720)?;
            assert!(frame.pixel(110, y + 20).unwrap().red() < 100);
            if i > 0 {
                assert!(frame.pixel(110, 160 - y).unwrap().red() > 200);
            }
        }
        assert!(ink.base_raster.is_some());
        for (x, y) in [(110, 32), (130, 60)] {
            ink.apply(&json!({"type":"eraser","points":[[x,y]]}))?;
            assert_eq!(pixels(&ink)?[y * 1280 + x], 0);
        }
        let wipe = json!({"type":"eraser","size":500,"points":[[160,100]]});
        ink.apply(&wipe)?;
        assert!(ink.items.is_empty() && ink.base_raster.is_none());
        ink.apply(&wipe)?;
        assert!(ink.items.is_empty() && ink.base_raster.is_none());
        Ok(())
    }

    #[test]
    fn eraser_touching_a_surface_edge_is_a_miss() -> Result<()> {
        let eraser = Eraser {
            path: Arc::new(polyline(&[(660., 390.), (1230., 390.)])?),
            width: 450.,
        };
        for anti_alias in [false, true] {
            let mut surface = Pixmap::new(149, 90).context("test surface")?;
            surface.fill(SkiaColor::WHITE);
            let before = surface.clone();
            // Padded left and top bounds are 434 and 164. Translate them
            // exactly to the right or bottom edge of the local surface.
            for (x, y) in [(-285., -345.), (-660., -74.), (-285., -74.)] {
                let offset = Transform::from_translate(x, y);
                assert!(!eraser.erase_region(&mut surface, offset, anti_alias));
                assert_eq!(surface.data(), before.data());
            }
            // Moving a little farther in must still clear the last column.
            let offset = Transform::from_translate(-288., -345.);
            assert!(eraser.erase_region(&mut surface, offset, anti_alias));
            assert_eq!(surface.pixel(148, 45).unwrap().alpha(), 0);
            assert_eq!(surface.pixel(0, 45).unwrap().alpha(), 255);
        }
        Ok(())
    }

    #[test]
    fn repeated_partial_erasures_bound_retained_state() -> Result<()> {
        let mut ink = Ink::new(480, 240);
        let reply = json!({"type":"text1","points":[[96,40]],"text":"first line\nsecond line"});
        let erase = json!({"type":"eraser","points":[[110,60]],"size":20});
        let mut frame = ink.surface()?;
        for i in 0..80 {
            ink.apply(&reply)?;
            ink.apply(&erase)?;
            assert!(
                ink.items.len() <= MAX_VECTOR_ITEMS,
                "pair {i}: {} items",
                ink.items.len()
            );
        }
        frame.fill(SkiaColor::TRANSPARENT);
        ink.paint(&mut frame, 480, 240)?;
        assert_eq!(frame.pixel(110, 60).unwrap().alpha(), 0);
        assert_eq!(frame.pixel(130, 100).unwrap().alpha(), 255);
        ink.apply(&json!({"type":"eraser","points":[[110,60]],"size":4}))?;
        let before = pixels(&ink)?;
        ink.apply(&json!({"type":"eraser","points":[[130,100]],"size":4}))?;
        assert_ne!(before, pixels(&ink)?);
        assert_eq!(pixels(&ink)?[100 * 480 + 130], 0);
        Ok(())
    }

    #[test]
    fn erasing_one_card_preserves_the_other_and_ignores_misses() -> Result<()> {
        let mut ink = Ink::new(480, 240);
        for x in [60, 310] {
            ink.apply(&json!({"type":"text1","points":[[x,40]],"text":"hello"}))?;
        }
        assert_eq!(card_count(&ink), 2);
        let before = pixels(&ink)?;
        // Eraser outside both cards and in the gap between them leaves cards untouched.
        ink.apply(&json!({"type":"eraser","points":[[20,15],[450,15],[450,220]]}))?;
        assert_eq!(pixels(&ink)?, before);
        ink.apply(&json!({"type":"eraser","points":[[220,70]]}))?;
        assert_eq!(pixels(&ink)?, before);
        assert!(ink.items.iter().all(|item| item.eraser_count() == 0));

        // Partial erasure on left card leaves right card pixel-identical.
        ink.apply(&json!({"type":"eraser","size":20,"points":[[80,20],[80,68]]}))?;
        let partial = pixels(&ink)?;
        // Erasing inside an already-erased hole is a no-op and does not append redundant erasers.
        ink.apply(&json!({"type":"eraser","size":4,"points":[[80,54]]}))?;
        assert_eq!(partial, pixels(&ink)?);
        assert_eq!(ink.items[0].eraser_count(), 1);
        assert_eq!(ink.items[1].eraser_count(), 0);
        assert_eq!(partial[66 * 480 + 80], 0);
        for y in 0..240 {
            let right = y * 480 + 240..(y + 1) * 480;
            assert_eq!(&partial[right.clone()], &before[right]);
        }

        // Full wipe removes the left card cleanly while retaining the right card.
        let wipe = json!({"type":"eraser","size":200,"points":[[100,70]]});
        ink.apply(&wipe)?;
        assert_eq!(card_count(&ink), 1);
        let wiped = pixels(&ink)?;
        ink.apply(&wipe)?;
        assert_eq!(wiped, pixels(&ink)?);
        Ok(())
    }

    #[test]
    fn only_consecutive_stacked_replies_share_a_card() -> Result<()> {
        let reply = |x, y| json!({"type":"text1","points":[[x,y]],"text":"hello"});
        for (middle, last, expected) in [
            (reply(96, 40), None, 2),
            (reply(380, 60), Some(reply(96, 80)), 3),
            (reply(96, 80), Some(reply(96, 80)), 2),
            (
                json!({"type":"annotations.label","text":"note","x":280,"y":50}),
                Some(reply(96, 80)),
                2,
            ),
        ] {
            let mut ink = Ink::new(480, 240);
            ink.apply(&reply(96, 40))?;
            ink.apply(&middle)?;
            if let Some(last) = last {
                ink.apply(&last)?;
            }
            assert_eq!(card_count(&ink), expected, "{middle}");
        }
        Ok(())
    }

    #[test]
    fn dark_replies_use_light_backgrounds_and_dark_text() -> Result<()> {
        for color in ["black", "#000000"] {
            let mut ink = Ink::new(360, 140);
            ink.apply(&json!({"type":"text1","size":28,"points":[[45,12]],"text":"Skydive","color":color}))?;
            let frame = pixels(&ink)?;
            assert!(frame[16 * 360 + 65] & 255 > 230, "{color}");
            assert!(
                frame
                    .chunks(360)
                    .skip(30)
                    .take(25)
                    .any(|row| row[50..110].iter().any(|p| p & 255 < 80 && p >> 24 > 230))
            );
        }
        Ok(())
    }

    #[test]
    fn wider_reply_at_the_same_anchor_covers_old_glyphs() -> Result<()> {
        let reply =
            |text| json!({"type":"text1","size":28,"color":"cyan","points":[[96,40]],"text":text});
        let mut ink = Ink::new(480, 240);
        ink.apply(&reply("OLD"))?;
        ink.apply(&reply("NEW VALUE"))?;
        let mut single = Ink::new(480, 240);
        single.apply(&reply("NEW VALUE"))?;
        for (old, new) in pixels(&ink)?.iter().zip(pixels(&single)?) {
            if new >> 24 == 255 {
                assert_eq!(*old, new);
            }
        }
        Ok(())
    }

    #[test]
    fn separate_card_backgrounds_never_cover_glyphs_on_transparent_or_opaque_canvas() -> Result<()>
    {
        let mut ink = Ink::new(960, 320);
        ink.apply(&json!({"type":"computer.ink","tool":"text1","size":28,"color":"cyan","points":[[96,40]],"text":"другу ряд"}))?;
        let before = pixels(&ink)?;
        ink.apply(&json!({"type":"computer.ink","tool":"text1","size":28,"color":"orange","points":[[96,66]],"text":"другу ряд"}))?;
        assert_eq!(card_count(&ink), 2);
        let after = pixels(&ink)?;
        for (a, b) in before.iter().zip(&after) {
            if a & 255 > 100 {
                assert_eq!(*a, *b);
            }
        }
        // On an opaque Sandbox canvas, grazing card 2 must not restore Sandbox background pixels
        // over card 2's own rounded background.
        let sandbox_bg = Color(0.094, 0.11, 0.149, 1.0).to_skia();
        let mut opaque = Pixmap::new(960, 320).unwrap();
        opaque.fill(sandbox_bg);
        ink.paint(&mut opaque, 960, 320)?;
        // Card 2's interior background below card 1's text (row 80) must be black, not blue.
        let p = opaque.pixel(110, 80).unwrap();
        assert_eq!((p.red(), p.green(), p.blue(), p.alpha()), (0, 0, 0, 255));
        // Card 1's cyan glyphs must still be intact on the opaque canvas too.
        let mut opaque_before = Pixmap::new(960, 320).unwrap();
        opaque_before.fill(sandbox_bg);
        let mut first_only = Ink::new(960, 320);
        first_only.apply(&json!({"type":"computer.ink","tool":"text1","size":28,"color":"cyan","points":[[96,40]],"text":"другу ряд"}))?;
        first_only.paint(&mut opaque_before, 960, 320)?;
        for (a, b) in opaque_before.pixels().iter().zip(opaque.pixels()) {
            if a.blue() > 150 && a.green() > 150 && a.red() < 80 {
                assert_eq!(a, b);
            }
        }
        Ok(())
    }

    #[test]
    fn desktop_reply_at_1080p_uses_native_glyphs_even_after_pen_and_partial_erase() -> Result<()> {
        let coverage = |image: &Pixmap, y_range: std::ops::Range<usize>| {
            image.pixels().as_chunks::<1920>().0[y_range]
                .iter()
                .flat_map(|row| row.iter())
                .map(|p| p.blue())
                .filter(|&b| b > 0)
                .collect::<Vec<_>>()
        };
        for (size, font_px) in [(None, 26.0), (Some(28), 28.0)] {
            let mut ink = Ink::new(1280, 720);
            let mut reply = json!({"type":"text1","points":[[96,40]],"text":"H"});
            if let Some(size) = size {
                reply["size"] = json!(size);
            }
            ink.apply(&reply)?;
            let mut frame = Pixmap::new(1920, 1080).unwrap();
            ink.paint(&mut frame, 1920, 1080)?;
            let height = frame
                .pixels()
                .as_chunks::<1920>()
                .0
                .iter()
                .filter(|row| row.iter().any(|p| p.alpha() == 255))
                .count();
            assert!((58..=66).contains(&height), "pill height {height}");

            let mut reference = Pixmap::new(64, 64).unwrap();
            TextBlock::styled("H", font_px, 64, Weight::MEDIUM, 1.36)?.draw(
                &mut reference,
                0,
                0,
                Color::parse("primary"),
            );
            let expected: Vec<_> = reference
                .pixels()
                .iter()
                .map(|p| p.blue())
                .filter(|&b| b > 0)
                .collect();
            assert!(!expected.is_empty() && coverage(&frame, 0..1080) == expected);

            // Adding a pen stroke, a second card, and partially erasing the bottom-right corner
            // of the first card must keep the first card's glyph native-scale crisp at 1080p!
            ink.apply(
                &json!({"type":"pen","color":"red","size":6,"points":[[500,500],[600,500]]}),
            )?;
            ink.apply(
                &json!({"type":"text1","color":"orange","points":[[500,300]],"text":"second"}),
            )?;
            ink.apply(&json!({"type":"eraser","size":8,"points":[[96,82]]}))?;
            assert!(ink.base_raster.is_none());
            let mut after = Pixmap::new(1920, 1080).unwrap();
            ink.paint(&mut after, 1920, 1080)?;
            assert_eq!(coverage(&after, 0..200), expected);
        }
        Ok(())
    }

    #[test]
    fn attached_and_standalone_labels_render_crisp_at_hidpi() -> Result<()> {
        let mut ink = Ink::new(1280, 720);
        ink.apply(&json!({"type":"annotations.label","size":20,"x":96,"y":40,"text":"H","color":"primary"}))?;
        let mut frame = Pixmap::new(1920, 1080).unwrap();
        ink.paint(&mut frame, 1920, 1080)?;
        let got: Vec<_> = frame
            .pixels()
            .iter()
            .map(|p| p.blue())
            .filter(|&b| b > 0)
            .collect();
        let mut reference = Pixmap::new(64, 64).unwrap();
        TextBlock::styled("H", 30.0, 64, Weight::MEDIUM, 1.36)?.draw(
            &mut reference,
            0,
            0,
            Color::parse("primary"),
        );
        let expected: Vec<_> = reference
            .pixels()
            .iter()
            .map(|p| p.blue())
            .filter(|&b| b > 0)
            .collect();
        assert!(!expected.is_empty() && got == expected);
        Ok(())
    }

    #[test]
    fn desktop_card_wraps_long_text_and_widens_huge_replies() -> Result<()> {
        // Moderately long reply wraps inside the 42% desktop column.
        let mut ink = Ink::new(1280, 720);
        ink.apply(&json!({"type":"computer.ink","tool":"text1","points":[[32,32]],"text":"a very long message ".repeat(24)}))?;
        let mut image = Pixmap::new(1920, 1080).unwrap();
        ink.paint(&mut image, 1920, 1080)?;
        let width = image
            .pixels()
            .as_chunks::<1920>()
            .0
            .iter()
            .filter_map(|row| row.iter().rposition(|p| p.blue() > 0))
            .max()
            .unwrap()
            + 1
            - 48;
        assert!((720..=807).contains(&width), "text width {width}");
        assert!(image.pixels()[300 * 1920..].iter().any(|p| p.blue() > 0));

        // Huge reply exceeding canvas height at 42% width widens across available canvas width
        // instead of crushing into an illegible narrow strip.
        let mut huge = Ink::new(1280, 720);
        huge.apply(&json!({"type":"computer.ink","tool":"text1","points":[[32,32]],"text":"a very long message ".repeat(140)}))?;
        let mut huge_img = Pixmap::new(1920, 1080).unwrap();
        huge.paint(&mut huge_img, 1920, 1080)?;
        let huge_width = huge_img
            .pixels()
            .as_chunks::<1920>()
            .0
            .iter()
            .filter_map(|row| row.iter().rposition(|p| p.blue() > 0))
            .max()
            .unwrap()
            + 1;
        assert!(
            huge_width > 1200,
            "expected huge reply to widen beyond 42% column, got {huge_width}"
        );
        Ok(())
    }

    #[test]
    fn replies_stay_on_the_monitor_they_are_anchored_to() -> Result<()> {
        // A 2560x1440 monitor beside a 1080x1920 one, shared as one 1366x720 video.
        // Video below y 540 on the left is outside both monitors.
        let view = |x, width, height| View {
            x,
            y: 0.0,
            width,
            height,
            status: false,
        };
        let scale = 1366.0 / 3640.0;
        let views = [
            view(0.0, 2560.0 * scale, 540.0),
            view(2560.0 * scale, 1080.0 * scale, 720.0),
        ];
        let landscape = Rect::from_ltrb(0.0, 0.0, 960.0, 540.0).unwrap();
        let portrait = Rect::from_ltrb(961.0, 0.0, 1366.0, 720.0).unwrap();
        let long = "I can browse, use apps, and draw or explain things on your screen.";
        let bounds = |ink: &mut Ink, at: &str, text: &str| -> Result<Rect> {
            ink.reset();
            ink.apply(&json!({"type":"computer.ink","tool":"text1","points":[at],"size":21.0,"text":text}))?;
            let [InkItem::Card(card)] = ink.items.as_slice() else {
                panic!("expected one card");
            };
            Ok(card.bounds())
        };

        let mut ink = Ink::new(1366, 720);
        let whole_canvas = bounds(&mut ink, "1020,550", long)?;
        assert!(whole_canvas.left() < portrait.left());

        ink.set_text_areas(&views);
        for (at, text, monitor) in [
            ("1020,550", long, portrait),
            ("1360,715", long, portrait),
            ("1020,550", &long.repeat(12), portrait),
            ("140,175", long, landscape),
            ("940,530", long, landscape),
            // Gaps go to the nearest monitor instead of being drawn out of sight.
            ("500,600", long, landscape),
            ("940,700", long, portrait),
        ] {
            let card = bounds(&mut ink, at, text)?;
            assert!(
                card.left() >= monitor.left()
                    && card.top() >= monitor.top()
                    && card.right() <= monitor.right()
                    && card.bottom() <= monitor.bottom(),
                "{at}: {card:?} is outside {monitor:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn unicode_rtl_cjk_emoji_and_combining_marks_fit_compact_cards() -> Result<()> {
        for (label, text) in [
            ("arabic", "مرحبا"),
            ("hebrew", "שלום"),
            ("cjk", "日本語テスト"),
            ("combining", "e\u{0301} a\u{0302}\u{0308}"),
            ("emoji", "OK 🚀"),
        ] {
            let mut ink = Ink::new(1280, 720);
            ink.apply(&json!({"type":"text1","points":[[96,40]],"text":text}))?;
            let [InkItem::Card(card)] = ink.items.as_slice() else {
                panic!("expected card for {label}");
            };
            // A short word must stay compact, never stretched to the 42% wrap limit (~537 px).
            let bounds = card.bounds();
            assert!(
                bounds.width() < 260.0,
                "{label} card unexpectedly wide: {}",
                bounds.width()
            );
            let mut frame = Pixmap::new(1920, 1080).unwrap();
            ink.paint(&mut frame, 1920, 1080)?;
            assert!(
                frame.pixels().iter().any(|p| p.alpha() == 255),
                "{label} rendered empty"
            );
        }
        // Zero-width space is non-whitespace and must not panic during shaping or painting.
        let mut zwsp = Ink::new(640, 480);
        zwsp.apply(&json!({"type":"text1","points":[[96,40]],"text":"\u{200b}"}))?;
        let _ = pixels(&zwsp)?;
        Ok(())
    }

    #[test]
    fn stacked_replies_match_one_card_down_to_the_descenders() -> Result<()> {
        let reply = |y, text: &str| json!({"type":"computer.ink","tool":"text1","color":"cyan","size":28,"points":[[96,y]],"text":text});
        let compare = |lines: &[(i32, &str)]| -> Result<Ink> {
            let mut stacked = Ink::new(960, 320);
            for &(y, text) in lines {
                stacked.apply(&reply(y, text))?;
            }
            assert_eq!(card_count(&stacked), 1, "{lines:?}");
            let mut multiline = Ink::new(960, 320);
            let text = lines
                .iter()
                .map(|(_, text)| *text)
                .collect::<Vec<_>>()
                .join("\n");
            multiline.apply(&reply(40, &text))?;
            assert!(pixels(&stacked)? == pixels(&multiline)?, "{lines:?}");
            Ok(stacked)
        };
        compare(&[
            (40, "first"),
            (66, "second"),
            (92, "third"),
            (118, "fourth"),
        ])?;
        let wrapped = "A desktop reply long enough to wrap onto another line of text.";
        assert_eq!(
            shape_lines(wrapped, 28.0 * 2.0 / 3.0, (960.0 * 0.42) as i32, false)?
                .lines
                .len(),
            2
        );
        compare(&[(40, wrapped), (78, "next")])?;
        let line = "другу ряд";
        let mut stacked = compare(&[(40, line), (78, line), (120, line)])?;
        let frame = pixels(&stacked)?;
        for row in 0..26 {
            let start = (49 + row) * 960;
            for offset in [26, 52] {
                let other = start + offset * 960;
                assert!(
                    frame[start..start + 960]
                        .iter()
                        .zip(&frame[other..other + 960])
                        .all(|(a, b)| a & 255 == b & 255)
                );
            }
        }
        stacked
            .apply(&json!({"type":"computer.ink","tool":"eraser","size":16,"points":[[120,80]]}))?;
        let erased = pixels(&stacked)?;
        assert_eq!(erased[80 * 960 + 120], 0);
        assert!(erased[90 * 960..] == frame[90 * 960..]);
        Ok(())
    }

    #[test]
    fn reply_wraps_at_the_bottom_right_corner() -> Result<()> {
        let mut ink = Ink::new(340, 205);
        ink.apply(&json!({"type":"computer.ink","tool":"text1","size":28,"color":"cyan","points":["324,190"],"text":"A blue planet with an ocean beneath a sheet of ice."}))?;
        let image = pixels(&ink)?;
        let rows: Vec<_> = image
            .chunks(340)
            .enumerate()
            .filter(|(_, row)| row.iter().any(|p| p & 0xff > 150 && (p >> 8) & 0xff > 150))
            .map(|(y, _)| y)
            .collect();
        assert!(
            rows.len() > 45 && rows.last().unwrap() - rows[0] > 60 && *rows.last().unwrap() < 204
        );
        Ok(())
    }

    #[test]
    fn pixmap_to_bgra_in_place_swaps_red_and_blue() {
        let mut pixmap = Pixmap::new(2, 1).unwrap();
        pixmap
            .data_mut()
            .copy_from_slice(&[10, 20, 30, 255, 40, 50, 60, 128]);
        pixmap_to_bgra_in_place(&mut pixmap);
        assert_eq!(pixmap.data(), &[30, 20, 10, 255, 60, 50, 40, 128]);
    }

    #[test]
    fn legacy_shape_geometry_and_replacement() -> Result<()> {
        assert_eq!(Color::parse("#336699cc"), Color(0.2, 0.4, 0.6, 0.8));
        assert_eq!(
            rectangle(&json!({"origin":[15,25],"size":[80,40]}))?,
            (15.0, 25.0, 80.0, 40.0)
        );
        assert_eq!(
            rectangle(&json!({"origin":{"x":10,"y":20},"size":{"width":100,"height":50}}))?,
            (10.0, 20.0, 100.0, 50.0)
        );
        assert_eq!(
            rectangle(&json!({"from":{"x":{"absolute":200},"y":100},"to":[50,40]}))?,
            (50.0, 40.0, 150.0, 60.0)
        );
        let mut ink = Ink::new(320, 180);
        for x in [5, 55] {
            ink.apply(&json!({"type":"box","x":x,"y":20,"style":{"stroke":"red","width":6},"drawing_id":"d1"}))?;
        }
        let image = pixels(&ink)?;
        assert_eq!(image[40 * 320 + 5], 0);
        assert!((image[40 * 320 + 55] >> 16) & 255 > 200);
        ink.apply(&json!({"type":"annotations.clear"}))?;
        assert!(ink.shapes.is_empty());
        Ok(())
    }
    #[test]
    fn partial_reply_erase_survives_compaction_and_scaled_redraw() -> Result<()> {
        for compact in [false, true] {
            let mut ink = Ink::new(480, 240);
            ink.apply(
                &json!({"type":"text1","points":[[96,40]],"text":"first line\nsecond line"}),
            )?;
            ink.apply(
                &json!({"type":"pen","size":20,"color":"#ff0000ff","points":[[25,60],[150,60]]}),
            )?;
            if compact {
                for _ in 0..MAX_VECTOR_ITEMS {
                    ink.apply(&json!({"type":"pen","points":[[320,30],[360,30]]}))?;
                }
                assert!(ink.base_replies.is_some());
            }
            let erase = |x, size| json!({"type":"eraser","points":[[x,60]],"size":size});
            assert!(!ink.apply(&erase(40, 12))?);
            assert!(ink.apply(&erase(110, 20))?);
            assert!(!ink.apply(&erase(110, 20))?);
            assert!(!ink.apply(&erase(110, 6))?);
            for (w, h) in [(480, 240), (720, 360), (960, 480)] {
                let mut frame = Pixmap::new(w, h).unwrap();
                ink.paint(&mut frame, w as i32, h as i32)?;
                let at = |x, y| frame.pixel(x * w / 480, y * h / 240).unwrap();
                assert_eq!(at(110, 60).alpha(), 0);
                assert_eq!(at(140, 60).red(), 255);
                assert_ne!(at(110, 100).alpha(), 0);
            }
            assert!(ink.apply(&erase(140, 10))?);
        }
        Ok(())
    }

    #[test]
    fn reply_erasure_ignores_pen_strokes_misses_and_repeated_passes() -> Result<()> {
        assert!(is_reply(
            &json!({"type":"computer.ink","tool":"text1","points":[[10,10]],"text":"hi"})
        ));
        assert!(is_reply(
            &json!({"type":"text1","points":[[10,10]],"text":"hi"})
        ));
        assert!(!is_reply(
            &json!({"type":"text1","x":10,"y":10,"text":"legacy shape"})
        ));
        assert!(!is_reply(
            &json!({"type":"computer.ink","tool":"pen","points":[[10,10]]})
        ));

        let mut ink = Ink::new(640, 480);
        assert!(ink.is_empty());

        assert!(
            ink.apply(
                &json!({"type":"computer.ink","tool":"text1","points":[[64,32]],"text":"   "})
            )
            .is_err()
        );
        assert!(ink.is_empty());

        // Erasing a pen stroke must not report a reply clear.
        assert!(!ink.apply(&outline())?);
        assert!(!ink.is_empty());
        assert!(ink.base_replies.is_none());
        assert!(!ink.apply(&json!({
            "type": "computer.ink",
            "tool": "eraser",
            "size": 40,
            "points": ["156,288", "464,288"]
        }))?);

        // Erasing far from or off-canvas relative to a reply does not clear it.
        assert!(!ink.apply(&json!({
            "type": "computer.ink",
            "tool": "text1",
            "points": [[64, 32]],
            "text": "hello"
        }))?);
        assert!(!ink.apply(&json!({
            "type": "computer.ink",
            "tool": "eraser",
            "size": 20,
            "points": [[500, 400]]
        }))?);
        assert!(!ink.apply(&json!({
            "type": "computer.ink",
            "tool": "eraser",
            "size": 20,
            "points": [[80, -40]]
        }))?);

        // Erasing a reply reports cleared once; repeating the same pass does not.
        let hit = json!({
            "type": "computer.ink",
            "tool": "eraser",
            "size": 120,
            "points": [[80, 45]]
        });
        assert!(ink.apply(&hit)?);
        assert!(!ink.apply(&hit)?);

        // Shorthand text1 is also tracked and cleared by drawing.eraser or annotations.clear.
        assert!(!ink.apply(&json!({
            "type": "text1",
            "points": [[64, 160]],
            "text": "second"
        }))?);
        assert!(ink.apply(&json!({
            "type": "drawing.eraser",
            "size": 40,
            "points": [[80, 175]]
        }))?);
        assert!(ink.apply(&json!({"type":"annotations.clear"}))?);
        assert!(ink.is_empty());
        assert!(ink.base_replies.is_none());

        ink.set_status("Working".into(), Tone::Info);
        assert!(!ink.is_empty());
        ink.reset();
        assert!(ink.is_empty());
        Ok(())
    }

    fn pixels_at(ink: &Ink, now: Instant) -> Result<(Vec<u32>, Option<Instant>)> {
        let mut pixmap = Pixmap::new(ink.width as u32, ink.height as u32)
            .context("Failed to allocate test pixmap")?;
        let end = ink.paint_at(&mut pixmap, ink.width, ink.height, None, now)?;
        let data = pixmap
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[r, g, b, a]| u32::from_be_bytes([a, r, g, b]))
            .collect();
        Ok((data, end))
    }

    #[test]
    fn typewriter_is_off_by_default_and_ignores_non_reply_drawings() -> Result<()> {
        let t0 = Instant::now();
        let mut plain = Ink::new(640, 480);
        plain.apply_at(
            &json!({"type":"text1","points":[[96,40]],"text":"Hello World"}),
            t0,
        )?;
        assert!(plain.reveal_end(t0).is_none());
        let plain_layout = shape_lines("Hello World", 20.0, 640, false)?;
        assert!(
            plain_layout
                .lines
                .iter()
                .all(|line| line.clusters.is_empty())
        );
        let (animated, end) = pixels_at(&plain, t0)?;
        assert!(end.is_none());
        assert_eq!(animated, pixels(&plain)?);

        let mut tw = Ink::with_typewriter(640, 480, true);
        tw.apply_at(&outline(), t0)?;
        tw.apply_at(
            &json!({"type":"box","origin":[40,40],"size":[160,80],"label":"Box Label"}),
            t0,
        )?;
        tw.apply_at(
            &json!({"type":"annotations.label","x":60,"y":180,"text":"Standalone"}),
            t0,
        )?;
        tw.set_status("Status banner".into(), Tone::Info);
        assert!(tw.reveal_end(t0).is_none());
        let (frame, end) = pixels_at(&tw, t0)?;
        assert!(end.is_none());
        assert_eq!(frame, pixels(&tw)?);
        Ok(())
    }

    #[test]
    fn switching_typewriter_mid_reply_finishes_once_and_preserves_existing_text() -> Result<()> {
        let mut ink = Ink::with_typewriter(640, 360, true);
        let t = Instant::now();
        let first = json!({"type":"text1","points":[[50,40]],"text":"A long reply for testing the animation switch"});
        ink.apply_at(&first, t)?;
        let complete = pixels(&ink)?;
        assert_ne!(pixels_at(&ink, t)?.0, complete);
        ink.set_typewriter(false);
        assert_eq!(pixels_at(&ink, t)?, (complete.clone(), None));
        ink.set_typewriter(true);
        assert_eq!(pixels_at(&ink, t)?, (complete, None));
        ink.apply_at(
            &json!({"type":"text1","points":[[50,80]],"text":"A second reply"}),
            t,
        )?;
        assert!(ink.reveal_end(t).is_some());
        ink.reset();
        ink.apply_at(&first, t)?;
        assert!(ink.reveal_end(t).is_some());
        Ok(())
    }

    #[test]
    fn typewriter_reveals_in_logical_order_for_ltr_rtl_bidi_and_combining() -> Result<()> {
        let t0 = Instant::now();
        let cyan_xs = |frame: &[u32], width: usize| -> Vec<usize> {
            frame
                .iter()
                .enumerate()
                .filter(|(_, p)| (*p & 0xff) > 150 && ((*p >> 8) & 0xff) > 150)
                .map(|(i, _)| i % width)
                .collect()
        };

        // LTR reveals left-to-right and settles pixel-identically to instant paint.
        let mut ltr = Ink::with_typewriter(640, 240, true);
        ltr.apply_at(
            &json!({"type":"text1","color":"cyan","size":28,"points":[[80,40]],"text":"Hello World"}),
            t0,
        )?;
        let end = ltr.reveal_end(t0).expect("LTR reply should animate");
        let (start_frame, start_end) = pixels_at(&ltr, t0)?;
        assert_eq!(start_end, Some(end));
        assert!(cyan_xs(&start_frame, 640).is_empty());

        let settled = pixels(&ltr)?;
        let settled_xs = cyan_xs(&settled, 640);
        let mid_x = (*settled_xs.iter().min().unwrap() + *settled_xs.iter().max().unwrap()) / 2;

        let (early_frame, early_end) = pixels_at(&ltr, t0 + (end - t0) / 4)?;
        assert_eq!(early_end, Some(end));
        let early_xs = cyan_xs(&early_frame, 640);
        assert!(!early_xs.is_empty());
        assert!(*early_xs.iter().max().unwrap() < mid_x);

        let (done_frame, done_end) = pixels_at(&ltr, end)?;
        assert!(done_end.is_none());
        assert_eq!(done_frame, settled);

        // RTL (Hebrew & Arabic) must reveal right-to-left (logical first character is on the right).
        for (label, text) in [("hebrew", "שלום עולם"), ("arabic", "مرحبا بالعالم")]
        {
            let mut rtl = Ink::with_typewriter(640, 240, true);
            rtl.apply_at(
                &json!({"type":"text1","color":"cyan","size":28,"points":[[80,40]],"text":text}),
                t0,
            )?;
            let end = rtl
                .reveal_end(t0)
                .unwrap_or_else(|| panic!("{label} should animate"));
            let settled = pixels(&rtl)?;
            let all_xs = cyan_xs(&settled, 640);
            let min_x = *all_xs.iter().min().unwrap();
            let max_x = *all_xs.iter().max().unwrap();
            let mid_x = (min_x + max_x) / 2;

            let (early, _) = pixels_at(&rtl, t0 + (end - t0) / 5)?;
            let early_xs = cyan_xs(&early, 640);
            assert!(!early_xs.is_empty(), "{label} early frame had no glyphs");
            assert!(
                *early_xs.iter().min().unwrap() > mid_x,
                "{label} revealed left side before right side: min={} mid={}",
                early_xs.iter().min().unwrap(),
                mid_x
            );
            let (done, done_end) = pixels_at(&rtl, end)?;
            assert!(done_end.is_none());
            assert_eq!(done, settled);
        }

        // Combining marks stay attached to their base characters as single clusters.
        let shaped = shape_lines("e\u{0301} a\u{0302}\u{0308}", 24.0, 400, true)?;
        assert_eq!(shaped.lines.len(), 1);
        assert_eq!(shaped.lines[0].clusters.len(), 3);

        // Mixed Bidi and single-cluster / ZWSP edge cases settle cleanly without panicking.
        let mut bidi = Ink::with_typewriter(640, 240, true);
        bidi.apply_at(
            &json!({"type":"text1","color":"cyan","size":28,"points":[[80,40]],"text":"OK שלום!"}),
            t0,
        )?;
        let bidi_end = bidi.reveal_end(t0).expect("bidi should animate");
        assert_eq!(pixels_at(&bidi, bidi_end)?.0, pixels(&bidi)?);

        for instant_text in ["H", "\u{200b}", "🇯🇵", "👩‍💻", "שָׁ"] {
            let mut single = Ink::with_typewriter(640, 240, true);
            single.apply_at(
                &json!({"type":"text1","points":[[80,40]],"text":instant_text}),
                t0,
            )?;
            assert!(single.reveal_end(t0).is_none());
        }
        Ok(())
    }

    #[test]
    fn typewriter_preserves_card_stacking_and_bounds_burst_duration() -> Result<()> {
        let t0 = Instant::now();
        let reply = |y, text: &str| json!({"type":"computer.ink","tool":"text1","color":"cyan","size":28,"points":[[96,y]],"text":text});
        let mut ink = Ink::with_typewriter(960, 320, true);
        ink.apply_at(&reply(40, "abcdefghij"), t0)?;
        let first_end = ink.reveal_end(t0).expect("first line animates");
        let mid = t0 + (first_end - t0) / 2;
        let (before_stack, _) = pixels_at(&ink, mid)?;

        // Stacking mid-reveal keeps one card, queues the new line after line 1, and does not
        // rewind already-visible pixels on line 1.
        ink.apply_at(&reply(66, "klmnopqrst"), mid)?;
        assert_eq!(card_count(&ink), 1);
        let second_end = ink.reveal_end(mid).expect("stacked line animates");
        assert!(second_end > first_end);
        let (at_mid, _) = pixels_at(&ink, mid)?;
        for y in 40..72 {
            let row = y * 960..(y + 1) * 960;
            for (before, after) in before_stack[row.clone()].iter().zip(&at_mid[row]) {
                if (*before & 0xff) > 150 {
                    assert_eq!(*before, *after);
                }
            }
        }
        assert_eq!(pixels_at(&ink, second_end)?.0, pixels(&ink)?);

        // Stacking after settle animates only the newly appended line starting at arrival time.
        let later = second_end + Duration::from_secs(3);
        ink.apply_at(&reply(92, "uvwxyz1234"), later)?;
        assert_eq!(card_count(&ink), 1);
        let third_end = ink.reveal_end(later).expect("appended line animates");
        assert!(third_end > later);
        assert_eq!(pixels_at(&ink, third_end)?.0, pixels(&ink)?);

        // Huge replies and rapid stacked bursts stay strictly bounded to <= 2s.
        let mut huge = Ink::with_typewriter(1280, 720, true);
        huge.apply_at(
            &json!({"type":"text1","points":[[32,32]],"text":"a very long message ".repeat(140)}),
            t0,
        )?;
        let huge_end = huge.reveal_end(t0).expect("huge reply animates");
        assert!(huge_end <= t0 + Duration::from_millis(2005));
        assert_eq!(pixels_at(&huge, huge_end)?.0, pixels(&huge)?);
        Ok(())
    }

    #[test]
    fn pen_blots_out_reply_and_partial_erasure_during_reveal_persists() -> Result<()> {
        let t0 = Instant::now();
        for compact in [false, true] {
            let mut ink = Ink::with_typewriter(480, 240, true);
            ink.apply_at(
                &json!({"type":"text1","points":[[96,40]],"text":"first line\nsecond line"}),
                t0,
            )?;
            let end = ink.reveal_end(t0).expect("reply animates");
            let mid = t0 + (end - t0) / 3;

            // Pen stroke drawn during reveal blots out the reply both mid-reveal and settled.
            ink.apply_at(
                &json!({"type":"pen","size":20,"color":"#ff0000ff","points":[[135,55],[135,105]]}),
                mid,
            )?;

            // Partial erasure during reveal hits once (never double-clears on repeat) and stays
            // erased even as later lines finish revealing, at HiDPI scales, and after compaction.
            let erase = json!({"type":"eraser","points":[[110,60],[110,100]],"size":20});
            assert!(ink.apply_at(&erase, mid)?);
            assert!(!ink.apply_at(&erase, mid)?);

            if compact {
                for _ in 0..MAX_VECTOR_ITEMS {
                    ink.apply_at(&json!({"type":"pen","points":[[340,30],[380,30]]}), mid)?;
                }
                assert!(ink.base_replies.is_some());
                assert!(ink.reveal_end(mid).is_none());
            }

            for t in [mid, end, end + Duration::from_secs(1)] {
                for (w, h) in [(480, 240), (720, 360), (960, 480)] {
                    let mut frame = Pixmap::new(w, h).unwrap();
                    let _ = ink.paint_at(&mut frame, w as i32, h as i32, None, t)?;
                    let at = |x, y| frame.pixel(x * w / 480, y * h / 240).unwrap();
                    // Erased strip stays transparent on both line 1 and line 2.
                    assert_eq!(at(110, 60).alpha(), 0, "compact={compact} {w}x{h}");
                    assert_eq!(at(110, 100).alpha(), 0, "compact={compact} {w}x{h}");
                    // Red pen blots out card pixels on both line 1 and line 2.
                    assert_eq!(at(135, 60).red(), 255, "compact={compact} {w}x{h}");
                    assert_eq!(at(135, 100).red(), 255, "compact={compact} {w}x{h}");
                    // Unerased area remains present.
                    assert_ne!(at(160, 60).alpha(), 0, "compact={compact} {w}x{h}");
                }
            }
        }

        // Full wipe during reveal stops animation immediately, and reset preserves typewriter.
        let mut ink = Ink::with_typewriter(480, 240, true);
        ink.apply_at(
            &json!({"type":"text1","points":[[96,40]],"text":"wipe me"}),
            t0,
        )?;
        assert!(ink.reveal_end(t0).is_some());
        assert!(ink.apply_at(&json!({"type":"eraser","size":260,"points":[[120,60]]}), t0)?);
        assert!(ink.reveal_end(t0).is_none());

        ink.apply_at(
            &json!({"type":"text1","points":[[96,40]],"text":"before reset"}),
            t0,
        )?;
        assert!(ink.reveal_end(t0).is_some());
        ink.reset();
        assert!(ink.is_empty());
        assert!(ink.reveal_end(t0).is_none());
        ink.apply_at(
            &json!({"type":"text1","points":[[96,40]],"text":"after reset"}),
            t0,
        )?;
        assert!(ink.reveal_end(t0).is_some());
        Ok(())
    }
}

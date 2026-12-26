//! Drawing into a wl_shm buffer. Shapes go through tiny-skia; glyphs come from ab_glyph, which
//! parses the font lazily so startup doesn't pay for glyphs that are never drawn.
//!
//! The buffer is `Argb8888`, which in memory is B, G, R, A. tiny-skia writes R, G, B, A, so every
//! colour is handed to it with red and blue swapped and the bytes come out right.
//! Coordinates given to [`Canvas`] are logical pixels; it scales them by the output scale.
//!
//! The canvas records the device-pixel box everything it drew falls in, so a later frame in the
//! same buffer clears only that box and the compositor is told only what changed.

use std::collections::HashMap;
use std::process::Command;

use ab_glyph::{Font as _, FontVec, PxScale, ScaleFont as _, point};
use anyhow::{Context, Result, bail};
use tiny_skia::{FillRule, Paint, PathBuilder, PixmapMut, Rect, Stroke, Transform};

use crate::config::Color;

/// A rasterized glyph: its coverage mask and where it sits relative to the pen on the baseline.
struct Glyph {
    left: i32,
    top: i32,
    width: usize,
    height: usize,
    advance: f32,
    coverage: Vec<u8>,
}

/// The font, loaded on a background thread while warpr connects to the compositor. Modes that
/// draw no text never wait for it.
pub struct LazyFont {
    state: FontState,
}

enum FontState {
    Loading(std::thread::JoinHandle<Result<Font>>),
    Ready(Font),
    Failed(String),
}

impl LazyFont {
    pub fn spawn(spec: String) -> Self {
        let state = match std::thread::Builder::new().name("font".into()).spawn({
            let spec = spec.clone();
            move || Font::load(&spec)
        }) {
            Ok(handle) => FontState::Loading(handle),
            // No thread to be had: load it here instead.
            Err(_) => match Font::load(&spec) {
                Ok(font) => FontState::Ready(font),
                Err(e) => FontState::Failed(format!("{e:#}")),
            },
        };
        Self { state }
    }

    /// The font, waiting for it to finish loading if need be.
    pub fn get(&mut self) -> Result<&mut Font> {
        let state = std::mem::replace(&mut self.state, FontState::Failed(String::new()));
        self.state = match state {
            FontState::Loading(handle) => match handle.join() {
                Ok(Ok(font)) => FontState::Ready(font),
                Ok(Err(e)) => FontState::Failed(format!("{e:#}")),
                Err(_) => FontState::Failed("the font loading thread panicked".into()),
            },
            other => other,
        };
        match &mut self.state {
            FontState::Ready(font) => Ok(font),
            FontState::Failed(e) => bail!("{e}"),
            FontState::Loading(_) => bail!("the font is still loading"),
        }
    }
}

pub struct Font {
    font: FontVec,
    /// Turns an em size in pixels into ab_glyph's scale, which measures ascent to descent.
    em_to_scale: f32,
    glyphs: HashMap<(char, u32), Glyph>,
}

impl Font {
    /// Loads a font file, or the file fontconfig picks for a pattern such as `monospace`.
    pub fn load(spec: &str) -> Result<Self> {
        let path = if spec.contains('/') {
            crate::config::expand_home(spec)
        } else {
            let out = Command::new("fc-match")
                .args(["-f", "%{file}", spec])
                .output()
                .context("running fc-match to find the hint font (set hints.font to a file path instead)")?;
            let file = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !out.status.success() || file.is_empty() {
                bail!("fc-match found no font for \"{spec}\"");
            }
            file.into()
        };
        let data =
            std::fs::read(&path).with_context(|| format!("reading font {}", path.display()))?;
        let font = FontVec::try_from_vec(data)
            .map_err(|e| anyhow::anyhow!("loading font {}: {e}", path.display()))?;
        let em_to_scale = font
            .units_per_em()
            .map_or(1.0, |upem| font.height_unscaled() / upem);
        Ok(Self {
            font,
            em_to_scale,
            glyphs: HashMap::new(),
        })
    }

    fn scale(&self, px: f32) -> PxScale {
        PxScale::from(px * self.em_to_scale)
    }

    fn glyph(&mut self, c: char, px: f32) -> &Glyph {
        let key = (c, (px * 64.0) as u32);
        let scale = self.scale(px);
        let font = &self.font;
        self.glyphs.entry(key).or_insert_with(|| {
            let id = font.glyph_id(c);
            let advance = font.as_scaled(scale).h_advance(id);
            let empty = Glyph {
                left: 0,
                top: 0,
                width: 0,
                height: 0,
                advance,
                coverage: Vec::new(),
            };
            let Some(outline) =
                font.outline_glyph(id.with_scale_and_position(scale, point(0.0, 0.0)))
            else {
                return empty;
            };
            let bounds = outline.px_bounds();
            let (width, height) = (bounds.width() as usize, bounds.height() as usize);
            let mut coverage = vec![0u8; width * height];
            outline.draw(|x, y, cov| {
                if let Some(px) = coverage.get_mut(y as usize * width + x as usize) {
                    *px = (cov.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            });
            Glyph {
                left: bounds.min.x as i32,
                top: bounds.min.y as i32,
                width,
                height,
                advance,
                coverage,
            }
        })
    }

    pub fn advance(&mut self, c: char, px: f32) -> f32 {
        self.glyph(c, px).advance
    }

    /// Ascent and descent (negative) at `px`.
    pub fn vmetrics(&self, px: f32) -> (f32, f32) {
        let scaled = self.font.as_scaled(self.scale(px));
        (scaled.ascent(), scaled.descent())
    }
}

/// Corners to round, in the order top-left, top-right, bottom-right, bottom-left.
pub type Corners = [bool; 4];

/// A box of device pixels, `x0..x1` by `y0..y1`, never empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Damage {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Damage {
    fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> Option<Self> {
        (x1 > x0 && y1 > y0).then_some(Self { x0, y0, x1, y1 })
    }

    pub fn union(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(a), Some(b)) => Some(Self {
                x0: a.x0.min(b.x0),
                y0: a.y0.min(b.y0),
                x1: a.x1.max(b.x1),
                y1: a.y1.max(b.y1),
            }),
            (a, b) => a.or(b),
        }
    }

    pub fn width(&self) -> i32 {
        self.x1 - self.x0
    }

    fn overlaps(&self, other: Option<Self>) -> bool {
        other.is_some_and(|o| self.x0 < o.x1 && o.x0 < self.x1 && self.y0 < o.y1 && o.y0 < self.y1)
    }

    pub fn height(&self) -> i32 {
        self.y1 - self.y0
    }

    pub fn pixels(&self) -> usize {
        self.width() as usize * self.height() as usize
    }
}

/// Copies `area` of a canvas with `row` bytes to a line into `out`, which holds the part `held` of
/// that canvas.
///
/// Memory new to `out` is found page by page by the kernel, which for something the size of an
/// output takes tens of milliseconds, so large areas are shared out over threads.
pub fn copy_area(canvas: &[u8], row: usize, area: Damage, out: &mut [u8], held: Damage) {
    const LARGE: usize = 1 << 18;
    let stride = held.width() as usize * 4;
    let bytes = area.width() as usize * 4;
    let (left, indent) = (area.x0 as usize * 4, (area.x0 - held.x0) as usize * 4);
    let skipped = (area.y0 - held.y0) as usize * stride;
    let out = &mut out[skipped..skipped + area.height() as usize * stride];
    let copy = |first: usize, part: &mut [u8]| {
        for (line, to) in part.chunks_exact_mut(stride).enumerate() {
            let from = (area.y0 as usize + first + line) * row + left;
            to[indent..indent + bytes].copy_from_slice(&canvas[from..from + bytes]);
        }
    };
    let threads = match area.pixels() {
        ..LARGE => 1,
        _ => std::thread::available_parallelism().map_or(1, |n| n.get().min(8)),
    };
    if threads == 1 {
        return copy(0, out);
    }
    let lines = (area.height() as usize).div_ceil(threads);
    std::thread::scope(|scope| {
        for (i, part) in out.chunks_mut(lines * stride).enumerate() {
            let copy = &copy;
            scope.spawn(move || copy(i * lines, part));
        }
    });
}

pub struct Canvas<'a> {
    pixmap: PixmapMut<'a>,
    scale: f32,
    drawn: Option<Damage>,
    /// Every pixel outside `drawn` is transparent.
    transparent: bool,
}

fn paint(color: Color) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.b, color.g, color.r, color.a);
    paint.anti_alias = true;
    paint
}

impl<'a> Canvas<'a> {
    pub fn new(bytes: &'a mut [u8], width: u32, height: u32, scale: f32) -> Self {
        let pixmap = PixmapMut::from_bytes(bytes, width, height).expect("buffer matches its size");
        Self {
            pixmap,
            scale,
            drawn: None,
            transparent: false,
        }
    }

    /// Declares that the buffer is transparent apart from what this canvas draws, so large fills
    /// can skip blending.
    pub fn assume_transparent(&mut self) {
        self.transparent = true;
    }

    /// Makes `area` fully transparent.
    pub fn clear(&mut self, area: Damage) {
        let Some(area) = self.clip(area.x0, area.y0, area.x1, area.y1) else {
            return;
        };
        let stride = self.pixmap.width() as usize * 4;
        let (x0, x1) = (area.x0 as usize * 4, area.x1 as usize * 4);
        let data = self.pixmap.data_mut();
        for row in area.y0 as usize..area.y1 as usize {
            data[row * stride + x0..row * stride + x1].fill(0);
        }
    }

    /// Device pixels per logical pixel.
    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub fn size(&self) -> (i32, i32) {
        (self.pixmap.width() as i32, self.pixmap.height() as i32)
    }

    /// The box everything drawn so far lies in.
    pub fn drawn(&self) -> Option<Damage> {
        self.drawn
    }

    fn clip(&self, x0: i32, y0: i32, x1: i32, y1: i32) -> Option<Damage> {
        let (w, h) = (self.pixmap.width() as i32, self.pixmap.height() as i32);
        Damage::new(x0.max(0), y0.max(0), x1.min(w), y1.min(h))
    }

    /// Records drawing in device pixels.
    fn touch(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        let area = self.clip(x0, y0, x1, y1);
        self.drawn = Damage::union(self.drawn, area);
    }

    /// Records drawing in the logical box `x, y, w, h` grown by `pad`, plus a pixel of anti-aliasing.
    fn touch_logical(&mut self, x: f32, y: f32, w: f32, h: f32, pad: f32) {
        let s = self.scale;
        let p = pad + 1.0;
        let x0 = ((x - p) * s).floor() as i32;
        let y0 = ((y - p) * s).floor() as i32;
        let x1 = ((x + w + p) * s).ceil() as i32;
        let y1 = ((y + h + p) * s).ceil() as i32;
        self.touch(x0, y0, x1, y1);
    }

    fn transform(&self) -> Transform {
        Transform::from_scale(self.scale, self.scale)
    }

    pub fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: Color) {
        if self.fill_aligned(x, y, w, h, color) {
            return;
        }
        if let Some(rect) = Rect::from_xywh(x, y, w, h) {
            let t = self.transform();
            self.pixmap.fill_rect(rect, &paint(color), t, None);
            self.touch_logical(x, y, w, h, 0.0);
        }
    }

    /// Fills a rectangle whose edges fall on device pixels straight into the buffer, which is
    /// many times faster than tiny-skia for a large area such as a screenshot selection.
    /// Returns false, drawing nothing, for a rectangle that needs anti-aliased edges.
    fn fill_aligned(&mut self, x: f32, y: f32, w: f32, h: f32, color: Color) -> bool {
        let s = self.scale;
        let edges = [x * s, y * s, (x + w) * s, (y + h) * s];
        if !edges.iter().all(|e| (e - e.round()).abs() < 1e-3) {
            return false;
        }
        let [x0, y0, x1, y1] = edges.map(|e| e.round() as i32);
        self.fill_device(x0, y0, x1, y1, color)
    }

    /// Fills the device pixels `x0..x1` by `y0..y1`, clipped, without smoothing. Returns false,
    /// drawing nothing, if the buffer is not aligned for it.
    pub fn fill_device(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: Color) -> bool {
        let Some(area) = self.clip(x0, y0, x1, y1) else {
            return true;
        };
        // Premultiplied, in the buffer's byte order (b, g, r, a).
        let a = color.a as u32;
        let pm = |c: u8| ((c as u32 * a + 127) / 255) as u8;
        let src = u32::from_le_bytes([pm(color.b), pm(color.g), pm(color.r), color.a]);
        let inv = 255 - a;
        // On pixels known to be transparent, source over is the source itself.
        let replace = inv == 0
            || (self.transparent
                && Damage::new(x0, y0, x1, y1).is_none_or(|r| !r.overlaps(self.drawn)));
        if bytemuck::try_cast_slice_mut::<u8, u32>(self.pixmap.data_mut()).is_err() {
            // Wayland shared memory is page aligned, so this only happens to odd test buffers.
            return false;
        }
        self.touch(x0, y0, x1, y1);
        let width = self.pixmap.width() as usize;
        let pixels: &mut [u32] = bytemuck::cast_slice_mut(self.pixmap.data_mut());
        for row in area.y0 as usize..area.y1 as usize {
            let line = &mut pixels[row * width + area.x0 as usize..row * width + area.x1 as usize];
            if replace {
                line.fill(src.to_le());
                continue;
            }
            // Source over: src + dst * (1 - src alpha), two channels at a time. Premultiplied
            // channels cannot overflow.
            for px in line {
                let d = u32::from_le(*px);
                let mul = |c: u32| {
                    let t = c * inv + 0x0080_0080;
                    ((t + ((t >> 8) & 0x00ff_00ff)) >> 8) & 0x00ff_00ff
                };
                *px = (src + (mul(d & 0x00ff_00ff) | (mul((d >> 8) & 0x00ff_00ff) << 8))).to_le();
            }
        }
        true
    }

    /// A rectangle outline whose stroke lies inside `x, y, w, h`.
    pub fn stroke_rect_inside(&mut self, x: f32, y: f32, w: f32, h: f32, width: f32, color: Color) {
        let half = width / 2.0;
        let Some(rect) = Rect::from_xywh(x + half, y + half, w - width, h - width) else {
            return;
        };
        let path = PathBuilder::from_rect(rect);
        let stroke = Stroke {
            width,
            ..Stroke::default()
        };
        let t = self.transform();
        self.pixmap
            .stroke_path(&path, &paint(color), &stroke, t, None);
        self.touch_logical(x, y, w, h, 0.0);
    }

    /// A rectangle outline centred on its edges.
    pub fn stroke_rect(&mut self, x: f32, y: f32, w: f32, h: f32, width: f32, color: Color) {
        let Some(rect) = Rect::from_xywh(x, y, w, h) else {
            return;
        };
        let path = PathBuilder::from_rect(rect);
        let stroke = Stroke {
            width,
            ..Stroke::default()
        };
        let t = self.transform();
        self.pixmap
            .stroke_path(&path, &paint(color), &stroke, t, None);
        self.touch_logical(x, y, w, h, width / 2.0);
    }

    pub fn fill_rounded(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        corners: Corners,
        color: Color,
    ) {
        let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);
        if r == 0.0 || !corners.contains(&true) {
            return self.fill_rect(x, y, w, h, color);
        }
        let rc = |i: usize| if corners[i] { r } else { 0.0 };
        let mut pb = PathBuilder::new();
        pb.move_to(x + rc(0), y);
        pb.line_to(x + w - rc(1), y);
        pb.quad_to(x + w, y, x + w, y + rc(1));
        pb.line_to(x + w, y + h - rc(2));
        pb.quad_to(x + w, y + h, x + w - rc(2), y + h);
        pb.line_to(x + rc(3), y + h);
        pb.quad_to(x, y + h, x, y + h - rc(3));
        pb.line_to(x, y + rc(0));
        pb.quad_to(x, y, x + rc(0), y);
        pb.close();
        if let Some(path) = pb.finish() {
            let t = self.transform();
            self.pixmap
                .fill_path(&path, &paint(color), FillRule::Winding, t, None);
            self.touch_logical(x, y, w, h, 0.0);
        }
    }

    /// Draws `text` with its left end at `x` and its baseline at `baseline`, `px` tall (logical).
    pub fn text(
        &mut self,
        font: &mut Font,
        text: &str,
        x: f32,
        baseline: f32,
        px: f32,
        color: Color,
    ) {
        let s = self.scale;
        let dpx = px * s;
        let mut pen = x * s;
        let base = (baseline * s).round() as i32;
        for c in text.chars() {
            let g = font.glyph(c, dpx);
            self.blit(
                pen.round() as i32 + g.left,
                base + g.top,
                g.width,
                g.height,
                &g.coverage,
                color,
            );
            pen += g.advance;
        }
    }

    /// Blends a coverage mask at device pixel `(x, y)`, source-over.
    fn blit(&mut self, x: i32, y: i32, w: usize, h: usize, coverage: &[u8], color: Color) {
        self.touch(x, y, x + w as i32, y + h as i32);
        let (pw, ph) = (self.pixmap.width() as i32, self.pixmap.height() as i32);
        let data = self.pixmap.data_mut();
        // Premultiplied source, in buffer order B, G, R.
        let src = [color.b as u32, color.g as u32, color.r as u32];
        for row in 0..h as i32 {
            let dy = y + row;
            if dy < 0 || dy >= ph {
                continue;
            }
            for col in 0..w as i32 {
                let dx = x + col;
                if dx < 0 || dx >= pw {
                    continue;
                }
                let cov = coverage[(row * w as i32 + col) as usize] as u32;
                let a = cov * color.a as u32 / 255;
                if a == 0 {
                    continue;
                }
                let i = ((dy * pw + dx) * 4) as usize;
                let inv = 255 - a;
                for k in 0..3 {
                    data[i + k] = ((src[k] * a + data[i + k] as u32 * inv) / 255) as u8;
                }
                data[i + 3] = (a + data[i + 3] as u32 * inv / 255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_land_in_argb8888_order() {
        let mut bytes = vec![0u8; 4 * 4 * 4];
        let mut canvas = Canvas::new(&mut bytes, 4, 4, 1.0);
        canvas.fill_rect(0.0, 0.0, 4.0, 4.0, Color::rgb(0x112233));
        // Little-endian ARGB: B, G, R, A.
        assert_eq!(&bytes[..4], &[0x33, 0x22, 0x11, 0xff]);
    }

    #[test]
    fn drawing_is_tracked_and_cleared() {
        let mut bytes = vec![0u8; 16 * 16 * 4];
        let mut canvas = Canvas::new(&mut bytes, 16, 16, 1.0);
        assert_eq!(canvas.drawn(), None);
        canvas.fill_rect(4.0, 4.0, 2.0, 2.0, Color::rgb(0xffffff));
        let drawn = canvas.drawn().unwrap();
        assert!(drawn.x0 <= 4 && drawn.y0 <= 4 && drawn.x1 >= 6 && drawn.y1 >= 6);
        assert!(
            drawn.width() <= 6,
            "only the square and its edge: {drawn:?}"
        );
        canvas.clear(drawn);
        assert!(bytes.iter().all(|b| *b == 0));
    }

    #[test]
    fn clear_takes_everything_drawn_off() {
        let mut bytes = vec![0; 4 * 4 * 4];
        let mut canvas = Canvas::new(&mut bytes, 4, 4, 1.0);
        canvas.fill_rect(1.0, 1.0, 2.0, 2.0, Color::rgb(0xffffff));
        let drawn = canvas.drawn().unwrap();
        canvas.clear(drawn);
        assert_eq!(bytes, [0; 4 * 4 * 4]);
    }

    #[test]
    fn areas_copy_the_same_on_one_thread_or_many() {
        let (w, h) = (700usize, 601usize);
        let canvas: Vec<u8> = (0..w * h * 4).map(|i| (i * 31 / 7) as u8).collect();
        for (x0, y0, x1, y1) in [(3, 5, 40, 9), (0, 0, 700, 601), (1, 2, 699, 600)] {
            let area = Damage::new(x0, y0, x1, y1).unwrap();
            // Shared memory comes in slots that may be longer than what they hold.
            let mut out = vec![0; (area.width() * area.height() * 4) as usize + 64];
            copy_area(&canvas, w * 4, area, &mut out, area);
            let want: Vec<u8> = (y0..y1)
                .flat_map(|y| (x0 * 4..x1 * 4).map(move |x| (y as usize) * w * 4 + x as usize))
                .map(|i| canvas[i])
                .collect();
            assert!(out[..want.len()] == want, "{area:?}");
            assert_eq!(out[want.len()..], [0; 64]);

            // Into a buffer for the whole canvas, only the area changes.
            let all = Damage::new(0, 0, w as i32, h as i32).unwrap();
            let mut out = vec![9; canvas.len()];
            copy_area(&canvas, w * 4, area, &mut out, all);
            let right = out.iter().enumerate().all(|(i, &b)| {
                let (x, y) = ((i / 4 % w) as i32, (i / 4 / w) as i32);
                let inside = (x0..x1).contains(&x) && (y0..y1).contains(&y);
                b == if inside { canvas[i] } else { 9 }
            });
            assert!(right, "{area:?}");
        }
    }

    #[test]
    fn damage_union_and_clipping() {
        let a = Damage::new(0, 0, 2, 2);
        let b = Damage::new(5, 5, 6, 8);
        assert_eq!(Damage::union(a, b), Damage::new(0, 0, 6, 8));
        assert_eq!(Damage::union(None, b), b);
        assert_eq!(Damage::new(3, 3, 3, 9), None);
        let mut bytes = vec![0u8; 4 * 4 * 4];
        let mut canvas = Canvas::new(&mut bytes, 4, 4, 1.0);
        canvas.fill_rect(-10.0, -10.0, 100.0, 100.0, Color::rgb(0xffffff));
        assert_eq!(canvas.drawn(), Damage::new(0, 0, 4, 4));
    }

    #[test]
    fn scale_doubles_device_pixels() {
        let mut bytes = vec![0u8; 4 * 4 * 4];
        let mut canvas = Canvas::new(&mut bytes, 4, 4, 2.0);
        canvas.fill_rect(0.0, 0.0, 1.0, 1.0, Color::rgb(0xffffff));
        assert_eq!(
            bytes[(4 + 1) * 4 + 3],
            0xff,
            "pixel (1,1) is covered at scale 2"
        );
        assert_eq!(bytes[(2 * 4 + 2) * 4 + 3], 0, "pixel (2,2) is not");
    }

    #[test]
    fn aligned_fill_matches_tiny_skia() {
        let (w, h) = (16u32, 8u32);
        let colors = [
            Color {
                r: 0x83,
                g: 0xa5,
                b: 0x98,
                a: 0x40,
            },
            Color {
                r: 0x10,
                g: 0xf0,
                b: 0x80,
                a: 0xc0,
            },
            Color::rgb(0xfabd2f),
        ];
        for transparent in [false, true] {
            for top in colors {
                let mut fast = vec![0u32; (w * h) as usize];
                let mut slow = fast.clone();
                for (buf, use_fast) in [(&mut fast, true), (&mut slow, false)] {
                    let mut canvas = Canvas::new(bytemuck::cast_slice_mut(buf), w, h, 2.0);
                    if transparent {
                        canvas.assume_transparent();
                    }
                    for (rect, color) in [
                        ((1.0, 1.0, 4.0, 2.0), colors[0]),
                        ((2.0, 0.5, 4.0, 3.0), top),
                    ] {
                        let (x, y, rw, rh) = rect;
                        if use_fast {
                            canvas.fill_rect(x, y, rw, rh, color);
                        } else {
                            let r = Rect::from_xywh(x, y, rw, rh).unwrap();
                            let t = canvas.transform();
                            canvas.pixmap.fill_rect(r, &paint(color), t, None);
                        }
                    }
                }
                for (i, (f, s)) in fast.iter().zip(&slow).enumerate() {
                    for (a, b) in f.to_le_bytes().iter().zip(s.to_le_bytes()) {
                        assert!(a.abs_diff(b) <= 1, "pixel {i}: {f:08x} vs {s:08x}");
                    }
                }
            }
        }
    }
}

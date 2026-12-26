//! What the overlay shows for a [`Model`].

use anyhow::Result;

use crate::capture::Picture;
use crate::config::Color;
use crate::model::{Base, Mode, Model};
use crate::render::{Canvas, Corners, Font, LazyFont};

/// yavcpdf's block-mode corner squares: the moving corner filled, the fixed one outlined.
const CORNER_ACTIVE: f32 = 14.0;
const CORNER_IDLE: f32 = 8.0;
const OUTLINE: f32 = 1.5;

/// The lens's colour for what lies beyond the picture.
const OUTSIDE: Color = Color::rgb(0x808080);
/// Space between the target pixel and the lens, in logical pixels.
const LENS_GAP: f32 = 16.0;

/// Draws onto a transparent canvas, which in pick mode lies over the frozen picture, `frozen`. Only hint
/// and pick modes need the font.
pub fn draw(
    canvas: &mut Canvas,
    font: &mut LazyFont,
    model: &Model,
    frozen: Option<&Picture>,
) -> Result<()> {
    // Nothing may show before the picture is taken.
    if model.base == Base::Pick && frozen.is_none() {
        return Ok(());
    }
    match model.mode {
        Mode::Hint => draw_hints(canvas, font.get()?, model),
        // Nothing that sits at the pointer until warpr knows where the pointer is.
        _ if !model.pointer_known => {}
        Mode::Grid => {
            draw_grid(canvas, model);
            if model.base == Base::Screenshot {
                draw_selection(canvas, model);
            }
            match frozen {
                Some(image) => draw_lens(canvas, font.get()?, model, image),
                None => draw_cursor(canvas, model),
            }
        }
        Mode::Base => match frozen {
            Some(image) => draw_lens(canvas, font.get()?, model, image),
            None if model.base == Base::Screenshot => draw_selection(canvas, model),
            None => draw_cursor(canvas, model),
        },
    }
    Ok(())
}

/// warpd's cursor: a square just right of the pointer, centred on it vertically.
fn draw_cursor(canvas: &mut Canvas, model: &Model) {
    let c = &model.config().cursor;
    let (x, y) = (model.x as f32, model.y as f32);
    canvas.fill_rect(x + 1.0, y - c.size / 2.0, c.size, c.size, c.color);
}

/// An outline `t` thick around the device pixels `x0..x1` by `y0..y1`, leaving them alone.
fn ring(canvas: &mut Canvas, x0: i32, y0: i32, x1: i32, y1: i32, t: i32, color: Color) {
    canvas.fill_device(x0 - t, y0 - t, x1 + t, y0, color);
    canvas.fill_device(x0 - t, y1, x1 + t, y1 + t, color);
    canvas.fill_device(x0 - t, y0, x0, y1, color);
    canvas.fill_device(x1, y0, x1 + t, y1, color);
}

/// A mark around the target pixel and, beside it, the pixels around it magnified, with the
/// colour written underneath.
fn draw_lens(canvas: &mut Canvas, font: &mut Font, model: &Model, image: &Picture) {
    let Some((tx, ty)) = model.pixel() else {
        return;
    };
    let (tx, ty) = (tx as i32, ty as i32);
    let Some(rgb) = image.rgb(tx as i64, ty as i64) else {
        return;
    };
    let cfg = &model.config().pick;
    let h = &model.config().hints;
    let s = canvas.scale();
    let line = (s.round() as i32).max(1);
    let device = |logical: f32| (logical * s).round() as i32;

    let text = crate::pick::format(cfg.format, rgb);
    let px = h.font_size;
    let (ascent, descent) = font.vmetrics(px);
    let pad = device((px * 0.3).max(2.0));
    let swatch = device(ascent - descent);
    let text_width: f32 = text.chars().map(|c| font.advance(c, px * s)).sum();
    let label = (
        swatch + text_width.ceil() as i32 + pad * 3,
        swatch + pad * 2,
    );

    let across = cfg.lens_pixels as i32;
    let Some(lens) = crate::pick::place(
        canvas.size(),
        (tx, ty),
        across,
        device(cfg.lens_zoom).max(1),
        line,
        label,
        device(LENS_GAP),
    ) else {
        return;
    };

    let near = line * 2;
    ring(
        canvas,
        tx - near,
        ty - near,
        tx + 1 + near,
        ty + 1 + near,
        line,
        cfg.accent,
    );

    let z = lens.zoom;
    let (x, y) = (lens.x + line, lens.y + line);
    ring(
        canvas,
        x,
        y,
        x + across * z,
        y + across * z,
        line,
        cfg.accent,
    );
    for row in 0..across {
        for col in 0..across {
            let source = image.rgb(
                (tx - across / 2 + col) as i64,
                (ty - across / 2 + row) as i64,
            );
            let color = source.map_or(OUTSIDE, |(r, g, b)| Color { r, g, b, a: 255 });
            let (cx, cy) = (x + col * z, y + row * z);
            canvas.fill_device(cx, cy, cx + z, cy + z, color);
        }
    }
    let c = x + across / 2 * z;
    let r = y + across / 2 * z;
    ring(canvas, c, r, c + z, r + z, line, cfg.accent);

    let top = lens.y + across * z + line * 2;
    canvas.fill_device(
        lens.x,
        top,
        lens.x + lens.width,
        top + label.1,
        h.key1.background,
    );
    let (r, g, b) = rgb;
    canvas.fill_device(
        lens.x + pad,
        top + pad,
        lens.x + pad + swatch,
        top + pad + swatch,
        Color { r, g, b, a: 255 },
    );
    canvas.text(
        font,
        &text,
        (lens.x + pad * 2 + swatch) as f32 / s,
        (top + pad) as f32 / s + ascent,
        px,
        h.key1.text,
    );
}

fn draw_hints(canvas: &mut Canvas, font: &mut Font, model: &Model) {
    let h = &model.config().hints;
    let px = h.font_size;
    let (ascent, descent) = font.vmetrics(px);
    // Every key gets a cell as wide as the widest character, so labels line up.
    let char_w = model
        .alphabet()
        .iter()
        .map(|c| font.advance(*c, px))
        .fold(0.0, f32::max);
    let pad = (px * 0.2).round().max(2.0);
    let cell_w = char_w + pad * 2.0;
    let cell_h = (ascent - descent).ceil() + pad;
    let typed = model.typed.len();
    for hint in crate::hints::matching(&model.hints, &model.typed) {
        let rest = &hint.label[typed..];
        let total = cell_w * rest.len() as f32;
        let x0 = (hint.x as f32 - total / 2.0).round();
        let y0 = (hint.y as f32 - cell_h / 2.0).round();
        for (i, c) in rest.iter().enumerate() {
            let pair = if i == 0 { h.key1 } else { h.key2 };
            let corners: Corners = [i == 0, i == rest.len() - 1, i == rest.len() - 1, i == 0];
            let x = x0 + cell_w * i as f32;
            canvas.fill_rounded(
                x,
                y0,
                cell_w,
                cell_h,
                h.border_radius,
                corners,
                pair.background,
            );
            let mut s = [0u8; 4];
            let text = c.encode_utf8(&mut s);
            let tx = x + (cell_w - font.advance(*c, px)) / 2.0;
            canvas.text(font, text, tx, y0 + pad / 2.0 + ascent, px, pair.text);
        }
    }
}

fn draw_grid(canvas: &mut Canvas, model: &Model) {
    let g = &model.config().grid;
    let a = model.grid;
    let (x, y, w, h) = (a.x as f32, a.y as f32, a.w as f32, a.h as f32);
    let lw = g.line_width;
    for i in 1..g.cols {
        let lx = x + w * i as f32 / g.cols as f32;
        canvas.fill_rect(lx - lw / 2.0, y, lw, h, g.color);
    }
    for i in 1..g.rows {
        let ly = y + h * i as f32 / g.rows as f32;
        canvas.fill_rect(x, ly - lw / 2.0, w, lw, g.color);
    }
    if g.border_width > 0.0 {
        canvas.stroke_rect_inside(x, y, w, h, g.border_width, g.border_color);
    }
}

/// yavcpdf's visual block look: a tinted area, an accent outline and a square on each corner.
fn draw_selection(canvas: &mut Canvas, model: &Model) {
    let Some(area) = model.selection() else {
        return;
    };
    let s = &model.config().screenshot;
    let (x, y, w, h) = (area.x as f32, area.y as f32, area.w as f32, area.h as f32);
    canvas.fill_rect(x, y, w, h, s.selection);
    canvas.stroke_rect_inside(x, y, w, h, OUTLINE, s.accent);
    if let Some((ax, ay)) = model.anchor {
        corner(canvas, ax as f32, ay as f32, CORNER_IDLE, s.accent);
    }
    let (cx, cy) = (model.x as f32, model.y as f32);
    corner(canvas, cx, cy, CORNER_ACTIVE, s.accent);
}

fn corner(canvas: &mut Canvas, x: f32, y: f32, side: f32, color: Color) {
    let (l, t) = (x - side / 2.0, y - side / 2.0);
    if side >= CORNER_ACTIVE {
        canvas.fill_rect(l, t, side, side, color);
    } else {
        canvas.stroke_rect(l, t, side, side, OUTLINE, color);
    }
}

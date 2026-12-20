//! What the overlay shows for a [`Model`].

use anyhow::Result;

use crate::config::Color;
use crate::model::{Base, Mode, Model};
use crate::render::{Canvas, Corners, Font, LazyFont};

/// yavcpdf's block-mode corner squares: the moving corner filled, the fixed one outlined.
const CORNER_ACTIVE: f32 = 14.0;
const CORNER_IDLE: f32 = 8.0;
const OUTLINE: f32 = 1.5;

/// Draws onto a transparent canvas. Only hint mode needs the font.
pub fn draw(canvas: &mut Canvas, font: &mut LazyFont, model: &Model) -> Result<()> {
    match model.mode {
        Mode::Hint => draw_hints(canvas, font.get()?, model),
        // Nothing that sits at the pointer until warpr knows where the pointer is.
        _ if !model.pointer_known => {}
        Mode::Grid => {
            draw_grid(canvas, model);
            if model.base == Base::Screenshot {
                draw_selection(canvas, model);
            }
            draw_cursor(canvas, model);
        }
        Mode::Base => {
            if model.base == Base::Screenshot {
                draw_selection(canvas, model);
            } else {
                draw_cursor(canvas, model);
            }
        }
    }
    Ok(())
}

/// warpd's cursor: a square just right of the pointer, centred on it vertically.
fn draw_cursor(canvas: &mut Canvas, model: &Model) {
    let c = &model.config().cursor;
    let (x, y) = (model.x as f32, model.y as f32);
    canvas.fill_rect(x + 1.0, y - c.size / 2.0, c.size, c.size, c.color);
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

//! Turns the views the server sends into pixels: the panes, the one-pixel borders, the cursor and the selection.
//! All of a picture is painted each time, on the processor.

use crate::config::Config;
use crate::draw::Model;
use crate::layout::Rect;
use crate::proto::PaneView;
use crate::vt::grid::{self, Cell, Color, Style, SPACER};
use crate::vt::width::width;

use super::font::Font;
use super::mouse::Selection;

/// Pixels as `wl_shm` wants them, `0xAARRGGBB`, row after row.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

impl Picture {
    pub fn new(width: u32, height: u32) -> Picture {
        Picture { width, height, pixels: vec![0xff00_0000; width as usize * height as usize] }
    }

    pub fn at(&self, x: u32, y: u32) -> u32 {
        self.pixels[(y * self.width + x) as usize]
    }

    /// Fills what of the rectangle lies in the picture.
    fn fill(&mut self, rect: Rect, color: u32) {
        let left = rect.x.min(self.width) as usize;
        let right = rect.x.saturating_add(rect.w).min(self.width) as usize;
        for y in rect.y.min(self.height)..rect.y.saturating_add(rect.h).min(self.height) {
            let start = y as usize * self.width as usize;
            self.pixels[start + left..start + right].fill(0xff00_0000 | color);
        }
    }
}

/// A colour of the 256: the 16 of the theme, a cube of six steps a side and 24 greys, as xterm has them.
fn indexed(config: &Config, index: u8) -> u32 {
    match index {
        0..=15 => config.palette[usize::from(index)],
        16..=231 => {
            let level = |v: u32| if v == 0 { 0 } else { 55 + 40 * v };
            let n = u32::from(index) - 16;
            level(n / 36) << 16 | level(n / 6 % 6) << 8 | level(n % 6)
        }
        _ => (8 + 10 * (u32::from(index) - 232)) * 0x01_0101,
    }
}

/// `to` taken `part` of 255 parts, `from` the rest.
fn mix(from: u32, to: u32, part: u32) -> u32 {
    let channel = |shift: u32| {
        let (a, b) = (from >> shift & 255, to >> shift & 255);
        ((a * (255 - part) + b * part + 127) / 255) << shift
    };
    channel(16) | channel(8) | channel(0)
}

/// The colour of the text and of what it stands on.
fn colors(config: &Config, style: Style) -> (u32, u32) {
    let resolve = |color, default| match color {
        Color::Default => default,
        Color::Index(index) => indexed(config, index),
        Color::Rgb(r, g, b) => u32::from_be_bytes([0, r, g, b]),
    };
    let mut text = resolve(style.fg, config.foreground);
    let mut paper = resolve(style.bg, config.background);
    if style.attrs & grid::DIM != 0 {
        text = match style.fg {
            Color::Default => config.dim,
            _ => mix(paper, text, 170),
        };
    }
    if style.attrs & grid::REVERSE != 0 {
        std::mem::swap(&mut text, &mut paper);
    }
    if style.attrs & grid::HIDDEN != 0 {
        text = paper;
    }
    (text, paper)
}

/// Where and how a cell is drawn.
struct Brush<'a> {
    picture: &'a mut Picture,
    font: &'a mut Font,
    config: &'a Config,
    /// Pixels of the picture for a dot of the font, each way.
    scale: u32,
}

impl Brush<'_> {
    fn size(&self) -> (u32, u32) {
        (self.font.width() * self.scale, self.font.height() * self.scale)
    }

    /// Draws one character in one or two cells whose top left corner is at `(left, top)`, within `clip`.
    #[allow(clippy::too_many_arguments)]
    fn glyph(&mut self, ch: char, columns: u32, left: u32, top: u32, ink: u32, bold: bool, clip: Rect) {
        let (width, scale) = (columns * self.font.width(), self.scale);
        let dots = self.font.glyph(ch, columns);
        for (y, row) in dots.chunks(width as usize).enumerate() {
            let mut before = 0;
            for (x, &dot) in row.iter().enumerate() {
                // Bold is the same dots once more, one to the right.
                let cover = if bold { dot.max(before) } else { dot };
                before = dot;
                if cover == 0 {
                    continue;
                }
                for py in top + y as u32 * scale..top + (y as u32 + 1) * scale {
                    for px in left + x as u32 * scale..left + (x as u32 + 1) * scale {
                        if clip.contains(px, py) && px < self.picture.width && py < self.picture.height {
                            let at = (py * self.picture.width + px) as usize;
                            let under = self.picture.pixels[at] & 0xff_ffff;
                            self.picture.pixels[at] = 0xff00_0000 | mix(under, ink, cover.into());
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn cell(&mut self, cell: &Cell, columns: u32, left: u32, top: u32, text: u32, paper: u32, clip: Rect) {
        let (w, h) = self.size();
        let span = columns * w;
        let within = |x: u32, y: u32, w: u32, h: u32| Rect {
            x,
            y,
            w: w.min((clip.x + clip.w).saturating_sub(x)),
            h: h.min((clip.y + clip.h).saturating_sub(y)),
        };
        self.picture.fill(within(left, top, span, h), paper);
        let attrs = cell.style.attrs;
        let bold = attrs & grid::BOLD != 0;
        if cell.ch != ' ' && !cell.ch.is_control() {
            self.glyph(cell.ch, columns, left, top, text, bold, clip);
        }
        for mark in cell.marks.as_deref().unwrap_or("").chars() {
            self.glyph(mark, columns, left, top, text, bold, clip);
        }
        let line = |dots: u32| within(left, top + dots * self.scale, span, self.scale);
        if attrs & grid::UNDERLINE != 0 {
            let under = line(self.font.height() - 1);
            self.picture.fill(under, text);
        }
        if attrs & grid::STRIKE != 0 {
            let through = line(self.font.height() / 2);
            self.picture.fill(through, text);
        }
    }

    /// Text of feet's own, in one style, from a corner as far as `clip` goes.
    #[allow(clippy::too_many_arguments)]
    fn write(&mut self, text: &str, mut left: u32, top: u32, ink: u32, paper: u32, bold: bool, clip: Rect) {
        let style = Style { attrs: if bold { grid::BOLD } else { 0 }, ..Style::default() };
        for c in text.chars().filter(|c| !c.is_control()) {
            let columns = width(c).max(1) as u32;
            self.cell(&Cell::new(c, style), columns, left, top, ink, paper, clip);
            left += columns * self.size().0;
        }
    }

    fn pane(&mut self, model: &Model, pane: &PaneView, focus: u32, selection: Option<&Selection>, focused: bool) {
        let (w, h) = self.size();
        let config = self.config;
        let selection = selection.filter(|s| s.pane == pane.id);
        for y in 0..pane.rows {
            let row = model.row(pane.id, y.into());
            let top = pane.rect.y + u32::from(y) * h;
            for x in 0..pane.cols {
                let blank = Cell::default();
                let cell = row.and_then(|r| r.cells.get(usize::from(x))).unwrap_or(&blank);
                if cell.ch == SPACER {
                    continue;
                }
                let second = row.and_then(|r| r.cells.get(usize::from(x) + 1));
                let wide = x + 1 < pane.cols && second.is_some_and(|c| c.ch == SPACER);
                let columns = if wide { 2 } else { 1 };
                let left = pane.rect.x + u32::from(x) * w;
                let (mut text, mut paper) = colors(config, cell.style);
                let line = pane.top + u64::from(y);
                if selection.is_some_and(|s| (x..x + columns).any(|x| s.contains(line, x))) {
                    (text, paper) = (config.selection_fg, config.selection_bg);
                }
                let cursor =
                    pane.cursor_visible && pane.cursor.1 == y && (x..x + columns).contains(&pane.cursor.0);
                let block = cursor && focused && pane.id == focus;
                if block {
                    (text, paper) = (config.background, config.accent);
                }
                self.cell(cell, columns.into(), left, top, text, paper, pane.rect);
                if cursor && !block {
                    let (cw, side) = (u32::from(columns) * w, self.scale);
                    for edge in [
                        Rect { x: left, y: top, w: cw, h: side },
                        Rect { x: left, y: top + h - side, w: cw, h: side },
                        Rect { x: left, y: top, w: side, h },
                        Rect { x: left + cw - side, y: top, w: side, h },
                    ] {
                        self.picture.fill(edge, config.accent);
                    }
                }
            }
        }
        if pane.scroll > 0 {
            let text = format!("[scroll {}/{}]", pane.scroll, pane.history);
            let wanted = text.len() as u32 * w;
            let left = pane.rect.x + (u32::from(pane.cols) * w).saturating_sub(wanted);
            self.write(&text, left, pane.rect.y, config.selection_fg, config.selection_bg, false, pane.rect);
        }
    }
}

/// Paints all of `picture`. `scale` is how many pixels a dot of the font takes each way, `focused` whether the
/// window has the keyboard.
pub fn paint(
    picture: &mut Picture,
    model: &Model,
    config: &Config,
    font: &mut Font,
    scale: u32,
    selection: Option<&Selection>,
    focused: bool,
) {
    let all = Rect { x: 0, y: 0, w: picture.width, h: picture.height };
    picture.fill(all, config.background);
    let Some(view) = &model.view else { return };
    let mut brush = Brush { picture, font, config, scale: scale.max(1) };
    for pane in &view.panes {
        brush.pane(model, pane, view.focus, selection, focused);
    }
    let around = view.panes.iter().find(|p| p.id == view.focus).map(|p| Rect {
        x: p.rect.x.saturating_sub(1),
        y: p.rect.y.saturating_sub(1),
        w: p.rect.w + 1 + p.rect.x.min(1),
        h: p.rect.h + 1 + p.rect.y.min(1),
    });
    for border in &view.borders {
        let line = border.rect;
        brush.picture.fill(line, config.border);
        // The part of the line that runs along the focused pane, its corners included.
        if let Some(r) = around {
            let (x, y) = (line.x.max(r.x), line.y.max(r.y));
            let w = (line.x + line.w).min(r.x + r.w).saturating_sub(x);
            let h = (line.y + line.h).min(r.y + r.h).saturating_sub(y);
            brush.picture.fill(Rect { x, y, w, h }, config.border_focused);
        }
    }
    if !view.message.is_empty() {
        let top = all.h.saturating_sub(brush.size().1);
        brush.write(&view.message, 0, top, config.error, config.background, true, all);
    }
}

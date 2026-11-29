//! Turns the views the server sends into the screen of the terminal a client runs in: the panes, the lines
//! between them, and as little output as the changes need.

use std::collections::BTreeMap;
use std::io::Write;

use crate::config::Config;
use crate::layout::{Axis, Rect};
use crate::proto::{self, PaneView, View};
use crate::vt::grid::{self, Cell, Color, Row, Style, SPACER};
use crate::vt::width::width;

/// The modes of the focused pane that the terminal outside has to be in too, for it to send what the program
/// expects: bit, on, off.
const MIRRORED: [(u8, &str, &str); 3] = [
    (proto::APP_CURSOR, "\x1b[?1h", "\x1b[?1l"),
    (proto::APP_KEYPAD, "\x1b=", "\x1b>"),
    (proto::BRACKETED_PASTE, "\x1b[?2004h", "\x1b[?2004l"),
];

/// Line characters by the directions they reach: 1 up, 2 down, 4 left, 8 right.
const LINES: [char; 16] = [' ', '│', '│', '│', '─', '┘', '┐', '┤', '─', '└', '┌', '├', '─', '┴', '┬', '┼'];

pub fn rgb(color: u32) -> Color {
    let [_, r, g, b] = color.to_be_bytes();
    Color::Rgb(r, g, b)
}

/// The cells that draw the borders: where, which character, and whether it runs along the focused pane.
pub fn border_cells(view: &View) -> Vec<(u32, u32, char, bool)> {
    let focused = view.panes.iter().find(|p| p.id == view.focus).map(|p| p.rect);
    let beside =
        |x: u32, y: u32| focused.is_some_and(|r| x + 1 >= r.x && x <= r.x + r.w && y + 1 >= r.y && y <= r.y + r.h);
    let axis_at = |x: u32, y: u32| view.borders.iter().find(|b| b.rect.contains(x, y)).map(|b| b.axis);
    let mut cells = Vec::new();
    for border in &view.borders {
        let Rect { x: left, y: top, w, h } = border.rect;
        for y in top..top + h {
            for x in left..left + w {
                // A line goes on along itself, and reaches for a line that ends against it.
                let across = |x: Option<u32>, y: Option<u32>, axis| {
                    x.zip(y).is_some_and(|(x, y)| axis_at(x, y) == Some(axis))
                };
                let reach = match border.axis {
                    Axis::SideBySide => {
                        let side = |x| across(x, Some(y), Axis::Stacked);
                        1 | 2 | u8::from(side(x.checked_sub(1))) << 2 | u8::from(side(Some(x + 1))) << 3
                    }
                    Axis::Stacked => {
                        let side = |y| across(Some(x), y, Axis::SideBySide);
                        4 | 8 | u8::from(side(y.checked_sub(1))) | u8::from(side(Some(y + 1))) << 1
                    }
                };
                cells.push((x, y, LINES[usize::from(reach)], beside(x, y)));
            }
        }
    }
    cells
}

/// Writes `text` over a row of cells from column `at`, as far as it fits before `end`.
fn overlay(line: &mut [Cell], at: usize, end: usize, text: &str, style: Style) {
    let end = end.min(line.len());
    let mut x = at;
    for c in text.chars().filter(|c| !c.is_control()) {
        let w = width(c).max(1);
        if x + w > end {
            break;
        }
        line[x] = Cell::new(c, style);
        for spacer in &mut line[x + 1..x + w] {
            *spacer = Cell::new(SPACER, style);
        }
        x += w;
    }
}

/// A wide character that lost its other half is blanked, or the line would shift.
fn mend(line: &mut [Cell]) {
    for x in 0..line.len() {
        let orphan = match line[x].ch {
            SPACER => x == 0 || width(line[x - 1].ch) != 2,
            c => width(c) == 2 && line.get(x + 1).is_none_or(|next| next.ch != SPACER),
        };
        if orphan {
            line[x] = Cell::blank(line[x].style);
        }
    }
}

/// The rows of the panes as the server last sent them.
#[derive(Default)]
pub struct Model {
    pub view: Option<View>,
    rows: BTreeMap<u32, Vec<Row>>,
}

impl Model {
    pub fn apply(&mut self, mut view: View) {
        if view.full {
            self.rows.clear();
        }
        for (id, y, row) in std::mem::take(&mut view.rows) {
            let Some(pane) = view.panes.iter().find(|p| p.id == id) else { continue };
            let rows = self.rows.entry(id).or_default();
            rows.resize(pane.rows.into(), Row::default());
            if let Some(slot) = rows.get_mut(usize::from(y)) {
                *slot = row;
            }
        }
        self.view = Some(view);
    }

    pub fn focused(&self) -> Option<&PaneView> {
        let view = self.view.as_ref()?;
        view.panes.iter().find(|p| p.id == view.focus)
    }

    pub fn row(&self, pane: u32, y: usize) -> Option<&Row> {
        self.rows.get(&pane)?.get(y)
    }
}

/// What the terminal outside is showing.
#[derive(Default)]
pub struct Painter {
    lines: Vec<Vec<u8>>,
    cursor: Option<(u32, u32)>,
    modes: u8,
}

impl Painter {
    /// Forgets what the terminal shows, so that the next frame draws all of it.
    pub fn clear(&mut self) {
        self.lines.clear();
    }

    fn compose(model: &Model, config: &Config, cols: usize, rows: usize) -> Vec<Vec<Cell>> {
        let mut screen = vec![vec![Cell::default(); cols]; rows];
        let Some(view) = &model.view else { return screen };
        for pane in &view.panes {
            let Rect { x, y, w, h } = pane.rect;
            for line in 0..h.min(pane.rows.into()) {
                let Some(target) = screen.get_mut((y + line) as usize) else { break };
                let Some(row) = model.row(pane.id, line as usize) else { continue };
                let end = ((x + w) as usize).min(cols);
                let Some(target) = target.get_mut(x as usize..end) else { continue };
                for (to, from) in target.iter_mut().zip(&row.cells) {
                    to.clone_from(from);
                }
                mend(target);
            }
            if pane.scroll > 0 {
                let text = format!("[scroll {}/{}]", pane.scroll, pane.history);
                let style = Style { fg: rgb(config.selection_fg), bg: rgb(config.selection_bg), attrs: 0 };
                if let Some(target) = screen.get_mut(y as usize) {
                    let at = (x + w.saturating_sub(text.len() as u32)) as usize;
                    overlay(target, at, (x + w) as usize, &text, style);
                    mend(target);
                }
            }
        }
        for (x, y, line, focused) in border_cells(view) {
            let color = if focused { config.border_focused } else { config.border };
            if let Some(cell) = screen.get_mut(y as usize).and_then(|l| l.get_mut(x as usize)) {
                *cell = Cell::new(line, Style { fg: rgb(color), ..Style::default() });
            }
        }
        if !view.message.is_empty() {
            if let Some(target) = screen.last_mut() {
                let style = Style { fg: rgb(config.error), bg: rgb(config.background), attrs: grid::BOLD };
                overlay(target, 0, cols, &view.message, style);
                mend(target);
            }
        }
        screen
    }

    /// The bytes that bring a terminal of this size up to date with `model`. Empty when it already is.
    pub fn paint(&mut self, model: &Model, config: &Config, cols: usize, rows: usize) -> Vec<u8> {
        let mut changes = Vec::new();
        self.lines.resize(rows, Vec::new());
        for (y, cells) in Self::compose(model, config, cols, rows).into_iter().enumerate() {
            let row = Row { cells, wraps: false, saved: false };
            let mut line = Vec::new();
            row.render(&mut line);
            // What is not drawn is erased. After a full line the cursor is still on its last cell, which erasing
            // would take.
            if row.trimmed().len() < cols {
                line.extend_from_slice(b"\x1b[K");
            }
            if line != self.lines[y] {
                let _ = write!(changes, "\x1b[{};1H", y + 1);
                changes.extend_from_slice(&line);
                self.lines[y] = line;
            }
        }
        let focused = model.focused();
        let cursor = focused.filter(|p| p.cursor_visible).and_then(|p| {
            let (x, y) = (u32::from(p.cursor.0), u32::from(p.cursor.1));
            (x < p.rect.w && y < p.rect.h).then(|| (p.rect.x + x, p.rect.y + y))
        });
        let modes = focused.map_or(0, |p| p.modes);
        let mut out = Vec::new();
        for (bit, on, off) in MIRRORED {
            if (modes ^ self.modes) & bit != 0 {
                out.extend_from_slice(if modes & bit != 0 { on } else { off }.as_bytes());
            }
        }
        self.modes = modes;
        if changes.is_empty() && cursor == self.cursor {
            return out;
        }
        self.cursor = cursor;
        // Synchronised output: the terminal shows the frame in one piece, if it knows how.
        out.extend_from_slice(b"\x1b[?2026h\x1b[?25l");
        out.extend_from_slice(&changes);
        if let Some((x, y)) = cursor {
            let _ = write!(out, "\x1b[{};{}H\x1b[?25h", y + 1, x + 1);
        }
        out.extend_from_slice(b"\x1b[?2026l");
        out
    }

    /// Turns off what was mirrored.
    pub fn leave(&self) -> Vec<u8> {
        let on = MIRRORED.iter().filter(|(bit, ..)| self.modes & bit != 0);
        on.flat_map(|(_, _, off)| off.bytes()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{Node, Rect};
    use crate::proto::Size;

    fn view(tree: &Node, w: u32, h: u32, focus: u32) -> View {
        let placed = tree.geometry(Rect { x: 0, y: 0, w, h }, (2, 1));
        let panes = placed.panes.iter().map(|&(id, rect)| PaneView {
            id,
            rect,
            cols: rect.w as u16,
            rows: rect.h as u16,
            cursor: (0, 0),
            cursor_visible: true,
            modes: 0,
            scroll: 0,
            history: 0,
            top: 0,
            title: String::new(),
        });
        View {
            size: Size::cells(w as u16, h as u16),
            focus,
            panes: panes.collect(),
            borders: placed.borders,
            full: true,
            rows: Vec::new(),
            message: String::new(),
        }
    }

    fn picture(view: &View, w: usize, h: usize) -> Vec<String> {
        let mut screen = vec![vec![' '; w]; h];
        for (x, y, c, _) in border_cells(view) {
            screen[y as usize][x as usize] = c;
        }
        screen.into_iter().map(|l| l.into_iter().collect()).collect()
    }

    #[test]
    fn borders_join_where_they_meet() {
        use Axis::{SideBySide, Stacked};
        let pane = Node::Pane;
        // Two lines ending against one from both sides cross it.
        let tree = Node::split(
            SideBySide,
            Node::split(Stacked, pane(0), pane(1)),
            Node::split(Stacked, pane(2), pane(3)),
        );
        assert_eq!(picture(&view(&tree, 7, 3, 0), 7, 3), ["   │   ", "───┼───", "   │   "]);
        let tree = Node::split(SideBySide, pane(0), Node::split(Stacked, pane(1), pane(2)));
        assert_eq!(picture(&view(&tree, 7, 3, 0), 7, 3), ["   │   ", "   ├───", "   │   "]);
        let tree = Node::split(Stacked, Node::split(SideBySide, pane(0), pane(1)), pane(2));
        assert_eq!(picture(&view(&tree, 7, 3, 0), 7, 3), ["   │   ", "───┴───", "       "]);
    }

    #[test]
    fn the_lines_beside_the_focused_pane_are_marked() {
        let tree = Node::split(
            Axis::SideBySide,
            Node::Pane(0),
            Node::split(Axis::SideBySide, Node::Pane(1), Node::Pane(2)),
        );
        let marked: Vec<u32> =
            border_cells(&view(&tree, 21, 1, 2)).into_iter().filter(|c| c.3).map(|c| c.0).collect();
        assert_eq!(marked, [view(&tree, 21, 1, 2).borders[1].rect.x]);
    }

    #[test]
    fn only_changes_are_painted_and_modes_follow_the_focus() {
        let config = Config::default();
        let tree = Node::Pane(0);
        let mut model = Model::default();
        let mut first = view(&tree, 6, 2, 0);
        first.rows = vec![(0, 0, Row::plain("hi", Style::default()))];
        model.apply(first);
        let mut painter = Painter::default();
        let drawn = String::from_utf8(painter.paint(&model, &config, 6, 2)).unwrap();
        assert!(drawn.contains("\x1b[1;1Hhi\x1b[K") && !drawn.contains("\x1b[?1l"), "{drawn:?}");
        assert!(painter.paint(&model, &config, 6, 2).is_empty());
        let mut next = view(&tree, 6, 2, 0);
        next.full = false;
        next.panes[0].modes = proto::APP_CURSOR;
        next.rows = vec![(0, 1, Row::plain("123456", Style::default()))];
        model.apply(next);
        let drawn = String::from_utf8(painter.paint(&model, &config, 6, 2)).unwrap();
        // The first line did not change; a full line is not erased after.
        assert!(drawn.starts_with("\x1b[?1h"), "{drawn:?}");
        assert!(drawn.contains("\x1b[2;1H123456\x1b[1;1H"), "{drawn:?}");
        assert!(!drawn.contains("hi"), "{drawn:?}");
        assert_eq!(painter.leave(), b"\x1b[?1l");
    }
}

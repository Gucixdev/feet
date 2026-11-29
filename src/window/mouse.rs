//! What the mouse does in the window, worked out from the view: a click focuses, a drag selects or moves a
//! border, the wheel scrolls, and a program that asked for the mouse is told about it.

use lazyui::input::{Key, Mods};

use crate::layout::Axis;
use crate::proto::{self, PaneView, ToServer, View};

use super::keys::encode;

/// Rows or arrow keys for one notch of the wheel.
const NOTCH: i32 = 3;
/// How near a border, in pixels at scale 1, the pointer catches it.
const GRAB: u32 = 2;
/// The last column or row the old form of mouse reports can name.
const OLD_LIMIT: u32 = 222;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

impl Button {
    fn code(self) -> u32 {
        match self {
            Button::Left => 0,
            Button::Middle => 1,
            Button::Right => 2,
        }
    }
}

/// What the pointer should look like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer {
    Text,
    ColResize,
    RowResize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    Tell(ToServer),
    /// A selection was made: its text is the primary selection from now on.
    Copy(Selection),
    PastePrimary,
}

/// Cells of one pane from one end to the other, both included. A cell is the number of its line, as
/// `PaneView::top` counts them, and its column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub pane: u32,
    pub anchor: (u64, u16),
    pub head: (u64, u16),
}

impl Selection {
    pub fn contains(&self, line: u64, column: u16) -> bool {
        let (from, to) = (self.anchor.min(self.head), self.anchor.max(self.head));
        (from..=to).contains(&(line, column))
    }
}

/// What the button that is held down is doing.
#[derive(Default)]
enum Held {
    #[default]
    Nothing,
    Selecting {
        pane: u32,
        anchor: (u64, u16),
        /// Where the pointer was last.
        at: (u32, u32),
    },
    Border {
        split: u32,
        axis: Axis,
        pos: u32,
    },
    /// The program in the pane is told.
    Reporting {
        pane: u32,
        button: Button,
        cell: (u32, u32),
    },
}

#[derive(Default)]
pub struct Mouse {
    pub selection: Option<Selection>,
    /// The width of the selected pane: with another one its lines have other numbers.
    cols: u16,
    held: Held,
}

fn pane_at(view: &View, at: (u32, u32)) -> Option<&PaneView> {
    view.panes.iter().find(|p| p.rect.contains(at.0, at.1))
}

/// The column and row of a pane under a point, or the nearest one of the pane to it.
fn cell_in(view: &View, pane: &PaneView, at: (u32, u32)) -> (u32, u32) {
    let one = |at: u32, from: u32, size: u32, count: u16| {
        (at.saturating_sub(from) / size.max(1)).min(u32::from(count.saturating_sub(1)))
    };
    (one(at.0, pane.rect.x, view.size.cell_w, pane.cols), one(at.1, pane.rect.y, view.size.cell_h, pane.rows))
}

fn border_at(view: &View, at: (u32, u32)) -> Option<(u32, Axis)> {
    let reach = GRAB * (view.size.cell_h / 13).max(1);
    let near = view.borders.iter().filter_map(|b| {
        let (across, along, from, length, line) = match b.axis {
            Axis::SideBySide => (at.0, at.1, b.rect.y, b.rect.h, b.rect.x),
            Axis::Stacked => (at.1, at.0, b.rect.x, b.rect.w, b.rect.y),
        };
        let beside = along >= from && along - from < length;
        let off = across.abs_diff(line);
        (beside && off <= reach).then_some((off, b.split, b.axis))
    });
    near.min_by_key(|n| n.0).map(|(_, split, axis)| (split, axis))
}

fn wants_mouse(pane: &PaneView) -> bool {
    pane.modes & (proto::MOUSE_CLICK | proto::MOUSE_DRAG) != 0
}

/// A report of the mouse as the program asked to have it: `code` is the button, or 64 and 65 for the wheel,
/// with 32 added for motion.
fn report(pane: &PaneView, code: u32, mods: Mods, cell: (u32, u32), released: bool) -> Option<Vec<u8>> {
    let code = code + 4 * u32::from(mods.shift) + 8 * u32::from(mods.alt) + 16 * u32::from(mods.ctrl);
    if pane.modes & proto::MOUSE_SGR != 0 {
        let end = if released { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{};{}{end}", cell.0 + 1, cell.1 + 1).into_bytes());
    }
    // The old form does not say which button was released.
    let code = if released { code | 3 } else { code };
    (cell.0 <= OLD_LIMIT && cell.1 <= OLD_LIMIT).then(|| {
        let byte = |v: u32| (v + 32).min(255) as u8;
        vec![0x1b, b'[', b'M', byte(code), byte(cell.0 + 1), byte(cell.1 + 1)]
    })
}

impl Mouse {
    pub fn pointer(&self, view: &View, at: (u32, u32)) -> Pointer {
        let axis = match &self.held {
            Held::Border { axis, .. } => Some(*axis),
            Held::Nothing => border_at(view, at).map(|b| b.1),
            _ => None,
        };
        match axis {
            Some(Axis::SideBySide) => Pointer::ColResize,
            Some(Axis::Stacked) => Pointer::RowResize,
            None => Pointer::Text,
        }
    }

    pub fn press(&mut self, view: &View, button: Button, at: (u32, u32), mods: Mods) -> Vec<Act> {
        if !matches!(self.held, Held::Nothing) {
            return Vec::new();
        }
        if let Some((split, axis)) = border_at(view, at).filter(|_| button == Button::Left) {
            let line = view.borders.iter().find(|b| b.split == split).map_or(at, |b| (b.rect.x, b.rect.y));
            let pos = if axis == Axis::SideBySide { line.0 } else { line.1 };
            self.held = Held::Border { split, axis, pos };
            return Vec::new();
        }
        let Some(pane) = pane_at(view, at) else { return Vec::new() };
        let mut acts = Vec::new();
        if pane.id != view.focus {
            acts.push(Act::Tell(ToServer::FocusPane(pane.id)));
        }
        let cell = cell_in(view, pane, at);
        if wants_mouse(pane) && !mods.shift {
            acts.extend(report(pane, button.code(), mods, cell, false).map(|b| Act::Tell(ToServer::Input(b))));
            self.held = Held::Reporting { pane: pane.id, button, cell };
            return acts;
        }
        match button {
            Button::Left => {
                self.selection = None;
                self.cols = pane.cols;
                let anchor = (pane.top + u64::from(cell.1), cell.0 as u16);
                self.held = Held::Selecting { pane: pane.id, anchor, at };
            }
            Button::Middle => acts.push(Act::PastePrimary),
            Button::Right => {}
        }
        acts
    }

    /// Moves the free end of the selection to where the pointer is.
    fn stretch(&mut self, view: &View) {
        let Held::Selecting { pane, anchor, at } = self.held else { return };
        let Some(pane) = view.panes.iter().find(|p| p.id == pane) else { return };
        let cell = cell_in(view, pane, at);
        let head = (pane.top + u64::from(cell.1), cell.0 as u16);
        if self.selection.is_some() || head != anchor {
            self.selection = Some(Selection { pane: pane.id, anchor, head });
        }
    }

    pub fn motion(&mut self, view: &View, to: (u32, u32), mods: Mods) -> Vec<Act> {
        match &mut self.held {
            Held::Nothing => Vec::new(),
            Held::Selecting { pane, at, .. } => {
                *at = to;
                let id = *pane;
                self.stretch(view);
                // Dragged past the top or the bottom, the pane scrolls on.
                let rect = view.panes.iter().find(|p| p.id == id).map(|p| p.rect);
                let by = match rect {
                    Some(r) if to.1 < r.y => 1,
                    Some(r) if to.1 >= r.y + r.h => -1,
                    _ => return Vec::new(),
                };
                vec![Act::Tell(ToServer::ScrollPane { pane: id, by })]
            }
            Held::Border { split, axis, pos } => {
                let wanted = if *axis == Axis::SideBySide { to.0 } else { to.1 };
                if wanted == *pos {
                    return Vec::new();
                }
                *pos = wanted;
                vec![Act::Tell(ToServer::Drag { split: *split, pos: wanted })]
            }
            Held::Reporting { pane, button, cell } => {
                let Some(pane) = view.panes.iter().find(|p| p.id == *pane) else { return Vec::new() };
                let now = cell_in(view, pane, to);
                if pane.modes & proto::MOUSE_DRAG == 0 || now == *cell {
                    return Vec::new();
                }
                *cell = now;
                let bytes = report(pane, button.code() + 32, mods, now, false);
                bytes.map(|b| Act::Tell(ToServer::Input(b))).into_iter().collect()
            }
        }
    }

    pub fn release(&mut self, view: &View, button: Button, at: (u32, u32), mods: Mods) -> Vec<Act> {
        match self.held {
            Held::Selecting { .. } if button == Button::Left => {
                self.held = Held::Nothing;
                self.selection.map(Act::Copy).into_iter().collect()
            }
            Held::Border { .. } if button == Button::Left => {
                self.held = Held::Nothing;
                Vec::new()
            }
            Held::Reporting { pane, button: held, .. } if button == held => {
                self.held = Held::Nothing;
                let Some(pane) = view.panes.iter().find(|p| p.id == pane) else { return Vec::new() };
                let cell = cell_in(view, pane, at);
                let bytes = report(pane, button.code(), mods, cell, true);
                bytes.map(|b| Act::Tell(ToServer::Input(b))).into_iter().collect()
            }
            _ => Vec::new(),
        }
    }

    /// The wheel turned by this many notches, less than none upwards.
    pub fn wheel(&mut self, view: &View, at: (u32, u32), notches: i32, mods: Mods) -> Vec<Act> {
        let Some(pane) = pane_at(view, at).filter(|_| notches != 0) else { return Vec::new() };
        let times = notches.unsigned_abs().min(100) as usize;
        let up = notches < 0;
        let input = if wants_mouse(pane) && !mods.shift {
            let code = if up { 64 } else { 65 };
            report(pane, code, mods, cell_in(view, pane, at), false).map(|one| one.repeat(times))
        } else if pane.modes & proto::ALTERNATE != 0 {
            // A full-screen program has no history to scroll; it moves by its arrow keys.
            let key = if up { Key::Up } else { Key::Down };
            Some(encode(key, Mods::NONE, pane.modes).repeat(times * NOTCH as usize))
        } else {
            let by = notches.saturating_mul(-NOTCH);
            return vec![Act::Tell(ToServer::ScrollPane { pane: pane.id, by })];
        };
        let Some(input) = input else { return Vec::new() };
        let focus = (pane.id != view.focus).then_some(Act::Tell(ToServer::FocusPane(pane.id)));
        focus.into_iter().chain([Act::Tell(ToServer::Input(input))]).collect()
    }

    /// To be called with each new view: the selection follows what scrolls under a held button, and goes when
    /// its lines get other numbers.
    pub fn follow(&mut self, view: &View) {
        let selected = match &self.held {
            Held::Selecting { pane, .. } => Some(*pane),
            _ => self.selection.map(|s| s.pane),
        };
        let Some(id) = selected else { return };
        if view.panes.iter().any(|p| p.id == id && p.cols == self.cols) {
            self.stretch(view);
        } else {
            self.selection = None;
            if matches!(self.held, Held::Selecting { .. }) {
                self.held = Held::Nothing;
            }
        }
    }

    /// Forgets the selection, as when something is typed.
    pub fn clear(&mut self) {
        if !matches!(self.held, Held::Selecting { .. }) {
            self.selection = None;
        }
    }
}

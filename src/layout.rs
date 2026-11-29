//! The tree of splits, and where its panes and borders lie. The unit is whatever the area is given in: cells for
//! a terminal, pixels for a window. A border is one unit wide and there are no gaps.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    SideBySide,
    /// One above the other.
    Stacked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

impl Dir {
    /// The split whose border moves in this direction.
    pub fn axis(self) -> Axis {
        match self {
            Dir::Left | Dir::Right => Axis::SideBySide,
            Dir::Up | Dir::Down => Axis::Stacked,
        }
    }
}

/// The whole of a split's length, in the units of its share.
const WHOLE: u64 = 1 << 16;
const HALF: u16 = (WHOLE / 2) as u16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Pane(u32),
    /// `share` of 65536 is how much of the room, without the border, the first child gets.
    Split {
        axis: Axis,
        share: u16,
        children: Box<(Node, Node)>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn contains(&self, x: u32, y: u32) -> bool {
        x >= self.x && x - self.x < self.w && y >= self.y && y - self.y < self.h
    }

    /// The two parts and the border between them, with `first` units for the first part.
    fn divide(self, axis: Axis, first: u32) -> (Rect, Rect, Rect) {
        match axis {
            Axis::SideBySide => {
                let border = Rect { x: self.x + first, w: 1.min(self.w - first), ..self };
                let second = self.w.saturating_sub(first + 1);
                (Rect { w: first, ..self }, border, Rect { x: border.x + border.w, w: second, ..self })
            }
            Axis::Stacked => {
                let border = Rect { y: self.y + first, h: 1.min(self.h - first), ..self };
                let second = self.h.saturating_sub(first + 1);
                (Rect { h: first, ..self }, border, Rect { y: border.y + border.h, h: second, ..self })
            }
        }
    }

    fn length(&self, axis: Axis) -> u32 {
        match axis {
            Axis::SideBySide => self.w,
            Axis::Stacked => self.h,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Border {
    pub rect: Rect,
    /// The axis of the split: the border of panes side by side is a vertical line.
    pub axis: Axis,
    /// The number of its split, counting splits from the root, parents before children, first before second.
    pub split: u32,
}

#[derive(Debug, Default)]
pub struct Geometry {
    pub panes: Vec<(u32, Rect)>,
    pub borders: Vec<Border>,
}

impl Geometry {
    pub fn pane(&self, id: u32) -> Option<Rect> {
        self.panes.iter().find(|(pane, _)| *pane == id).map(|(_, rect)| *rect)
    }

    /// The pane next to `from` in a direction. Of several, the one used last: `recent` ends with the latest.
    pub fn neighbour(&self, from: u32, dir: Dir, recent: &[u32]) -> Option<u32> {
        let at = self.pane(from)?;
        let overlap = |a: u32, an: u32, b: u32, bn: u32| a < b + bn && b < a + an;
        let next_to = |r: Rect| match dir {
            Dir::Left => r.x + r.w + 1 == at.x && overlap(r.y, r.h, at.y, at.h),
            Dir::Right => at.x + at.w + 1 == r.x && overlap(r.y, r.h, at.y, at.h),
            Dir::Up => r.y + r.h + 1 == at.y && overlap(r.x, r.w, at.x, at.w),
            Dir::Down => at.y + at.h + 1 == r.y && overlap(r.x, r.w, at.x, at.w),
        };
        let age = |id: u32| recent.iter().rposition(|&r| r == id);
        let found = self.panes.iter().filter(|(_, r)| next_to(*r)).map(|(id, _)| *id);
        // `max_by_key` takes the last of equals; reversed, that is the topmost or leftmost.
        found.rev().max_by_key(|&id| age(id))
    }
}

/// How long the first part of a split is.
fn first_length(room: u32, share: u16, min: (u32, u32)) -> u32 {
    let wanted = ((u64::from(room) * u64::from(share) + WHOLE / 2) / WHOLE) as u32;
    match room.checked_sub(min.1) {
        Some(most) if most >= min.0 => wanted.clamp(min.0, most),
        // Too little room for both.
        _ => room / 2,
    }
}

/// The share that gives the first part `first` of `room` units.
fn share_for(first: u32, room: u32) -> u16 {
    let share = (u64::from(first) * WHOLE).div_ceil(u64::from(room.max(1)));
    share.min(WHOLE - 1) as u16
}

impl Node {
    pub fn split(axis: Axis, first: Node, second: Node) -> Node {
        Node::Split { axis, share: HALF, children: Box::new((first, second)) }
    }

    /// The panes, first before second.
    pub fn panes(&self) -> Vec<u32> {
        match self {
            Node::Pane(id) => vec![*id],
            Node::Split { children, .. } => {
                let mut panes = children.0.panes();
                panes.extend(children.1.panes());
                panes
            }
        }
    }

    fn splits(&self) -> u32 {
        match self {
            Node::Pane(_) => 0,
            Node::Split { children, .. } => 1 + children.0.splits() + children.1.splits(),
        }
    }

    /// The least room along `axis` that gives every pane `pane` units of it.
    fn least(&self, axis: Axis, pane: (u32, u32)) -> u32 {
        match self {
            Node::Pane(_) => match axis {
                Axis::SideBySide => pane.0,
                Axis::Stacked => pane.1,
            },
            Node::Split { axis: mine, children, .. } => {
                let (a, b) = (children.0.least(axis, pane), children.1.least(axis, pane));
                match *mine == axis {
                    true => a + 1 + b,
                    false => a.max(b),
                }
            }
        }
    }

    fn first_of(axis: Axis, share: u16, children: &(Node, Node), area: Rect, pane: (u32, u32)) -> u32 {
        let min = (children.0.least(axis, pane), children.1.least(axis, pane));
        first_length(area.length(axis).saturating_sub(1), share, min).min(area.length(axis))
    }

    /// Lays the tree out in `area`. `pane` is the least width and height a pane should get.
    pub fn geometry(&self, area: Rect, pane: (u32, u32)) -> Geometry {
        let mut out = Geometry::default();
        self.lay(area, pane, 0, &mut out);
        out
    }

    fn lay(&self, area: Rect, pane: (u32, u32), number: u32, out: &mut Geometry) {
        match self {
            Node::Pane(id) => out.panes.push((*id, area)),
            Node::Split { axis, share, children } => {
                let first = Self::first_of(*axis, *share, children, area, pane);
                let (a, border, b) = area.divide(*axis, first);
                out.borders.push(Border { rect: border, axis: *axis, split: number });
                children.0.lay(a, pane, number + 1, out);
                children.1.lay(b, pane, number + 1 + children.0.splits(), out);
            }
        }
    }

    /// Puts `new` next to the pane `at`, after it.
    pub fn insert(&mut self, at: u32, axis: Axis, new: u32) -> bool {
        match self {
            Node::Pane(id) if *id == at => {
                *self = Node::split(axis, Node::Pane(at), Node::Pane(new));
                true
            }
            Node::Pane(_) => false,
            Node::Split { children, .. } => children.0.insert(at, axis, new) || children.1.insert(at, axis, new),
        }
    }

    /// Takes a pane out; its neighbour in the split gets the room. Returns the neighbour's panes, or `None` if
    /// the pane is not there or is the only one.
    pub fn remove(&mut self, pane: u32) -> Option<Vec<u32>> {
        let Node::Split { children, .. } = self else { return None };
        let keep = match (&children.0, &children.1) {
            (Node::Pane(id), other) | (other, Node::Pane(id)) if *id == pane => other.clone(),
            _ => return children.0.remove(pane).or_else(|| children.1.remove(pane)),
        };
        let panes = keep.panes();
        *self = keep;
        Some(panes)
    }

    /// Moves the border next to `pane` by `by` units towards the second part (negative: towards the first). It
    /// is the border of the nearest split along `axis` that holds the pane. False if there is none.
    pub fn nudge(&mut self, pane: u32, axis: Axis, by: i64, area: Rect, least: (u32, u32)) -> bool {
        let Node::Split { axis: mine, share, children } = self else { return false };
        let first = Self::first_of(*mine, *share, children, area, least);
        let (a, _, b) = area.divide(*mine, first);
        let in_first = children.0.panes().contains(&pane);
        let inner = match in_first {
            true => children.0.nudge(pane, axis, by, a, least),
            false => children.1.nudge(pane, axis, by, b, least),
        };
        if inner {
            return true;
        }
        if *mine != axis || !(in_first || children.1.panes().contains(&pane)) {
            return false;
        }
        let room = area.length(axis).saturating_sub(1);
        let wanted = (i64::from(first) + by).clamp(0, room.into()) as u32;
        let min = (children.0.least(axis, least), children.1.least(axis, least));
        if wanted >= min.0 && room - wanted >= min.1 {
            *share = share_for(wanted, room);
        }
        true
    }

    /// Moves the border of split number `split` to the coordinate `to`, as far as the panes allow.
    pub fn drag(&mut self, split: u32, to: u32, area: Rect, least: (u32, u32)) -> bool {
        let Node::Split { axis, share, children } = self else { return false };
        let first = Self::first_of(*axis, *share, children, area, least);
        if split == 0 {
            let start = match axis {
                Axis::SideBySide => area.x,
                Axis::Stacked => area.y,
            };
            let room = area.length(*axis).saturating_sub(1);
            let min = (children.0.least(*axis, least), children.1.least(*axis, least));
            if room < min.0 + min.1 {
                return false;
            }
            *share = share_for(to.saturating_sub(start).clamp(min.0, room - min.1), room);
            return true;
        }
        let (a, _, b) = area.divide(*axis, first);
        let before = children.0.splits();
        match split - 1 < before {
            true => children.0.drag(split - 1, to, a, least),
            false => children.1.drag(split - 1 - before, to, b, least),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEAST: (u32, u32) = (2, 1);

    fn area(w: u32, h: u32) -> Rect {
        Rect { x: 0, y: 0, w, h }
    }

    /// 0 on the left, 1 above 2 on the right.
    fn three() -> Node {
        let mut tree = Node::Pane(0);
        assert!(tree.insert(0, Axis::SideBySide, 1));
        assert!(tree.insert(1, Axis::Stacked, 2));
        tree
    }

    fn sizes(tree: &Node, w: u32, h: u32) -> Vec<(u32, u32)> {
        tree.geometry(area(w, h), LEAST).panes.iter().map(|(_, r)| (r.w, r.h)).collect()
    }

    #[test]
    fn panes_and_borders_fill_the_area_exactly() {
        for (w, h) in [(80, 24), (81, 25), (7, 3), (640, 400)] {
            let g = three().geometry(area(w, h), LEAST);
            let mut covered = vec![0; (w * h) as usize];
            for r in g.panes.iter().map(|p| p.1).chain(g.borders.iter().map(|b| b.rect)) {
                for y in r.y..r.y + r.h {
                    for x in r.x..r.x + r.w {
                        covered[(y * w + x) as usize] += 1;
                    }
                }
            }
            assert!(covered.iter().all(|&c| c == 1), "{w}x{h} {g:?}");
        }
        assert_eq!(sizes(&three(), 80, 24), [(40, 24), (39, 12), (39, 11)]);
    }

    #[test]
    fn any_size_is_laid_out_without_overflow() {
        let mut tree = three();
        assert!(tree.insert(2, Axis::SideBySide, 3));
        for w in 0..12 {
            for h in 0..6 {
                let g = tree.geometry(area(w, h), LEAST);
                assert!(g.panes.iter().all(|(_, r)| r.x + r.w <= w && r.y + r.h <= h), "{w}x{h} {g:?}");
            }
        }
    }

    #[test]
    fn removing_gives_the_room_to_the_neighbour() {
        let mut tree = three();
        assert_eq!(tree.remove(1), Some(vec![2]));
        assert_eq!(sizes(&tree, 80, 24), [(40, 24), (39, 24)]);
        assert_eq!(tree.remove(0), Some(vec![2]));
        assert_eq!(tree, Node::Pane(2));
        assert_eq!(tree.remove(2), None);
    }

    #[test]
    fn focus_goes_to_the_neighbour_used_last() {
        let g = three().geometry(area(80, 24), LEAST);
        assert_eq!(g.neighbour(0, Dir::Right, &[]), Some(1));
        assert_eq!(g.neighbour(0, Dir::Right, &[2, 0]), Some(2));
        assert_eq!(g.neighbour(0, Dir::Right, &[2, 1, 0]), Some(1));
        assert_eq!(g.neighbour(2, Dir::Up, &[]), Some(1));
        assert_eq!(g.neighbour(1, Dir::Left, &[]), Some(0));
        assert_eq!(g.neighbour(0, Dir::Left, &[]), None);
    }

    #[test]
    fn borders_move_by_units_and_by_dragging() {
        let mut tree = three();
        assert!(tree.nudge(2, Axis::SideBySide, -3, area(80, 24), LEAST));
        assert_eq!(sizes(&tree, 80, 24), [(37, 24), (42, 12), (42, 11)]);
        assert!(tree.nudge(2, Axis::Stacked, 2, area(80, 24), LEAST));
        assert_eq!(sizes(&tree, 80, 24), [(37, 24), (42, 14), (42, 9)]);
        // Split 0 is the root, split 1 the one on the right.
        assert!(tree.drag(0, 10, area(80, 24), LEAST));
        assert!(tree.drag(1, 5, area(80, 24), LEAST));
        assert_eq!(sizes(&tree, 80, 24), [(10, 24), (69, 5), (69, 18)]);
        // Neither side can be dragged away.
        assert!(tree.drag(0, 1000, area(80, 24), LEAST));
        assert_eq!(sizes(&tree, 80, 24)[1].0, 2);
        assert!(!tree.drag(2, 1, area(80, 24), LEAST));
        assert!(!Node::Pane(0).nudge(0, Axis::Stacked, 1, area(80, 24), LEAST));
    }
}

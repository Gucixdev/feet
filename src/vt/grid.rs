//! Cells, rows, the cursor and scrolling.

use std::io::Write;

pub const BOLD: u16 = 1;
pub const DIM: u16 = 1 << 1;
pub const ITALIC: u16 = 1 << 2;
pub const UNDERLINE: u16 = 1 << 3;
pub const BLINK: u16 = 1 << 4;
pub const REVERSE: u16 = 1 << 5;
pub const HIDDEN: u16 = 1 << 6;
pub const STRIKE: u16 = 1 << 7;
/// Attribute bit and the SGR number that sets it.
const ATTR_CODES: [(u16, u8); 8] =
    [(BOLD, 1), (DIM, 2), (ITALIC, 3), (UNDERLINE, 4), (BLINK, 5), (REVERSE, 7), (HIDDEN, 8), (STRIKE, 9)];

/// The `ch` of the cell to the right of a wide character.
pub const SPACER: char = '\0';
/// Combining characters kept on one cell; further ones are dropped.
pub const MAX_MARKS: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Color {
    #[default]
    Default,
    Index(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub attrs: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub style: Style,
    /// Combining characters that follow `ch`.
    pub marks: Option<Box<str>>,
}

impl Default for Cell {
    fn default() -> Self {
        Cell::blank(Style::default())
    }
}

impl Cell {
    pub fn blank(style: Style) -> Self {
        Cell { ch: ' ', style, marks: None }
    }

    pub fn new(ch: char, style: Style) -> Self {
        Cell { ch, style, marks: None }
    }

    pub fn add_mark(&mut self, mark: char) {
        let old = self.marks.as_deref().unwrap_or("");
        if old.chars().count() < MAX_MARKS {
            self.marks = Some(format!("{old}{mark}").into_boxed_str());
        }
    }
}

/// One line. On the screen it has at least as many cells as the screen has columns; cells past the right edge
/// are left over from a wider screen and stay until that end of the line is erased or edited.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub cells: Vec<Cell>,
    /// The text goes on in the next row without a line break.
    pub wraps: bool,
    /// The row is already in the history (it was put on the screen by a restore). It is not added again.
    pub saved: bool,
}

impl Row {
    pub fn blank(cols: usize, style: Style) -> Self {
        Row { cells: vec![Cell::blank(style); cols], wraps: false, saved: false }
    }

    /// A row holding `text`, one column per character, all in one style.
    pub fn plain(text: &str, style: Style) -> Self {
        Row { cells: text.chars().map(|c| Cell::new(c, style)).collect(), wraps: false, saved: false }
    }

    /// The cells without the untouched blank ones at the end. A wrapped row keeps them: its text goes on.
    pub fn trimmed(&self) -> &[Cell] {
        let blank = Cell::default();
        let len = match self.wraps {
            true => self.cells.len(),
            false => self.cells.iter().rposition(|c| *c != blank).map_or(0, |i| i + 1),
        };
        &self.cells[..len]
    }

    pub fn is_blank(&self) -> bool {
        self.trimmed().is_empty()
    }

    /// Whether the last cell is only there because the wide character at the start of `next` did not fit.
    pub fn filled(&self, next: &Row) -> bool {
        self.wraps
            && self.cells.last().is_some_and(|c| c.ch == ' ' && c.marks.is_none())
            && next.cells.get(1).is_some_and(|c| c.ch == SPACER)
    }

    /// The text without trailing spaces.
    pub fn text(&self) -> String {
        let mut s = String::new();
        for cell in self.cells.iter().filter(|c| c.ch != SPACER) {
            s.push(cell.ch);
            s.push_str(cell.marks.as_deref().unwrap_or(""));
        }
        s.truncate(s.trim_end_matches(' ').len());
        s
    }

    /// Appends the bytes that show this row on a terminal, without a line break. Ends with the default style.
    pub fn render(&self, out: &mut Vec<u8>) {
        let mut style = Style::default();
        for cell in self.trimmed().iter().filter(|c| c.ch != SPACER) {
            if cell.style != style {
                style = cell.style;
                sgr(style, out);
            }
            let mut buf = [0; 4];
            out.extend_from_slice(cell.ch.encode_utf8(&mut buf).as_bytes());
            out.extend_from_slice(cell.marks.as_deref().unwrap_or("").as_bytes());
        }
        if style != Style::default() {
            out.extend_from_slice(b"\x1b[0m");
        }
    }
}

fn sgr(style: Style, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[0");
    for (bit, code) in ATTR_CODES {
        if style.attrs & bit != 0 {
            let _ = write!(out, ";{code}");
        }
    }
    for (color, base) in [(style.fg, 30u16), (style.bg, 40)] {
        let _ = match color {
            Color::Default => Ok(()),
            Color::Index(i) if i < 8 => write!(out, ";{}", base + u16::from(i)),
            Color::Index(i) if i < 16 => write!(out, ";{}", base + 52 + u16::from(i)),
            Color::Index(i) => write!(out, ";{};5;{i}", base + 8),
            Color::Rgb(r, g, b) => write!(out, ";{};2;{r};{g};{b}", base + 8),
        };
    }
    out.push(b'm');
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    pub x: usize,
    pub y: usize,
    /// A character was written in the last column; the next one goes to the next line first.
    pub wrap_pending: bool,
}

/// The cells of one line that was cut into `rows`, all but the last of which go on in the next one.
pub fn join(rows: &[Row]) -> Vec<Cell> {
    let mut cells = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        match rows.get(i + 1) {
            Some(next) => cells.extend_from_slice(&row.cells[..row.cells.len() - usize::from(row.filled(next))]),
            None => cells.extend_from_slice(row.trimmed()),
        }
    }
    cells
}

/// A line cut into rows of `cols` columns, each with the position in `cells` where it begins. A wide character is
/// never cut. `wraps` says whether the line goes on after its last cell.
pub fn cut(cells: &[Cell], cols: usize, wraps: bool, saved: bool) -> Vec<(usize, Row)> {
    let mut rows = Vec::new();
    let (mut start, mut at) = (0, 0);
    while at < cells.len() {
        let width = if cells.get(at + 1).is_some_and(|c| c.ch == SPACER) { 2 } else { 1 };
        if at + width - start > cols {
            let mut row = cells[start..at].to_vec();
            row.resize(cols, Cell::default());
            rows.push((start, Row { cells: row, wraps: true, saved }));
            start = at;
        }
        at += width;
    }
    rows.push((start, Row { cells: cells[start..].to_vec(), wraps, saved }));
    rows
}

/// A screenful of rows. `style` arguments are the style of newly blanked cells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grid {
    pub lines: Vec<Row>,
    pub cols: usize,
    pub cursor: Cursor,
    /// The scroll region, both ends included.
    pub top: usize,
    pub bottom: usize,
}

impl Grid {
    pub fn new(cols: usize, rows: usize) -> Self {
        Grid {
            lines: vec![Row::blank(cols, Style::default()); rows],
            cols,
            cursor: Cursor::default(),
            top: 0,
            bottom: rows - 1,
        }
    }

    pub fn rows(&self) -> usize {
        self.lines.len()
    }

    /// A line about to be changed: from now on it is not what the history holds.
    pub fn line_mut(&mut self, y: usize) -> &mut Row {
        let line = &mut self.lines[y];
        line.saved = false;
        line
    }

    pub fn move_to(&mut self, x: usize, y: usize) {
        self.cursor = Cursor { x: x.min(self.cols - 1), y: y.min(self.rows() - 1), wrap_pending: false };
    }

    /// Scrolls the lines `top..=self.bottom` up by `n`. `gone` sees each line that leaves at the top.
    fn shift_up(&mut self, top: usize, n: usize, style: Style, mut gone: impl FnMut(&Row)) {
        for _ in 0..n.min(self.bottom + 1 - top) {
            let line = self.lines.remove(top);
            gone(&line);
            self.lines.insert(self.bottom, Row::blank(self.cols, style));
        }
    }

    fn shift_down(&mut self, top: usize, n: usize, style: Style) {
        for _ in 0..n.min(self.bottom + 1 - top) {
            self.lines.remove(self.bottom);
            self.lines.insert(top, Row::blank(self.cols, style));
        }
    }

    pub fn scroll_up(&mut self, n: usize, style: Style, gone: impl FnMut(&Row)) {
        self.shift_up(self.top, n, style, gone);
    }

    pub fn scroll_down(&mut self, n: usize, style: Style) {
        self.shift_down(self.top, n, style);
    }

    /// IL: nothing happens outside the scroll region.
    pub fn insert_lines(&mut self, n: usize, style: Style) {
        let y = self.cursor.y;
        if (self.top..=self.bottom).contains(&y) {
            self.shift_down(y, n, style);
            self.move_to(0, y);
        }
    }

    /// DL: deleted lines are gone, they did not scroll off.
    pub fn delete_lines(&mut self, n: usize, style: Style) {
        let y = self.cursor.y;
        if (self.top..=self.bottom).contains(&y) {
            self.shift_up(y, n, style, |_| {});
            self.move_to(0, y);
        }
    }

    /// Blanks both halves of any wide character that the edge before column `x` would cut in two.
    fn split_at(line: &mut Row, x: usize) {
        if x > 0 && x < line.cells.len() && line.cells[x].ch == SPACER {
            let style = line.cells[x].style;
            line.cells[x - 1] = Cell::blank(style);
            line.cells[x] = Cell::blank(style);
        }
    }

    /// Blanks the columns `from..to` of line `y`.
    pub fn erase(&mut self, y: usize, from: usize, to: usize, style: Style) {
        let cols = self.cols;
        if from >= to.min(cols) {
            return;
        }
        let line = self.line_mut(y);
        Self::split_at(line, from);
        if to >= cols {
            line.cells.truncate(cols);
            line.wraps = false;
        } else {
            Self::split_at(line, to);
        }
        line.cells[from..to.min(cols)].fill(Cell::blank(style));
    }

    pub fn erase_lines(&mut self, from: usize, to: usize, style: Style) {
        for y in from..to.min(self.rows()) {
            self.erase(y, 0, self.cols, style);
        }
    }

    /// ICH: blanks appear at the cursor and the rest of the line moves right.
    pub fn insert_cells(&mut self, n: usize, style: Style) {
        let (x, y, cols) = (self.cursor.x, self.cursor.y, self.cols);
        let n = n.min(cols - x);
        let line = self.line_mut(y);
        Self::split_at(line, x);
        Self::split_at(line, cols - n);
        line.cells.truncate(cols - n);
        line.cells.splice(x..x, std::iter::repeat_n(Cell::blank(style), n));
        line.wraps = false;
    }

    /// DCH: cells at the cursor go and the rest of the line moves left.
    pub fn delete_cells(&mut self, n: usize, style: Style) {
        let (x, y, cols) = (self.cursor.x, self.cursor.y, self.cols);
        let n = n.min(cols - x);
        let line = self.line_mut(y);
        Self::split_at(line, x);
        Self::split_at(line, x + n);
        Self::split_at(line, cols);
        line.cells.truncate(cols);
        line.cells.drain(x..x + n);
        line.cells.resize(cols, Cell::blank(style));
        line.wraps = false;
    }

    /// Writes a character of `width` columns at the cursor, which must have room for it.
    pub fn put(&mut self, ch: char, width: usize, style: Style) {
        let (x, y, cols) = (self.cursor.x, self.cursor.y, self.cols);
        let line = self.line_mut(y);
        Self::split_at(line, x);
        Self::split_at(line, x + width);
        line.cells[x] = Cell::new(ch, style);
        if width == 2 {
            line.cells[x + 1] = Cell::new(SPACER, style);
        }
        if x + width >= cols {
            line.wraps = false;
        }
    }

    /// Adds a combining character to the character just written.
    pub fn combine(&mut self, mark: char) {
        let Cursor { x, y, wrap_pending } = self.cursor;
        let Some(mut x) = (if wrap_pending { Some(x) } else { x.checked_sub(1) }) else { return };
        if self.lines[y].cells[x].ch == SPACER && x > 0 {
            x -= 1;
        }
        self.line_mut(y).cells[x].add_mark(mark);
    }

    /// Changes the size and cuts the lines again at the new width. The cursor stays on its character. Lines that
    /// no longer fit leave at the top, and `gone` sees them; none comes back from there.
    pub fn reflow(&mut self, cols: usize, rows: usize, mut gone: impl FnMut(&Row)) {
        let old = self.cols;
        let used = self.lines.iter().rposition(|l| !l.is_blank()).unwrap_or(0).max(self.cursor.y) + 1;
        let mut lines = std::mem::take(&mut self.lines);
        lines.truncate(used);
        for line in &mut lines {
            line.cells.truncate(old);
        }

        let mut out: Vec<Row> = Vec::new();
        let mut cursor = Cursor::default();
        let mut first = 0;
        while first < lines.len() {
            let mut last = first;
            while lines[last].wraps && last + 1 < lines.len() {
                last += 1;
            }
            let line = &lines[first..=last];
            let mut cells = join(line);
            // Where on this line the cursor is, if it is on it.
            let at = (first..=last).contains(&self.cursor.y).then(|| {
                let before = &lines[first..self.cursor.y];
                let filled = |(i, row): (usize, &Row)| usize::from(row.filled(&lines[first + i + 1]));
                let before: usize = before.iter().enumerate().map(|(i, r)| r.cells.len() - filled((i, r))).sum();
                before + self.cursor.x + usize::from(self.cursor.wrap_pending)
            });
            if let Some(at) = at.filter(|&at| at > cells.len()) {
                cells.resize(at, Cell::default());
            }
            let cut = cut(&cells, cols, lines[last].wraps, line.iter().all(|r| r.saved));
            if let Some(at) = at {
                let row = cut.iter().rposition(|(start, _)| *start <= at).unwrap_or(0);
                let x = at - cut[row].0;
                cursor = Cursor { x: x.min(cols - 1), y: out.len() + row, wrap_pending: x >= cols };
            }
            out.extend(cut.into_iter().map(|(_, row)| row));
            first = last + 1;
        }

        for line in out.drain(..out.len().saturating_sub(rows)) {
            gone(&line);
            cursor.y = cursor.y.saturating_sub(1);
        }
        for line in &mut out {
            if line.cells.len() < cols {
                line.cells.resize(cols, Cell::default());
            }
        }
        out.resize_with(rows, || Row::blank(cols, Style::default()));
        (self.lines, self.cols, self.cursor) = (out, cols, cursor);
        (self.top, self.bottom) = (0, rows - 1);
    }

    /// Changes the size. Lines are not rewrapped. Blank lines under the cursor go first when the screen gets
    /// lower; after that lines leave at the top, and `gone` sees them.
    pub fn resize(&mut self, cols: usize, rows: usize, mut gone: impl FnMut(&Row)) {
        while self.rows() > rows && self.rows() - 1 > self.cursor.y && self.lines[self.rows() - 1].is_blank() {
            self.lines.pop();
        }
        while self.rows() > rows {
            gone(&self.lines.remove(0));
            self.cursor.y = self.cursor.y.saturating_sub(1);
        }
        self.cols = cols;
        for line in &mut self.lines {
            if line.cells.len() < cols {
                line.cells.resize(cols, Cell::default());
            }
        }
        self.lines.resize_with(rows, || Row::blank(cols, Style::default()));
        (self.top, self.bottom) = (0, rows - 1);
        self.move_to(self.cursor.x, self.cursor.y);
    }
}

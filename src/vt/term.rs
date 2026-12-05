//! Applies actions to the grids. What the history must learn is passed to a sink as it happens, in order:
//! a row that left the top of the primary screen, or that the history was cleared.

use std::path::PathBuf;

use super::grid::{self, Color, Grid, Row, Style};
use super::parser::{Action, Csi, Parser};
use super::width::width;

/// Screen sizes are clamped to these, whatever the system reports.
pub const MIN_COLS: usize = 2;
pub const MAX_COLS: usize = 1000;
pub const MAX_ROWS: usize = 1000;
const MAX_TITLE_CHARS: usize = 512;
const MAX_REPLY_BYTES: usize = 1024;
/// The DEC special graphics set, for the characters '`' to '~'.
const LINE_DRAWING: &str = "◆▒␉␌␍␊°±␤␋┘┐┌└┼⎺⎻─⎼⎽├┤┴┬│≤≥π≠£·";

#[derive(Debug)]
pub enum Event<'a> {
    /// A row scrolled off the top of the primary screen. One marked `saved` was put on the screen by a restore and
    /// the history on disk has it already; it also comes when the whole screen is erased, because it can still be
    /// scrolled to.
    Row(&'a Row),
    /// The history was erased. Everything before this event is gone.
    Clear,
}

pub type Sink<'a> = dyn FnMut(Event<'_>) + 'a;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Modes {
    pub autowrap: bool,
    pub cursor_visible: bool,
    pub insert: bool,
    pub bracketed_paste: bool,
    /// Cursor and keypad keys send their application sequences (DECCKM and DECKPAM).
    pub app_cursor: bool,
    pub app_keypad: bool,
    /// 1000, 1002 and 1006.
    pub mouse_click: bool,
    pub mouse_drag: bool,
    pub mouse_sgr: bool,
}

impl Default for Modes {
    fn default() -> Self {
        Modes {
            autowrap: true,
            cursor_visible: true,
            insert: false,
            bracketed_paste: false,
            app_cursor: false,
            app_keypad: false,
            mouse_click: false,
            mouse_drag: false,
            mouse_sgr: false,
        }
    }
}

/// What the next character is written with.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Pen {
    style: Style,
    /// Whether G0 and G1 are the line drawing set, and which of them is in use.
    graphics: [bool; 2],
    shift_out: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SavedCursor {
    cursor: grid::Cursor,
    pen: Pen,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Term {
    parser: Parser,
    primary: Grid,
    alternate: Grid,
    on_alternate: bool,
    pen: Pen,
    /// For the primary and for the alternate screen.
    saved: [SavedCursor; 2],
    modes: Modes,
    tabs: Vec<bool>,
    last_printed: Option<char>,
    title: String,
    osc7_dir: Option<PathBuf>,
    replies: Vec<u8>,
}

fn clamp_size(cols: usize, rows: usize) -> (usize, usize) {
    (cols.clamp(MIN_COLS, MAX_COLS), rows.clamp(1, MAX_ROWS))
}

fn default_tab(column: usize) -> bool {
    column > 0 && column.is_multiple_of(8)
}

impl Term {
    pub fn new(cols: usize, rows: usize) -> Self {
        let (cols, rows) = clamp_size(cols, rows);
        Term {
            parser: Parser::default(),
            primary: Grid::new(cols, rows),
            alternate: Grid::new(cols, rows),
            on_alternate: false,
            pen: Pen::default(),
            saved: Default::default(),
            modes: Modes::default(),
            tabs: (0..cols).map(default_tab).collect(),
            last_printed: None,
            title: String::new(),
            osc7_dir: None,
            replies: Vec::new(),
        }
    }

    pub fn feed(&mut self, bytes: &[u8], sink: &mut Sink<'_>) {
        let mut parser = std::mem::take(&mut self.parser);
        for &byte in bytes {
            parser.advance(byte, &mut |action| self.apply(action, sink));
        }
        self.parser = parser;
    }

    /// The screen being shown.
    pub fn grid(&self) -> &Grid {
        if self.on_alternate {
            &self.alternate
        } else {
            &self.primary
        }
    }

    fn grid_mut(&mut self) -> &mut Grid {
        if self.on_alternate {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    pub fn on_alternate(&self) -> bool {
        self.on_alternate
    }

    pub fn modes(&self) -> Modes {
        self.modes
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn set_title(&mut self, title: &str) {
        self.title = title.chars().filter(|c| !c.is_control()).take(MAX_TITLE_CHARS).collect();
    }

    /// The directory the last OSC 7 named.
    pub fn osc7_dir(&self) -> Option<&PathBuf> {
        self.osc7_dir.as_ref()
    }

    /// The answers to DSR and DA that have collected since the last call.
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.replies)
    }

    /// What the screen snapshot holds: the rows of the primary screen that the history does not have,
    /// without the blank ones at the bottom.
    pub fn snapshot_rows(&self) -> Vec<&Row> {
        let mut rows: Vec<&Row> = self.primary.lines.iter().filter(|r| !r.saved).collect();
        while rows.last().is_some_and(|r| r.is_blank()) {
            rows.pop();
        }
        rows
    }

    /// Marks the lines above the cursor as being in the history already.
    pub fn mark_saved_above_cursor(&mut self) {
        let y = self.primary.cursor.y;
        for line in &mut self.primary.lines[..y] {
            line.saved = true;
        }
    }

    /// As `resize`, but the lines of the primary screen are cut again at the new width. Full-screen programs draw
    /// the alternate one themselves.
    pub fn reflow(&mut self, cols: usize, rows: usize, sink: &mut Sink<'_>) {
        let (cols, rows) = clamp_size(cols, rows);
        self.primary.reflow(cols, rows, |row| sink(Event::Row(row)));
        if self.on_alternate {
            // Where the cursor goes back to when the full-screen program is done.
            self.saved[0].cursor = self.primary.cursor;
        }
        self.resize_rest(cols, rows);
    }

    pub fn resize(&mut self, cols: usize, rows: usize, sink: &mut Sink<'_>) {
        let (cols, rows) = clamp_size(cols, rows);
        self.primary.resize(cols, rows, |row| sink(Event::Row(row)));
        self.resize_rest(cols, rows);
    }

    /// Everything but the primary screen.
    fn resize_rest(&mut self, cols: usize, rows: usize) {
        self.alternate.resize(cols, rows, |_| {});
        let old = self.tabs.len();
        self.tabs.resize(cols, false);
        for (column, stop) in self.tabs.iter_mut().enumerate().skip(old) {
            *stop = default_tab(column);
        }
    }

    /// The style of cells that get erased: only the background colour carries over.
    fn blank(&self) -> Style {
        Style { bg: self.pen.style.bg, ..Style::default() }
    }

    fn scroll_up(&mut self, n: usize, sink: &mut Sink<'_>) {
        let style = self.blank();
        let keep = !self.on_alternate && self.primary.top == 0;
        self.grid_mut().scroll_up(n, style, |row| {
            if keep {
                sink(Event::Row(row));
            }
        });
    }

    fn line_feed(&mut self, sink: &mut Sink<'_>) {
        let grid = self.grid_mut();
        grid.cursor.wrap_pending = false;
        if grid.cursor.y == grid.bottom {
            self.scroll_up(1, sink);
        } else if grid.cursor.y + 1 < grid.rows() {
            grid.cursor.y += 1;
        }
    }

    fn reverse_line_feed(&mut self) {
        let style = self.blank();
        let grid = self.grid_mut();
        grid.cursor.wrap_pending = false;
        if grid.cursor.y == grid.top {
            grid.scroll_down(1, style);
        } else {
            grid.cursor.y = grid.cursor.y.saturating_sub(1);
        }
    }

    fn wrap(&mut self, sink: &mut Sink<'_>) {
        let grid = self.grid_mut();
        let y = grid.cursor.y;
        grid.line_mut(y).wraps = true;
        grid.cursor.x = 0;
        self.line_feed(sink);
    }

    fn print(&mut self, mut c: char, sink: &mut Sink<'_>) {
        if ('\u{80}'..='\u{9f}').contains(&c) {
            return;
        }
        if self.pen.graphics[self.pen.shift_out] && ('`'..='~').contains(&c) {
            c = LINE_DRAWING.chars().nth(c as usize - '`' as usize).unwrap_or(c);
        }
        let w = width(c);
        if w == 0 {
            self.grid_mut().combine(c);
            return;
        }
        self.last_printed = Some(c);
        let (style, blank, modes) = (self.pen.style, self.blank(), self.modes);
        if self.grid().cursor.wrap_pending && modes.autowrap {
            self.wrap(sink);
        }
        let cols = self.grid().cols;
        if self.grid().cursor.x + w > cols {
            if modes.autowrap {
                let grid = self.grid_mut();
                let (x, y) = (grid.cursor.x, grid.cursor.y);
                grid.erase(y, x, cols, blank);
                self.wrap(sink);
            } else {
                self.grid_mut().cursor.x = cols - w;
            }
        }
        let grid = self.grid_mut();
        if modes.insert {
            grid.insert_cells(w, blank);
        }
        grid.put(c, w, style);
        grid.cursor.wrap_pending = grid.cursor.x + w >= cols;
        grid.cursor.x = (grid.cursor.x + w).min(cols - 1);
    }

    fn apply(&mut self, action: Action<'_>, sink: &mut Sink<'_>) {
        match action {
            Action::Print(c) => self.print(c, sink),
            Action::Execute(byte) => self.execute(byte, sink),
            Action::Esc { intermediates, fin } => self.escape(intermediates, fin, sink),
            Action::Csi(csi) => self.csi(csi, sink),
            Action::Osc(text) => self.osc(text),
        }
    }

    fn execute(&mut self, byte: u8, sink: &mut Sink<'_>) {
        match byte {
            0x08 => {
                let grid = self.grid_mut();
                grid.move_to(grid.cursor.x.saturating_sub(1), grid.cursor.y);
            }
            0x09 => self.tab_forward(1),
            0x0A..=0x0C => self.line_feed(sink),
            0x0D => {
                let grid = self.grid_mut();
                grid.move_to(0, grid.cursor.y);
            }
            0x0E => self.pen.shift_out = 1,
            0x0F => self.pen.shift_out = 0,
            _ => {}
        }
    }

    fn tab_forward(&mut self, n: usize) {
        let mut x = self.grid().cursor.x;
        let last = self.tabs.len() - 1;
        for _ in 0..n.min(self.tabs.len()) {
            x = (x + 1..=last).find(|&i| self.tabs[i]).unwrap_or(last);
        }
        self.grid_mut().cursor.x = x;
    }

    fn tab_backward(&mut self, n: usize) {
        let mut x = self.grid().cursor.x;
        for _ in 0..n.min(self.tabs.len()) {
            x = (0..x).rev().find(|&i| self.tabs[i]).unwrap_or(0);
        }
        let grid = self.grid_mut();
        grid.move_to(x, grid.cursor.y);
    }

    fn save_cursor(&mut self) {
        self.saved[usize::from(self.on_alternate)] = SavedCursor { cursor: self.grid().cursor, pen: self.pen };
    }

    fn restore_cursor(&mut self) {
        let saved = self.saved[usize::from(self.on_alternate)];
        self.pen = saved.pen;
        let grid = self.grid_mut();
        grid.move_to(saved.cursor.x, saved.cursor.y);
        grid.cursor.wrap_pending = saved.cursor.wrap_pending && saved.cursor.x + 1 == grid.cols;
    }

    fn set_alternate(&mut self, on: bool) {
        if on == self.on_alternate {
            return;
        }
        let cursor = self.grid().cursor;
        self.on_alternate = on;
        if on {
            self.alternate = Grid::new(self.primary.cols, self.primary.rows());
            let blank = self.blank();
            self.alternate.erase_lines(0, self.alternate.rows(), blank);
        }
        self.grid_mut().cursor = cursor;
    }

    /// To be called before the whole primary screen is blanked: what a restore put on it is history, and stays.
    fn release_restored(&self, sink: &mut Sink<'_>) {
        for line in self.primary.lines.iter().filter(|line| line.saved) {
            sink(Event::Row(line));
        }
    }

    /// RIS. The screen is blanked and the history is left alone.
    fn full_reset(&mut self, sink: &mut Sink<'_>) {
        self.release_restored(sink);
        let mut fresh = Term::new(self.primary.cols, self.primary.rows());
        fresh.title = std::mem::take(&mut self.title);
        fresh.osc7_dir = self.osc7_dir.take();
        fresh.replies = std::mem::take(&mut self.replies);
        *self = fresh;
    }

    /// DECSTR: modes and settings go back to their defaults; the screen stays.
    fn soft_reset(&mut self) {
        self.modes = Modes { bracketed_paste: self.modes.bracketed_paste, ..Modes::default() };
        self.pen = Pen::default();
        self.saved = Default::default();
        let grid = self.grid_mut();
        (grid.top, grid.bottom) = (0, grid.rows() - 1);
    }

    fn escape(&mut self, intermediates: &[u8], fin: u8, sink: &mut Sink<'_>) {
        match (intermediates, fin) {
            ([], b'7') => self.save_cursor(),
            ([], b'8') => self.restore_cursor(),
            ([], b'D') => self.line_feed(sink),
            ([], b'E') => {
                self.grid_mut().cursor.x = 0;
                self.line_feed(sink);
            }
            ([], b'M') => self.reverse_line_feed(),
            ([], b'H') => {
                let x = self.grid().cursor.x;
                self.tabs[x] = true;
            }
            ([], b'c') => self.full_reset(sink),
            ([], b'=') => self.modes.app_keypad = true,
            ([], b'>') => self.modes.app_keypad = false,
            ([b'('], set) => self.pen.graphics[0] = set == b'0',
            ([b')'], set) => self.pen.graphics[1] = set == b'0',
            _ => {}
        }
    }

    fn csi(&mut self, csi: &Csi, sink: &mut Sink<'_>) {
        match (csi.private, csi.intermediates()) {
            (0, []) => self.plain_csi(csi, sink),
            (b'?', []) if matches!(csi.fin, b'h' | b'l') => {
                for &mode in csi.params() {
                    self.private_mode(mode, csi.fin == b'h');
                }
            }
            (0, [b'!']) if csi.fin == b'p' => self.soft_reset(),
            _ => {}
        }
    }

    fn private_mode(&mut self, mode: u16, on: bool) {
        match mode {
            1 => self.modes.app_cursor = on,
            7 => self.modes.autowrap = on,
            25 => self.modes.cursor_visible = on,
            // 47 and 1047 are older forms of 1049; they must keep out of the history just the same.
            47 | 1047 => self.set_alternate(on),
            1048 if on => self.save_cursor(),
            1048 => self.restore_cursor(),
            1049 if on && !self.on_alternate => {
                self.save_cursor();
                self.set_alternate(true);
            }
            1049 if !on && self.on_alternate => {
                self.set_alternate(false);
                self.restore_cursor();
            }
            1000 => self.modes.mouse_click = on,
            1002 => self.modes.mouse_drag = on,
            1006 => self.modes.mouse_sgr = on,
            2004 => self.modes.bracketed_paste = on,
            _ => {}
        }
    }

    fn reply(&mut self, text: &str) {
        if self.replies.len() + text.len() <= MAX_REPLY_BYTES {
            self.replies.extend_from_slice(text.as_bytes());
        }
    }

    fn clear_history(&mut self, sink: &mut Sink<'_>) {
        // What is still on the screen is no longer in the history.
        for line in &mut self.primary.lines {
            line.saved = false;
        }
        sink(Event::Clear);
    }

    fn erase_display(&mut self, how: u16, sink: &mut Sink<'_>) {
        let home = (self.grid().cursor.x, self.grid().cursor.y) == (0, 0);
        if !self.on_alternate && (how == 2 || (how == 0 && home)) {
            self.release_restored(sink);
        }
        let blank = self.blank();
        let grid = self.grid_mut();
        let (x, y, cols, rows) = (grid.cursor.x, grid.cursor.y, grid.cols, grid.rows());
        match how {
            0 => {
                grid.erase(y, x, cols, blank);
                grid.erase_lines(y + 1, rows, blank);
            }
            1 => {
                grid.erase_lines(0, y, blank);
                grid.erase(y, 0, x + 1, blank);
            }
            // Only the screen, as in xterm: `clear -x` and Ctrl+L keep the history, `clear` also sends 3 J.
            2 => grid.erase_lines(0, rows, blank),
            3 => self.clear_history(sink),
            _ => {}
        }
    }

    fn plain_csi(&mut self, csi: &Csi, sink: &mut Sink<'_>) {
        let n = usize::from(csi.get(0, 1));
        let first = csi.params().first().copied().unwrap_or(0);
        let blank = self.blank();
        let grid = self.grid_mut();
        let (x, y, cols, rows) = (grid.cursor.x, grid.cursor.y, grid.cols, grid.rows());
        // Vertical moves stop at the margin of the scroll region when they start inside it.
        let up_stop = if y >= grid.top { grid.top } else { 0 };
        let down_stop = if y <= grid.bottom { grid.bottom } else { rows - 1 };
        match csi.fin {
            b'A' => grid.move_to(x, y.saturating_sub(n).max(up_stop)),
            b'B' => grid.move_to(x, (y + n).min(down_stop)),
            b'e' => grid.move_to(x, y + n),
            b'C' | b'a' => grid.move_to(x + n, y),
            b'D' => grid.move_to(x.saturating_sub(n), y),
            b'E' => grid.move_to(0, (y + n).min(down_stop)),
            b'F' => grid.move_to(0, y.saturating_sub(n).max(up_stop)),
            b'G' | b'`' => grid.move_to(n - 1, y),
            b'd' => grid.move_to(x, n - 1),
            b'H' | b'f' => grid.move_to(usize::from(csi.get(1, 1)) - 1, n - 1),
            b'J' => self.erase_display(first, sink),
            b'K' => match first {
                0 => grid.erase(y, x, cols, blank),
                1 => grid.erase(y, 0, x + 1, blank),
                2 => grid.erase(y, 0, cols, blank),
                _ => {}
            },
            b'X' => grid.erase(y, x, x + n, blank),
            b'@' => grid.insert_cells(n, blank),
            b'P' => grid.delete_cells(n, blank),
            b'L' => grid.insert_lines(n, blank),
            b'M' => grid.delete_lines(n, blank),
            b'S' => self.scroll_up(n, sink),
            b'T' if csi.params().len() <= 1 => grid.scroll_down(n, blank),
            b'r' => {
                let top = n - 1;
                let bottom = usize::from(csi.get(1, rows as u16)).min(rows) - 1;
                if top < bottom {
                    (grid.top, grid.bottom) = (top, bottom);
                    grid.move_to(0, 0);
                }
            }
            b'I' => self.tab_forward(n),
            b'Z' => self.tab_backward(n),
            b'g' if first == 0 => self.tabs[x] = false,
            b'g' if first == 3 => self.tabs.fill(false),
            // REP. A program repeats a character within a line, so one line is the most it gets.
            b'b' => {
                if let Some(c) = self.last_printed {
                    for _ in 0..n.min(cols) {
                        self.print(c, sink);
                    }
                }
            }
            b'm' => sgr(&mut self.pen.style, csi),
            b'h' | b'l' if csi.params().contains(&4) => self.modes.insert = csi.fin == b'h',
            b's' if csi.params().is_empty() => self.save_cursor(),
            b'u' if csi.params().is_empty() => self.restore_cursor(),
            b'n' if first == 5 => self.reply("\x1b[0n"),
            b'n' if first == 6 => self.reply(&format!("\x1b[{};{}R", y + 1, x + 1)),
            // A VT220 with colour.
            b'c' if first == 0 => self.reply("\x1b[?62;22c"),
            _ => {}
        }
    }

    /// Titles and directories are only ever stored; nothing reads them back to the program.
    fn osc(&mut self, text: &[u8]) {
        let Some(split) = text.iter().position(|&b| b == b';') else { return };
        let (command, value) = (&text[..split], &text[split + 1..]);
        match command {
            b"0" | b"2" => self.set_title(&String::from_utf8_lossy(value)),
            b"7" => {
                if let Some(dir) = file_url_path(value) {
                    self.osc7_dir = Some(dir);
                }
            }
            _ => {}
        }
    }
}

/// The path of `file://host/path`, percent escapes decoded. Paths with control bytes are refused.
fn file_url_path(url: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let rest = url.strip_prefix(b"file://")?;
    let path = &rest[rest.iter().position(|&b| b == b'/')?..];
    let hex = |b: u8| char::from(b).to_digit(16);
    let mut out = Vec::with_capacity(path.len());
    let mut i = 0;
    while i < path.len() {
        let escaped = match path.get(i..i + 3) {
            Some(&[b'%', high, low]) => hex(high).zip(hex(low)).map(|(h, l)| (h * 16 + l) as u8),
            _ => None,
        };
        out.push(escaped.unwrap_or(path[i]));
        i += if escaped.is_some() { 3 } else { 1 };
    }
    let clean = !out.iter().any(|&b| b < 0x20 || b == 0x7F);
    clean.then(|| PathBuf::from(std::ffi::OsString::from_vec(out)))
}

fn sgr(style: &mut Style, csi: &Csi) {
    let params = csi.params();
    if params.is_empty() {
        *style = Style::default();
    }
    let byte = |v: u16| v.min(255) as u8;
    let mut i = 0;
    while i < params.len() {
        // A parameter and the ':' sub-parameters that belong to it.
        let mut end = i + 1;
        while csi.is_sub(end) {
            end += 1;
        }
        let (code, subs) = (params[i], &params[i + 1..end]);
        i = end;
        let mut set = 0;
        let mut clear = 0;
        match code {
            0 => *style = Style::default(),
            1 => set = grid::BOLD,
            2 => set = grid::DIM,
            3 => set = grid::ITALIC,
            4 if subs.first() == Some(&0) => clear = grid::UNDERLINE,
            4 | 21 => set = grid::UNDERLINE,
            5 | 6 => set = grid::BLINK,
            7 => set = grid::REVERSE,
            8 => set = grid::HIDDEN,
            9 => set = grid::STRIKE,
            22 => clear = grid::BOLD | grid::DIM,
            23 => clear = grid::ITALIC,
            24 => clear = grid::UNDERLINE,
            25 => clear = grid::BLINK,
            27 => clear = grid::REVERSE,
            28 => clear = grid::HIDDEN,
            29 => clear = grid::STRIKE,
            30..=37 => style.fg = Color::Index(byte(code - 30)),
            39 => style.fg = Color::Default,
            40..=47 => style.bg = Color::Index(byte(code - 40)),
            49 => style.bg = Color::Default,
            90..=97 => style.fg = Color::Index(byte(code - 90 + 8)),
            100..=107 => style.bg = Color::Index(byte(code - 100 + 8)),
            38 | 48 | 58 => {
                // 38:5:n, 38:2:r:g:b, 38:2::r:g:b, or the same spread over ';' parameters.
                let color = if subs.is_empty() {
                    let (used, color) = match params.get(i..) {
                        Some(&[5, n, ..]) => (2, Color::Index(byte(n))),
                        Some(&[2, r, g, b, ..]) => (4, Color::Rgb(byte(r), byte(g), byte(b))),
                        // Cut short: what is left cannot be told apart from other attributes.
                        _ => (params.len(), Color::Default),
                    };
                    i += used;
                    (i <= params.len()).then_some(color)
                } else {
                    match *subs {
                        [5, n, ..] => Some(Color::Index(byte(n))),
                        [2, r, g, b] | [2, _, r, g, b, ..] => Some(Color::Rgb(byte(r), byte(g), byte(b))),
                        _ => None,
                    }
                };
                match (code, color) {
                    (38, Some(color)) => style.fg = color,
                    (48, Some(color)) => style.bg = color,
                    // 58 is the underline colour: read so its numbers are not taken for attributes.
                    _ => {}
                }
            }
            _ => {}
        }
        style.attrs = (style.attrs | set) & !clear;
    }
}

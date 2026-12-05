//! The server of one session. It owns the session's pseudo-terminals, follows what their programs print, writes
//! it down, and shows it to whichever client is attached. It is started by the first client and lives until its
//! last pane is gone, it is killed, or it is told to end.
//!
//! A shell that ends takes its pane off the screen at once, but not yet off the disk: at power off the shells are
//! hung up at about the time the server is told to end, in no certain order, and every pane must come back. So for
//! `GRACE` after a pane's program ended the saved layout is left as it was.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::layout::{Axis, Dir, Geometry, Node, Rect};
use crate::pane::{self, Pane, Program, Saver};
use crate::proto::{self, PaneView, Size, ToClient, ToServer, View, Wire, Wish};
use crate::pty::{self, Pty};
use crate::runtime;
use crate::scrollback::Scrollback;
use crate::search;
use crate::store::{self, Layout, Saved, Session, SessionLayout, MAX_PANES};
use crate::vt::grid::{Cell, Row, SPACER};
use crate::vt::term::{Event, Term, MAX_COLS, MAX_ROWS, MIN_COLS};

/// How long after a pane's program ended the pane stays in the saved layout.
pub const GRACE: Duration = Duration::from_secs(2);
/// A view is sent at most this often, and only once the one before has left.
const VIEW_EVERY: Duration = Duration::from_millis(10);
const MESSAGE_FOR: Duration = Duration::from_secs(3);
/// Input waiting for a program that does not read it. More than this is dropped, and the user is told.
const MAX_PENDING_INPUT: usize = 4 << 20;
const MAX_CLIENTS: usize = 16;
/// The most text handed back for one selection.
const MAX_COPY: usize = 4 << 20;
/// How long the last words to the clients may take when the server ends.
const GOODBYE: Duration = Duration::from_millis(500);

pub struct Options {
    pub name: String,
    pub size: Size,
    pub persist: bool,
    /// The session ends when the client that shows it goes and none takes its place.
    pub tied: bool,
    /// Runs in the focused pane in place of a shell; empty for a shell.
    pub command: Vec<OsString>,
}

/// A pane that is on the screen.
struct Live {
    pane: Pane,
    pty: Pty,
    child: Child,
    /// When the program was seen to have ended; its last output is still read for a moment.
    ended: Option<Instant>,
    /// Bytes on their way to the program.
    input: Vec<u8>,
    history: Scrollback,
    /// How many rows back the pane is scrolled.
    scroll: usize,
}

/// Keeps the history in memory in step with what the pane says.
fn remember<'a>(history: &'a mut Scrollback, scroll: &'a mut usize) -> impl FnMut(Event<'_>) + 'a {
    move |event| match event {
        Event::Row(row) => {
            history.push(row);
            // What is being looked at stays where it is.
            if *scroll > 0 {
                *scroll = (*scroll + 1).min(history.len());
            }
        }
        Event::Clear => {
            history.clear();
            *scroll = 0;
        }
    }
}

impl Live {
    fn output(&mut self, bytes: &[u8]) {
        self.pane.output(bytes, &mut remember(&mut self.history, &mut self.scroll));
        // The pane is the terminal here, so it answers what the program asks.
        let replies = self.pane.term.take_replies();
        if self.input.len() + replies.len() <= MAX_PENDING_INPUT {
            self.input.extend_from_slice(&replies);
        }
    }

    /// Shows a line from feet itself among the program's output.
    fn say(&mut self, lines: &[String]) {
        let mut bytes = Vec::new();
        for line in lines {
            bytes.extend_from_slice(format!("\r\n\x1b[31m{line}\x1b[0m").as_bytes());
        }
        bytes.extend_from_slice(b"\r\n");
        self.pane.term.feed(&bytes, &mut remember(&mut self.history, &mut self.scroll));
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let grid = self.pane.term.grid();
        if (grid.cols, grid.rows()) != (cols.into(), rows.into()) {
            if grid.cols != usize::from(cols) {
                // First the rows that are there, so that those leaving the screen now join them at the same width.
                self.history.reflow(cols.into());
                self.scroll = self.scroll.min(self.history.len());
            }
            self.pane.reflow(cols, rows, &mut remember(&mut self.history, &mut self.scroll));
            // A program that cannot be told keeps the old size; there is nothing else to do about it.
            let _ = self.pty.resize(cols, rows);
        }
    }

    /// The rows of the pane as they are to be shown, cut to its width.
    fn rows(&self) -> impl Iterator<Item = Row> + '_ {
        let grid = self.pane.term.grid();
        let top = self.history.len() - self.shown_scroll();
        (top..top + grid.rows()).map(move |i| {
            let mut row = match i.checked_sub(self.history.len()) {
                Some(y) => grid.lines[y].clone(),
                None => self.history.row(i).unwrap_or_default(),
            };
            cut(&mut row, grid.cols);
            row
        })
    }

    fn shown_scroll(&self) -> usize {
        match self.pane.term.on_alternate() {
            true => 0,
            false => self.scroll.min(self.history.len()),
        }
    }

    /// The number of the first row shown.
    fn top(&self) -> u64 {
        self.history.first() + (self.history.len() - self.shown_scroll()) as u64
    }

    /// The row with this number, in the history or on the screen.
    fn line(&self, number: u64) -> Option<Row> {
        let grid = self.pane.term.grid();
        let index = usize::try_from(number.checked_sub(self.history.first())?).ok()?;
        let mut row = match index.checked_sub(self.history.len()) {
            Some(y) => grid.lines.get(y)?.clone(),
            None => self.history.row(index)?,
        };
        cut(&mut row, grid.cols);
        Some(row)
    }

    /// The lines of text on the screen, or from the oldest row of the history on.
    fn lines(&self, history: bool) -> Vec<String> {
        let rows = self.history.len() + self.pane.term.grid().rows();
        let from = if history { 0 } else { self.history.len() };
        search::lines((from..rows).filter_map(|i| self.line(self.history.first() + i as u64)))
    }

    /// The rows of the screen, or from the oldest row of the history on, each as it is, with its colours.
    fn rows_with_colours(&self, history: bool) -> Vec<String> {
        let rows = self.history.len() + self.pane.term.grid().rows();
        let from = if history { 0 } else { self.history.len() };
        let shown = |row: Row| {
            let mut bytes = Vec::new();
            row.render(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        };
        (from..rows).filter_map(|i| self.line(self.history.first() + i as u64)).map(shown).collect()
    }

    /// The text from one cell to another, both included. A row that goes on in the next gets no line break.
    fn text_between(&self, from: (u64, u16), to: (u64, u16)) -> String {
        let (from, to) = (from.min(to), from.max(to));
        let rows = self.history.len() + self.pane.term.grid().rows();
        let first = from.0.max(self.history.first());
        let last = to.0.min(self.history.first() + rows as u64 - 1);
        let mut text = String::new();
        for number in first..=last {
            let Some(row) = self.line(number) else { break };
            let mut end = row.cells.len();
            if row.wraps && self.line(number + 1).is_some_and(|next| row.filled(&next)) {
                end -= 1;
            }
            // Past the last character of a line that ends there, there is nothing to take.
            let written = row.cells.iter().rposition(|c| c.ch != ' ' || c.marks.is_some()).map_or(0, |i| i + 1);
            let mut ends_the_line = !row.wraps;
            if number == to.0 && usize::from(to.1) + 1 < end {
                end = usize::from(to.1) + 1;
                ends_the_line &= end >= written;
            }
            if ends_the_line {
                end = end.min(written);
            }
            let mut start = if number == from.0 { usize::from(from.1).min(end) } else { 0 };
            // Half of a wide character selects it.
            if start > 0 && row.cells.get(start).is_some_and(|c| c.ch == SPACER) {
                start -= 1;
            }
            for cell in row.cells[start..end].iter().filter(|c| c.ch != SPACER) {
                text.push(cell.ch);
                text.push_str(cell.marks.as_deref().unwrap_or(""));
            }
            if number < last && !row.wraps {
                text.push('\n');
            }
            if text.len() > MAX_COPY {
                break;
            }
        }
        text
    }
}

/// Pasted text as the program is given it. Line breaks become the Enter key's byte. A program that asked for
/// bracketed paste gets it between the two marks, and the text cannot hold the one that ends it.
fn pasted(bytes: &[u8], bracketed: bool) -> Vec<u8> {
    const END: &[u8] = b"\x1b[201~";
    let mut out: Vec<u8> = if bracketed { b"\x1b[200~".to_vec() } else { Vec::new() };
    let from = out.len();
    for (i, &byte) in bytes.iter().enumerate() {
        match byte {
            b'\n' if i > 0 && bytes[i - 1] == b'\r' => {}
            b'\n' => out.push(b'\r'),
            _ => out.push(byte),
        }
        // Looked for as the text grows, so that taking one out cannot leave another behind.
        if bracketed && out.len() >= from + END.len() && out.ends_with(END) {
            out.truncate(out.len() - END.len());
        }
    }
    if bracketed {
        out.extend_from_slice(END);
    }
    out
}

fn cut(row: &mut Row, cols: usize) {
    // A wide character cut in half is not shown.
    if row.cells.get(cols).is_some_and(|c| c.ch == SPACER) {
        row.cells[cols - 1] = Cell::blank(row.cells[cols - 1].style);
    }
    row.cells.truncate(cols);
}

struct Client {
    id: u64,
    wire: Wire,
    /// What its hello named. Nothing is taken from it before.
    version: Option<u32>,
    /// Nothing more is read; the connection closes once everything is sent.
    leaving: bool,
    gone: bool,
}

impl Client {
    fn bye(&mut self, message: &str, code: u8) {
        self.wire.tell_client(&ToClient::Bye { message: message.into(), code });
        self.leaving = true;
    }
}

/// What the attached client has been sent, so that only what changed goes again.
#[derive(Default)]
struct Shown {
    panes: Vec<(u32, Rect)>,
    rows: BTreeMap<u32, Vec<Vec<u8>>>,
}

struct Server {
    name: String,
    config: Config,
    session: Option<Session>,
    tree: Node,
    focus: u32,
    /// Panes in the order they were focused, the latest last.
    recent: Vec<u32>,
    next_id: u32,
    panes: BTreeMap<u32, Live>,
    /// Panes whose program has ended and that are still in the saved layout, until `commit_at`.
    closing: Vec<(u32, Pane)>,
    commit_at: Option<Instant>,
    /// The last pane, once its program has ended: the session is over.
    last: Option<(u32, Pane)>,
    /// Programs that are no longer shown and not yet reaped.
    ended: Vec<Child>,
    size: Size,
    clients: Vec<Client>,
    next_client: u64,
    /// The client that shows the session.
    viewer: Option<u64>,
    tied: bool,
    /// A client has shown the session at some time.
    shown_once: bool,
    shown: Shown,
    stale: bool,
    last_view: Instant,
    message: Option<(String, Instant)>,
    done: bool,
}

fn pane_env(name: &str, id: u32) -> [(&'static str, String); 2] {
    [("FEET_SESSION", name.to_string()), ("FEET_PANE", id.to_string())]
}

/// Columns and rows of a pane that has this much room.
fn grid_size(rect: Rect, size: Size) -> (u16, u16) {
    let cols = ((rect.w / size.cell_w) as usize).clamp(MIN_COLS, MAX_COLS);
    let rows = ((rect.h / size.cell_h) as usize).clamp(1, MAX_ROWS);
    (cols as u16, rows as u16)
}

fn least(size: Size) -> (u32, u32) {
    (MIN_COLS as u32 * size.cell_w, size.cell_h)
}

fn geometry(tree: &Node, size: Size) -> Geometry {
    tree.geometry(Rect { x: 0, y: 0, w: size.width, h: size.height }, least(size))
}

impl Server {
    /// Opens the session: starts a program for each of its panes and brings back what was saved of them.
    fn open(options: Options, config: Config) -> io::Result<Server> {
        let name = options.name;
        let mut session = match options.persist {
            true => Some(Session::open(&store::root()?, &name)?),
            false => None,
        };
        let saved = match &mut session {
            Some(session) => {
                session.set_limits(config.history_rows, config.history_bytes);
                session.layout()?
            }
            None => None,
        };
        let restoring = saved.is_some();
        let layout = saved.unwrap_or_else(|| SessionLayout::single(0, Layout::default()));
        let size = options.size.clamped();
        let placed = geometry(&layout.root, size);

        // All of them start before anything saved is changed: a command that cannot run leaves the session as it
        // was.
        let shell = pane::shell(config.shell.as_deref());
        let mut started = Vec::new();
        for (id, rect) in &placed.panes {
            let command: &[OsString] = if *id == layout.focus { &options.command } else { &[] };
            // A restored pane with no directory on record gets $HOME: the empty path cannot be entered.
            let dir = layout.panes.get(id).and_then(|p| p.dir.clone());
            let wanted = dir.or_else(|| restoring.then(PathBuf::new));
            let (cols, rows) = grid_size(*rect, size);
            let program = Program { command, shell: &shell, env: &pane_env(&name, *id) };
            started.push((*id, cols, rows, program.start(wanted.as_deref(), cols, rows)?));
        }

        let mut server = Server {
            name,
            config,
            session,
            tree: layout.root,
            focus: layout.focus,
            recent: vec![layout.focus],
            next_id: layout.next_id,
            panes: BTreeMap::new(),
            closing: Vec::new(),
            commit_at: None,
            last: None,
            ended: Vec::new(),
            size,
            clients: Vec::new(),
            next_client: 0,
            viewer: None,
            tied: options.tied,
            shown_once: false,
            shown: Shown::default(),
            stale: false,
            last_view: Instant::now(),
            message: None,
            done: false,
        };
        for (id, cols, rows, (pty, child, dir)) in started {
            let (store, saved) = match &server.session {
                Some(session) => {
                    let (store, saved) = session.pane(id)?;
                    (Some(store), saved)
                }
                None => (None, Saved::default()),
            };
            let info = layout.panes.get(&id).filter(|_| restoring);
            let live = server.live(cols, rows, pty, child, dir, store, saved, info);
            server.panes.insert(id, live);
        }
        server.write_layout();
        Ok(server)
    }

    /// A pane on the screen, showing what was saved of it.
    #[allow(clippy::too_many_arguments)]
    fn live(
        &self,
        cols: u16,
        rows: u16,
        pty: Pty,
        child: Child,
        dir: PathBuf,
        store: Option<store::Store>,
        mut saved: Saved,
        info: Option<&Layout>,
    ) -> Live {
        let restoring = info.is_some() || pane::has_content(&saved);
        // Only its being there matters from here on, and it can be large.
        drop(std::mem::take(&mut saved.history));
        let mut live = Live {
            pane: Pane::new(Term::new(cols.into(), rows.into()), Saver::new(store), dir),
            pty,
            child,
            ended: None,
            input: Vec::new(),
            history: Scrollback::new(self.config.history_rows, self.config.history_bytes),
            scroll: 0,
        };
        if let Some(info) = info {
            live.pane.term.set_title(&info.title);
        }
        if restoring {
            let records = pane::restore(&mut live.pane.saver, saved.screen);
            let shown = pane::replay(&records, cols.into());
            let (history, scroll) = (&mut live.history, &mut live.scroll);
            live.pane.term.feed(&shown, &mut remember(history, scroll));
            live.pane.term.take_replies();
            live.pane.term.mark_saved_above_cursor();
        }
        live
    }

    fn session_layout(&self) -> SessionLayout {
        let panes = self.panes.iter().map(|(&id, live)| (id, live.pane.layout()));
        let last = self.last.iter().map(|(id, pane)| (*id, pane.layout()));
        let panes = panes.chain(last).collect();
        SessionLayout { root: self.tree.clone(), focus: self.focus, next_id: self.next_id, panes }
    }

    /// Writes the layout, unless it has to stay as it was for now.
    fn write_layout(&mut self) {
        if !self.closing.is_empty() {
            return;
        }
        let layout = self.session_layout();
        if let Some(Err(error)) = self.session.as_mut().map(|s| s.write_layout(&layout)) {
            self.tell(format!("feet: the layout is not saved: {error}"));
        }
    }

    /// Takes the panes whose programs have ended out of what is saved.
    fn commit(&mut self) {
        self.commit_at = None;
        if self.closing.is_empty() {
            return;
        }
        let gone: Vec<u32> = std::mem::take(&mut self.closing).into_iter().map(|(id, _)| id).collect();
        self.write_layout();
        self.forget(&gone);
    }

    fn forget(&mut self, gone: &[u32]) {
        for &id in gone {
            if let Some(Err(error)) = self.session.as_mut().map(|s| s.remove_pane(id)) {
                self.tell(format!("feet: a closed pane is still on disk: {error}"));
            }
        }
    }

    fn tell(&mut self, message: String) {
        self.message = Some((message, Instant::now()));
        self.stale = true;
    }

    fn viewer(&mut self) -> Option<&mut Client> {
        let id = self.viewer?;
        self.clients.iter_mut().find(|c| c.id == id)
    }

    fn focus_on(&mut self, id: u32) {
        if self.panes.contains_key(&id) {
            self.focus = id;
            self.recent.retain(|&r| r != id);
            self.recent.push(id);
            self.stale = true;
        }
    }

    fn resize_panes(&mut self) {
        for (id, rect) in geometry(&self.tree, self.size).panes {
            let (cols, rows) = grid_size(rect, self.size);
            if let Some(live) = self.panes.get_mut(&id) {
                live.resize(cols, rows);
            }
        }
        self.stale = true;
    }

    /// Splits the pane `at` and focuses the new one, whose number it returns. The error is why there is none.
    fn split(&mut self, at: u32, axis: Axis) -> Result<u32, String> {
        let id = self.next_id;
        let mut tree = self.tree.clone();
        tree.insert(at, axis, id);
        let placed = geometry(&tree, self.size);
        let (min_w, min_h) = least(self.size);
        if placed.panes.iter().any(|(_, r)| r.w < min_w || r.h < min_h) {
            return Err("too small to split".into());
        }
        if self.panes.len() >= MAX_PANES {
            return Err(format!("a session holds {MAX_PANES} panes"));
        }
        let (Some(rect), Some(from)) = (placed.pane(id), self.panes.get_mut(&at)) else {
            return Err(format!("no pane {at}"));
        };
        from.pane.follow_dir(&from.pty);
        let dir = from.pane.dir.clone();
        let (cols, rows) = grid_size(rect, self.size);
        let shell = pane::shell(self.config.shell.as_deref());
        let program = Program { command: &[], shell: &shell, env: &pane_env(&self.name, id) };
        let (pty, child, dir) = program.start(Some(&dir), cols, rows).map_err(|e| e.to_string())?;
        // The user is here and has changed the layout: what waited is taken as meant.
        self.commit();
        // Nothing left over under this number may show up in the new pane.
        let store = self.session.as_mut().map(|s| s.remove_pane(id).and_then(|()| s.pane(id)));
        let store = match store.transpose() {
            Ok(opened) => opened.map(|(store, _)| store),
            Err(error) => {
                self.tell(format!("feet: the new pane is not saved: {error}"));
                None
            }
        };
        let live = self.live(cols, rows, pty, child, dir, store, Saved::default(), None);
        self.panes.insert(id, live);
        self.tree = tree;
        self.next_id += 1;
        self.focus_on(id);
        self.resize_panes();
        self.write_layout();
        Ok(id)
    }

    /// Takes a pane that is not the only one off the screen. Focus goes to the neighbour used last.
    fn take_out(&mut self, id: u32) -> Option<Live> {
        let neighbours = self.tree.remove(id)?;
        let live = self.panes.remove(&id)?;
        self.recent.retain(|&r| r != id);
        if self.focus == id {
            let used = neighbours.iter().copied().max_by_key(|&n| self.recent.iter().rposition(|&r| r == n));
            self.focus_on(used.unwrap_or(self.focus));
        }
        self.resize_panes();
        Some(live)
    }

    /// The program of a pane has ended.
    fn program_ended(&mut self, id: u32) {
        // The disk gets the layout with this pane in it before the layout stops changing.
        self.write_layout();
        let Some(live) = self.panes.get_mut(&id) else { return };
        live.pane.save();
        if self.panes.len() > 1 {
            let Some(live) = self.take_out(id) else { return };
            self.ended.push(live.child);
            self.closing.push((id, live.pane));
        } else if let Some(live) = self.panes.remove(&id) {
            self.ended.push(live.child);
            self.last = Some((id, live.pane));
            if let Some(viewer) = self.viewer() {
                viewer.bye("the session ended", 0);
            }
            self.viewer = None;
        }
        if !self.closing.is_empty() {
            self.commit_at = Some(Instant::now() + GRACE);
        }
    }

    /// The user closes a pane. The only pane closes the session; its history stays.
    fn close(&mut self, id: u32) {
        if self.panes.len() == 1 {
            self.commit();
            self.end("the session ended", 0);
            return;
        }
        self.commit();
        let Some(live) = self.take_out(id) else { return };
        self.ended.push(live.child);
        drop((live.pane, live.pty));
        self.write_layout();
        self.forget(&[id]);
    }

    /// Writes everything down and ends. The saved layout stays as it is when panes are still waiting to leave it.
    fn end(&mut self, message: &str, code: u8) {
        for live in self.panes.values_mut() {
            if matches!(live.child.try_wait(), Ok(None)) {
                live.pane.follow_dir(&live.pty);
            }
            live.pane.save();
        }
        self.write_layout();
        if let Some(viewer) = self.viewer() {
            viewer.bye(message, code);
        }
        self.viewer = None;
        self.done = true;
    }

    /// Passes bytes on to the program of a pane. False when too much is waiting for it already.
    fn input_to(&mut self, id: u32, bytes: &[u8]) -> bool {
        let Some(live) = self.panes.get_mut(&id) else { return true };
        if live.scroll != 0 {
            live.scroll = 0;
            self.stale = true;
        }
        let room = live.input.len() + bytes.len() <= MAX_PENDING_INPUT;
        if room {
            live.input.extend_from_slice(bytes);
        }
        room
    }

    fn input(&mut self, bytes: &[u8]) {
        if !self.input_to(self.focus, bytes) {
            self.tell("feet: input dropped, the program is not reading it".into());
        }
    }

    fn paste(&mut self, bytes: &[u8]) {
        let Some(live) = self.panes.get(&self.focus) else { return };
        let bytes = pasted(bytes, live.pane.term.modes().bracketed_paste);
        self.input(&bytes);
    }

    fn drag(&mut self, split: u32, pos: u32) {
        let area = Rect { x: 0, y: 0, w: self.size.width, h: self.size.height };
        if self.tree.drag(split, pos, area, least(self.size)) {
            self.commit();
            self.resize_panes();
            self.write_layout();
        }
    }

    fn scroll(&mut self, id: u32, to: impl FnOnce(usize) -> usize) {
        let Some(live) = self.panes.get_mut(&id) else { return };
        if !live.pane.term.on_alternate() {
            live.scroll = to(live.scroll).min(live.history.len());
            self.stale = true;
        }
    }

    fn move_focus(&mut self, dir: Dir) {
        if let Some(id) = geometry(&self.tree, self.size).neighbour(self.focus, dir, &self.recent) {
            self.focus_on(id);
            self.write_layout();
        }
    }

    fn nudge(&mut self, dir: Dir) {
        let step = match dir.axis() {
            Axis::SideBySide => i64::from(self.size.cell_w),
            Axis::Stacked => i64::from(self.size.cell_h),
        };
        let step = if matches!(dir, Dir::Left | Dir::Up) { -step } else { step };
        let area = Rect { x: 0, y: 0, w: self.size.width, h: self.size.height };
        if self.tree.nudge(self.focus, dir.axis(), step, area, least(self.size)) {
            self.commit();
            self.resize_panes();
            self.write_layout();
        }
    }

    /// One line a pane, in the order they lie on the screen.
    fn list_panes(&mut self) -> String {
        let mut listed = String::new();
        for id in self.tree.panes() {
            let Some(live) = self.panes.get_mut(&id) else { continue };
            live.pane.follow_dir(&live.pty);
            let grid = live.pane.term.grid();
            let mark = if id == self.focus { "*" } else { "-" };
            // A directory or a title with a tab or a line break must not pass for more panes.
            let plain = |text: &str| text.replace(char::is_control, "?");
            let dir = plain(&live.pane.dir.to_string_lossy());
            let (cols, rows, title) = (grid.cols, grid.rows(), plain(live.pane.term.title()));
            listed.push_str(&format!("{id}\t{mark}\t{cols}x{rows}\t{dir}\t{title}\n"));
        }
        listed
    }

    /// Does what the command line asks, about `pane` or the focused one. The error is why it was not done.
    fn control(&mut self, pane: Option<u32>, wish: Wish) -> Result<String, String> {
        let id = pane.unwrap_or(self.focus);
        let Some(live) = self.panes.get(&id) else { return Err(format!("no pane {id}")) };
        match wish {
            Wish::Panes => return Ok(self.list_panes()),
            Wish::Split(axis) => return self.split(id, axis).map(|new| format!("{new}\n")),
            Wish::Close => self.close(id),
            Wish::Focus => {
                self.focus_on(id);
                self.write_layout();
            }
            Wish::Send(bytes) => {
                if !self.input_to(id, &bytes) {
                    return Err("the program in the pane is not reading its input".into());
                }
            }
            Wish::Capture { history, ansi } => {
                let mut lines = if ansi { live.rows_with_colours(history) } else { live.lines(history) };
                let written = lines.iter().rposition(|l| !l.is_empty()).map_or(0, |last| last + 1);
                lines.truncate(written);
                // When it is too much, the newest is what is kept.
                let mut size = 0;
                let fits = |line: &&String| {
                    size += line.len() + 1;
                    size <= MAX_COPY
                };
                let kept = lines.iter().rev().take_while(fits).count();
                return Ok(lines[lines.len() - kept..].iter().map(|l| format!("{l}\n")).collect());
            }
            Wish::Search(query) => {
                let mut found = String::new();
                for id in self.tree.panes() {
                    let Some(live) = self.panes.get(&id) else { continue };
                    search::matches(&mut found, &query, &self.name, id, &live.lines(true));
                }
                return Ok(found);
            }
            Wish::Resize { cols, rows } => {
                if self.viewer.is_some() {
                    return Err("a window or terminal that shows the session sets its size".into());
                }
                let (cell_w, cell_h) = (self.size.cell_w, self.size.cell_h);
                let (width, height) = (u32::from(cols) * cell_w, u32::from(rows) * cell_h);
                self.size = Size { width, height, cell_w, cell_h }.clamped();
                self.resize_panes();
            }
            Wish::Cursor => {
                let term = &live.pane.term;
                let cursor = term.grid().cursor;
                let seen = if term.modes().cursor_visible { "shown" } else { "hidden" };
                return Ok(format!("{} {} {seen}\n", cursor.x, cursor.y));
            }
        }
        Ok(String::new())
    }

    fn handle(&mut self, id: u64, message: ToServer) {
        let attached = self.viewer == Some(id);
        let Some(client) = self.clients.iter_mut().find(|c| c.id == id) else { return };
        if client.leaving {
            return;
        }
        match message {
            ToServer::Hello(version) => client.version = Some(version),
            _ if client.version.is_none() => client.gone = true,
            // A client of another version can still end the server, and nothing else.
            _ if message != ToServer::Kill && client.version != Some(proto::VERSION) => {
                let text = format!(
                    "the server of session {0:?} is another version of feet; `feet kill {0}` ends it",
                    self.name
                );
                client.bye(&text, 1);
            }
            ToServer::Attach { size, no_persist } => {
                if no_persist && self.session.is_some() {
                    let text = format!(
                        "session {:?} is running and is being saved; --no-persist cannot change that",
                        self.name
                    );
                    return client.bye(&text, 1);
                }
                if let Some(old) = self.viewer().filter(|c| c.id != id) {
                    old.bye("detached: the session was attached elsewhere", 0);
                }
                self.viewer = Some(id);
                self.shown_once = true;
                self.shown = Shown::default();
                self.size = size.clamped();
                self.resize_panes();
            }
            ToServer::Kill => {
                client.wire.tell_client(&ToClient::Reply { ok: true, text: String::new() });
                self.commit();
                self.end("the session was killed", 0);
            }
            ToServer::Control { pane, wish } => {
                let (ok, text) = match self.control(pane, wish) {
                    Ok(text) => (true, text),
                    Err(why) => (false, why),
                };
                if let Some(client) = self.clients.iter_mut().find(|c| c.id == id) {
                    client.wire.tell_client(&ToClient::Reply { ok, text });
                }
            }
            _ if !attached => client.gone = true,
            ToServer::Resize(size) => {
                self.size = size.clamped();
                self.resize_panes();
            }
            ToServer::Input(bytes) => self.input(&bytes),
            ToServer::Split(axis) => {
                if let Err(why) = self.split(self.focus, axis) {
                    self.tell(format!("feet: {why}"));
                }
            }
            ToServer::Close => self.close(self.focus),
            ToServer::Focus(dir) => self.move_focus(dir),
            ToServer::FocusNext => {
                let order = self.tree.panes();
                let at = order.iter().position(|&p| p == self.focus).unwrap_or(0);
                self.focus_on(order[(at + 1) % order.len()]);
                self.write_layout();
            }
            ToServer::Nudge(dir) => self.nudge(dir),
            ToServer::Scroll(by) => self.scroll(self.focus, |now| now.saturating_add_signed(by as isize)),
            ToServer::ScrollTo(to) => self.scroll(self.focus, |_| to as usize),
            ToServer::ScrollPane { pane, by } => self.scroll(pane, |now| now.saturating_add_signed(by as isize)),
            ToServer::Paste(bytes) => self.paste(&bytes),
            ToServer::FocusPane(pane) => {
                self.focus_on(pane);
                self.write_layout();
            }
            ToServer::Drag { split, pos } => self.drag(split, pos),
            ToServer::Copy { pane, from, to } => {
                let text = self.panes.get(&pane).map_or_else(String::new, |live| live.text_between(from, to));
                client.wire.tell_client(&ToClient::Clipboard(text));
            }
            ToServer::Detach => {
                client.bye("detached", 0);
                self.viewer = None;
            }
        }
    }

    /// The view for the attached client: the panes, and the rows that changed since the last one.
    fn view(&mut self) -> View {
        let placed = geometry(&self.tree, self.size);
        let full = self.shown.panes != placed.panes;
        if full {
            self.shown = Shown { panes: placed.panes.clone(), rows: BTreeMap::new() };
        }
        let (mut panes, mut changed) = (Vec::new(), Vec::new());
        for &(id, rect) in &placed.panes {
            let Some(live) = self.panes.get(&id) else { continue };
            let term = &live.pane.term;
            let (grid, modes) = (term.grid(), term.modes());
            let sent = self.shown.rows.entry(id).or_default();
            sent.resize(grid.rows(), Vec::new());
            for (y, row) in live.rows().enumerate() {
                let data = store::encode_row(&row);
                if full || sent[y] != data {
                    sent[y] = data;
                    changed.push((id, y as u16, row));
                }
            }
            let bits = [
                (modes.app_cursor, proto::APP_CURSOR),
                (modes.app_keypad, proto::APP_KEYPAD),
                (modes.bracketed_paste, proto::BRACKETED_PASTE),
                (modes.mouse_click, proto::MOUSE_CLICK),
                (modes.mouse_drag, proto::MOUSE_DRAG),
                (modes.mouse_sgr, proto::MOUSE_SGR),
                (term.on_alternate(), proto::ALTERNATE),
            ];
            let scroll = live.shown_scroll();
            panes.push(PaneView {
                id,
                rect,
                cols: grid.cols as u16,
                rows: grid.rows() as u16,
                cursor: (grid.cursor.x as u16, grid.cursor.y as u16),
                cursor_visible: modes.cursor_visible && scroll == 0,
                modes: bits.iter().filter(|b| b.0).fold(0, |all, b| all | b.1),
                scroll: scroll as u32,
                history: live.history.len() as u32,
                top: live.top(),
                title: term.title().to_string(),
            });
        }
        let message = self.message.as_ref().map(|(text, _)| text.clone()).unwrap_or_default();
        View { size: self.size, focus: self.focus, panes, borders: placed.borders, full, rows: changed, message }
    }

    /// Sends a view when one is due. Returns how long until one may be.
    fn show(&mut self) -> Option<Duration> {
        if !self.stale || self.viewer().is_none_or(|v| v.wire.waiting() > 0) {
            return None;
        }
        if let Some(wait) = VIEW_EVERY.checked_sub(self.last_view.elapsed()).filter(|w| !w.is_zero()) {
            return Some(wait);
        }
        let view = ToClient::View(self.view());
        if let Some(viewer) = self.viewer() {
            viewer.wire.tell_client(&view);
        }
        self.stale = false;
        self.last_view = Instant::now();
        None
    }

    /// Does what is due and returns how long until the next thing is.
    fn tick(&mut self) -> Duration {
        let mut wait = pane::TICK;
        let mut layout_due = false;
        let mut stopped = Vec::new();
        for (&id, live) in &mut self.panes {
            let (next, due) = live.pane.tick(Some(&live.pty));
            wait = wait.min(next);
            layout_due |= due;
            if let Some(error) = live.pane.saver.error.take() {
                live.say(&pane::saving_stopped(&error, &self.name));
                self.stale = true;
            }
            match live.ended {
                None if matches!(live.child.try_wait(), Ok(Some(_))) => live.ended = Some(Instant::now()),
                Some(at) if at.elapsed() >= pane::LINGER => stopped.push(id),
                _ => {}
            }
            if live.ended.is_some() {
                wait = wait.min(Duration::from_millis(20));
            }
        }
        for id in stopped {
            self.program_ended(id);
        }
        if layout_due {
            self.write_layout();
        }
        match self.commit_at.map(|at| at.saturating_duration_since(Instant::now())) {
            Some(left) if left.is_zero() => self.commit(),
            Some(left) => wait = wait.min(left),
            None => {}
        }
        // A session whose last program ended is over once nothing waits to leave the saved layout.
        if self.last.is_some() && self.commit_at.is_none() {
            self.write_layout();
            self.done = true;
        }
        self.ended.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        if let Some((_, since)) = &self.message {
            match MESSAGE_FOR.checked_sub(since.elapsed()) {
                Some(left) => wait = wait.min(left),
                None => {
                    self.message = None;
                    self.stale = true;
                }
            }
        }
        wait
    }

    fn accept(&mut self, listener: &UnixListener) {
        while let Ok((stream, _)) = listener.accept() {
            // The directory keeps others out already; this holds also where its permissions do not.
            if pty::peer_uid(&stream).ok() != Some(pty::uid()) || self.clients.len() >= MAX_CLIENTS {
                continue;
            }
            if let Ok(wire) = Wire::new(stream, proto::MAX_FROM_CLIENT) {
                self.next_client += 1;
                let id = self.next_client;
                self.clients.push(Client { id, wire, version: None, leaving: false, gone: false });
            }
        }
    }

    fn hear(&mut self, id: u64) {
        let Some(client) = self.clients.iter_mut().find(|c| c.id == id) else { return };
        let mut messages = Vec::new();
        match client.wire.receive() {
            Ok(true) => {}
            _ => client.gone = true,
        }
        loop {
            match client.wire.frame() {
                Ok(Some((kind, payload))) => match ToServer::decode(kind, payload) {
                    Some(message) => messages.push(message),
                    None => client.gone = true,
                },
                Ok(None) => break,
                Err(_) => {
                    client.gone = true;
                    break;
                }
            }
        }
        for message in messages {
            if !self.done {
                self.handle(id, message);
            }
        }
    }

    fn send_and_drop(&mut self) {
        for client in &mut self.clients {
            if client.wire.waiting() > 0 && client.wire.send().is_err() {
                client.gone = true;
            }
            client.gone |= client.leaving && client.wire.waiting() == 0;
        }
        self.clients.retain(|c| !c.gone);
        if self.viewer().is_none() {
            self.viewer = None;
        }
    }

    fn serve(&mut self, listener: UnixListener, socket: &Path) -> io::Result<()> {
        let mut listener = Some(listener);
        let mut buf = vec![0; proto::CHUNK];
        while !self.done {
            if pty::told_to_end() {
                self.end("the server was told to end", 1);
                break;
            }
            let mut wait = self.tick();
            // Once the session is over nobody new is let in.
            if self.last.is_some() && listener.take().is_some() {
                let _ = fs::remove_file(socket);
            }
            if let Some(soon) = self.show() {
                wait = wait.min(soon);
            }
            self.send_and_drop();
            if self.tied && self.shown_once && self.viewer.is_none() && !self.done {
                self.end("the window of the session is gone", 0);
            }
            if self.done {
                break;
            }

            let poll = |fd, events| pty::pollfd { fd, events, revents: 0 };
            let accepting = listener.as_ref().map_or(-1, std::os::fd::AsRawFd::as_raw_fd);
            let mut fds = vec![poll(accepting, pty::POLLIN)];
            let clients: Vec<u64> = self.clients.iter().map(|c| c.id).collect();
            for client in &self.clients {
                let mut events = if client.leaving { 0 } else { pty::POLLIN };
                if client.wire.waiting() > 0 {
                    events |= pty::POLLOUT;
                }
                fds.push(poll(client.wire.fd(), events));
            }
            let panes: Vec<u32> = self.panes.keys().copied().collect();
            for live in self.panes.values() {
                let events = if live.input.is_empty() { pty::POLLIN } else { pty::POLLIN | pty::POLLOUT };
                fds.push(poll(live.pty.fd(), events));
            }
            pty::poll(&mut fds, wait.as_millis() as i32 + 1)?;

            let readable = pty::POLLIN | pty::POLLHUP | pty::POLLERR;
            let (client_fds, pane_fds) = fds[1..].split_at(clients.len());
            // Output first: what a key does must not come before what the program had already said.
            for (&id, fd) in panes.iter().zip(pane_fds) {
                let Some(live) = self.panes.get_mut(&id) else { continue };
                if fd.revents & readable != 0 {
                    match live.pty.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            live.output(&buf[..n]);
                            self.stale = true;
                        }
                        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                        // EIO: every handle on the terminal's other side is closed.
                        _ => self.program_ended(id),
                    }
                }
            }
            for (&id, fd) in clients.iter().zip(client_fds) {
                if fd.revents & readable != 0 {
                    self.hear(id);
                }
            }
            if fds[0].revents & readable != 0 {
                if let Some(listener) = &listener {
                    self.accept(listener);
                }
            }
            for live in self.panes.values_mut() {
                if !live.input.is_empty() {
                    match live.pty.write(&live.input) {
                        Ok(n) => drop(live.input.drain(..n)),
                        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                        Err(_) => live.input.clear(),
                    }
                }
            }
        }
        let _ = fs::remove_file(socket);
        let end = Instant::now() + GOODBYE;
        while self.clients.iter().any(|c| c.wire.waiting() > 0) && Instant::now() < end {
            self.send_and_drop();
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }
}

/// Everything up to the point where clients can connect. `None` when the session has a server already.
fn start(options: Options) -> io::Result<Option<(Server, UnixListener, PathBuf, std::fs::File)>> {
    let dir = runtime::dir()?;
    let socket = runtime::socket_path(&dir, &options.name)?;
    let Some(lock) = runtime::lock(&dir, &options.name)? else { return Ok(None) };
    let log = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(dir.join(format!("{}.log", options.name)))?;
    pty::leave_terminal();
    pty::catch_signals()?;
    let (config, _) = crate::config::load();
    let server = Server::open(options, config)?;
    // A socket left by a server that was killed. With the lock held it is nobody's.
    match fs::remove_file(&socket) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    writeln!(io::stdout(), "ready")?;
    io::stdout().flush()?;
    pty::detach_stdio(&log)?;
    // The server must not keep whatever it was started in from being unmounted.
    std::env::set_current_dir("/")?;
    Ok(Some((server, listener, socket, lock)))
}

/// Runs the server of a session. Whoever started it reads one line from its standard output: `ready`, `busy`
/// when the session has a server already, or `error: ...`.
pub fn run(options: Options) -> io::Result<()> {
    match start(options) {
        Ok(Some((mut server, listener, socket, lock))) => {
            let served = server.serve(listener, &socket);
            drop(server);
            // The lock goes last: once it is free, everything of this server is written and gone.
            drop(lock);
            served
        }
        Ok(None) => writeln!(io::stdout(), "busy"),
        Err(error) => {
            writeln!(io::stdout(), "error: {}", error.to_string().replace('\n', " "))?;
            Err(error)
        }
    }
}

//! One pane: the program on its pseudo-terminal, the grid that follows its output, and what is saved of it.
//! `feet run` has one; the server has one for each pane of its session.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use crate::pty::{self, Pty};
use crate::store::{self, Layout, Record, Saved, Store};
use crate::vt::grid::{self, Row, Style};
use crate::vt::term::{Event, Sink, Term};

/// The screen snapshot is written at most this often.
const SNAPSHOT_EVERY: Duration = Duration::from_millis(200);
/// The history is fdatasynced at most this often while output flows, and once it has been quiet for `QUIET`.
const SYNC_EVERY: Duration = Duration::from_secs(1);
const QUIET: Duration = Duration::from_millis(200);
/// The longest wait: the directory is looked up at least this often.
pub const TICK: Duration = Duration::from_millis(500);
/// How long output is still read after the child has ended, if something else keeps the terminal open.
pub const LINGER: Duration = Duration::from_millis(200);

/// The store of a running pane. After the first failure nothing more is written; the failure waits in `error`
/// to be told to the user.
pub struct Saver {
    pub store: Option<Store>,
    pub error: Option<String>,
}

impl Saver {
    pub fn new(store: Option<Store>) -> Saver {
        Saver { store, error: None }
    }

    pub fn keep(&mut self, write: impl FnOnce(&mut Store) -> io::Result<()>) {
        if let Some(Err(error)) = self.store.as_mut().map(write) {
            self.store = None;
            self.error = Some(error.to_string());
        }
    }

    fn take(&mut self, event: Event<'_>) {
        self.keep(|store| match event {
            // What a restore put back on the screen is on the disk already.
            Event::Row(row) if row.saved => Ok(()),
            Event::Row(row) => store.push(row),
            Event::Clear => store.clear(),
        });
    }
}

/// What to say when saving has stopped.
pub fn saving_stopped(error: &str, session: &str) -> [String; 2] {
    [
        format!("feet: saving has stopped: {error}"),
        format!("feet: what is on disk may be old and may hold cleared text; `feet wipe {session}` removes it"),
    ]
}

/// Everything that follows the child's output.
pub struct Pane {
    pub term: Term,
    pub saver: Saver,
    pub dir: PathBuf,
    /// The screen may differ from the last snapshot.
    changed: bool,
    last_snapshot: Option<Instant>,
    last_dir_check: Instant,
    last_output: Instant,
    last_sync: Instant,
}

impl Pane {
    pub fn new(term: Term, saver: Saver, dir: PathBuf) -> Pane {
        let now = Instant::now();
        Pane {
            term,
            saver,
            dir,
            changed: true,
            last_snapshot: None,
            last_dir_check: now,
            last_output: now,
            last_sync: now,
        }
    }

    /// Feeds output into the grid and saves what leaves it. `also` hears of the same, after the store.
    pub fn output(&mut self, bytes: &[u8], also: &mut Sink<'_>) {
        let saver = &mut self.saver;
        let mut cleared = false;
        self.term.feed(bytes, &mut |event| {
            match event {
                Event::Row(row) => {
                    saver.take(Event::Row(row));
                    also(Event::Row(row));
                }
                Event::Clear => {
                    cleared = true;
                    saver.take(Event::Clear);
                    also(Event::Clear);
                }
            };
        });
        saver.keep(Store::flush);
        if cleared {
            self.snapshot();
        }
        self.changed = true;
        self.last_output = Instant::now();
    }

    pub fn resize(&mut self, cols: u16, rows: u16, also: &mut Sink<'_>) {
        self.resized(also, |term, sink| term.resize(cols.into(), rows.into(), sink));
    }

    /// As `resize`, with the lines cut again at the new width: for a pane that feet itself shows.
    pub fn reflow(&mut self, cols: u16, rows: u16, also: &mut Sink<'_>) {
        self.resized(also, |term, sink| term.reflow(cols.into(), rows.into(), sink));
    }

    fn resized(&mut self, also: &mut Sink<'_>, how: impl FnOnce(&mut Term, &mut Sink<'_>)) {
        let saver = &mut self.saver;
        how(&mut self.term, &mut |event| {
            if let Event::Row(row) = event {
                saver.take(Event::Row(row));
                also(Event::Row(row));
            }
        });
        saver.keep(Store::flush);
        self.changed = true;
    }

    /// Takes the child's directory from /proc, or from OSC 7 when /proc cannot tell.
    pub fn follow_dir(&mut self, pty: &Pty) {
        if let Some(dir) = pty.foreground_dir().or_else(|| self.term.osc7_dir().cloned()) {
            self.dir = dir;
        }
    }

    pub fn layout(&self) -> Layout {
        Layout { dir: Some(self.dir.clone()), title: self.term.title().to_string() }
    }

    pub fn snapshot(&mut self) {
        let rows = self.term.snapshot_rows();
        self.saver.keep(|store| store.write_screen(&rows));
        self.changed = false;
        self.last_snapshot = Some(Instant::now());
    }

    /// Writes everything down and waits until it is on the disk.
    pub fn save(&mut self) {
        self.snapshot();
        self.saver.keep(Store::sync);
    }

    /// Does what is due. Returns how long until the next thing is, and whether the directory or title may have
    /// changed, so that the layout is due as well. `pty` is `None` once the program is gone.
    pub fn tick(&mut self, pty: Option<&Pty>) -> (Duration, bool) {
        let mut wait = TICK;
        let mut layout_due = false;
        // A directory can change without any output.
        if self.last_dir_check.elapsed() >= TICK {
            if let Some(pty) = pty {
                self.follow_dir(pty);
            }
            layout_due = true;
            self.last_dir_check = Instant::now();
        }
        if self.changed {
            let since = self.last_snapshot.map_or(SNAPSHOT_EVERY, |t| t.elapsed());
            if since >= SNAPSHOT_EVERY {
                if let Some(pty) = pty {
                    self.follow_dir(pty);
                }
                layout_due = true;
                self.snapshot();
            } else {
                wait = wait.min(SNAPSHOT_EVERY - since);
            }
        }
        if self.saver.store.as_ref().is_some_and(Store::needs_sync) {
            let (since_sync, quiet) = (self.last_sync.elapsed(), self.last_output.elapsed());
            if since_sync >= SYNC_EVERY || quiet >= QUIET {
                self.saver.keep(Store::sync);
                self.last_sync = Instant::now();
            } else {
                wait = wait.min((SYNC_EVERY - since_sync).min(QUIET - quiet));
            }
        }
        (wait, layout_due)
    }
}

/// The bytes that show saved rows on a terminal `cols` wide.
pub fn replay(records: &[Record], cols: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rows = store::restored(records).peekable();
    while let Some(mut row) = rows.next() {
        // A row that wrapped goes on in the next one, which the terminal cuts at its own width. A line saved just
        // before a restore may have been cut short there.
        let next = rows.peek().filter(|next| row.wraps && !is_restored_marker(next));
        let joined = next.is_some();
        if next.is_some_and(|next| row.filled(next) && row.cells.len() != cols) {
            row.cells.pop();
        }
        row.render(&mut out);
        if !joined {
            out.extend_from_slice(b"\r\n");
        }
    }
    out
}

pub(crate) fn is_restored_marker(row: &Row) -> bool {
    row.cells.first().is_some_and(|c| c.style.attrs & grid::DIM != 0) && row.text().starts_with("── restored ")
}

fn restored_marker() -> Row {
    let style = Style { attrs: grid::DIM, ..Style::default() };
    Row::plain(&format!("── restored {} ──", pty::local_time()), style)
}

/// Turns what was saved of a pane into history, ready to be shown again: the old screen joins it, then a line
/// that says when. One row at a time under the same numbering, so a crash in the middle loses nothing and doubles
/// nothing; only then is the old snapshot replaced. Returns the history.
pub fn restore(saver: &mut Saver, screen: Vec<Row>) -> Vec<Record> {
    let mut history = Vec::new();
    saver.keep(|store| {
        for row in &screen {
            store.push(row)?;
        }
        store.push(&restored_marker())?;
        store.sync()?;
        store.write_screen(&[])?;
        history = store.history()?;
        Ok(())
    });
    history
}

/// Whether a saved pane has anything to bring back.
pub fn has_content(saved: &Saved) -> bool {
    saved.layout.is_some() || !saved.history.is_empty() || !saved.screen.is_empty()
}

/// The program a new pane runs when none is named: `shell` from the config, else `$SHELL`.
pub fn shell(configured: Option<&OsStr>) -> OsString {
    let from_env = || std::env::var_os("SHELL").filter(|s| !s.is_empty());
    configured.map(OsStr::to_os_string).or_else(from_env).unwrap_or_else(|| "/bin/sh".into())
}

/// What starts in a pane: a command, or the shell when it is empty.
pub struct Program<'a> {
    pub command: &'a [OsString],
    pub shell: &'a OsStr,
    /// Variables set for it besides `TERM`.
    pub env: &'a [(&'a str, String)],
}

impl Program<'_> {
    fn spawn(&self, dir: Option<&Path>, cols: u16, rows: u16) -> io::Result<(Pty, Child)> {
        let (program, args) = match self.command.split_first() {
            Some((program, args)) => (program.as_os_str(), args),
            None => (self.shell, &[][..]),
        };
        let mut child = Command::new(program);
        child.args(args).env("TERM", "xterm-256color").env_remove("LINES").env_remove("COLUMNS");
        child.envs(self.env.iter().map(|(name, value)| (name, value)));
        if let Some(dir) = dir {
            child.current_dir(dir);
        }
        Pty::spawn(child, cols, rows)
            .map_err(|e| io::Error::new(e.kind(), format!("cannot start {program:?}: {e}")))
    }

    /// Starts in `wanted`, or in `$HOME` when that cannot be entered; without a wish, where feet is. The empty
    /// path cannot be entered. Returns the directory it was.
    pub fn start(&self, wanted: Option<&Path>, cols: u16, rows: u16) -> io::Result<(Pty, Child, PathBuf)> {
        let Some(wanted) = wanted else {
            let (pty, child) = self.spawn(None, cols, rows)?;
            return Ok((pty, child, std::env::current_dir().unwrap_or_else(|_| "/".into())));
        };
        if wanted.is_dir() {
            if let Ok((pty, child)) = self.spawn(Some(wanted), cols, rows) {
                return Ok((pty, child, wanted.to_path_buf()));
            }
        }
        let home = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_dir());
        let home = home.unwrap_or_else(|| "/".into());
        let (pty, child) = self.spawn(Some(&home), cols, rows)?;
        Ok((pty, child, home))
    }
}

//! The command line and the run loop.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode, ExitStatus};
use std::time::{Duration, Instant};

use feet::pty::{self, Pty};
use feet::store::{self, Layout, Record, Store};
use feet::vt::grid::{self, Row, Style};
use feet::vt::term::{Event, Term};

const USAGE: &str = "usage: feet run [--session NAME] [--no-persist] [-- CMD...]
       feet list
       feet wipe NAME

run   one pane inside this terminal; what scrolls by is saved under the session's name (default: \"default\")
      and shown again when the session is started the next time
list  the saved sessions: name, running or saved, directory
wipe  remove everything saved for a session

Saved history is not encrypted and holds whatever was printed.";

/// The screen snapshot is written at most this often.
const SNAPSHOT_EVERY: Duration = Duration::from_millis(200);
/// The history is fdatasynced at most this often while output flows, and once it has been quiet for `QUIET`.
const SYNC_EVERY: Duration = Duration::from_secs(1);
const QUIET: Duration = Duration::from_millis(200);
/// The longest wait: the directory is looked up and the child checked on at least this often.
const TICK: Duration = Duration::from_millis(500);
/// How long output is still read after the child has ended, if something else keeps the terminal open.
const LINGER: Duration = Duration::from_millis(200);
const MAX_PENDING_INPUT: usize = 64 * 1024;

enum Invocation {
    Run { session: String, persist: bool, command: Vec<OsString> },
    List,
    Wipe(String),
    Help,
    Version,
}

fn session_name(value: Option<OsString>) -> Result<String, String> {
    let name = value.ok_or("a session name is missing")?;
    match name.to_str() {
        Some(name) if store::valid_name(name) => Ok(name.to_string()),
        _ => Err(format!("bad session name {name:?}: 1 to 64 of A-Z a-z 0-9 . _ -, not starting with . or -")),
    }
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Invocation, String> {
    let first = args.next().ok_or("no command given")?;
    let invocation = match first.to_str() {
        Some("run") => {
            let (mut session, mut persist, mut command) = ("default".to_string(), true, Vec::new());
            while let Some(arg) = args.next() {
                match arg.to_str() {
                    Some("--session") => session = session_name(args.next())?,
                    Some("--no-persist") => persist = false,
                    Some("--") => {
                        command = args.by_ref().collect();
                        if command.is_empty() {
                            return Err("no command after --".into());
                        }
                    }
                    _ => return Err(format!("run: unknown argument {arg:?}")),
                }
            }
            return Ok(Invocation::Run { session, persist, command });
        }
        Some("list") => Invocation::List,
        Some("wipe") => Invocation::Wipe(session_name(args.next())?),
        Some("help" | "--help" | "-h") => Invocation::Help,
        Some("--version" | "-V") => Invocation::Version,
        _ => return Err(format!("unknown command {first:?}")),
    };
    match args.next() {
        Some(extra) => Err(format!("unexpected argument {extra:?}")),
        None => Ok(invocation),
    }
}

fn main() -> ExitCode {
    let invocation = match parse(std::env::args_os().skip(1)) {
        Ok(invocation) => invocation,
        Err(message) => {
            eprintln!("feet: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = match invocation {
        Invocation::Run { session, persist, command } => run(&session, persist, &command),
        Invocation::List => list().map(|()| 0),
        Invocation::Wipe(name) => store::root().and_then(|root| store::wipe(&root, &name)).map(|()| 0),
        Invocation::Help => writeln!(io::stdout(), "{USAGE}").map(|()| 0),
        Invocation::Version => writeln!(io::stdout(), "feet {}", env!("CARGO_PKG_VERSION")).map(|()| 0),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("feet: {error}");
            ExitCode::FAILURE
        }
    }
}

fn list() -> io::Result<()> {
    let mut out = io::stdout().lock();
    for entry in store::list(&store::root()?)? {
        let state = if entry.running { "running" } else { "saved" };
        // A directory name may hold anything, also bytes a terminal would act on.
        let dir = entry.dir.map(|d| d.to_string_lossy().replace(char::is_control, "?")).unwrap_or_default();
        writeln!(out, "{}\t{state}\t{dir}", entry.name)?;
    }
    Ok(())
}

/// The store of a running session. After the first failure nothing more is written, and the user is told.
struct Saver {
    store: Option<Store>,
    session: String,
}

impl Saver {
    fn keep(&mut self, write: impl FnOnce(&mut Store) -> io::Result<()>) {
        if let Some(Err(error)) = self.store.as_mut().map(write) {
            self.store = None;
            // Not eprint!: it panics when stderr is gone, and the program in the pane must go on.
            let _ = write!(
                io::stderr(),
                "\r\nfeet: saving has stopped: {error}\r\nfeet: what is on disk may be old and may hold \
                 cleared text; `feet wipe {}` removes it\r\n",
                self.session
            );
        }
    }

    fn take(&mut self, event: Event<'_>) {
        self.keep(|store| match event {
            Event::Row(row) => store.push(row),
            Event::Clear => store.clear(),
        });
    }
}

/// Everything that follows the child's output: the grid, and what is saved of it.
struct Pane {
    term: Term,
    saver: Saver,
    dir: PathBuf,
    /// The screen may differ from the last snapshot.
    changed: bool,
    last_snapshot: Option<Instant>,
    last_dir_check: Instant,
    last_output: Instant,
    last_sync: Instant,
}

impl Pane {
    fn output(&mut self, bytes: &[u8]) {
        let saver = &mut self.saver;
        let mut cleared = false;
        self.term.feed(bytes, &mut |event| {
            cleared |= matches!(event, Event::Clear);
            saver.take(event);
        });
        // In pass-through the terminal outside answers DSR and DA; a second answer would be typed twice.
        self.term.take_replies();
        saver.keep(Store::flush);
        if cleared {
            self.snapshot();
        }
        self.changed = true;
        self.last_output = Instant::now();
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let saver = &mut self.saver;
        self.term.resize(cols.into(), rows.into(), &mut |event| saver.take(event));
        saver.keep(Store::flush);
        self.changed = true;
    }

    /// Takes the child's directory from /proc, or from OSC 7 when /proc cannot tell.
    fn follow_dir(&mut self, pty: &Pty) {
        if let Some(dir) = pty.foreground_dir().or_else(|| self.term.osc7_dir().cloned()) {
            self.dir = dir;
        }
    }

    fn save_layout(&mut self) {
        let layout = Layout { dir: Some(self.dir.clone()), title: self.term.title().to_string() };
        self.saver.keep(|store| store.write_layout(&layout));
    }

    fn snapshot(&mut self) {
        let rows = self.term.snapshot_rows();
        self.saver.keep(|store| store.write_screen(&rows));
        self.changed = false;
        self.last_snapshot = Some(Instant::now());
    }

    /// Does what is due and returns how long until the next thing is.
    fn tick(&mut self, pty: &Pty) -> Duration {
        let mut wait = TICK;
        // A directory can change without any output.
        if self.last_dir_check.elapsed() >= TICK {
            self.follow_dir(pty);
            self.save_layout();
            self.last_dir_check = Instant::now();
        }
        if self.changed {
            let since = self.last_snapshot.map_or(SNAPSHOT_EVERY, |t| t.elapsed());
            if since >= SNAPSHOT_EVERY {
                self.follow_dir(pty);
                self.save_layout();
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
        wait
    }
}

/// The bytes that show saved rows on a terminal `cols` wide.
fn replay(records: &[Record], cols: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for row in store::restored(records) {
        row.render(&mut out);
        // A row that wrapped at this very width wraps again by itself.
        if !(row.wraps && row.cells.len() == cols) {
            out.extend_from_slice(b"\r\n");
        }
    }
    out
}

fn restored_marker() -> Row {
    let style = Style { attrs: grid::DIM, ..Style::default() };
    Row::plain(&format!("── restored {} ──", pty::local_time()), style)
}

fn spawn(command: &[OsString], dir: Option<&PathBuf>, cols: u16, rows: u16) -> io::Result<(Pty, Child)> {
    let shell = std::env::var_os("SHELL").filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
    let (program, args) = match command.split_first() {
        Some((program, args)) => (program, args),
        None => (&shell, &[][..]),
    };
    let mut child = Command::new(program);
    child.args(args).env("TERM", "xterm-256color").env_remove("LINES").env_remove("COLUMNS");
    if let Some(dir) = dir {
        child.current_dir(dir);
    }
    Pty::spawn(child, cols, rows).map_err(|e| io::Error::new(e.kind(), format!("cannot start {program:?}: {e}")))
}

/// A restored session starts where it was: in the saved directory, or in $HOME when that cannot be entered.
fn start(
    command: &[OsString],
    saved: Option<&PathBuf>,
    cols: u16,
    rows: u16,
) -> io::Result<(Pty, Child, PathBuf)> {
    let here = || std::env::current_dir().unwrap_or_else(|_| "/".into());
    let Some(saved) = saved else {
        let (pty, child) = spawn(command, None, cols, rows)?;
        return Ok((pty, child, here()));
    };
    if saved.is_dir() {
        if let Ok((pty, child)) = spawn(command, Some(saved), cols, rows) {
            return Ok((pty, child, saved.clone()));
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_dir()).unwrap_or_else(|| "/".into());
    let (pty, child) = spawn(command, Some(&home), cols, rows)?;
    Ok((pty, child, home))
}

/// Writes to the terminal outside, which may be set not to block.
fn write_out(out: &mut File, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match out.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut fds = [pty::pollfd { fd: out.as_raw_fd(), events: pty::POLLOUT, revents: 0 }];
                pty::poll(&mut fds, -1)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Turns off the modes the programs left on in the terminal outside, e.g. because they were killed.
fn leave_modes(term: &Term) -> Vec<u8> {
    let modes = term.modes();
    let grid = term.grid();
    let region_set = grid.top != 0 || grid.bottom != grid.rows() - 1;
    let mut out = b"\x1b[0m".to_vec();
    for (needed, sequence) in [
        (term.on_alternate(), "\x1b[?1049l"),
        // CSI r moves the cursor home, so the position is saved around it.
        (region_set, "\x1b7\x1b[r\x1b8"),
        (!modes.autowrap, "\x1b[?7h"),
        (!modes.cursor_visible, "\x1b[?25h"),
        (modes.insert, "\x1b[4l"),
        (modes.bracketed_paste, "\x1b[?2004l"),
        (modes.mouse_click, "\x1b[?1000l"),
        (modes.mouse_drag, "\x1b[?1002l"),
        (modes.mouse_sgr, "\x1b[?1006l"),
    ] {
        if needed {
            out.extend_from_slice(sequence.as_bytes());
        }
    }
    out
}

fn exit_code(status: ExitStatus) -> u8 {
    use std::os::unix::process::ExitStatusExt;
    status.code().or_else(|| status.signal().map(|s| 128 + s)).map_or(1, |c| c as u8)
}

fn run(session: &str, persist: bool, command: &[OsString]) -> io::Result<u8> {
    let (mut store, mut saved) = (None, store::Saved::default());
    if persist {
        let (opened, found) = Store::open(&store::root()?, session)?;
        (store, saved) = (Some(opened), found);
    }
    let mut input_file = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut out = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let (stdin_is_terminal, stdout_is_terminal) = (io::stdin().is_terminal(), io::stdout().is_terminal());
    let size = || pty::terminal_size(0).or_else(|| pty::terminal_size(1));
    let (cols, rows) = size().unwrap_or((80, 24));

    let saved_dir = saved.layout.as_ref().and_then(|l| l.dir.clone());
    let restoring = saved.layout.is_some() || !saved.history.is_empty() || !saved.screen.is_empty();
    // Only its being there matters from here on, and it can be large.
    drop(std::mem::take(&mut saved.history));
    // Started before anything saved is changed: a command that cannot run leaves the session as it was.
    // A restored session that has no directory on record gets $HOME: the empty path cannot be entered.
    let wanted_dir = saved_dir.or_else(|| restoring.then(PathBuf::new));
    let (pty, mut child, dir) = start(command, wanted_dir.as_ref(), cols, rows)?;

    pty::catch_signals()?;
    let _raw = stdin_is_terminal.then(|| pty::RawMode::enable(input_file.as_raw_fd())).transpose()?;

    let mut pane = Pane {
        term: Term::new(cols.into(), rows.into()),
        saver: Saver { store, session: session.to_string() },
        dir,
        changed: true,
        last_snapshot: None,
        last_dir_check: Instant::now(),
        last_output: Instant::now(),
        last_sync: Instant::now(),
    };
    if let Some(layout) = &saved.layout {
        pane.term.set_title(&layout.title);
    }
    // The terminal outside is made to look like feet's grid: what it showed moves to its own scrollback and the
    // cursor goes to the top.
    if stdout_is_terminal {
        write_out(&mut out, format!("\x1b[r\x1b[{rows};1H{}\x1b[H", "\n".repeat(rows.into())).as_bytes())?;
    }
    if restoring {
        let mut history = Vec::new();
        pane.saver.keep(|store| {
            // The old screen joins the history, one row at a time under the same numbering, so a crash in the
            // middle loses nothing and doubles nothing. Only then is the old snapshot replaced.
            for row in std::mem::take(&mut saved.screen) {
                store.push(&row)?;
            }
            store.push(&restored_marker())?;
            store.sync()?;
            store.write_screen(&[])?;
            history = store.history()?;
            Ok(())
        });
        let shown = replay(&history, pane.term.grid().cols);
        write_out(&mut out, &shown)?;
        pane.term.feed(&shown, &mut |_| {});
        pane.term.take_replies();
        pane.term.mark_saved_above_cursor();
    }
    pane.save_layout();

    let mut buf = vec![0; 64 * 1024];
    let mut pending = Vec::new();
    let mut stdin_open = true;
    let mut ended: Option<Instant> = None;
    while !pty::told_to_end() {
        if pty::resized() {
            if let Some((cols, rows)) = size() {
                pty.resize(cols, rows)?;
                pane.resize(cols, rows);
            }
        }
        let mut wait = pane.tick(&pty);
        if ended.is_some() {
            wait = wait.min(Duration::from_millis(20));
        }
        let want_input = stdin_open && pending.len() < MAX_PENDING_INPUT;
        let master_events = if pending.is_empty() { pty::POLLIN } else { pty::POLLIN | pty::POLLOUT };
        let mut fds = [
            // poll skips negative descriptors.
            pty::pollfd {
                fd: if want_input { input_file.as_raw_fd() } else { -1 },
                events: pty::POLLIN,
                revents: 0,
            },
            pty::pollfd { fd: pty.fd(), events: master_events, revents: 0 },
        ];
        pty::poll(&mut fds, wait.as_millis() as i32 + 1)?;
        let readable = pty::POLLIN | pty::POLLHUP | pty::POLLERR;
        if fds[1].revents & readable != 0 {
            match pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    // Saved first, shown second: what the user has seen is on its way to the disk.
                    pane.output(&buf[..n]);
                    if write_out(&mut out, &buf[..n]).is_err() {
                        break;
                    }
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                // EIO: every handle on the terminal's other side is closed.
                Err(_) => break,
            }
        }
        if fds[0].revents & readable != 0 {
            match input_file.read(&mut buf) {
                Ok(n) if n > 0 => pending.extend_from_slice(&buf[..n]),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                // The terminal outside is gone. Input from a pipe just ends.
                _ if stdin_is_terminal => break,
                _ => stdin_open = false,
            }
        }
        if !pending.is_empty() {
            match pty.write(&pending) {
                Ok(n) => drop(pending.drain(..n)),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                Err(_) => pending.clear(),
            }
        }
        match ended {
            None if child.try_wait()?.is_some() => ended = Some(Instant::now()),
            Some(at) if at.elapsed() >= LINGER => break,
            _ => {}
        }
    }

    if child.try_wait()?.is_none() {
        pane.follow_dir(&pty);
    }
    pane.save_layout();
    pane.snapshot();
    pane.saver.keep(Store::sync);
    if stdout_is_terminal {
        let _ = write_out(&mut out, &leave_modes(&pane.term));
    }
    // The child may need a moment between closing the terminal and being gone. One that stays gets SIGHUP when
    // the terminal is closed on return.
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait()? {
            Some(status) => return Ok(exit_code(status)),
            None if Instant::now() >= deadline || pty::told_to_end() => return Ok(0),
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

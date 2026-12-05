//! The command line, and the run loop of `feet run`.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::{ExitCode, ExitStatus};
use std::time::{Duration, Instant};

use feet::client::{self, write_out, Wanted};
use feet::layout::Axis;
use feet::pane::{self, Pane, Program, Saver};
use feet::proto::{self, Size, Wish};
use feet::pty;
use feet::runtime;
use feet::search;
use feet::server;
use feet::store::{self, Store};
use feet::vt::term::Term;

const USAGE: &str = "usage: feet
       feet -e CMD...
       feet window [NAME] [--no-persist] [-- CMD...]
       feet reopen
       feet start [NAME] [--size COLSxROWS] [--no-persist] [-- CMD...]
       feet resize [-s NAME] COLSxROWS
       feet attach [NAME] [--no-persist] [-- CMD...]
       feet kill NAME
       feet search TEXT [NAME]
       feet panes [-s NAME]
       feet split [-s NAME] [-p PANE] [--stacked]
       feet focus [-s NAME] PANE
       feet close [-s NAME] [-p PANE]
       feet send [-s NAME] [-p PANE] [--enter] [--] TEXT...
       feet capture [-s NAME] [-p PANE] [--history] [--ansi]
       feet cursor [-s NAME] [-p PANE]
       feet run [--session NAME] [--no-persist] [-- CMD...]
       feet list
       feet wipe NAME

feet    alone, the same as feet window
-e      a window of its own for CMD, as a desktop runs a program that needs a terminal: nothing is saved, and the
        window and the program end together. All that follows -e is the command
window  show a session in a window of its own (without a name: default, default-2, ...)
start   start a session that nobody shows, for a script or for later (80x24 without --size)
resize  the size of a session nobody shows; a window or terminal that shows it sets it itself
reopen  open again the windows that were open, each on its session
attach  show a session (default: \"default\") in this terminal, with splits; start it if need be. Its programs go
        on running after you leave it
kill    end a running session and its programs; what was saved stays
run     one pane inside this terminal, without a server; what scrolls by is saved under the session's name
list    the saved sessions: name, running or saved, directory
wipe    remove everything saved for a session
search  the lines that have TEXT, in every pane of every saved session, running or not, as
        session:pane:line: text. A TEXT without capitals matches both cases. Exits 1 when nothing matches
panes   the panes of a running session: number, * on the focused one, size, directory, title
split   split a pane side by side, or with --stacked one above the other; prints the new pane's number
focus, close   focus or close a pane
send    type TEXT into a pane; --enter presses Enter after it
capture print the text on a pane's screen, or with --history all of it. --ansi prints it row by row as the screen
        has it, with its colours
cursor  where the cursor of a pane is: column and row from 0, then shown or hidden
        Without -s the session is $FEET_SESSION, else \"default\". Without -p the pane is the one the command is
        typed in, else the focused one.

In an attached session, after the prefix key (Ctrl+B unless the config says otherwise):
  e or %  split side by side       o or \"  split one above the other
  arrows  move the focus           Tab      focus the next pane
  Ctrl+arrows  move a border       w or x   close the pane
  [       scroll back (q leaves)   d        detach
  the prefix again                 the prefix key itself

In a window:
  Ctrl+Shift+E  split side by side    Ctrl+Shift+O  split one above the other
  Alt+arrows    move the focus        Ctrl+Shift+W  close the pane
  Ctrl+Shift+C  copy                  Ctrl+Shift+V  paste
  Shift+PageUp, Shift+PageDown, the wheel    scroll
  The mouse focuses panes, drags their borders and selects; the middle button pastes the selection.

Saved history is not encrypted and holds whatever was printed.";

const MAX_PENDING_INPUT: usize = 64 * 1024;

enum Invocation {
    Run { session: String, persist: bool, command: Vec<OsString> },
    Window { session: Option<String>, persist: bool, command: Vec<OsString> },
    Execute(Vec<OsString>),
    Reopen,
    Start { session: String, persist: bool, size: Size, command: Vec<OsString> },
    Attach { session: String, persist: bool, command: Vec<OsString> },
    Server(server::Options),
    Kill(String),
    Search { query: String, session: Option<String> },
    Control { session: String, pane: Option<u32>, wish: Wish },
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

/// What follows `--`.
fn rest(args: &mut impl Iterator<Item = OsString>) -> Result<Vec<OsString>, String> {
    let command: Vec<OsString> = args.collect();
    match command.is_empty() {
        true => Err("no command after --".into()),
        false => Ok(command),
    }
}

/// `run` takes the name after `--session`; `attach` and `window` take it as it is.
fn parse_session(
    verb: &str,
    args: &mut impl Iterator<Item = OsString>,
) -> Result<(Option<String>, bool, Vec<OsString>), String> {
    let (mut session, mut persist, mut command) = (None, true, Vec::new());
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--session") if verb == "run" => session = Some(session_name(args.next())?),
            Some("--no-persist") => persist = false,
            Some("--") => command = rest(args)?,
            Some(word) if verb != "run" && session.is_none() && !word.starts_with('-') => {
                session = Some(session_name(Some(arg))?);
            }
            _ => return Err(format!("{verb}: unknown argument {arg:?}")),
        }
    }
    Ok((session, persist, command))
}

fn or_default(session: Option<String>) -> String {
    session.unwrap_or_else(|| "default".into())
}

/// `COLSxROWS`, both at least 1.
fn parse_cells(value: Option<OsString>) -> Result<(u16, u16), String> {
    let text = value.ok_or("a size is missing (COLSxROWS)")?;
    let number = |n: &str| n.parse::<u16>().ok().filter(|&n| n > 0);
    let both = text.to_str().and_then(|t| t.split_once('x')).and_then(|(w, h)| Some((number(w)?, number(h)?)));
    both.ok_or(format!("not a size (COLSxROWS): {text:?}"))
}

fn parse_start(args: &mut impl Iterator<Item = OsString>) -> Result<Invocation, String> {
    let (mut session, mut persist, mut command) = (None, true, Vec::new());
    let mut size = (80, 24);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--size") => size = parse_cells(args.next())?,
            Some("--no-persist") => persist = false,
            Some("--") => command = rest(args)?,
            Some(word) if session.is_none() && !word.starts_with('-') => session = Some(session_name(Some(arg))?),
            _ => return Err(format!("start: unknown argument {arg:?}")),
        }
    }
    Ok(Invocation::Start { session: or_default(session), persist, size: Size::cells(size.0, size.1), command })
}

/// The arguments a client starts a server with. Not for people.
fn parse_server(args: &mut impl Iterator<Item = OsString>) -> Result<server::Options, String> {
    let mut name = None;
    let mut size = Size::cells(80, 24);
    let (mut persist, mut tied, mut command) = (true, false, Vec::new());
    while let Some(arg) = args.next() {
        let mut value = || args.next().and_then(|v| v.into_string().ok()).ok_or("server: a value is missing");
        let number = |v: &str| v.parse::<u32>().map_err(|_| format!("server: {v:?} is not a number"));
        match arg.to_str() {
            Some("--session") => name = Some(session_name(Some(value()?.into()))?),
            Some("--width") => size.width = number(&value()?)?,
            Some("--height") => size.height = number(&value()?)?,
            Some("--cell") => {
                let cell = value()?;
                let (w, h) = cell.split_once('x').ok_or("server: --cell is WxH")?;
                (size.cell_w, size.cell_h) = (number(w)?, number(h)?);
            }
            Some("--no-persist") => persist = false,
            Some("--tied") => tied = true,
            Some("--") => command = rest(args)?,
            _ => return Err(format!("server: unknown argument {arg:?}")),
        }
    }
    let name = name.ok_or("server: no --session")?;
    Ok(server::Options { name, size, persist, tied, command })
}

/// `panes`, `split`, `focus`, `close`, `send`, `capture`, `cursor` and `resize`: what is asked of a running session.
fn parse_control(verb: &str, args: &mut impl Iterator<Item = OsString>) -> Result<Invocation, String> {
    let (mut session, mut pane) = (None, None);
    let (mut stacked, mut enter, mut history, mut ansi) = (false, false, false, false);
    let mut size = None;
    let mut words: Vec<OsString> = Vec::new();
    let number = |value: Option<OsString>| {
        let text = value.ok_or("a pane number is missing")?;
        text.to_str().and_then(|t| t.parse::<u32>().ok()).ok_or(format!("not a pane number: {text:?}"))
    };
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-s") => session = Some(session_name(args.next())?),
            Some("-p") if !matches!(verb, "panes" | "focus" | "resize") => pane = Some(number(args.next())?),
            Some("--stacked") if verb == "split" => stacked = true,
            Some("--enter") if verb == "send" => enter = true,
            Some("--history") if verb == "capture" => history = true,
            Some("--ansi") if verb == "capture" => ansi = true,
            Some("--") if verb == "send" => words.extend(args.by_ref()),
            // The first word of a text ends the options: what follows is part of it.
            _ if verb == "send" && !arg.as_encoded_bytes().starts_with(b"-") => {
                words.push(arg);
                words.extend(args.by_ref());
            }
            _ if verb == "focus" && pane.is_none() => pane = Some(number(Some(arg))?),
            _ if verb == "resize" && size.is_none() => size = Some(parse_cells(Some(arg))?),
            _ => return Err(format!("unknown argument {arg:?}")),
        }
    }

    // Inside a pane the session is the one it belongs to, and its number counts there and nowhere else.
    let own = std::env::var("FEET_SESSION").ok().filter(|name| store::valid_name(name));
    let session = session.or_else(|| own.clone()).unwrap_or_else(|| "default".into());
    if pane.is_none() && !matches!(verb, "panes" | "focus" | "resize") && own.as_ref() == Some(&session) {
        pane = std::env::var("FEET_PANE").ok().and_then(|p| p.parse().ok());
    }
    let wish = match verb {
        "panes" => Wish::Panes,
        "split" => Wish::Split(if stacked { Axis::Stacked } else { Axis::SideBySide }),
        "focus" if pane.is_none() => return Err("which pane?".into()),
        "focus" => Wish::Focus,
        "close" => Wish::Close,
        "capture" => Wish::Capture { history, ansi },
        "cursor" => Wish::Cursor,
        "resize" => {
            let (cols, rows) = size.ok_or("a size is missing (COLSxROWS)")?;
            Wish::Resize { cols, rows }
        }
        _ => {
            if words.is_empty() && !enter {
                return Err("nothing to send".into());
            }
            let words: Vec<Vec<u8>> = words.into_iter().map(OsString::into_vec).collect();
            let mut bytes = words.join(&b' ');
            if enter {
                bytes.push(b'\r');
            }
            if bytes.len() > proto::MAX_FROM_CLIENT - 64 {
                return Err("too much to send at once".into());
            }
            Wish::Send(bytes)
        }
    };
    Ok(Invocation::Control { session, pane, wish })
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Invocation, String> {
    let Some(first) = args.next() else {
        return Ok(Invocation::Window { session: None, persist: true, command: Vec::new() });
    };
    let invocation = match first.to_str() {
        Some("run") => {
            let (session, persist, command) = parse_session("run", &mut args)?;
            Invocation::Run { session: or_default(session), persist, command }
        }
        Some("attach") => {
            let (session, persist, command) = parse_session("attach", &mut args)?;
            Invocation::Attach { session: or_default(session), persist, command }
        }
        Some("window") => {
            let (session, persist, command) = parse_session("window", &mut args)?;
            Invocation::Window { session, persist, command }
        }
        Some("-e") => {
            let command: Vec<OsString> = args.by_ref().collect();
            if command.is_empty() {
                return Err("no command after -e".into());
            }
            Invocation::Execute(command)
        }
        Some("reopen") => Invocation::Reopen,
        Some("start") => parse_start(&mut args)?,
        Some("server") => Invocation::Server(parse_server(&mut args)?),
        Some("kill") => Invocation::Kill(session_name(args.next())?),
        Some("search") => {
            let query = args.next().ok_or("what to search for is missing")?;
            let query = query.into_string().map_err(|q| format!("not text: {q:?}"))?;
            if query.is_empty() {
                return Err("what to search for is missing".into());
            }
            let session = args.next().map(|name| session_name(Some(name))).transpose()?;
            Invocation::Search { query, session }
        }
        Some(verb @ ("panes" | "split" | "focus" | "close" | "send" | "capture" | "cursor" | "resize")) => {
            parse_control(verb, &mut args)?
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
        Invocation::Attach { session, persist, command } => {
            client::attach(&Wanted { session: &session, persist, tied: false, command: &command })
        }
        Invocation::Window { session, persist, command } => window(session.as_deref(), persist, &command),
        Invocation::Execute(command) => execute(&command),
        Invocation::Reopen => reopen(),
        Invocation::Start { session, persist, size, command } => {
            let wanted = Wanted { session: &session, persist, tied: false, command: &command };
            client::start(&wanted, size).map(|()| 0)
        }
        Invocation::Server(options) => server::run(options).map(|()| 0),
        Invocation::Kill(name) => client::kill(&name).map(|()| 0),
        Invocation::List => list().map(|()| 0),
        // As with grep: 1 says that nothing matched, 2 that the search failed.
        Invocation::Search { query, session } => match search(&query, session.as_deref()) {
            Err(error) => {
                eprintln!("feet: {error}");
                Ok(2)
            }
            found => found,
        },
        Invocation::Control { session, pane, wish } => {
            // The escape sequences of the colours are the server's own; what is on the screen holds none.
            let escapes = matches!(wish, Wish::Capture { ansi: true, .. });
            client::ask(&session, pane, wish).and_then(|text| print_filtered(&text, escapes)).map(|()| 0)
        }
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

#[cfg(feature = "window")]
use feet::window::app::{execute, reopen, run as window};

#[cfg(not(feature = "window"))]
fn without_window() -> io::Result<u8> {
    Err(io::Error::other("this feet was built without the window; build it with `--features window`"))
}

#[cfg(not(feature = "window"))]
fn window(_: Option<&str>, _: bool, _: &[OsString]) -> io::Result<u8> {
    without_window()
}

#[cfg(not(feature = "window"))]
fn execute(_: &[OsString]) -> io::Result<u8> {
    without_window()
}

#[cfg(not(feature = "window"))]
fn reopen() -> io::Result<u8> {
    without_window()
}

/// Prints text that holds what programs wrote or what files are named, without anything a terminal would act on.
fn print_plain(text: &str) -> io::Result<()> {
    print_filtered(text, false)
}

/// `print_plain`, which with `escapes` lets ESC through.
fn print_filtered(text: &str, escapes: bool) -> io::Result<()> {
    let kept = |c: char| c == '\n' || c == '\t' || (escapes && c == '\x1b');
    let plain = text.replace(|c: char| c.is_control() && !kept(c), "\u{fffd}");
    io::stdout().lock().write_all(plain.as_bytes())
}

/// Searches one session, or every saved one. Returns the exit code.
fn search(query: &str, only: Option<&str>) -> io::Result<u8> {
    let (root, dir) = (store::root()?, runtime::dir()?);
    let saved: Vec<String> = store::list(&root)?.into_iter().map(|entry| entry.name).collect();
    let names = match only {
        Some(name) => vec![name.to_string()],
        None => saved.clone(),
    };
    let mut any = false;
    for name in names {
        // A running server has what is on the disk, and what is not there yet.
        let found = if runtime::connect(&dir, &name)?.is_some() {
            client::ask(&name, None, Wish::Search(query.into()))?
        } else if saved.contains(&name) {
            search::saved(&root, &name, query)?
        } else {
            return Err(io::Error::other(format!("no session {name:?}")));
        };
        any |= !found.is_empty();
        print_plain(&found)?;
        if found.len() >= search::MAX_FOUND {
            eprintln!("feet: session {name} has more matches; they are left out");
        }
    }
    Ok(u8::from(!any))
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
        (modes.app_cursor, "\x1b[?1l"),
        (modes.app_keypad, "\x1b>"),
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

/// Tells the user, once, that saving has stopped.
fn report(pane: &mut Pane, session: &str) {
    if let Some(error) = pane.saver.error.take() {
        let [first, second] = pane::saving_stopped(&error, session);
        // Not eprint!: it panics when stderr is gone, and the program in the pane must go on.
        let _ = write!(io::stderr(), "\r\n{first}\r\n{second}\r\n");
    }
}

fn save_layout(pane: &mut Pane) {
    let layout = pane.layout();
    pane.saver.keep(|store| store.write_layout(&layout));
}

fn run(session: &str, persist: bool, command: &[OsString]) -> io::Result<u8> {
    let (config, complaints) = feet::config::load();
    for line in complaints {
        eprintln!("feet: {line}");
    }
    let (mut store, mut saved) = (None, store::Saved::default());
    if persist {
        let (mut opened, found) = Store::open(&store::root()?, session)?;
        opened.set_limits(config.history_rows, config.history_bytes);
        (store, saved) = (Some(opened), found);
    }
    let mut input_file = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut out = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let (stdin_is_terminal, stdout_is_terminal) = (io::stdin().is_terminal(), io::stdout().is_terminal());
    let size = || pty::terminal_size(0).or_else(|| pty::terminal_size(1));
    let (cols, rows) = size().unwrap_or((80, 24));

    let saved_dir = saved.layout.as_ref().and_then(|l| l.dir.clone());
    let restoring = pane::has_content(&saved);
    // Only its being there matters from here on, and it can be large.
    drop(std::mem::take(&mut saved.history));
    // Started before anything saved is changed: a command that cannot run leaves the session as it was.
    // A restored session that has no directory on record gets $HOME: the empty path cannot be entered.
    let wanted_dir = saved_dir.or_else(|| restoring.then(PathBuf::new));
    let shell = pane::shell(config.shell.as_deref());
    let program = Program { command, shell: &shell, env: &[] };
    let (pty, mut child, dir) = program.start(wanted_dir.as_deref(), cols, rows)?;

    pty::catch_signals()?;
    let _raw = stdin_is_terminal.then(|| pty::RawMode::enable(input_file.as_raw_fd())).transpose()?;

    let mut pane = Pane::new(Term::new(cols.into(), rows.into()), Saver::new(store), dir);
    if let Some(layout) = &saved.layout {
        pane.term.set_title(&layout.title);
    }
    // The terminal outside is made to look like feet's grid: what it showed moves to its own scrollback and the
    // cursor goes to the top.
    if stdout_is_terminal {
        write_out(&mut out, format!("\x1b[r\x1b[{rows};1H{}\x1b[H", "\n".repeat(rows.into())).as_bytes())?;
    }
    if restoring {
        let history = pane::restore(&mut pane.saver, std::mem::take(&mut saved.screen));
        let shown = pane::replay(&history, pane.term.grid().cols);
        write_out(&mut out, &shown)?;
        pane.term.feed(&shown, &mut |_| {});
        pane.term.take_replies();
        pane.term.mark_saved_above_cursor();
    }
    save_layout(&mut pane);
    report(&mut pane, session);

    let mut buf = vec![0; 64 * 1024];
    let mut pending = Vec::new();
    let mut stdin_open = true;
    let mut ended: Option<Instant> = None;
    while !pty::told_to_end() {
        if pty::resized() {
            if let Some((cols, rows)) = size() {
                pty.resize(cols, rows)?;
                pane.resize(cols, rows, &mut |_| {});
            }
        }
        let (mut wait, layout_due) = pane.tick(Some(&pty));
        if layout_due {
            save_layout(&mut pane);
        }
        report(&mut pane, session);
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
                    pane.output(&buf[..n], &mut |_| {});
                    // In pass-through the terminal outside answers DSR and DA; a second answer would be typed
                    // twice.
                    pane.term.take_replies();
                    report(&mut pane, session);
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
            Some(at) if at.elapsed() >= pane::LINGER => break,
            _ => {}
        }
    }

    if child.try_wait()?.is_none() {
        pane.follow_dir(&pty);
    }
    save_layout(&mut pane);
    pane.save();
    report(&mut pane, session);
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

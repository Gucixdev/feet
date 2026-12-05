//! The side that shows a session: finds or starts its server, and in a terminal passes keys on and draws the
//! views. Everything a session is lives in the server; a client that goes away takes nothing with it.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::{self, Config};
use crate::draw::{Model, Painter};
use crate::keys::Keys;
use crate::proto::{self, Size, ToClient, ToServer, Wire, Wish};
use crate::pty;
use crate::runtime;

/// How long a server that is ending, or starting for somebody else, is waited for.
const PATIENCE: Duration = Duration::from_secs(10);
/// Keys are not read while this much waits to reach the server.
const MAX_UNSENT: usize = 1 << 20;

/// A session to be shown, and how to start its server should it have none.
pub struct Wanted<'a> {
    pub session: &'a str,
    pub persist: bool,
    /// The session ends with the client that shows it.
    pub tied: bool,
    /// Runs in the focused pane in place of a shell; empty for a shell.
    pub command: &'a [OsString],
}

fn failed(text: String) -> io::Error {
    io::Error::other(text)
}

/// Starts a server and waits for its word. False when the session has one already that cannot be reached yet.
fn start_server(wanted: &Wanted, size: Size) -> io::Result<bool> {
    // The running program itself, also when its file has been replaced since it started.
    let mut server = Command::new("/proc/self/exe");
    server.arg0("feet").args(["server", "--session", wanted.session]);
    server.args(["--width", &size.width.to_string(), "--height", &size.height.to_string()]);
    server.args(["--cell", &format!("{}x{}", size.cell_w, size.cell_h)]);
    if !wanted.persist {
        server.arg("--no-persist");
    }
    if wanted.tied {
        server.arg("--tied");
    }
    if !wanted.command.is_empty() {
        server.arg("--").args(wanted.command);
    }
    let mut child = server.stdin(Stdio::null()).stdout(Stdio::piped()).spawn()?;
    let mut word = String::new();
    if let Some(out) = child.stdout.take() {
        io::BufReader::new(out).read_line(&mut word)?;
    }
    let word = word.trim_end();
    if word == "ready" {
        return Ok(true);
    }
    // Anything else ends the server, so it can be waited for.
    child.wait()?;
    match word.strip_prefix("error: ") {
        _ if word == "busy" => Ok(false),
        Some(error) => Err(failed(error.to_string())),
        None => Err(failed("the server ended before it was ready".into())),
    }
}

/// A connection to the server of a session, which is started if need be. The flag says that it was.
pub fn connect_or_start(wanted: &Wanted, size: Size) -> io::Result<(Wire, bool)> {
    let dir = runtime::dir()?;
    let end = Instant::now() + PATIENCE;
    let mut started = false;
    loop {
        if let Some(stream) = runtime::connect(&dir, wanted.session)? {
            return Ok((Wire::new(stream, proto::MAX_FROM_SERVER)?, started));
        }
        if Instant::now() >= end {
            let session = wanted.session;
            return Err(failed(format!("the server of session {session:?} does not answer")));
        }
        started = start_server(wanted, size)?;
        if !started {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Starts the server of a session, with nobody showing it.
pub fn start(wanted: &Wanted, size: Size) -> io::Result<()> {
    let dir = runtime::dir()?;
    if runtime::connect(&dir, wanted.session)?.is_some() || !start_server(wanted, size)? {
        return Err(failed(format!("session {:?} is running already", wanted.session)));
    }
    Ok(())
}

/// Ends the server of a session and waits until it is gone. What is saved stays.
pub fn kill(session: &str) -> io::Result<()> {
    let dir = runtime::dir()?;
    let Some(stream) = runtime::connect(&dir, session)? else {
        return Err(failed(format!("session {session:?} is not running")));
    };
    let mut wire = Wire::new(stream, proto::MAX_FROM_SERVER)?;
    wire.tell_server(&ToServer::Hello(proto::VERSION));
    wire.tell_server(&ToServer::Kill);
    let end = Instant::now() + PATIENCE;
    let mut open = true;
    while open && Instant::now() < end {
        wire.send()?;
        let events = if wire.waiting() > 0 { pty::POLLIN | pty::POLLOUT } else { pty::POLLIN };
        pty::poll(&mut [pty::pollfd { fd: wire.fd(), events, revents: 0 }], 100)?;
        open = wire.receive()?;
        while let Some((kind, payload)) = wire.frame()? {
            match ToClient::decode(kind, payload) {
                Some(ToClient::Reply { ok: false, text }) => return Err(failed(text)),
                Some(ToClient::Bye { message, code }) if code != 0 => return Err(failed(message)),
                _ => {}
            }
        }
    }
    runtime::wait_until_gone(&dir, session, PATIENCE)
}

/// Asks the running server of a session for something and returns its answer. No server is started.
pub fn ask(session: &str, pane: Option<u32>, wish: Wish) -> io::Result<String> {
    let dir = runtime::dir()?;
    let Some(stream) = runtime::connect(&dir, session)? else {
        return Err(failed(format!("session {session:?} is not running")));
    };
    let mut wire = Wire::new(stream, proto::MAX_FROM_SERVER)?;
    wire.tell_server(&ToServer::Hello(proto::VERSION));
    wire.tell_server(&ToServer::Control { pane, wish });
    let end = Instant::now() + PATIENCE;
    let mut open = true;
    while open && Instant::now() < end {
        wire.send()?;
        let events = if wire.waiting() > 0 { pty::POLLIN | pty::POLLOUT } else { pty::POLLIN };
        pty::poll(&mut [pty::pollfd { fd: wire.fd(), events, revents: 0 }], 100)?;
        open = wire.receive()?;
        while let Some((kind, payload)) = wire.frame()? {
            match ToClient::decode(kind, payload) {
                Some(ToClient::Reply { ok: true, text }) => return Ok(text),
                Some(ToClient::Reply { ok: false, text } | ToClient::Bye { message: text, .. }) => {
                    return Err(failed(text))
                }
                _ => {}
            }
        }
    }
    Err(failed(format!("the server of session {session:?} did not answer")))
}

/// Writes to the terminal outside, which may be set not to block.
pub fn write_out(out: &mut File, mut bytes: &[u8]) -> io::Result<()> {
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

fn terminal_size() -> (u16, u16) {
    pty::terminal_size(0).or_else(|| pty::terminal_size(1)).unwrap_or((80, 24))
}

/// How a session stopped being shown: what to say, and the exit code.
type Ending = (String, u8);

fn lost() -> Ending {
    ("lost the connection to the server".into(), 1)
}

/// Passes keys and views back and forth until one side is done.
fn converse(wire: &mut Wire, config: &Config, painter: &mut Painter) -> io::Result<Ending> {
    let mut input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut out = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let (mut cols, mut rows) = terminal_size();
    let mut model = Model::default();
    let mut keys = Keys::new(config.prefix);
    let mut buf = vec![0; proto::CHUNK];
    while !pty::told_to_end() {
        let mut draw = false;
        if pty::resized() {
            (cols, rows) = terminal_size();
            wire.tell_server(&ToServer::Resize(Size::cells(cols, rows)));
            painter.clear();
            draw = true;
        }
        if wire.send().is_err() {
            // What the server said before it went is still to be read.
            if !hear(wire, &mut model, &mut draw)?.1 {
                return Ok(lost());
            }
        }
        let socket = if wire.waiting() > 0 { pty::POLLIN | pty::POLLOUT } else { pty::POLLIN };
        let keyboard = if wire.waiting() < MAX_UNSENT { input.as_raw_fd() } else { -1 };
        let mut fds = [
            pty::pollfd { fd: keyboard, events: pty::POLLIN, revents: 0 },
            pty::pollfd { fd: wire.fd(), events: socket, revents: 0 },
        ];
        // A signal that arrives just before the wait is seen when it ends.
        pty::poll(&mut fds, if draw { 0 } else { 200 })?;
        let readable = pty::POLLIN | pty::POLLHUP | pty::POLLERR;
        if fds[0].revents & readable != 0 {
            match input.read(&mut buf) {
                Ok(n) if n > 0 => {
                    let page = model.focused().map_or(1, |p| u32::from(p.rows.saturating_sub(1)));
                    for message in keys.feed(&buf[..n], page) {
                        wire.tell_server(&message);
                    }
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                // The terminal outside is gone.
                _ => break,
            }
        }
        if fds[1].revents & readable != 0 {
            let (ending, open) = hear(wire, &mut model, &mut draw)?;
            if let Some(ending) = ending {
                return Ok(ending);
            }
            if !open {
                return Ok(lost());
            }
        }
        if draw && model.view.is_some() {
            let frame = painter.paint(&model, config, cols.into(), rows.into());
            if write_out(&mut out, &frame).is_err() {
                break;
            }
        }
    }
    Ok((String::new(), 0))
}

/// Takes what the server sent. Returns how it ends, if it said so, and whether the connection is open.
fn hear(wire: &mut Wire, model: &mut Model, draw: &mut bool) -> io::Result<(Option<Ending>, bool)> {
    let open = wire.receive().unwrap_or(false);
    while let Some((kind, payload)) = wire.frame()? {
        match ToClient::decode(kind, payload) {
            Some(ToClient::View(view)) => {
                model.apply(view);
                *draw = true;
            }
            Some(ToClient::Bye { message, code }) => return Ok((Some((message, code)), open)),
            // A terminal client asks for no text.
            Some(ToClient::Reply { .. } | ToClient::Clipboard(_)) => {}
            None => return Err(failed("the server said something this feet does not understand".into())),
        }
    }
    Ok((None, open))
}

/// Shows a session in the terminal feet runs in. Returns the exit code.
pub fn attach(wanted: &Wanted) -> io::Result<u8> {
    let session = wanted.session;
    if std::env::var_os("FEET_SESSION").is_some_and(|own| own == session) {
        return Err(failed(format!("this is session {session:?}; it cannot be shown inside itself")));
    }
    // Said first: without a safe place for the socket nothing else matters.
    runtime::dir()?;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(failed("attach needs a terminal".into()));
    }
    let (config, complaints) = config::load();
    for line in complaints {
        eprintln!("feet: {line}");
    }
    let (cols, rows) = terminal_size();
    let size = Size::cells(cols, rows);
    let (mut wire, started) = connect_or_start(wanted, size)?;
    if !started && !wanted.command.is_empty() {
        eprintln!("feet: session {session} is already running; the command was not started");
    }
    wire.tell_server(&ToServer::Hello(proto::VERSION));
    wire.tell_server(&ToServer::Attach { size, no_persist: !wanted.persist });

    pty::catch_signals()?;
    let mut painter = Painter::default();
    let mut out = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let result = {
        let _raw = pty::RawMode::enable(io::stdin().as_raw_fd())?;
        let enter = format!("\x1b[?1049h\x1b[0m\x1b[H\x1b[2J\x1b]2;feet: {session}\x1b\\");
        let result =
            write_out(&mut out, enter.as_bytes()).and_then(|()| converse(&mut wire, &config, &mut painter));
        let mut leave = painter.leave();
        leave.extend_from_slice(b"\x1b[0m\x1b[?25h\x1b[?1049l");
        // The terminal may be gone already.
        let _ = write_out(&mut out, &leave);
        result
    };
    let (message, code) = result?;
    if !message.is_empty() {
        // Not eprintln!, which panics when the terminal is gone.
        let _ = writeln!(io::stderr(), "feet: {session}: {message}");
    }
    Ok(code)
}

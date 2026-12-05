//! `feet window`: one window on one session. It is a client like the one in a terminal: everything the session
//! is lives in the server, and a window that goes away takes nothing with it.

use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use lazyui::input::{Event, Mods};
use lazyui::wl::panel::State;
use lazyui::wl::window::Window;
use lazyui::wl::wire::{self, Arg, Conn, Msg};
use lazyui::wl::xkb::Xkb;
use lazyui::wl::{find, registry, Global};

use crate::client::{self, Wanted};
use crate::config::{self, Config};
use crate::draw::Model;
use crate::proto::{self, Size, ToClient, ToServer, Wire};
use crate::{pty, runtime, server, store};

use super::clipboard::{Board, Clipboard, MANAGERS};
use super::font::Font;
use super::keys::{encode, shortcut, Shortcut};
use super::mouse::{Act, Button, Mouse, Pointer, Selection};
use super::paint::{paint, Picture};

const DISPLAY: u32 = 1;
/// A window as big as a terminal of 80 by 24, for a session whose window has no size on record.
const COLS: u32 = 80;
const ROWS: u32 = 24;
/// How long something feet itself has to say stays on screen.
const NOTICE: Duration = Duration::from_secs(10);
/// Windows without a name are of these sessions: `default`, `default-2`, and so on.
const MOST_UNNAMED: u32 = 99;
/// Windows made for one command are of the sessions `cmd-1`, `cmd-2`, and so on.
const MOST_COMMANDS: u32 = 999;

fn failed(text: String) -> io::Error {
    io::Error::other(text)
}

/// The name of a session no window shows and the lock that keeps it so.
fn claim(dir: &std::path::Path, session: Option<&str>) -> io::Result<(String, File)> {
    if let Some(name) = session {
        if let Some(lock) = runtime::handed_window_lock(dir, name) {
            return Ok((name.into(), lock));
        }
        return match runtime::window_lock(dir, name)? {
            Some(lock) => Ok((name.into(), lock)),
            None => Err(failed(format!("session {name:?} already has a window"))),
        };
    }
    for number in 1..=MOST_UNNAMED {
        let name = if number == 1 { "default".into() } else { format!("default-{number}") };
        if let Some(lock) = runtime::window_lock(dir, &name)? {
            return Ok((name, lock));
        }
    }
    Err(failed("too many windows without a name".into()))
}

/// A session for one command: no window shows it and no server has it.
fn claim_new(dir: &std::path::Path) -> io::Result<(String, File)> {
    for number in 1..=MOST_COMMANDS {
        let name = format!("cmd-{number}");
        let Some(lock) = runtime::window_lock(dir, &name)? else { continue };
        // Taken and given back at once: it only says that no server is running, or still ending.
        if runtime::lock(dir, &name)?.is_some() {
            return Ok((name, lock));
        }
    }
    Err(failed("too many windows for commands".into()))
}

/// Starts this window again with its session named on the command line, so that whoever starts it once more from
/// there, as a compositor that restores its windows does, gets the same session. Returns only if that failed.
fn start_named(session: &str, lock: File) -> io::Error {
    let mut args = std::env::args_os();
    let mut again = Command::new("/proc/self/exe");
    again.arg0(args.next().unwrap_or_else(|| "feet".into()));
    // What is left starts with `window`, or is nothing when feet was started alone.
    again.arg("window").arg(session).args(args.skip(1)).stdin(lock);
    again.exec()
}

/// Why a window goes.
enum Ending {
    /// The user closed it.
    Closed,
    /// The server said goodbye.
    Bye { message: String, code: u8 },
    /// The window was told to end.
    Told,
    /// The server is gone without a word.
    NoServer,
}

/// What the wheel has done since the last frame of the pointer.
#[derive(Default)]
struct Wheel {
    notches: i32,
    distance: f64,
    /// Distance not yet worth a notch.
    left: f64,
}

#[derive(Default)]
struct Seat {
    id: u32,
    version: u32,
    pointer: u32,
    keyboard: u32,
    /// `wp_cursor_shape_manager_v1`, and its device for the pointer.
    shapes: u32,
    shape: u32,
    shown_shape: u32,
    entered: u32,
}

struct Keyboard {
    xkb: Xkb,
    mods: Mods,
    focused: bool,
    /// Repeats per second and the wait before the first, in milliseconds.
    rate: u32,
    delay: u32,
    /// The key held down and when it comes again.
    repeat: Option<(u32, Instant)>,
}

struct App {
    conn: Conn,
    window: Window,
    config: Config,
    font: Font,
    server: Wire,
    model: Model,
    mouse: Mouse,
    clipboard: Clipboard,
    seat: Seat,
    keyboard: Keyboard,
    /// Where the pointer is, in pixels of the picture.
    at: (u32, u32),
    wheel: Wheel,
    /// Descriptors that came and wait for the event they belong to.
    fds: VecDeque<OwnedFd>,
    /// The serial of the last key or button.
    serial: u32,
    /// Texts asked of the server, in order, and what each is for.
    copies: VecDeque<(Board, u32)>,
    picture: Picture,
    dirty: bool,
    /// The callback of the frame the compositor has not yet shown, and the ids free to be used again.
    frame: Option<u32>,
    callbacks: HashSet<u32>,
    free: Vec<u32>,
    sent: Size,
    notice: Option<(String, Instant)>,
    /// Where the window is noted as open; `None` for a session that is not saved.
    noted: Option<PathBuf>,
    session: String,
}

impl App {
    fn size(&self) -> Size {
        let (width, height) = self.window.size();
        let scale = self.window.scale();
        Size {
            width: width * scale,
            height: height * scale,
            cell_w: self.font.width() * scale,
            cell_h: self.font.height() * scale,
        }
    }

    fn tell(&mut self, message: ToServer) {
        self.server.tell_server(&message);
    }

    fn say(&mut self, text: String) {
        eprintln!("feet: {text}");
        self.notice = Some((format!("feet: {text}"), Instant::now() + NOTICE));
        self.dirty = true;
    }

    fn note_window(&mut self) {
        let Some(root) = &self.noted else { return };
        if let Err(error) = store::save_window(root, &self.session, self.window.size()) {
            self.say(format!("the window is not noted for `feet reopen`: {error}"));
            self.noted = None;
        }
    }

    fn forget_window(&mut self) {
        if let Some(root) = &self.noted {
            if let Err(error) = store::forget_window(root, &self.session) {
                eprintln!("feet: {error}");
            }
        }
    }

    /// The compositor changed the size or the scale.
    fn resized(&mut self) {
        let size = self.size();
        if size != self.sent {
            self.sent = size;
            self.tell(ToServer::Resize(size));
        }
        self.note_window();
        self.dirty = true;
    }

    fn copy(&mut self, selection: Selection, board: Board) {
        let (from, to) = (selection.anchor.min(selection.head), selection.anchor.max(selection.head));
        self.tell(ToServer::Copy { pane: selection.pane, from, to });
        self.copies.push_back((board, self.serial));
    }

    fn act(&mut self, acts: Vec<Act>) -> io::Result<()> {
        for act in acts {
            match act {
                Act::Tell(message) => self.tell(message),
                Act::Copy(selection) => self.copy(selection, Board::Primary),
                Act::PastePrimary => self.clipboard.paste(&mut self.conn, Board::Primary)?,
            }
        }
        Ok(())
    }

    fn key(&mut self, code: u32) -> io::Result<()> {
        let mods = self.keyboard.mods;
        // The modifiers come from `mods`: lazyUI's key drops Shift from a chord, and a shortcut needs it.
        let Some(Event::Key(key, _)) = self.keyboard.xkb.key(code, mods) else { return Ok(()) };
        self.dirty |= self.notice.take().is_some();
        match shortcut(key, mods) {
            Some(Shortcut::Tell(message)) => self.tell(message),
            Some(Shortcut::Copy) => {
                if let Some(selection) = self.mouse.selection {
                    self.copy(selection, Board::Clipboard);
                }
            }
            Some(Shortcut::Paste) => self.clipboard.paste(&mut self.conn, Board::Clipboard)?,
            Some(Shortcut::Page(pages)) => {
                if let Some(pane) = self.model.focused() {
                    let page = i32::from(pane.rows.saturating_sub(1).max(1));
                    let message = ToServer::ScrollPane { pane: pane.id, by: pages * page };
                    self.tell(message);
                }
            }
            Some(Shortcut::Search) => {}
            None => {
                let modes = self.model.focused().map_or(0, |p| p.modes);
                let bytes = encode(key, mods, modes);
                if !bytes.is_empty() {
                    self.dirty |= self.mouse.selection.is_some();
                    self.mouse.clear();
                    self.tell(ToServer::Input(bytes));
                }
            }
        }
        Ok(())
    }

    fn keyboard_event(&mut self, message: &Msg) -> io::Result<()> {
        let mut reader = message.reader();
        match message.opcode {
            // The keymap: its format, then its size; the file comes beside the message.
            0 => {
                let (format, size) = (reader.u32()?, reader.u32()?);
                let Some(fd) = self.fds.pop_front() else { return Ok(()) };
                if format != 1 || size > 4 << 20 {
                    self.say("the compositor's keymap is of a kind feet cannot read".into());
                    return Ok(());
                }
                let mut text = vec![0; size as usize];
                File::from(fd).read_exact_at(&mut text, 0)?;
                self.keyboard.xkb.set_keymap(&text)?;
            }
            1 => self.keyboard.focused = true,
            2 => {
                self.keyboard.focused = false;
                self.keyboard.repeat = None;
            }
            3 => {
                let (serial, _time, code, state) = (reader.u32()?, reader.u32()?, reader.u32()?, reader.u32()?);
                self.serial = serial;
                if state == 1 {
                    self.key(code)?;
                    if self.keyboard.rate > 0 && self.keyboard.xkb.key_repeats(code) {
                        let wait = Duration::from_millis(self.keyboard.delay.into());
                        self.keyboard.repeat = Some((code, Instant::now() + wait));
                    }
                } else if self.keyboard.repeat.is_some_and(|r| r.0 == code) {
                    self.keyboard.repeat = None;
                }
                return Ok(());
            }
            4 => {
                let _serial = reader.u32()?;
                let (down, latched, locked, group) = (reader.u32()?, reader.u32()?, reader.u32()?, reader.u32()?);
                self.keyboard.mods = self.keyboard.xkb.update_mask(down, latched, locked, group);
                return Ok(());
            }
            5 => {
                (self.keyboard.rate, self.keyboard.delay) = (reader.u32()?.min(1000), reader.u32()?);
                return Ok(());
            }
            _ => return Ok(()),
        }
        self.dirty = true;
        Ok(())
    }

    fn repeat(&mut self) -> io::Result<()> {
        let Some((code, due)) = self.keyboard.repeat else { return Ok(()) };
        if Instant::now() >= due {
            // From now, not from when it was due: a window that was held up does not type a burst.
            let next = Instant::now() + Duration::from_secs(1) / self.keyboard.rate.max(1);
            self.keyboard.repeat = Some((code, next));
            self.key(code)?;
        }
        Ok(())
    }

    /// Gives the pointer the shape that fits what is under it.
    fn shape(&mut self) -> io::Result<()> {
        let Some(view) = &self.model.view else { return Ok(()) };
        // The numbers of wp_cursor_shape_device_v1.
        let shape = match self.mouse.pointer(view, self.at) {
            Pointer::Text => 9,
            Pointer::ColResize => 30,
            Pointer::RowResize => 31,
        };
        if self.seat.shape != 0 && shape != self.seat.shown_shape {
            let args = [Arg::U32(self.seat.entered), Arg::U32(shape)];
            self.conn.send(self.seat.shape, 1, &args, &[])?;
            self.seat.shown_shape = shape;
        }
        Ok(())
    }

    fn moved(&mut self, x: f64, y: f64) {
        let scale = f64::from(self.window.scale());
        let pixel = |v: f64| (v * scale).max(0.0) as u32;
        self.at = (pixel(x), pixel(y));
    }

    fn turn(&mut self) -> io::Result<()> {
        let mut notches = std::mem::take(&mut self.wheel.notches);
        let distance = std::mem::take(&mut self.wheel.distance);
        // A wheel says its notches; a touchpad only a distance, of which ten make one.
        if notches == 0 {
            self.wheel.left += distance;
            notches = (self.wheel.left / 10.0) as i32;
            self.wheel.left -= f64::from(notches) * 10.0;
        } else {
            self.wheel.left = 0.0;
        }
        if notches != 0 {
            if let Some(view) = &self.model.view {
                let acts = self.mouse.wheel(view, self.at, notches, self.keyboard.mods);
                self.act(acts)?;
            }
        }
        Ok(())
    }

    fn pointer_event(&mut self, message: &Msg) -> io::Result<()> {
        let mut reader = message.reader();
        let mods = self.keyboard.mods;
        let selection = self.mouse.selection;
        match message.opcode {
            0 => {
                self.seat.entered = reader.u32()?;
                let _surface = reader.u32()?;
                let (x, y) = (reader.fixed()?, reader.fixed()?);
                self.moved(x, y);
                self.seat.shown_shape = 0;
                self.shape()?;
            }
            2 => {
                let _time = reader.u32()?;
                let (x, y) = (reader.fixed()?, reader.fixed()?);
                self.moved(x, y);
                if let Some(view) = &self.model.view {
                    let acts = self.mouse.motion(view, self.at, mods);
                    self.act(acts)?;
                }
                self.shape()?;
            }
            3 => {
                let (serial, _time, code, state) = (reader.u32()?, reader.u32()?, reader.u32()?, reader.u32()?);
                self.serial = serial;
                let button = match code {
                    0x110 => Button::Left,
                    0x111 => Button::Right,
                    0x112 => Button::Middle,
                    _ => return Ok(()),
                };
                if let Some(view) = &self.model.view {
                    let acts = match state {
                        1 => self.mouse.press(view, button, self.at, mods),
                        _ => self.mouse.release(view, button, self.at, mods),
                    };
                    self.act(acts)?;
                }
            }
            4 => {
                let (_time, axis, value) = (reader.u32()?, reader.u32()?, reader.fixed()?);
                if axis == 0 {
                    self.wheel.distance += value;
                    // Before version 5 nothing says that a group of events is complete.
                    if self.seat.version < 5 {
                        self.turn()?;
                    }
                }
            }
            5 => self.turn()?,
            8 => {
                let (axis, notches) = (reader.u32()?, reader.i32()?);
                if axis == 0 {
                    self.wheel.notches = self.wheel.notches.saturating_add(notches);
                }
            }
            _ => {}
        }
        self.dirty |= self.mouse.selection != selection;
        Ok(())
    }

    fn seat_event(&mut self, message: &Msg) -> io::Result<()> {
        if message.opcode != 0 {
            return Ok(());
        }
        let capabilities = message.reader().u32()?;
        if capabilities & 1 != 0 && self.seat.pointer == 0 {
            self.seat.pointer = self.conn.new_id();
            self.conn.send(self.seat.id, 0, &[Arg::New(self.seat.pointer)], &[])?;
            if self.seat.shapes != 0 {
                self.seat.shape = self.conn.new_id();
                let args = [Arg::New(self.seat.shape), Arg::Obj(self.seat.pointer)];
                self.conn.send(self.seat.shapes, 1, &args, &[])?;
            }
        }
        if capabilities & 2 != 0 && self.seat.keyboard == 0 {
            self.seat.keyboard = self.conn.new_id();
            self.conn.send(self.seat.id, 1, &[Arg::New(self.seat.keyboard)], &[])?;
        }
        Ok(())
    }

    /// One event of the compositor. Returns how the window ends if it does.
    fn compositor(&mut self, message: &Msg) -> io::Result<Option<Ending>> {
        // This also answers pings and reports the compositor's errors.
        match self.window.handle(&mut self.conn, message)? {
            State::Open => {}
            State::Resized => self.resized(),
            State::Closed => return Ok(Some(Ending::Closed)),
        }
        if message.obj == DISPLAY && message.opcode == 1 {
            let id = message.reader().u32()?;
            if self.callbacks.remove(&id) {
                self.free.push(id);
            }
        } else if Some(message.obj) == self.frame {
            self.frame = None;
        } else if message.obj == self.seat.id {
            self.seat_event(message)?;
        } else if message.obj == self.seat.keyboard {
            self.keyboard_event(message)?;
        } else if message.obj == self.seat.pointer {
            self.pointer_event(message)?;
        } else {
            self.clipboard.handle(&mut self.conn, message, &mut self.fds)?;
        }
        Ok(None)
    }

    /// Takes what the server sent. Returns how the window ends if it does.
    fn hear(&mut self) -> io::Result<Option<Ending>> {
        let open = self.server.receive().unwrap_or(false);
        while let Some((kind, payload)) = self.server.frame()? {
            match ToClient::decode(kind, payload) {
                Some(ToClient::View(view)) => {
                    self.model.apply(view);
                    if let Some(view) = &self.model.view {
                        self.mouse.follow(view);
                    }
                    self.dirty = true;
                }
                Some(ToClient::Bye { message, code }) => return Ok(Some(Ending::Bye { message, code })),
                Some(ToClient::Clipboard(text)) => {
                    if let Some((board, serial)) = self.copies.pop_front() {
                        if !text.is_empty() {
                            self.clipboard.set(&mut self.conn, board, text, serial)?;
                        }
                    }
                }
                Some(ToClient::Reply { .. }) => {}
                None => return Err(failed("the server said something this feet does not understand".into())),
            }
        }
        Ok((!open).then_some(Ending::NoServer))
    }

    /// Puts a new picture on screen if there is one to show and the compositor is ready for it.
    fn draw(&mut self) -> io::Result<()> {
        let size = self.size();
        // A view made for another size is not shown: the one for this size is on its way.
        let fits = self.model.view.as_ref().is_some_and(|v| v.size == size.clamped());
        if !self.dirty || self.frame.is_some() || !fits {
            return Ok(());
        }
        if (self.picture.width, self.picture.height) != (size.width, size.height) {
            self.picture = Picture::new(size.width, size.height);
        }
        // feet's own message has the place of the server's when that has none.
        let own = self.notice.as_ref().map(|n| &n.0);
        let borrowed = match (own, &mut self.model.view) {
            (Some(own), Some(view)) if view.message.is_empty() => {
                view.message.clone_from(own);
                true
            }
            _ => false,
        };
        let scale = self.window.scale();
        let selection = self.mouse.selection;
        let focused = self.keyboard.focused;
        let (model, config, font) = (&self.model, &self.config, &mut self.font);
        paint(&mut self.picture, model, config, font, scale, selection.as_ref(), focused);
        if let Some(view) = self.model.view.as_mut().filter(|_| borrowed) {
            view.message.clear();
        }
        let callback = self.free.pop().unwrap_or_else(|| self.conn.new_id());
        self.conn.send(self.window.surface(), 3, &[Arg::New(callback)], &[])?;
        self.callbacks.insert(callback);
        self.frame = Some(callback);
        self.window.draw(&mut self.conn, &self.picture.pixels)?;
        self.dirty = false;
        Ok(())
    }

    fn converse(&mut self) -> io::Result<Ending> {
        loop {
            if pty::told_to_end() {
                return Ok(Ending::Told);
            }
            while let Some(mut message) = self.conn.take()? {
                self.fds.extend(message.fds.drain(..));
                if let Some(ending) = self.compositor(&message)? {
                    return Ok(ending);
                }
            }
            self.repeat()?;
            self.clipboard.expire();
            if self.notice.as_ref().is_some_and(|n| n.1 <= Instant::now()) {
                self.notice = None;
                self.dirty = true;
            }
            self.draw()?;
            if self.server.send().is_err() {
                // What the server said before it went is still to be read.
                return Ok(self.hear()?.unwrap_or(Ending::NoServer));
            }

            let wait = self.keyboard.repeat.map_or(Duration::from_millis(200), |r| {
                r.1.saturating_duration_since(Instant::now()).min(Duration::from_millis(200))
            });
            let socket = if self.server.waiting() > 0 { pty::POLLIN | pty::POLLOUT } else { pty::POLLIN };
            let mut fds = [
                pty::pollfd { fd: self.conn.raw_fd(), events: pty::POLLIN, revents: 0 },
                pty::pollfd { fd: self.server.fd(), events: socket, revents: 0 },
                pty::pollfd { fd: self.clipboard.waiting().unwrap_or(-1), events: pty::POLLIN, revents: 0 },
            ];
            // Rounded up, so that a wait for a repeat does not end just before it is due.
            pty::poll(&mut fds, wait.as_micros().div_ceil(1000) as i32)?;
            let readable = pty::POLLIN | pty::POLLHUP | pty::POLLERR;
            if fds[1].revents & readable != 0 {
                if let Some(ending) = self.hear()? {
                    return Ok(ending);
                }
            }
            if fds[2].revents & readable != 0 {
                if let Some((text, cut)) = self.clipboard.read() {
                    if cut {
                        self.say("the paste was too long and has been cut at 1 MB".into());
                    }
                    if !text.is_empty() {
                        self.tell(ToServer::Paste(text));
                    }
                }
            }
            if fds[0].revents & readable != 0 {
                self.conn.fill()?;
            }
        }
    }

    /// True if, a while from now, the compositor still answers and nothing has told the window to end. At power
    /// off and at logout the shells, the server and the compositor end in no certain order, and a session that
    /// seems to end then must not cost the window its place on the list.
    fn nothing_else_is_ending(&mut self) -> bool {
        let end = Instant::now() + server::GRACE;
        while Instant::now() < end {
            if pty::told_to_end() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let callback = self.conn.new_id();
        if self.conn.send(DISPLAY, 0, &[Arg::New(callback)], &[]).is_err() {
            return false;
        }
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until && !pty::told_to_end() {
            match self.conn.take() {
                Ok(Some(message)) if message.obj == callback => return true,
                Ok(Some(_)) => continue,
                Ok(None) => {}
                Err(_) => return false,
            }
            let mut fds = [pty::pollfd { fd: self.conn.raw_fd(), events: pty::POLLIN, revents: 0 }];
            if pty::poll(&mut fds, 100).is_err() || (fds[0].revents != 0 && self.conn.fill().is_err()) {
                return false;
            }
        }
        false
    }

    /// What is left to do when the window goes. Returns the exit code.
    fn leave(mut self, ending: Ending) -> u8 {
        match ending {
            Ending::Closed => {
                self.forget_window();
                self.tell(ToServer::Detach);
                let _ = self.server.send();
                let _ = self.window.close(&mut self.conn);
                0
            }
            Ending::Bye { message, code } => {
                if !message.is_empty() {
                    eprintln!("feet: {}: {message}", self.session);
                }
                // With another code the server was stopped or failed: the window is to come back.
                if code == 0 {
                    let surface = self.window.surface();
                    // Off the screen at once, whatever happens to the list.
                    let hidden = self.conn.send(surface, 1, &[Arg::Obj(0), Arg::I32(0), Arg::I32(0)], &[]);
                    let hidden = hidden.and_then(|()| self.conn.send(surface, 6, &[], &[]));
                    if hidden.is_ok() && self.nothing_else_is_ending() {
                        self.forget_window();
                    }
                }
                code
            }
            Ending::Told => 0,
            Ending::NoServer => {
                eprintln!("feet: {}: lost the connection to the server", self.session);
                1
            }
        }
    }
}

fn bind(conn: &mut Conn, registry: u32, global: &Global, version: u32) -> io::Result<u32> {
    let id = conn.new_id();
    let args =
        [Arg::U32(global.name), Arg::Str(&global.interface), Arg::U32(global.version.min(version)), Arg::New(id)];
    conn.send(registry, 0, &args, &[])?;
    Ok(id)
}

/// Shows a session in a window until one of them ends. Returns the exit code.
pub fn run(session: Option<&str>, persist: bool, command: &[OsString]) -> io::Result<u8> {
    let dir = runtime::dir()?;
    let unnamed = session.is_none();
    let (session, lock) = claim(&dir, session)?;
    if unnamed {
        return Err(start_named(&session, lock));
    }
    let _lock = lock;
    let title = format!("feet: {session}");
    // The compositor can tell the windows apart, and place each again, by this name.
    let app_id = format!("feet.{session}");
    show(Wanted { session: &session, persist, tied: false, command }, &title, &app_id)
}

/// Runs a command in a window of its own: nothing is saved, and the two end together. Returns the exit code.
pub fn execute(command: &[OsString]) -> io::Result<u8> {
    let (session, _lock) = claim_new(&runtime::dir()?)?;
    let program = command.first().map(std::path::Path::new).and_then(|p| p.file_name()).unwrap_or_default();
    let title = format!("feet: {}", program.to_string_lossy());
    // One name for all of them: what restores windows starts each again from its command line.
    show(Wanted { session: &session, persist: false, tied: true, command }, &title, "feet")
}

fn show(wanted: Wanted, title: &str, app_id: &str) -> io::Result<u8> {
    let (session, persist) = (wanted.session.to_string(), wanted.persist);
    let (config, complaints) = config::load();
    let (font, missing) = Font::load(&config.font);
    let root = if persist { Some(store::root()?) } else { None };

    let unreachable = |e| failed(format!("cannot reach a Wayland compositor: {e}"));
    let mut conn = wire::connect().map_err(unreachable)?;
    let (registry, globals) = registry(&mut conn)?;
    let size = root.as_deref().and_then(|root| store::window_size(root, &session));
    let size = size.unwrap_or((COLS * font.width(), ROWS * font.height()));
    let window = Window::open(&mut conn, registry, &globals, title, app_id, size)?;

    let mut clipboard = Clipboard::default();
    let mut seat = Seat::default();
    if let Some(global) = find(&globals, "wp_cursor_shape_manager_v1") {
        seat.shapes = bind(&mut conn, registry, global, 1)?;
    }
    for (board, interface) in MANAGERS {
        if let Some(global) = find(&globals, interface) {
            let version = if board == Board::Clipboard { 3 } else { 1 };
            clipboard.manager(board, bind(&mut conn, registry, global, version)?);
        }
    }
    let global = find(&globals, "wl_seat").ok_or_else(|| failed("the compositor has no wl_seat".into()))?;
    seat.version = global.version.min(5);
    seat.id = bind(&mut conn, registry, global, 5)?;
    clipboard.seat(&mut conn, seat.id)?;
    let keyboard =
        Keyboard { xkb: Xkb::load()?, mods: Mods::NONE, focused: false, rate: 25, delay: 600, repeat: None };

    let scale = window.scale();
    let size = Size {
        width: window.size().0 * scale,
        height: window.size().1 * scale,
        cell_w: font.width() * scale,
        cell_h: font.height() * scale,
    };
    let (mut server, started) = client::connect_or_start(&wanted, size)?;
    if !started && wanted.tied {
        return Err(failed(format!("session {session} is already running; the command was not started")));
    }
    if !started && !wanted.command.is_empty() {
        eprintln!("feet: session {session} is already running; the command was not started");
    }
    server.tell_server(&ToServer::Hello(proto::VERSION));
    server.tell_server(&ToServer::Attach { size, no_persist: !persist });
    pty::catch_signals()?;

    let mut app = App {
        conn,
        window,
        config,
        font,
        server,
        model: Model::default(),
        mouse: Mouse::default(),
        clipboard,
        seat,
        keyboard,
        at: (0, 0),
        wheel: Wheel::default(),
        fds: VecDeque::new(),
        serial: 0,
        copies: VecDeque::new(),
        picture: Picture::new(0, 0),
        dirty: true,
        frame: None,
        callbacks: HashSet::new(),
        free: Vec::new(),
        sent: size,
        notice: None,
        noted: root,
        session,
    };
    for line in complaints.into_iter().chain(missing) {
        app.say(line);
    }
    app.note_window();
    match app.converse() {
        Ok(ending) => Ok(app.leave(ending)),
        // The compositor went away or something failed: the window stays on the list.
        Err(error) => Err(error),
    }
}

/// Starts a window for each session that had one and has none now.
pub fn reopen() -> io::Result<u8> {
    let dir = runtime::dir()?;
    let mut started = 0;
    for name in store::windows(&store::root()?)? {
        // Taken and given back at once: the new window takes it for itself.
        if runtime::window_lock(&dir, &name)?.is_none() {
            continue;
        }
        let mut window = Command::new("/proc/self/exe");
        window.arg0("feet").args(["window", &name]);
        // A group of its own: Ctrl+C where `reopen` was typed does not reach the windows.
        window.stdin(Stdio::null()).stdout(Stdio::null()).process_group(0);
        window.spawn()?;
        started += 1;
    }
    match started {
        0 => println!("feet: no window to reopen"),
        n => println!("feet: windows reopened: {n}"),
    }
    Ok(0)
}

//! A pretend Wayland compositor on a socket in a test's own runtime directory. It speaks as much of the protocol
//! as `feet window` uses, keeps the pixels of each frame, and plays the keyboard, the mouse and the clipboard.
//! No real desktop takes any part.
#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use feet::pty;
use lazyui::wl::wire::{Arg, Conn, Msg};

use super::common::{Dirs, BIN};

pub const DISPLAY_NAME: &str = "wayland-feet-test";
const PATIENCE: Duration = Duration::from_secs(30);

pub const BLACK: u32 = 0xff00_0000;
pub const GREEN: u32 = 0xff00_ff88;
pub const DARK_GREEN: u32 = 0xff00_552d;

/// The size of a cell of the fixture font.
pub const CW: u32 = 6;
pub const CH: u32 = 13;

pub const SHIFT: u32 = 1;
pub const CTRL: u32 = 4;
pub const ALT: u32 = 8;
pub const ALTGR: u32 = 128;

pub mod code {
    pub const W: u32 = 17;
    pub const E: u32 = 18;
    pub const O: u32 = 24;
    pub const A: u32 = 30;
    pub const D: u32 = 32;
    pub const X: u32 = 45;
    pub const C: u32 = 46;
    pub const V: u32 = 47;
    pub const ENTER: u32 = 28;
    pub const UP: u32 = 103;
    pub const PAGE_UP: u32 = 104;
    pub const LEFT: u32 = 105;
    pub const RIGHT: u32 = 106;
    pub const DOWN: u32 = 108;
}

pub const LEFT_BUTTON: u32 = 0x110;
pub const MIDDLE_BUTTON: u32 = 0x112;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Board {
    Clipboard = 0,
    Primary = 1,
}

/// Writes the config that gives the window the five-glyph fixture font.
pub fn use_fixture_font(dirs: &Dirs) {
    let dir = dirs.config.join("feet");
    std::fs::create_dir_all(&dir).unwrap();
    let font = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mini.bdf");
    std::fs::write(dir.join("config"), format!("font = {font}\n")).unwrap();
}

/// A running `feet window` or `feet reopen`.
pub struct Process {
    pub child: Child,
    errors: PathBuf,
}

impl Process {
    pub fn start(dirs: &Dirs, args: &[&str]) -> Process {
        let errors = dirs.work.join(format!("stderr-{}", std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()));
        let mut command = Command::new(BIN);
        command.args(args);
        dirs.env(&mut command);
        command.env("WAYLAND_DISPLAY", DISPLAY_NAME).stdin(Stdio::null()).stdout(Stdio::null());
        command.stderr(File::create(&errors).unwrap());
        Process { child: command.spawn().unwrap(), errors }
    }

    pub fn errors(&self) -> String {
        std::fs::read_to_string(&self.errors).unwrap_or_default()
    }

    pub fn signal(&self, signal: &str) {
        signal_process(self.child.id(), signal);
    }

    pub fn wait(&mut self) -> ExitStatus {
        let end = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < end, "feet did not end; it said: {}", self.errors());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn signal_process(pid: u32, signal: &str) {
    let status = Command::new("/bin/sh").arg("-c").arg(format!("kill -{signal} {pid}")).status();
    assert!(status.unwrap().success());
}

pub fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < end, "not seen: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The Polish layout as the compositor would send it, NUL at the end.
fn keymap() -> &'static [u8] {
    static KEYMAP: OnceLock<Vec<u8>> = OnceLock::new();
    KEYMAP.get_or_init(|| {
        let out = Command::new("xkbcli").args(["compile-keymap", "--layout", "pl"]).output().unwrap();
        assert!(out.status.success(), "xkbcli failed");
        let mut text = out.stdout;
        text.push(0);
        text
    })
}

pub struct Desktop {
    listener: UnixListener,
    /// Offer `wl_output` too.
    pub output: bool,
}

impl Desktop {
    pub fn new(dirs: &Dirs) -> Desktop {
        let listener = UnixListener::bind(dirs.runtime.join(DISPLAY_NAME)).unwrap();
        listener.set_nonblocking(true).unwrap();
        Desktop { listener, output: false }
    }

    /// The next program that connects.
    pub fn accept(&self) -> Client {
        let mut stream = None;
        wait_for("a connection to the compositor", || {
            stream = self.listener.accept().ok().map(|a| a.0);
            stream.is_some()
        });
        let stream = stream.unwrap();
        stream.set_nonblocking(false).unwrap();
        Client::new(Conn::from_stream(stream), self.output)
    }

    /// A program that connected within a short while, if one did.
    pub fn nobody_comes(&self) -> bool {
        std::thread::sleep(Duration::from_millis(700));
        self.listener.accept().is_err()
    }
}

#[derive(Clone, Default)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

impl Frame {
    pub fn at(&self, x: u32, y: u32) -> u32 {
        if x < self.width && y < self.height {
            self.pixels[(y * self.width + x) as usize]
        } else {
            0
        }
    }

    /// Which dots of a cell are not background.
    pub fn cell(&self, column: u32, row: u32) -> Vec<bool> {
        (0..CH)
            .flat_map(|y| (0..CW).map(move |x| (x, y)))
            .map(|(x, y)| self.at(column * CW + x, row * CH + y) != BLACK)
            .collect()
    }

    pub fn count(&self, color: u32, x: std::ops::Range<u32>, y: std::ops::Range<u32>) -> usize {
        y.flat_map(|y| x.clone().map(move |x| (x, y))).filter(|&(x, y)| self.at(x, y) == color).count()
    }

    fn is_line(&self, x: u32, y: u32) -> bool {
        matches!(self.at(x, y), GREEN | DARK_GREEN)
    }

    /// The columns of pixels that are border from top to bottom.
    pub fn vertical_lines(&self) -> Vec<u32> {
        (0..self.width).filter(|&x| (0..self.height).all(|y| self.is_line(x, y))).collect()
    }

    /// The rows of pixels that are border all the way across `x`.
    pub fn horizontal_lines(&self, x: std::ops::Range<u32>) -> Vec<u32> {
        (0..self.height).filter(|&y| !x.is_empty() && x.clone().all(|x| self.is_line(x, y))).collect()
    }
}

pub struct Client {
    conn: Conn,
    fds: VecDeque<OwnedFd>,
    kinds: HashMap<u32, String>,
    ids: HashMap<String, u32>,
    pools: HashMap<u32, File>,
    buffers: HashMap<u32, (u32, u32, u32, u32)>,
    attached: u32,
    callbacks: Vec<u32>,
    configured: bool,
    with_output: bool,
    serial: u32,
    offers: u32,
    pub title: String,
    pub app_id: String,
    pub frame: Frame,
    pub frames: usize,
    pub scale: i32,
    /// The types each source of the program offers.
    sources: HashMap<u32, Vec<String>>,
    /// The source the program last made each selection with.
    pub selections: [Option<u32>; 2],
    /// How often each selection was set.
    pub selection_count: [usize; 2],
    /// Pipes the program asked an offer of ours to be written into.
    receives: Vec<(u32, String, OwnedFd)>,
    pub cursor_shape: u32,
    pub gone: bool,
}

impl Client {
    fn new(conn: Conn, with_output: bool) -> Client {
        Client {
            conn,
            fds: VecDeque::new(),
            kinds: HashMap::from([(1, "wl_display".to_string())]),
            ids: HashMap::new(),
            pools: HashMap::new(),
            buffers: HashMap::new(),
            attached: 0,
            callbacks: Vec::new(),
            configured: false,
            with_output,
            serial: 100,
            offers: 0,
            title: String::new(),
            app_id: String::new(),
            frame: Frame::default(),
            frames: 0,
            scale: 1,
            sources: HashMap::new(),
            selections: [None; 2],
            selection_count: [0; 2],
            receives: Vec::new(),
            cursor_shape: 0,
            gone: false,
        }
    }

    fn event(&mut self, obj: u32, opcode: u16, args: &[Arg]) {
        if self.conn.send(obj, opcode, args, &[]).is_err() {
            self.gone = true;
        }
    }

    fn next_serial(&mut self) -> u32 {
        self.serial += 1;
        self.serial
    }

    pub fn id(&self, kind: &str) -> u32 {
        self.ids.get(kind).copied().unwrap_or(0)
    }

    /// Takes what the program has sent, waiting at most `wait` for the first of it.
    pub fn pump(&mut self, wait: Duration) {
        let mut wait = wait.as_millis() as i32;
        loop {
            loop {
                let message = self.conn.take().unwrap();
                let Some(mut message) = message else { break };
                self.fds.extend(message.fds.drain(..));
                self.request(&message);
            }
            if self.gone {
                std::thread::sleep(Duration::from_millis(wait as u64));
                return;
            }
            let mut fds = [pty::pollfd { fd: self.conn.raw_fd(), events: pty::POLLIN, revents: 0 }];
            pty::poll(&mut fds, wait).unwrap();
            if fds[0].revents == 0 {
                return;
            }
            if self.conn.fill().is_err() {
                self.gone = true;
            }
            wait = 0;
        }
    }

    pub fn wait_until(&mut self, what: &str, mut done: impl FnMut(&Client) -> bool) {
        let end = Instant::now() + PATIENCE;
        while !done(self) {
            assert!(Instant::now() < end, "not seen: {what} (after {} frames)", self.frames);
            self.pump(Duration::from_millis(20));
        }
    }

    pub fn pump_for(&mut self, time: Duration) {
        let end = Instant::now() + time;
        while Instant::now() < end {
            self.pump(Duration::from_millis(20));
        }
    }

    /// Until the window is on screen and listens to the keyboard and the mouse.
    pub fn ready(&mut self) {
        self.wait_until("a window with a keyboard and a pointer", |c| {
            c.frames > 0 && c.id("wl_keyboard") != 0 && c.id("wl_pointer") != 0
        });
    }

    fn made(&mut self, id: u32, kind: &str) {
        self.kinds.insert(id, kind.to_string());
        self.ids.insert(kind.to_string(), id);
    }

    fn done(&mut self, callback: u32) {
        self.event(callback, 0, &[Arg::U32(0)]);
        self.event(1, 1, &[Arg::U32(callback)]);
    }

    /// Asks the program for this size; zeroes leave the size to the program.
    pub fn configure(&mut self, width: i32, height: i32) {
        let toplevel = self.id("xdg_toplevel");
        // The last argument is an empty array.
        self.event(toplevel, 0, &[Arg::I32(width), Arg::I32(height), Arg::U32(0)]);
        let serial = self.next_serial();
        let surface = self.id("xdg_surface");
        self.event(surface, 0, &[Arg::U32(serial)]);
    }

    /// The user closes the window.
    pub fn close(&mut self) {
        let toplevel = self.id("xdg_toplevel");
        self.event(toplevel, 1, &[]);
    }

    /// Puts the window on an output of this scale.
    pub fn set_scale(&mut self, scale: i32) {
        let (output, surface) = (self.id("wl_output"), self.id("wl_surface"));
        self.event(output, 3, &[Arg::I32(scale)]);
        self.event(output, 2, &[]);
        self.event(surface, 0, &[Arg::Obj(output)]);
    }

    fn request(&mut self, m: &Msg) {
        let kind = self.kinds.get(&m.obj).cloned().unwrap_or_default();
        let mut r = m.reader();
        let mut u32 = || r.u32().unwrap();
        match (kind.as_str(), m.opcode) {
            ("wl_display", 0) => {
                let callback = u32();
                self.done(callback);
            }
            ("wl_display", 1) => {
                let registry = u32();
                self.made(registry, "wl_registry");
                let mut globals = vec![
                    ("wl_compositor", 4),
                    ("wl_shm", 1),
                    ("xdg_wm_base", 2),
                    ("wl_seat", 5),
                    ("wl_data_device_manager", 3),
                    ("zwp_primary_selection_device_manager_v1", 1),
                    ("wp_cursor_shape_manager_v1", 1),
                ];
                if self.with_output {
                    globals.push(("wl_output", 2));
                }
                for (name, (interface, version)) in globals.into_iter().enumerate() {
                    let args = [Arg::U32(name as u32 + 1), Arg::Str(interface), Arg::U32(version)];
                    self.event(registry, 0, &args);
                }
            }
            ("wl_registry", 0) => {
                let _name = u32();
                let interface = r.string().unwrap();
                let _version = r.u32().unwrap();
                let id = r.u32().unwrap();
                self.made(id, &interface);
                if interface == "wl_seat" {
                    self.event(id, 0, &[Arg::U32(3)]);
                }
            }
            ("wl_compositor", 0) => {
                let id = u32();
                self.made(id, "wl_surface");
            }
            ("xdg_wm_base", 2) => {
                let id = u32();
                self.made(id, "xdg_surface");
            }
            ("xdg_surface", 1) => {
                let id = u32();
                self.made(id, "xdg_toplevel");
            }
            ("xdg_toplevel", 2) => self.title = r.string().unwrap(),
            ("xdg_toplevel", 3) => self.app_id = r.string().unwrap(),
            ("wl_surface", 1) => self.attached = u32(),
            ("wl_surface", 3) => {
                let id = u32();
                self.callbacks.push(id);
            }
            ("wl_surface", 8) => self.scale = r.i32().unwrap(),
            ("wl_surface", 6) => self.commit(),
            ("wl_shm", 0) => {
                let id = u32();
                self.made(id, "wl_shm_pool");
                let fd = self.fds.pop_front().expect("a pool without a file");
                self.pools.insert(id, File::from(fd));
            }
            ("wl_shm_pool", 0) => {
                let (id, offset, width, height) = (u32(), u32(), u32(), u32());
                self.made(id, "wl_buffer");
                self.buffers.insert(id, (m.obj, offset, width, height));
            }
            ("wl_seat", 0) => {
                let id = u32();
                self.made(id, "wl_pointer");
            }
            ("wl_seat", 1) => {
                let id = u32();
                self.made(id, "wl_keyboard");
                self.start_keyboard(id);
            }
            ("wl_data_device_manager", 0) => {
                let id = u32();
                self.made(id, "wl_data_source");
            }
            ("wl_data_device_manager", 1) => {
                let id = u32();
                self.made(id, "wl_data_device");
            }
            ("zwp_primary_selection_device_manager_v1", 0) => {
                let id = u32();
                self.made(id, "primary_source");
            }
            ("zwp_primary_selection_device_manager_v1", 1) => {
                let id = u32();
                self.made(id, "primary_device");
            }
            ("wl_data_source" | "primary_source", 0) => {
                let mime = r.string().unwrap();
                self.sources.entry(m.obj).or_default().push(mime);
            }
            ("wl_data_device", 1) => {
                let source = u32();
                self.selections[0] = Some(source);
                self.selection_count[0] += 1;
            }
            ("primary_device", 0) => {
                let source = u32();
                self.selections[1] = Some(source);
                self.selection_count[1] += 1;
            }
            ("wl_data_offer", 1) | ("primary_offer", 0) => {
                let mime = r.string().unwrap();
                let fd = self.fds.pop_front().expect("receive without a file");
                self.receives.push((m.obj, mime, fd));
            }
            ("wp_cursor_shape_manager_v1", 1) => {
                let id = u32();
                self.made(id, "cursor_shape_device");
            }
            ("cursor_shape_device", 1) => {
                let _serial = u32();
                self.cursor_shape = u32();
            }
            _ => {}
        }
    }

    fn commit(&mut self) {
        if !self.configured {
            self.configured = true;
            self.configure(0, 0);
            return;
        }
        if let Some(&(pool, offset, width, height)) = self.buffers.get(&self.attached) {
            let mut bytes = vec![0; (width * height * 4) as usize];
            self.pools[&pool].read_exact_at(&mut bytes, offset.into()).unwrap();
            let pixels = bytes.as_chunks::<4>().0.iter().map(|p| u32::from_ne_bytes(*p)).collect();
            self.frame = Frame { width, height, pixels };
            self.frames += 1;
        }
        for callback in std::mem::take(&mut self.callbacks) {
            self.done(callback);
        }
    }

    fn start_keyboard(&mut self, keyboard: u32) {
        let text = keymap();
        let mut file = tempfile();
        file.write_all(text).unwrap();
        file.rewind().unwrap();
        let args = [Arg::U32(1), Arg::Fd, Arg::U32(text.len() as u32)];
        self.conn.send(keyboard, 0, &args, &[file.as_raw_fd()]).unwrap();
        // 25 a second after 200 ms.
        self.event(keyboard, 5, &[Arg::I32(25), Arg::I32(200)]);
        let (serial, surface) = (self.next_serial(), self.id("wl_surface"));
        self.event(keyboard, 1, &[Arg::U32(serial), Arg::Obj(surface), Arg::U32(0)]);
    }

    fn modifiers(&mut self, mods: u32) {
        let (serial, keyboard) = (self.next_serial(), self.id("wl_keyboard"));
        let args = [Arg::U32(serial), Arg::U32(mods), Arg::U32(0), Arg::U32(0), Arg::U32(0)];
        self.event(keyboard, 4, &args);
    }

    pub fn key_state(&mut self, key: u32, pressed: bool) {
        let (serial, keyboard) = (self.next_serial(), self.id("wl_keyboard"));
        let args = [Arg::U32(serial), Arg::U32(0), Arg::U32(key), Arg::U32(pressed.into())];
        self.event(keyboard, 3, &args);
    }

    /// Presses and releases a key with these modifiers held.
    pub fn key(&mut self, key: u32, mods: u32) {
        self.modifiers(mods);
        self.key_state(key, true);
        self.key_state(key, false);
        self.modifiers(0);
        self.pump(Duration::ZERO);
    }

    /// Types lower case letters, digits, spaces and newlines.
    pub fn type_text(&mut self, text: &str) {
        const ROWS: [(&str, u32); 4] = [("1234567890", 2), ("qwertyuiop", 16), ("asdfghjkl", 30), ("zxcvbnm", 44)];
        for c in text.chars() {
            let key = match c {
                ' ' => 57,
                '\n' => code::ENTER,
                _ => ROWS
                    .iter()
                    .find_map(|(row, first)| row.find(c).map(|i| first + i as u32))
                    .expect("no such key"),
            };
            self.key(key, 0);
        }
    }

    fn pointer_event(&mut self, opcode: u16, args: &[Arg]) {
        let pointer = self.id("wl_pointer");
        self.event(pointer, opcode, args);
        self.event(pointer, 5, &[]);
        self.pump(Duration::ZERO);
    }

    pub fn point(&mut self, x: u32, y: u32) {
        let (serial, surface) = (self.next_serial(), self.id("wl_surface"));
        let fixed = |v: u32| Arg::I32(v as i32 * 256);
        self.pointer_event(0, &[Arg::U32(serial), Arg::Obj(surface), fixed(x), fixed(y)]);
        self.pointer_event(2, &[Arg::U32(0), fixed(x), fixed(y)]);
    }

    pub fn button(&mut self, button: u32, pressed: bool) {
        let serial = self.next_serial();
        let args = [Arg::U32(serial), Arg::U32(0), Arg::U32(button), Arg::U32(pressed.into())];
        self.pointer_event(3, &args);
    }

    pub fn click(&mut self, button: u32) {
        self.button(button, true);
        self.button(button, false);
    }

    pub fn drag(&mut self, from: (u32, u32), to: (u32, u32)) {
        self.point(from.0, from.1);
        self.button(LEFT_BUTTON, true);
        self.point(to.0, to.1);
        self.button(LEFT_BUTTON, false);
    }

    /// One notch of a wheel, as compositors send it: -1 up, 1 down.
    pub fn wheel(&mut self, notch: i32) {
        let pointer = self.id("wl_pointer");
        self.event(pointer, 8, &[Arg::U32(0), Arg::I32(notch)]);
        self.pointer_event(4, &[Arg::U32(0), Arg::U32(0), Arg::I32(notch * 15 * 256)]);
    }

    /// What the program's selection holds, asked for as another program would ask.
    pub fn paste_from_program(&mut self, board: Board) -> Option<String> {
        let source = self.selections[board as usize]?;
        let mime = self.sources.get(&source)?.iter().find(|m| m.as_str() == "text/plain;charset=utf-8")?.clone();
        let (mut reader, writer) = std::io::pipe().unwrap();
        let event = if board == Board::Clipboard { 1 } else { 0 };
        self.conn.send(source, event, &[Arg::Str(&mime), Arg::Fd], &[writer.as_raw_fd()]).unwrap();
        drop(writer);
        let reading = std::thread::spawn(move || {
            let mut text = String::new();
            reader.read_to_string(&mut text).unwrap();
            text
        });
        let end = Instant::now() + PATIENCE;
        while !reading.is_finished() {
            assert!(Instant::now() < end, "the program did not write its selection");
            self.pump(Duration::from_millis(10));
        }
        Some(reading.join().unwrap())
    }

    /// Another program takes a selection: the window is told what it offers.
    pub fn offer(&mut self, board: Board) -> u32 {
        let (device, kind) = match board {
            Board::Clipboard => (self.id("wl_data_device"), "wl_data_offer"),
            Board::Primary => (self.id("primary_device"), "primary_offer"),
        };
        let offer = 0xff00_0000 + self.offers;
        self.offers += 1;
        self.made(offer, kind);
        self.event(device, 0, &[Arg::U32(offer)]);
        self.event(offer, 0, &[Arg::Str("text/html")]);
        self.event(offer, 0, &[Arg::Str("text/plain;charset=utf-8")]);
        let selection = if board == Board::Clipboard { 5 } else { 1 };
        self.event(device, selection, &[Arg::Obj(offer)]);
        offer
    }

    /// Waits for the window to ask for the text of an offer and writes it.
    pub fn supply(&mut self, offer: u32, text: &str) {
        self.wait_until("a request for the offered text", |c| c.receives.iter().any(|r| r.0 == offer));
        let at = self.receives.iter().position(|r| r.0 == offer).unwrap();
        let (_, mime, fd) = self.receives.remove(at);
        assert_eq!(mime, "text/plain;charset=utf-8");
        File::from(fd).write_all(text.as_bytes()).unwrap();
    }
}

/// A file without a name, for the keymap.
fn tempfile() -> File {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let count = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("ft-keymap-{}-{count}", std::process::id()));
    let file = File::options().read(true).write(true).create_new(true).open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    file
}

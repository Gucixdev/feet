//! The clipboard and the primary selection: two Wayland protocols that do the same under different numbers.
//! Only the user's own acts reach this: nothing a program prints can set or read either one.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, PipeReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lazyui::wl::wire::{Arg, Conn, Msg};

use crate::proto;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Board {
    Clipboard,
    Primary,
}

pub const MANAGERS: [(Board, &str); 2] =
    [(Board::Clipboard, "wl_data_device_manager"), (Board::Primary, "zwp_primary_selection_device_manager_v1")];

/// The kinds of text offered, and asked for in this order.
const TYPES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
/// The most that is pasted at once: it goes to the server as one message, which a bracketed paste has to.
pub const MAX_PASTE: usize = proto::MAX_FROM_CLIENT - 64;
/// How long the program that owns a selection has to hand it over.
const PATIENCE: Duration = Duration::from_secs(5);

/// The numbers of the requests and events that differ.
struct Codes {
    set_selection: u16,
    selection: u16,
    send: u16,
    cancelled: u16,
    receive: u16,
    destroy_offer: u16,
}

const CODES: [Codes; 2] = [
    Codes { set_selection: 1, selection: 5, send: 1, cancelled: 2, receive: 1, destroy_offer: 2 },
    Codes { set_selection: 0, selection: 1, send: 0, cancelled: 1, receive: 0, destroy_offer: 1 },
];

#[derive(Default)]
struct Side {
    manager: u32,
    device: u32,
    /// The offer that is the selection now, or 0.
    offer: u32,
}

struct Reading {
    pipe: PipeReader,
    text: Vec<u8>,
    until: Instant,
}

#[derive(Default)]
pub struct Clipboard {
    sides: [Side; 2],
    /// What each offer of another program has.
    offers: HashMap<u32, Vec<String>>,
    /// What each source of ours holds, until the compositor says it is done with.
    sources: HashMap<u32, (Board, Arc<str>)>,
    reading: VecDeque<Reading>,
}

impl Clipboard {
    pub fn manager(&mut self, board: Board, id: u32) {
        self.sides[board as usize].manager = id;
    }

    pub fn seat(&mut self, conn: &mut Conn, seat: u32) -> io::Result<()> {
        for side in &mut self.sides {
            if side.manager != 0 {
                side.device = conn.new_id();
                conn.send(side.manager, 1, &[Arg::New(side.device), Arg::Obj(seat)], &[])?;
            }
        }
        Ok(())
    }

    /// Makes `text` the selection. `serial` is that of the key or button that asked for it.
    pub fn set(&mut self, conn: &mut Conn, board: Board, text: String, serial: u32) -> io::Result<()> {
        let side = &self.sides[board as usize];
        if side.device == 0 {
            return Ok(());
        }
        let source = conn.new_id();
        conn.send(side.manager, 0, &[Arg::New(source)], &[])?;
        for mime in TYPES {
            conn.send(source, 0, &[Arg::Str(mime)], &[])?;
        }
        let set = CODES[board as usize].set_selection;
        conn.send(side.device, set, &[Arg::Obj(source), Arg::U32(serial)], &[])?;
        self.sources.insert(source, (board, text.into()));
        Ok(())
    }

    /// Asks for the text of the selection. It arrives through the descriptors of `waiting`.
    pub fn paste(&mut self, conn: &mut Conn, board: Board) -> io::Result<()> {
        let offer = self.sides[board as usize].offer;
        let Some(types) = self.offers.get(&offer) else { return Ok(()) };
        let Some(mime) = TYPES.iter().find(|t| types.iter().any(|o| o == *t)) else { return Ok(()) };
        let (pipe, theirs) = io::pipe()?;
        conn.send(offer, CODES[board as usize].receive, &[Arg::Str(mime), Arg::Fd], &[theirs.as_raw_fd()])?;
        self.reading.push_back(Reading { pipe, text: Vec::new(), until: Instant::now() + PATIENCE });
        Ok(())
    }

    /// Handles an event of these protocols. A descriptor that came with it is the next of `fds`.
    pub fn handle(&mut self, conn: &mut Conn, message: &Msg, fds: &mut VecDeque<OwnedFd>) -> io::Result<()> {
        if let Some(at) = self.sides.iter().position(|s| s.device == message.obj) {
            let id = message.reader().u32().unwrap_or(0);
            if message.opcode == 0 {
                self.offers.insert(id, Vec::new());
            } else if message.opcode == CODES[at].selection {
                let old = std::mem::replace(&mut self.sides[at].offer, id);
                if old != id && self.offers.remove(&old).is_some() {
                    conn.send(old, CODES[at].destroy_offer, &[], &[])?;
                }
            }
        } else if let Some(types) = self.offers.get_mut(&message.obj) {
            if message.opcode == 0 && types.len() < 64 {
                types.push(message.reader().string()?);
            }
        } else if let Some((board, text)) = self.sources.get(&message.obj) {
            let codes = &CODES[*board as usize];
            if message.opcode == codes.send {
                if let Some(fd) = fds.pop_front() {
                    let text = text.clone();
                    // Beside the window: whoever reads may take its time.
                    std::thread::spawn(move || File::from(fd).write_all(text.as_bytes()));
                }
            } else if message.opcode == codes.cancelled {
                conn.send(message.obj, 1, &[], &[])?;
                self.sources.remove(&message.obj);
            }
        }
        Ok(())
    }

    /// The descriptor to wait on for a text that was asked for.
    pub fn waiting(&self) -> Option<RawFd> {
        self.reading.front().map(|r| r.pipe.as_raw_fd())
    }

    /// Reads once from a descriptor that is ready. Returns the text when all of it, or as much as is taken, is
    /// here; the flag says that some was left behind.
    pub fn read(&mut self) -> Option<(Vec<u8>, bool)> {
        let reading = self.reading.front_mut()?;
        let mut buf = [0; 64 * 1024];
        match reading.pipe.read(&mut buf) {
            Ok(n) if n > 0 => {
                reading.text.extend_from_slice(&buf[..n]);
                if reading.text.len() <= MAX_PASTE {
                    return None;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return None,
            _ => {}
        }
        let mut text = self.reading.pop_front()?.text;
        let cut = text.len() > MAX_PASTE;
        text.truncate(MAX_PASTE);
        Some((text, cut))
    }

    /// Gives up on a text that does not come.
    pub fn expire(&mut self) {
        if self.reading.front().is_some_and(|r| r.until < Instant::now()) {
            self.reading.pop_front();
        }
    }
}

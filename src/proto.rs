//! What a client and the server say to each other. A message is a frame: length, kind, payload. The server holds
//! all the state; a client sends keys and wishes and gets views to draw. Whatever arrives is checked: every read
//! says no rather than going past the end.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

use crate::layout::{Axis, Border, Dir, Rect};
use crate::store::{self, put_bytes, Input};
use crate::vt::grid::Row;

pub const VERSION: u32 = 2;
/// The largest payload taken from a client, and the size to cut pasted text into.
pub const MAX_FROM_CLIENT: usize = 1 << 20;
pub const CHUNK: usize = 64 * 1024;
pub const MAX_FROM_SERVER: usize = 32 << 20;

/// The room a client has, in its own units: cells for a terminal (a cell is 1 by 1), pixels for a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
    pub cell_w: u32,
    pub cell_h: u32,
}

impl Size {
    pub fn cells(cols: u16, rows: u16) -> Size {
        Size { width: cols.into(), height: rows.into(), cell_w: 1, cell_h: 1 }
    }

    /// Whatever a client claims is brought within reason.
    pub fn clamped(self) -> Size {
        let cell = |c: u32| c.clamp(1, 256);
        let side = |s: u32| s.clamp(1, 1 << 15);
        Size {
            width: side(self.width),
            height: side(self.height),
            cell_w: cell(self.cell_w),
            cell_h: cell(self.cell_h),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToServer {
    /// First of all. The server says nothing until it has it.
    Hello(u32),
    /// Wants to be the one that shows the session. `no_persist` refuses a session that is being saved.
    Attach {
        size: Size,
        no_persist: bool,
    },
    Resize(Size),
    /// Bytes for the program in the focused pane, as a terminal would send them.
    Input(Vec<u8>),
    Split(Axis),
    /// Closes the focused pane.
    Close,
    Focus(Dir),
    FocusNext,
    /// Moves the border next to the focused pane one cell this way.
    Nudge(Dir),
    /// Scrolls the focused pane by so many rows; positive is back into history.
    Scroll(i32),
    /// So many rows back; 0 is the bottom and the largest number the oldest row.
    ScrollTo(u32),
    Detach,
    /// Ends the session's server. What is saved stays.
    Kill,
    /// Text pasted into the focused pane. The server wraps it if the program asked for that.
    Paste(Vec<u8>),
    FocusPane(u32),
    /// Moves the border of split number `split` to this coordinate, as far as the panes allow.
    Drag {
        split: u32,
        pos: u32,
    },
    /// As `Scroll`, for a pane that need not be the focused one.
    ScrollPane {
        pane: u32,
        by: i32,
    },
    /// Asks for the text of a pane from one cell to another, both included, in either order. A cell is named by
    /// the number of its line, as `PaneView::top` counts them, and its column.
    Copy {
        pane: u32,
        from: (u64, u16),
        to: (u64, u16),
    },
    /// A wish from the command line, about this pane or the focused one. It is answered with a `Reply` and needs
    /// no attach.
    Control {
        pane: Option<u32>,
        wish: Wish,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wish {
    /// One line a pane: number, `*` for the focused one, size, directory, title, with tabs between.
    Panes,
    /// The answer is the number of the new pane.
    Split(Axis),
    Close,
    Focus,
    /// Bytes for the pane's program, as if typed.
    Send(Vec<u8>),
    /// The text on the pane's screen, or with all of its history. With `ansi` it comes row by row as the screen has
    /// it, with the escape sequences of its colours; without, a wrapped line is one line.
    Capture {
        history: bool,
        ansi: bool,
    },
    /// The lines of every pane that have this text.
    Search(String),
    /// The size of a session that nobody shows.
    Resize {
        cols: u16,
        rows: u16,
    },
    /// Where the pane's cursor is: column and row from 0, then `shown` or `hidden`.
    Cursor,
}

impl Wish {
    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Wish::Panes => out.push(0),
            Wish::Split(axis) => out.extend_from_slice(&[1, axis_code(*axis)]),
            Wish::Close => out.push(2),
            Wish::Focus => out.push(3),
            Wish::Send(bytes) => {
                out.push(4);
                put_bytes(out, bytes);
            }
            // A code of its own for `ansi`: a server that does not know it says nothing instead of something else.
            Wish::Capture { history, ansi } => out.extend_from_slice(&[if *ansi { 7 } else { 5 }, u8::from(*history)]),
            Wish::Search(query) => {
                out.push(6);
                put_bytes(out, query.as_bytes());
            }
            Wish::Resize { cols, rows } => {
                out.push(8);
                put16(out, *cols);
                put16(out, *rows);
            }
            Wish::Cursor => out.push(9),
        }
    }

    fn get(input: &mut Input) -> Option<Wish> {
        Some(match get8(input)? {
            0 => Wish::Panes,
            1 => Wish::Split(get_axis(input)?),
            2 => Wish::Close,
            3 => Wish::Focus,
            4 => Wish::Send(input.bytes()?.to_vec()),
            code @ (5 | 7) => Wish::Capture { history: get8(input)? != 0, ansi: code == 7 },
            6 => Wish::Search(get_text(input)?),
            8 => Wish::Resize { cols: get16(input)?, rows: get16(input)? },
            9 => Wish::Cursor,
            _ => return None,
        })
    }
}

/// Bits of `PaneView::modes`: what the program in the pane asked of its terminal.
pub const APP_CURSOR: u8 = 1;
pub const APP_KEYPAD: u8 = 1 << 1;
pub const BRACKETED_PASTE: u8 = 1 << 2;
pub const MOUSE_CLICK: u8 = 1 << 3;
pub const MOUSE_DRAG: u8 = 1 << 4;
pub const MOUSE_SGR: u8 = 1 << 5;
pub const ALTERNATE: u8 = 1 << 6;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneView {
    pub id: u32,
    pub rect: Rect,
    pub cols: u16,
    pub rows: u16,
    /// Column and row, and whether the program wants it seen.
    pub cursor: (u16, u16),
    pub cursor_visible: bool,
    pub modes: u8,
    /// How many rows back the pane is scrolled, and how many there are.
    pub scroll: u32,
    pub history: u32,
    /// The number of the first row shown. A line keeps its number until the pane's width changes.
    pub top: u64,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub size: Size,
    pub focus: u32,
    pub panes: Vec<PaneView>,
    pub borders: Vec<Border>,
    /// Everything shown before is void; every row follows.
    pub full: bool,
    /// The rows that changed: pane, row, content cut to the pane's width.
    pub rows: Vec<(u32, u16, Row)>,
    /// Something to tell the user for a moment, or nothing.
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToClient {
    View(View),
    /// The server is done with this client. `code` is what the client should exit with.
    Bye {
        message: String,
        code: u8,
    },
    /// The answer to a command.
    Reply {
        ok: bool,
        text: String,
    },
    /// The text a `Copy` asked for.
    Clipboard(String),
}

fn put32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn get16(input: &mut Input) -> Option<u16> {
    input.array().map(u16::from_le_bytes)
}

fn get8(input: &mut Input) -> Option<u8> {
    Some(input.take(1)?[0])
}

fn get_text(input: &mut Input) -> Option<String> {
    Some(String::from_utf8_lossy(input.bytes()?).into_owned())
}

fn put64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn get64(input: &mut Input) -> Option<u64> {
    input.array().map(u64::from_le_bytes)
}

fn put_size(out: &mut Vec<u8>, size: Size) {
    for value in [size.width, size.height, size.cell_w, size.cell_h] {
        put32(out, value);
    }
}

fn get_size(input: &mut Input) -> Option<Size> {
    Some(Size { width: input.u32()?, height: input.u32()?, cell_w: input.u32()?, cell_h: input.u32()? })
}

fn put_rect(out: &mut Vec<u8>, rect: Rect) {
    for value in [rect.x, rect.y, rect.w, rect.h] {
        put32(out, value);
    }
}

fn get_rect(input: &mut Input) -> Option<Rect> {
    Some(Rect { x: input.u32()?, y: input.u32()?, w: input.u32()?, h: input.u32()? })
}

fn axis_code(axis: Axis) -> u8 {
    u8::from(axis == Axis::Stacked)
}

fn get_axis(input: &mut Input) -> Option<Axis> {
    match get8(input)? {
        0 => Some(Axis::SideBySide),
        1 => Some(Axis::Stacked),
        _ => None,
    }
}

const DIRS: [Dir; 4] = [Dir::Left, Dir::Right, Dir::Up, Dir::Down];

fn dir_code(dir: Dir) -> u8 {
    DIRS.iter().position(|&d| d == dir).unwrap_or(0) as u8
}

fn get_dir(input: &mut Input) -> Option<Dir> {
    DIRS.get(usize::from(get8(input)?)).copied()
}

impl ToServer {
    fn encode(&self) -> (u8, Vec<u8>) {
        let mut out = Vec::new();
        let kind = match self {
            ToServer::Hello(version) => {
                put32(&mut out, *version);
                1
            }
            ToServer::Attach { size, no_persist } => {
                put_size(&mut out, *size);
                out.push(u8::from(*no_persist));
                2
            }
            ToServer::Resize(size) => {
                put_size(&mut out, *size);
                3
            }
            ToServer::Input(bytes) => {
                out.extend_from_slice(bytes);
                4
            }
            ToServer::Split(axis) => {
                out.push(axis_code(*axis));
                5
            }
            ToServer::Close => 6,
            ToServer::Focus(dir) => {
                out.push(dir_code(*dir));
                7
            }
            ToServer::FocusNext => 8,
            ToServer::Nudge(dir) => {
                out.push(dir_code(*dir));
                9
            }
            ToServer::Scroll(by) => {
                out.extend_from_slice(&by.to_le_bytes());
                10
            }
            ToServer::ScrollTo(to) => {
                put32(&mut out, *to);
                11
            }
            ToServer::Detach => 12,
            ToServer::Kill => 13,
            ToServer::Paste(bytes) => {
                out.extend_from_slice(bytes);
                14
            }
            ToServer::FocusPane(pane) => {
                put32(&mut out, *pane);
                15
            }
            ToServer::Drag { split, pos } => {
                put32(&mut out, *split);
                put32(&mut out, *pos);
                16
            }
            ToServer::ScrollPane { pane, by } => {
                put32(&mut out, *pane);
                out.extend_from_slice(&by.to_le_bytes());
                17
            }
            ToServer::Copy { pane, from, to } => {
                put32(&mut out, *pane);
                for (line, column) in [from, to] {
                    put64(&mut out, *line);
                    put16(&mut out, *column);
                }
                18
            }
            ToServer::Control { pane, wish } => {
                out.push(u8::from(pane.is_some()));
                put32(&mut out, pane.unwrap_or(0));
                wish.put(&mut out);
                19
            }
        };
        (kind, out)
    }

    pub fn decode(kind: u8, payload: &[u8]) -> Option<ToServer> {
        let input = &mut Input(payload);
        let message = match kind {
            1 => ToServer::Hello(input.u32()?),
            2 => ToServer::Attach { size: get_size(input)?, no_persist: get8(input)? != 0 },
            3 => ToServer::Resize(get_size(input)?),
            4 => return Some(ToServer::Input(payload.to_vec())),
            5 => ToServer::Split(get_axis(input)?),
            6 => ToServer::Close,
            7 => ToServer::Focus(get_dir(input)?),
            8 => ToServer::FocusNext,
            9 => ToServer::Nudge(get_dir(input)?),
            10 => ToServer::Scroll(i32::from_le_bytes(input.array()?)),
            11 => ToServer::ScrollTo(input.u32()?),
            12 => ToServer::Detach,
            13 => ToServer::Kill,
            14 => return Some(ToServer::Paste(payload.to_vec())),
            15 => ToServer::FocusPane(input.u32()?),
            16 => ToServer::Drag { split: input.u32()?, pos: input.u32()? },
            17 => ToServer::ScrollPane { pane: input.u32()?, by: i32::from_le_bytes(input.array()?) },
            18 => ToServer::Copy {
                pane: input.u32()?,
                from: (get64(input)?, get16(input)?),
                to: (get64(input)?, get16(input)?),
            },
            19 => {
                let (named, number) = (get8(input)? != 0, input.u32()?);
                ToServer::Control { pane: named.then_some(number), wish: Wish::get(input)? }
            }
            _ => return None,
        };
        input.0.is_empty().then_some(message)
    }
}

impl ToClient {
    fn encode(&self) -> (u8, Vec<u8>) {
        let mut out = Vec::new();
        let kind = match self {
            ToClient::View(view) => {
                view.put(&mut out);
                1
            }
            ToClient::Bye { message, code } => {
                out.push(*code);
                out.extend_from_slice(message.as_bytes());
                2
            }
            ToClient::Reply { ok, text } => {
                out.push(u8::from(*ok));
                out.extend_from_slice(text.as_bytes());
                3
            }
            ToClient::Clipboard(text) => {
                out.extend_from_slice(text.as_bytes());
                4
            }
        };
        (kind, out)
    }

    pub fn decode(kind: u8, payload: &[u8]) -> Option<ToClient> {
        let input = &mut Input(payload);
        let rest = |input: &mut Input| String::from_utf8_lossy(input.0).into_owned();
        match kind {
            1 => {
                let view = View::get(input)?;
                input.0.is_empty().then_some(ToClient::View(view))
            }
            2 => Some(ToClient::Bye { code: get8(input)?, message: rest(input) }),
            3 => Some(ToClient::Reply { ok: get8(input)? != 0, text: rest(input) }),
            4 => Some(ToClient::Clipboard(rest(input))),
            _ => None,
        }
    }
}

impl View {
    fn put(&self, out: &mut Vec<u8>) {
        put_size(out, self.size);
        put32(out, self.focus);
        out.push(u8::from(self.full));
        put_bytes(out, self.message.as_bytes());
        put32(out, self.panes.len() as u32);
        for pane in &self.panes {
            put32(out, pane.id);
            put_rect(out, pane.rect);
            for value in [pane.cols, pane.rows, pane.cursor.0, pane.cursor.1] {
                put16(out, value);
            }
            out.extend_from_slice(&[u8::from(pane.cursor_visible), pane.modes]);
            put32(out, pane.scroll);
            put32(out, pane.history);
            put64(out, pane.top);
            put_bytes(out, pane.title.as_bytes());
        }
        put32(out, self.borders.len() as u32);
        for border in &self.borders {
            put_rect(out, border.rect);
            out.push(axis_code(border.axis));
            put32(out, border.split);
        }
        put32(out, self.rows.len() as u32);
        for (pane, y, row) in &self.rows {
            put32(out, *pane);
            put16(out, *y);
            put_bytes(out, &store::encode_row(row));
        }
    }

    fn get(input: &mut Input) -> Option<View> {
        let (size, focus, full) = (get_size(input)?, input.u32()?, get8(input)? != 0);
        let message = get_text(input)?;
        // The counts are not trusted with an allocation: a list ends where the bytes do.
        let mut panes = Vec::new();
        for _ in 0..input.u32()? {
            panes.push(PaneView {
                id: input.u32()?,
                rect: get_rect(input)?,
                cols: get16(input)?,
                rows: get16(input)?,
                cursor: (get16(input)?, get16(input)?),
                cursor_visible: get8(input)? != 0,
                modes: get8(input)?,
                scroll: input.u32()?,
                history: input.u32()?,
                top: get64(input)?,
                title: get_text(input)?,
            });
        }
        let mut borders = Vec::new();
        for _ in 0..input.u32()? {
            borders.push(Border { rect: get_rect(input)?, axis: get_axis(input)?, split: input.u32()? });
        }
        let mut rows = Vec::new();
        for _ in 0..input.u32()? {
            rows.push((input.u32()?, get16(input)?, store::decode_row(input.bytes()?)));
        }
        Some(View { size, focus, panes, borders, full, rows, message })
    }
}

/// One end of the socket. It never blocks: what cannot be sent yet waits here.
pub struct Wire {
    stream: UnixStream,
    received: Vec<u8>,
    to_send: Vec<u8>,
    /// How much of `received` has been taken.
    taken: usize,
    most: usize,
}

impl Wire {
    /// `most` is the largest payload to take from the other end.
    pub fn new(stream: UnixStream, most: usize) -> io::Result<Wire> {
        stream.set_nonblocking(true)?;
        Ok(Wire { stream, received: Vec::new(), to_send: Vec::new(), taken: 0, most })
    }

    pub fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    pub fn stream(&self) -> &UnixStream {
        &self.stream
    }

    fn queue(&mut self, (kind, payload): (u8, Vec<u8>)) {
        put32(&mut self.to_send, payload.len() as u32);
        self.to_send.push(kind);
        self.to_send.extend_from_slice(&payload);
    }

    pub fn tell_server(&mut self, message: &ToServer) {
        self.queue(message.encode());
    }

    pub fn tell_client(&mut self, message: &ToClient) {
        self.queue(message.encode());
    }

    /// How many bytes wait to be sent.
    pub fn waiting(&self) -> usize {
        self.to_send.len()
    }

    /// Sends what the socket takes now.
    pub fn send(&mut self) -> io::Result<()> {
        let mut sent = 0;
        let result = loop {
            if sent == self.to_send.len() {
                break Ok(());
            }
            match self.stream.write(&self.to_send[sent..]) {
                Ok(0) => break Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        self.to_send.drain(..sent);
        result
    }

    /// Reads what has arrived, at most one buffer of it. False when the other end is gone.
    pub fn receive(&mut self) -> io::Result<bool> {
        self.received.drain(..std::mem::take(&mut self.taken));
        let mut buf = [0; CHUNK];
        match self.stream.read(&mut buf) {
            Ok(0) => Ok(false),
            Ok(n) => {
                self.received.extend_from_slice(&buf[..n]);
                Ok(true)
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// The next whole frame that has arrived.
    pub fn frame(&mut self) -> io::Result<Option<(u8, &[u8])>> {
        let rest = &self.received[self.taken..];
        let Some(head) = rest.get(..5) else { return Ok(None) };
        let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
        if len > self.most {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "a frame is too long"));
        }
        if rest.len() < 5 + len {
            return Ok(None);
        }
        let kind = head[4];
        let start = self.taken + 5;
        self.taken = start + len;
        Ok(Some((kind, &self.received[start..start + len])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vt::grid::{Color, Style};

    fn view() -> View {
        let pane = PaneView {
            id: 4,
            rect: Rect { x: 1, y: 2, w: 30, h: 10 },
            cols: 30,
            rows: 10,
            cursor: (3, 4),
            cursor_visible: true,
            modes: APP_CURSOR | ALTERNATE,
            scroll: 5,
            history: 9,
            top: 1 << 40,
            title: "t".into(),
        };
        let style = Style { fg: Color::Rgb(1, 2, 3), bg: Color::Index(4), attrs: 1 };
        View {
            size: Size::cells(80, 24),
            focus: 4,
            panes: vec![pane],
            borders: vec![Border { rect: Rect { x: 40, y: 0, w: 1, h: 24 }, axis: Axis::SideBySide, split: 0 }],
            full: true,
            rows: vec![(4, 0, Row::plain("hello", style))],
            message: "m".into(),
        }
    }

    #[test]
    fn every_message_comes_out_as_it_went_in() {
        let to_server = [
            ToServer::Hello(VERSION),
            ToServer::Attach { size: Size::cells(80, 24), no_persist: true },
            ToServer::Resize(Size { width: 640, height: 480, cell_w: 6, cell_h: 13 }),
            ToServer::Input(b"abc\x00".to_vec()),
            ToServer::Split(Axis::Stacked),
            ToServer::Close,
            ToServer::Focus(Dir::Down),
            ToServer::FocusNext,
            ToServer::Nudge(Dir::Left),
            ToServer::Scroll(-7),
            ToServer::ScrollTo(u32::MAX),
            ToServer::Detach,
            ToServer::Kill,
            ToServer::Paste(b"p\n".to_vec()),
            ToServer::FocusPane(3),
            ToServer::Drag { split: 2, pos: 77 },
            ToServer::ScrollPane { pane: 1, by: -3 },
            ToServer::Copy { pane: 1, from: (1 << 33, 4), to: (u64::MAX, u16::MAX) },
            ToServer::Control { pane: None, wish: Wish::Panes },
            ToServer::Control { pane: Some(0), wish: Wish::Split(Axis::Stacked) },
            ToServer::Control { pane: Some(u32::MAX), wish: Wish::Close },
            ToServer::Control { pane: Some(2), wish: Wish::Focus },
            ToServer::Control { pane: None, wish: Wish::Send(b"ls\r\x00".to_vec()) },
            ToServer::Control { pane: None, wish: Wish::Capture { history: true, ansi: false } },
            ToServer::Control { pane: None, wish: Wish::Capture { history: false, ansi: true } },
            ToServer::Control { pane: None, wish: Wish::Resize { cols: 300, rows: 1 } },
            ToServer::Control { pane: Some(1), wish: Wish::Cursor },
            ToServer::Control { pane: None, wish: Wish::Search("zażółć".into()) },
        ];
        for message in to_server {
            let (kind, payload) = message.encode();
            assert_eq!(ToServer::decode(kind, &payload), Some(message));
        }
        let to_client = [
            ToClient::View(view()),
            ToClient::Bye { message: "bye".into(), code: 1 },
            ToClient::Reply { ok: true, text: "yes".into() },
            ToClient::Clipboard("copied\n".into()),
        ];
        for message in to_client {
            let (kind, payload) = message.encode();
            assert_eq!(ToClient::decode(kind, &payload), Some(message));
        }
    }

    #[test]
    fn cut_or_made_up_bytes_are_refused() {
        let (kind, payload) = ToClient::View(view()).encode();
        for len in 0..payload.len() {
            assert_eq!(ToClient::decode(kind, &payload[..len]), None, "{len}");
        }
        assert_eq!(ToClient::decode(kind, &[0xff; 4096]), None);
        for kind in 0..=255 {
            ToServer::decode(kind, &[0xff; 3]);
            assert_eq!(ToServer::decode(200, &[]), None);
        }
    }

    #[test]
    fn frames_cross_a_socket_in_pieces_and_long_ones_are_refused() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut from = Wire::new(a, MAX_FROM_SERVER).unwrap();
        let mut to = Wire::new(b, MAX_FROM_CLIENT).unwrap();
        let big = ToServer::Input(vec![7; 300_000]);
        from.tell_server(&big);
        from.tell_server(&ToServer::Close);
        let mut got = Vec::new();
        while got.len() < 2 {
            from.send().unwrap();
            assert!(to.receive().unwrap());
            while let Some((kind, payload)) = to.frame().unwrap() {
                got.push(ToServer::decode(kind, payload).unwrap());
            }
        }
        assert_eq!(got, [big, ToServer::Close]);
        from.tell_server(&ToServer::Input(vec![0; MAX_FROM_CLIENT + 1]));
        let refused = loop {
            from.send().unwrap();
            to.receive().unwrap();
            if let Err(e) = to.frame() {
                break e;
            }
        };
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
    }
}

//! The keys of a session shown inside another terminal. Everything goes to the program in the focused pane, but
//! for the prefix key and the key after it, and the keys of scroll mode. Pasted text is never taken for commands.

use crate::layout::{Axis, Dir};
use crate::proto::ToServer;

const ESC: u8 = 0x1b;
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
/// No key is longer; what is, is thrown away.
const MAX_KEY: usize = 32;

pub struct Keys {
    prefix: u8,
    /// The prefix has been pressed.
    prefixed: bool,
    scrolling: bool,
    pasting: bool,
    /// How much of the next paste mark the bytes passed on so far end with.
    matched: usize,
    /// The start of a key that is not all here yet.
    partial: Vec<u8>,
}

/// How many bytes the key at the start of `bytes` has, or `None` if more must come.
fn key_length(bytes: &[u8]) -> Option<usize> {
    let wanted = match bytes {
        [ESC, b'[', rest @ ..] => 3 + rest.iter().position(|b| (0x40..=0x7e).contains(b))?,
        [ESC, b'O', ..] => 3,
        [ESC, ESC, ..] => 1,
        [ESC, _, ..] => 2,
        [ESC] => return None,
        [0xc0..=0xdf, ..] => 2,
        [0xe0..=0xef, ..] => 3,
        [0xf0..=0xf7, ..] => 4,
        _ => 1,
    };
    (bytes.len() >= wanted).then_some(wanted)
}

fn arrow(key: &[u8]) -> Option<Dir> {
    match key {
        [ESC, b'[' | b'O', fin] => direction(*fin),
        _ => None,
    }
}

fn direction(fin: u8) -> Option<Dir> {
    match fin {
        b'A' => Some(Dir::Up),
        b'B' => Some(Dir::Down),
        b'C' => Some(Dir::Right),
        b'D' => Some(Dir::Left),
        _ => None,
    }
}

const PAGE_UP: &[u8] = b"\x1b[5~";

impl Keys {
    pub fn new(prefix: u8) -> Keys {
        Keys { prefix, prefixed: false, scrolling: false, pasting: false, matched: 0, partial: Vec::new() }
    }

    /// What to tell the server about bytes the terminal sent. `page` is how many rows a page of scrolling is.
    pub fn feed(&mut self, bytes: &[u8], page: u32) -> Vec<ToServer> {
        let mut out = Vec::new();
        let mut input = Vec::new();
        for &byte in bytes {
            if !self.prefixed && !self.scrolling {
                if byte == self.prefix && !self.pasting {
                    flush(&mut input, &mut out);
                    self.prefixed = true;
                    self.matched = 0;
                } else {
                    input.push(byte);
                    self.watch_paste(byte);
                }
                continue;
            }
            self.partial.push(byte);
            if key_length(&self.partial).is_some() || self.partial.len() >= MAX_KEY {
                let key = std::mem::take(&mut self.partial);
                self.key(&key, page.clamp(1, 1000) as i32, &mut input, &mut out);
            }
        }
        // An escape with nothing behind it is the Escape key.
        if self.partial == [ESC] {
            let key = std::mem::take(&mut self.partial);
            self.key(&key, page.clamp(1, 1000) as i32, &mut input, &mut out);
        }
        flush(&mut input, &mut out);
        out
    }

    fn watch_paste(&mut self, byte: u8) {
        let mark = if self.pasting { PASTE_END } else { PASTE_START };
        self.matched = match byte {
            _ if byte == mark[self.matched] => self.matched + 1,
            ESC => 1,
            _ => 0,
        };
        if self.matched == mark.len() {
            self.pasting = !self.pasting;
            self.matched = 0;
        }
    }

    /// A key after the prefix, or one pressed in scroll mode.
    fn key(&mut self, key: &[u8], page: i32, input: &mut Vec<u8>, out: &mut Vec<ToServer>) {
        if key == PASTE_START {
            self.leave_scroll(out);
            self.prefixed = false;
            self.pasting = true;
            input.extend_from_slice(key);
            return;
        }
        match self.prefixed {
            true => self.command(key, page, input, out),
            false => self.scroll_key(key, page, out),
        }
    }

    fn command(&mut self, key: &[u8], page: i32, input: &mut Vec<u8>, out: &mut Vec<ToServer>) {
        self.prefixed = false;
        if key == b"[" || key == PAGE_UP {
            self.scrolling = true;
            if key == PAGE_UP {
                out.push(ToServer::Scroll(page));
            }
            return;
        }
        // Everything else ends a look into the history.
        self.leave_scroll(out);
        let message = match key {
            b"d" => ToServer::Detach,
            b"o" | b"\"" => ToServer::Split(Axis::Stacked),
            b"e" | b"%" => ToServer::Split(Axis::SideBySide),
            b"w" | b"x" => ToServer::Close,
            b"\t" | b"n" => ToServer::FocusNext,
            [ESC, b'[', b'1', b';', b'5', fin] => match direction(*fin) {
                Some(dir) => ToServer::Nudge(dir),
                None => return,
            },
            // The prefix twice is the prefix for the program.
            &[byte] if byte == self.prefix => return input.push(byte),
            _ => match arrow(key) {
                Some(dir) => ToServer::Focus(dir),
                None => return,
            },
        };
        flush(input, out);
        out.push(message);
    }

    fn scroll_key(&mut self, key: &[u8], page: i32, out: &mut Vec<ToServer>) {
        let message = match key {
            b"k" => ToServer::Scroll(1),
            b"j" => ToServer::Scroll(-1),
            b"b" => ToServer::Scroll(page),
            b"f" | b" " | b"\x1b[6~" => ToServer::Scroll(-page),
            PAGE_UP => ToServer::Scroll(page),
            b"g" | b"\x1b[H" | b"\x1bOH" | b"\x1b[1~" => ToServer::ScrollTo(u32::MAX),
            b"G" | b"\x1b[F" | b"\x1bOF" | b"\x1b[4~" => ToServer::ScrollTo(0),
            b"q" | b"\x1b" | b"\r" | b"\x03" => return self.leave_scroll(out),
            &[byte] if byte == self.prefix => {
                self.prefixed = true;
                return;
            }
            _ => match arrow(key) {
                Some(Dir::Up) => ToServer::Scroll(1),
                Some(Dir::Down) => ToServer::Scroll(-1),
                _ => return,
            },
        };
        out.push(message);
    }

    fn leave_scroll(&mut self, out: &mut Vec<ToServer>) {
        if std::mem::take(&mut self.scrolling) {
            out.push(ToServer::ScrollTo(0));
        }
    }
}

fn flush(input: &mut Vec<u8>, out: &mut Vec<ToServer>) {
    if !input.is_empty() {
        out.push(ToServer::Input(std::mem::take(input)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(bytes: &[u8]) -> ToServer {
        ToServer::Input(bytes.to_vec())
    }

    /// Input that comes in several messages is the same input.
    fn joined(messages: impl IntoIterator<Item = ToServer>) -> Vec<ToServer> {
        let mut all = Vec::new();
        for message in messages {
            match (all.last_mut(), message) {
                (Some(ToServer::Input(before)), ToServer::Input(more)) => before.extend(more),
                (_, message) => all.push(message),
            }
        }
        all
    }

    /// What comes out when the bytes arrive one at a time or all at once.
    fn both_ways(bytes: &[u8]) -> Vec<ToServer> {
        let whole = joined(Keys::new(2).feed(bytes, 10));
        let mut keys = Keys::new(2);
        let piece_wise = joined(bytes.chunks(1).flat_map(|chunk| keys.feed(chunk, 10)));
        // One at a time, an escape is always alone: only the whole is comparable when there are sequences.
        if !bytes.contains(&ESC) {
            assert_eq!(piece_wise, whole);
        }
        whole
    }

    #[test]
    fn only_the_prefix_is_taken_from_the_program() {
        assert_eq!(both_ways(b"a\x0f\x05\x17\x1b[A"), [input(b"a\x0f\x05\x17\x1b[A")]);
        assert_eq!(both_ways(b"x\x02ey"), [input(b"x"), ToServer::Split(Axis::SideBySide), input(b"y")]);
        assert_eq!(both_ways(b"x\x02\x02y"), [input(b"x\x02y")]);
        assert_eq!(both_ways(b"\x02?z"), [input(b"z")]);
        assert_eq!(both_ways("\x02é€z".as_bytes()), [input("€z".as_bytes())]);
        assert_eq!(both_ways(b"\x02\x1b[D"), [ToServer::Focus(Dir::Left)]);
        assert_eq!(both_ways(b"\x02\x1b[1;5C"), [ToServer::Nudge(Dir::Right)]);
        assert_eq!(both_ways(b"\x02\x1bk"), []);
    }

    #[test]
    fn pasted_text_is_text_even_when_the_marks_arrive_in_pieces() {
        let paste: &[u8] = b"\x1b[200~a\x02d\x1b[201~";
        assert_eq!(Keys::new(2).feed(paste, 1), [input(paste)]);
        for cut in 1..paste.len() {
            let mut keys = Keys::new(2);
            let mut got = Vec::new();
            for part in [&paste[..cut], &paste[cut..], b"\x02d"] {
                got.extend(keys.feed(part, 1));
            }
            assert_eq!(got.last(), Some(&ToServer::Detach), "cut at {cut}: {got:?}");
            let passed: Vec<u8> = got
                .iter()
                .filter_map(|m| match m {
                    ToServer::Input(bytes) => Some(bytes.clone()),
                    _ => None,
                })
                .flatten()
                .collect();
            assert_eq!(passed, paste, "cut at {cut}");
        }
    }

    #[test]
    fn scroll_mode_takes_its_keys_until_it_is_left() {
        let mut keys = Keys::new(2);
        assert_eq!(keys.feed(b"\x02[", 10), []);
        let moves = keys.feed(b"kjbfgG\x1b[A\x1b[5~\x1b[6~zz", 10);
        use ToServer::{Scroll, ScrollTo};
        let want = [1, -1, 10, -10].map(Scroll);
        assert_eq!(moves[..4], want);
        assert_eq!(moves[4..], [ScrollTo(u32::MAX), ScrollTo(0), Scroll(1), Scroll(10), Scroll(-10)]);
        assert_eq!(keys.feed(b"qq", 10), [ScrollTo(0), input(b"q")]);
        assert_eq!(keys.feed(b"\x02\x1b[5~", 23), [Scroll(23)]);
        // A lone escape leaves.
        assert_eq!(keys.feed(b"\x1b", 10), [ScrollTo(0)]);
        assert_eq!(keys.feed(b"a", 10), [input(b"a")]);
        // So does a command, and pasting.
        keys.feed(b"\x02[", 10);
        assert_eq!(keys.feed(b"\x02d", 10), [ScrollTo(0), ToServer::Detach]);
        keys.feed(b"\x02[", 10);
        assert_eq!(keys.feed(b"\x1b[200~\x02\x1b[201~", 10), [ScrollTo(0), input(b"\x1b[200~\x02\x1b[201~")]);
    }
}

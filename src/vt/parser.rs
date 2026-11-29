//! Bytes to actions, after the DEC ANSI parser state diagram at vt100.net, with UTF-8 in place of 8-bit controls.
//! It takes one byte at a time and keeps all its state, so how a stream is cut into pieces cannot matter.
//! Every buffer has a fixed limit; a sequence that exceeds one is consumed and ignored.

pub const MAX_PARAMS: usize = 32;
pub const MAX_STRING: usize = 8192;
const MAX_INTERMEDIATES: usize = 2;
const REPLACEMENT: char = '\u{FFFD}';

/// A complete control sequence.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Csi {
    params: [u16; MAX_PARAMS],
    /// Bit i: parameter i was introduced by ':' (a sub-parameter of the one before it).
    sub: u32,
    len: usize,
    /// One of `<=>?`, or 0.
    pub private: u8,
    intermediates: [u8; MAX_INTERMEDIATES],
    n_intermediates: usize,
    pub fin: u8,
}

impl Csi {
    pub fn params(&self) -> &[u16] {
        &self.params[..self.len]
    }

    pub fn is_sub(&self, i: usize) -> bool {
        i < self.len && self.sub & (1 << i) != 0
    }

    pub fn intermediates(&self) -> &[u8] {
        &self.intermediates[..self.n_intermediates]
    }

    /// Parameter i, where a missing parameter and 0 both mean `default`.
    pub fn get(&self, i: usize, default: u16) -> u16 {
        match self.params().get(i) {
            Some(&v) if v != 0 => v,
            _ => default,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Action<'a> {
    Print(char),
    /// A C0 control.
    Execute(u8),
    Esc {
        intermediates: &'a [u8],
        fin: u8,
    },
    Csi(&'a Csi),
    Osc(&'a [u8]),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum State {
    #[default]
    Ground,
    Escape,
    CsiParam,
    CsiIgnore,
    Osc,
    /// DCS, SOS, PM and APC: everything up to the terminator is dropped.
    IgnoredString,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Parser {
    state: State,
    csi: Csi,
    /// A digit, separator, private marker or intermediate was seen: a private marker may no longer follow.
    csi_started: bool,
    overflow: bool,
    string: Vec<u8>,
    utf8: Utf8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Utf8 {
    need: u8,
    code: u32,
    /// The range the next continuation byte must be in; this rejects overlong forms and surrogates.
    low: u8,
    high: u8,
}

impl Parser {
    pub fn advance(&mut self, byte: u8, emit: &mut impl FnMut(Action<'_>)) {
        if self.utf8.need > 0 {
            if byte >= self.utf8.low && byte <= self.utf8.high {
                self.utf8.code = self.utf8.code << 6 | u32::from(byte & 0x3F);
                self.utf8.need -= 1;
                (self.utf8.low, self.utf8.high) = (0x80, 0xBF);
                if self.utf8.need == 0 {
                    let c = char::from_u32(self.utf8.code).unwrap_or(REPLACEMENT);
                    self.utf8 = Utf8::default();
                    emit(Action::Print(c));
                }
                return;
            }
            // The sequence broke off: say so, then read this byte afresh.
            self.utf8 = Utf8::default();
            emit(Action::Print(REPLACEMENT));
        }
        match byte {
            // CAN and SUB abort any sequence.
            0x18 | 0x1A => {
                self.state = State::Ground;
                emit(Action::Execute(byte));
            }
            0x1B => {
                // ESC ends a string; the '\' of ST then arrives as a sequence of its own and does nothing.
                if self.state == State::Osc && !self.overflow {
                    emit(Action::Osc(&self.string));
                }
                self.enter_escape();
            }
            _ => match self.state {
                State::Ground => self.ground(byte, emit),
                State::Escape => self.escape(byte, emit),
                State::CsiParam => self.csi_param(byte, emit),
                State::CsiIgnore => match byte {
                    0x00..=0x1F => emit(Action::Execute(byte)),
                    0x40..=0x7E => self.state = State::Ground,
                    _ => {}
                },
                State::Osc => match byte {
                    0x07 => {
                        self.state = State::Ground;
                        if !self.overflow {
                            emit(Action::Osc(&self.string));
                        }
                    }
                    0x00..=0x1F => {}
                    _ if self.string.len() < MAX_STRING => self.string.push(byte),
                    _ => self.overflow = true,
                },
                State::IgnoredString => {}
            },
        }
    }

    fn ground(&mut self, byte: u8, emit: &mut impl FnMut(Action<'_>)) {
        let (need, code, low, high) = match byte {
            0x00..=0x1F => return emit(Action::Execute(byte)),
            0x20..=0x7E => return emit(Action::Print(char::from(byte))),
            0x7F => return,
            0xC2..=0xDF => (1, byte & 0x1F, 0x80, 0xBF),
            0xE0 => (2, 0, 0xA0, 0xBF),
            0xED => (2, 0x0D, 0x80, 0x9F),
            0xE1..=0xEF => (2, byte & 0x0F, 0x80, 0xBF),
            0xF0 => (3, 0, 0x90, 0xBF),
            0xF1..=0xF3 => (3, byte & 0x07, 0x80, 0xBF),
            0xF4 => (3, 4, 0x80, 0x8F),
            _ => return emit(Action::Print(REPLACEMENT)),
        };
        self.utf8 = Utf8 { need, code: u32::from(code), low, high };
    }

    fn enter_escape(&mut self) {
        self.state = State::Escape;
        self.csi = Csi::default();
        self.csi_started = false;
        self.overflow = false;
        self.string.clear();
    }

    fn escape(&mut self, byte: u8, emit: &mut impl FnMut(Action<'_>)) {
        let first = self.csi.n_intermediates == 0 && !self.overflow;
        match byte {
            0x00..=0x1F => emit(Action::Execute(byte)),
            0x20..=0x2F => self.collect(byte),
            b'[' if first => self.state = State::CsiParam,
            b']' if first => self.state = State::Osc,
            b'P' | b'X' | b'^' | b'_' if first => self.state = State::IgnoredString,
            0x30..=0x7E => {
                self.state = State::Ground;
                if !self.overflow {
                    emit(Action::Esc { intermediates: self.csi.intermediates(), fin: byte });
                }
            }
            _ => {}
        }
    }

    fn collect(&mut self, byte: u8) {
        if self.csi.n_intermediates < MAX_INTERMEDIATES {
            self.csi.intermediates[self.csi.n_intermediates] = byte;
            self.csi.n_intermediates += 1;
        } else {
            self.overflow = true;
        }
    }

    fn csi_param(&mut self, byte: u8, emit: &mut impl FnMut(Action<'_>)) {
        match byte {
            0x00..=0x1F => return emit(Action::Execute(byte)),
            // Parameter bytes may not follow an intermediate.
            0x30..=0x3F if self.csi.n_intermediates > 0 => self.state = State::CsiIgnore,
            b'0'..=b'9' => {
                if self.csi.len == 0 {
                    self.csi.len = 1;
                }
                let p = &mut self.csi.params[self.csi.len - 1];
                *p = p.saturating_mul(10).saturating_add(u16::from(byte - b'0'));
            }
            b';' | b':' => {
                if self.csi.len == 0 {
                    self.csi.len = 1;
                }
                if self.csi.len == MAX_PARAMS {
                    self.state = State::CsiIgnore;
                } else {
                    if byte == b':' {
                        self.csi.sub |= 1 << self.csi.len;
                    }
                    self.csi.len += 1;
                }
            }
            b'<'..=b'?' if !self.csi_started => self.csi.private = byte,
            b'<'..=b'?' => self.state = State::CsiIgnore,
            0x20..=0x2F => self.collect(byte),
            0x40..=0x7E => {
                self.state = State::Ground;
                self.csi.fin = byte;
                if !self.overflow {
                    emit(Action::Csi(&self.csi));
                }
            }
            _ => return,
        }
        self.csi_started = true;
    }
}

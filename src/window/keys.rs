//! What the keys of the window do: Terminator's shortcuts, and for everything else the bytes xterm would send.

use lazyui::input::{Key, Mods};

use crate::layout::{Axis, Dir};
use crate::proto::{self, ToServer};

#[derive(Clone, Debug, PartialEq)]
pub enum Shortcut {
    Tell(ToServer),
    /// The selection goes to the clipboard.
    Copy,
    Paste,
    /// Scrolls by a page: 1 back into the history, -1 forward.
    Page(i32),
    Search,
}

/// The key that came with these modifiers, if feet keeps it for itself. A letter is given in lower case.
pub fn shortcut(key: Key, mods: Mods) -> Option<Shortcut> {
    let ctrl_shift = mods.ctrl && mods.shift && !mods.alt;
    let alt = mods.alt && !mods.ctrl && !mods.shift;
    let shift = mods.shift && !mods.ctrl && !mods.alt;
    let focus = |dir| Some(Shortcut::Tell(ToServer::Focus(dir)));
    match key {
        Key::Char(c) if ctrl_shift => match c.to_ascii_lowercase() {
            'o' => Some(Shortcut::Tell(ToServer::Split(Axis::Stacked))),
            'e' => Some(Shortcut::Tell(ToServer::Split(Axis::SideBySide))),
            'w' => Some(Shortcut::Tell(ToServer::Close)),
            'c' => Some(Shortcut::Copy),
            'v' => Some(Shortcut::Paste),
            _ => None,
        },
        Key::Left if alt => focus(Dir::Left),
        Key::Right if alt => focus(Dir::Right),
        Key::Up if alt => focus(Dir::Up),
        Key::Down if alt => focus(Dir::Down),
        Key::PageUp if shift => Some(Shortcut::Page(1)),
        Key::PageDown if shift => Some(Shortcut::Page(-1)),
        _ => None,
    }
}

/// The byte a terminal sends for a character typed with Ctrl.
fn control(c: char) -> Option<u8> {
    Some(match c {
        'a'..='z' | 'A'..='Z' => c.to_ascii_uppercase() as u8 - b'@',
        ' ' | '@' | '2' => 0,
        '[' | '3' => 27,
        '\\' | '4' => 28,
        ']' | '5' => 29,
        '^' | '6' => 30,
        '_' | '/' | '7' => 31,
        '8' | '?' => 127,
        _ => return None,
    })
}

/// The bytes the program in a pane with these modes (see `proto`) is given for a key.
pub fn encode(key: Key, mods: Mods, modes: u8) -> Vec<u8> {
    // 1 and one bit each for Shift, Alt and Ctrl, as xterm counts them.
    let held = 1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.ctrl);
    let with_alt = |bytes: &[u8]| -> Vec<u8> {
        let mut out = if mods.alt { vec![0x1b] } else { Vec::new() };
        out.extend_from_slice(bytes);
        out
    };
    // A key named by a letter: the cursor keys, Home, End and F1 to F4.
    let lettered = |letter: char, ss3: bool| match held {
        1 if ss3 => format!("\x1bO{letter}").into_bytes(),
        1 => format!("\x1b[{letter}").into_bytes(),
        _ => format!("\x1b[1;{held}{letter}").into_bytes(),
    };
    let numbered = |number: u8| match held {
        1 => format!("\x1b[{number}~").into_bytes(),
        _ => format!("\x1b[{number};{held}~").into_bytes(),
    };
    let cursor = modes & proto::APP_CURSOR != 0;
    match key {
        Key::Char(c) => {
            if let Some(byte) = control(c).filter(|_| mods.ctrl) {
                return with_alt(&[byte]);
            }
            // With Alt or Ctrl the key is named without its Shift.
            let c = if mods.shift && mods.alt { c.to_ascii_uppercase() } else { c };
            with_alt(c.encode_utf8(&mut [0; 4]).as_bytes())
        }
        Key::Enter => with_alt(b"\r"),
        Key::Tab => with_alt(b"\t"),
        Key::BackTab => with_alt(b"\x1b[Z"),
        Key::Backspace => with_alt(if mods.ctrl { b"\x08" } else { b"\x7f" }),
        Key::Esc => with_alt(b"\x1b"),
        Key::Up => lettered('A', cursor),
        Key::Down => lettered('B', cursor),
        Key::Right => lettered('C', cursor),
        Key::Left => lettered('D', cursor),
        Key::Home => lettered('H', cursor),
        Key::End => lettered('F', cursor),
        Key::Insert => numbered(2),
        Key::Delete => numbered(3),
        Key::PageUp => numbered(5),
        Key::PageDown => numbered(6),
        Key::F(n @ 1..=4) => lettered(char::from(b'P' + n - 1), true),
        Key::F(n @ 5..=12) => numbered([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)]),
        Key::F(_) => Vec::new(),
    }
}

//! The server as a window uses it, spoken to over its socket: paste, selection, the mouse's wishes and rewrapping.

mod common;

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{Dirs, BIN};
use feet::draw::Model;
use feet::layout::Axis;
use feet::proto::{self, PaneView, Size, ToClient, ToServer, Wire};

struct Peer {
    wire: Wire,
    model: Model,
    clipboard: Option<String>,
    closed: bool,
    server: Option<Child>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        if let Some(server) = &mut self.server {
            let _ = server.kill();
            let _ = server.wait();
        }
    }
}

fn connect(dirs: &Dirs, session: &str) -> Peer {
    let socket = dirs.runtime.join(format!("feet/{session}.sock"));
    let stream = UnixStream::connect(socket).unwrap();
    let mut wire = Wire::new(stream, proto::MAX_FROM_SERVER).unwrap();
    wire.tell_server(&ToServer::Hello(proto::VERSION));
    Peer { wire, model: Model::default(), clipboard: None, closed: false, server: None }
}

/// A server of its own on a terminal 80 by 24, and a client attached to it.
fn start(dirs: &Dirs, session: &str) -> Peer {
    let mut command = Command::new(BIN);
    command.args(["server", "--session", session, "--width", "80", "--height", "24", "--cell", "1x1"]);
    dirs.env(&mut command);
    let mut server = command.stdin(Stdio::null()).stdout(Stdio::piped()).spawn().unwrap();
    let mut word = String::new();
    BufReader::new(server.stdout.take().unwrap()).read_line(&mut word).unwrap();
    assert_eq!(word.trim_end(), "ready");
    let mut peer = connect(dirs, session);
    peer.server = Some(server);
    peer.tell(ToServer::Attach { size: Size::cells(80, 24), no_persist: false });
    peer.wait("the first view", |p| p.model.view.is_some());
    peer
}

impl Peer {
    fn tell(&mut self, message: ToServer) {
        self.wire.tell_server(&message);
        self.pump(Duration::ZERO);
    }

    fn pump(&mut self, wait: Duration) {
        if self.wire.send().is_err() {
            self.closed = true;
        }
        std::thread::sleep(wait);
        if !matches!(self.wire.receive(), Ok(true)) {
            self.closed = true;
        }
        while let Some((kind, payload)) = self.wire.frame().unwrap() {
            match ToClient::decode(kind, payload).expect("a frame nobody understands") {
                ToClient::View(view) => self.model.apply(view),
                ToClient::Clipboard(text) => self.clipboard = Some(text),
                ToClient::Bye { .. } | ToClient::Reply { .. } => {}
            }
        }
    }

    fn wait(&mut self, what: &str, mut done: impl FnMut(&Peer) -> bool) {
        let end = Instant::now() + Duration::from_secs(30);
        while !done(self) {
            assert!(Instant::now() < end && !self.closed, "not seen: {what}\n{}", self.text(0));
            self.pump(Duration::from_millis(5));
        }
    }

    fn pane(&self, nth: usize) -> PaneView {
        self.model.view.as_ref().unwrap().panes[nth].clone()
    }

    fn panes(&self) -> usize {
        self.model.view.as_ref().map_or(0, |v| v.panes.len())
    }

    fn focus(&self) -> u32 {
        self.model.view.as_ref().unwrap().focus
    }

    /// The rows the nth pane shows.
    fn rows(&self, nth: usize) -> Vec<String> {
        if self.model.view.is_none() {
            return Vec::new();
        }
        let pane = self.pane(nth);
        (0..pane.rows).map(|y| self.model.row(pane.id, y.into()).map_or(String::new(), |r| r.text())).collect()
    }

    fn text(&self, nth: usize) -> String {
        match self.panes() > nth {
            true => self.rows(nth).join("\n"),
            false => String::new(),
        }
    }

    fn type_line(&mut self, line: &str) {
        self.tell(ToServer::Input(format!("{line}\r").into_bytes()));
    }

    /// The number of the first row shown by the nth pane that begins with `start`.
    fn line_of(&self, nth: usize, start: &str) -> u64 {
        let y = self.rows(nth).iter().position(|r| r.starts_with(start));
        self.pane(nth).top + y.unwrap_or_else(|| panic!("no {start:?} in\n{}", self.text(nth))) as u64
    }

    fn copy(&mut self, pane: u32, from: (u64, u16), to: (u64, u16)) -> String {
        self.clipboard = None;
        self.tell(ToServer::Copy { pane, from, to });
        self.wait("the copied text", |p| p.clipboard.is_some());
        self.clipboard.take().unwrap()
    }
}

#[test]
fn paste_is_wrapped_only_when_the_program_asked_for_it() {
    let dirs = Dirs::new();
    let mut peer = start(&dirs, "s");
    let out = dirs.home.join("pasted");
    // The program asks for bracketed paste, then reads the bytes as they are.
    let script = |count: usize, on: &str| {
        format!("stty raw -echo; printf '\\033[?2004{on}READY'; head -c {count} > {}; stty sane", out.display())
    };
    let pasted = "one\r\ntwo\n\x1b[20\x1b[201~1~three";
    for (on, want) in [('h', "\x1b[200~one\rtwo\rthree\x1b[201~"), ('l', "one\rtwo\r\x1b[20\x1b[201~1~three")] {
        let _ = std::fs::remove_file(&out);
        peer.type_line(&format!("clear; {}", script(want.len(), &on.to_string())));
        peer.wait("the program is ready", |p| {
            p.text(0).contains("READY") && (p.pane(0).modes & proto::BRACKETED_PASTE != 0) == (on == 'h')
        });
        peer.tell(ToServer::Paste(pasted.into()));
        peer.wait("what the program read", |_| std::fs::read(&out).is_ok_and(|b| b.len() == want.len()));
        assert_eq!(std::fs::read_to_string(&out).unwrap(), want);
    }
}

#[test]
fn selected_rows_are_copied_as_the_lines_they_were() {
    let dirs = Dirs::new();
    let mut peer = start(&dirs, "s");
    peer.type_line("clear; i=0; while [ $i -lt 60 ]; do i=$((i+1)); echo L-$i; done; echo E''ND");
    peer.wait("the output", |p| p.text(0).contains("END"));
    peer.tell(ToServer::ScrollTo(u32::MAX));
    peer.wait("the top", |p| p.text(0).contains("L-1\n"));
    let id = peer.pane(0).id;
    let (five, seven) = (peer.line_of(0, "L-5"), peer.line_of(0, "L-7"));
    assert_eq!(peer.copy(id, (five, 0), (seven, 2)), "L-5\nL-6\nL-7");
    // Dragged from the end to the start it is the same text, and columns past the text add nothing.
    assert_eq!(peer.copy(id, (seven, 79), (five, 2)), "5\nL-6\nL-7");
    // The same line numbers hold after scrolling back down.
    peer.tell(ToServer::ScrollTo(0));
    peer.wait("the bottom", |p| p.text(0).contains("END"));
    assert_eq!(peer.copy(id, (five, 0), (five, 79)), "L-5");

    // A line wider than the pane is one line when copied.
    peer.type_line("clear; printf 'W%.0s' $(seq 100); printf 'Z\\n'; echo E''ND2");
    peer.wait("the long line", |p| p.text(0).contains("END2"));
    let first = peer.line_of(0, "WWWW");
    assert_eq!(peer.copy(id, (first, 0), (first + 1, 79)), format!("{}Z", "W".repeat(100)));
    // Line numbers that were never there give nothing and do no harm.
    assert_eq!(peer.copy(id, (u64::MAX - 1, 0), (u64::MAX, u16::MAX)), "");
    assert_eq!(peer.copy(999, (0, 0), (u64::MAX, 0)), "");
    let all = peer.copy(id, (0, 0), (u64::MAX, u16::MAX));
    assert!(all.starts_with(&"W".repeat(100)) && all.contains("Z\nEND2\n"), "{all}");
    assert!(!all.contains("L-1"), "what `clear` erased came back: {all}");
}

#[test]
fn a_new_width_rewraps_what_is_shown_and_what_scrolled_off() {
    let dirs = Dirs::new();
    let mut peer = start(&dirs, "s");
    let long = format!("{}{}", "a".repeat(50), "b".repeat(50));
    peer.type_line(&format!("clear; PS1=; echo {long}; i=0; while [ $i -lt 40 ]; do i=$((i+1)); echo F-$i; done"));
    peer.wait("the output", |p| p.text(0).contains("F-40"));
    peer.tell(ToServer::ScrollTo(u32::MAX));
    peer.wait("the long line at 80", |p| p.rows(0).iter().any(|r| r == &long[..80]));
    for (cols, parts) in [(40u16, vec![&long[..40], &long[40..80], &long[80..]]), (120, vec![&long[..]])] {
        peer.tell(ToServer::ScrollTo(0));
        peer.tell(ToServer::Resize(Size::cells(cols, 24)));
        peer.tell(ToServer::ScrollTo(u32::MAX));
        peer.wait("the long line cut anew", |p| {
            p.pane(0).cols == cols && p.rows(0).windows(parts.len()).any(|w| w == parts.as_slice())
        });
    }
}

#[test]
fn the_mouse_focuses_a_pane_scrolls_it_and_drags_the_border() {
    let dirs = Dirs::new();
    let mut peer = start(&dirs, "s");
    peer.type_line("clear; i=0; while [ $i -lt 60 ]; do i=$((i+1)); echo S-$i; done; echo E''ND");
    peer.wait("the output", |p| p.text(0).contains("END"));
    let left = peer.focus();
    peer.tell(ToServer::Split(Axis::SideBySide));
    peer.wait("two panes", |p| p.panes() == 2 && p.focus() != left);
    let right = peer.focus();

    // The wheel over a pane scrolls it and leaves the focus alone.
    let before = peer.pane(0).history;
    peer.tell(ToServer::ScrollPane { pane: left, by: 5 });
    peer.wait("the left pane scrolled", |p| p.pane(0).scroll == 5);
    assert_eq!((peer.focus(), peer.pane(1).scroll, peer.pane(0).history), (right, 0, before));
    peer.tell(ToServer::ScrollPane { pane: left, by: -100 });
    peer.wait("the left pane at the bottom", |p| p.pane(0).scroll == 0);

    peer.tell(ToServer::FocusPane(left));
    peer.wait("the focus", |p| p.focus() == left);
    peer.tell(ToServer::FocusPane(999));

    let border = peer.model.view.as_ref().unwrap().borders[0];
    peer.tell(ToServer::Drag { split: border.split, pos: 20 });
    peer.wait("the border moved", |p| p.pane(0).cols == 20 && p.pane(1).cols == 59);
    peer.type_line("clear; stty size");
    peer.wait("the program knows", |p| p.text(0).contains("24 20"));
    // As far as the panes allow, and a split that does not exist is nothing.
    peer.tell(ToServer::Drag { split: border.split, pos: u32::MAX });
    peer.wait("the border at the end", |p| p.pane(1).cols == 2);
    peer.tell(ToServer::Drag { split: 999, pos: 5 });
    peer.tell(ToServer::Drag { split: border.split, pos: 40 });
    peer.wait("the border back", |p| p.pane(0).cols == 40);
}

#[test]
fn a_connection_that_has_not_attached_gets_no_text() {
    let dirs = Dirs::new();
    let mut peer = start(&dirs, "s");
    peer.type_line("echo sec''ret");
    peer.wait("the output", |p| p.text(0).contains("secret"));
    for message in
        [ToServer::Copy { pane: 0, from: (0, 0), to: (u64::MAX, 0) }, ToServer::Paste("touch pwned\n".into())]
    {
        let mut other = connect(&dirs, "s");
        other.tell(message);
        let end = Instant::now() + Duration::from_secs(10);
        while !other.closed {
            assert!(Instant::now() < end, "the server kept the connection");
            other.pump(Duration::from_millis(5));
        }
        assert_eq!(other.clipboard, None);
    }
    peer.type_line("ls; echo L''S-DONE");
    peer.wait("the listing", |p| p.text(0).contains("LS-DONE"));
    assert!(!dirs.home.join("pwned").exists() && !dirs.work.join("pwned").exists());
}

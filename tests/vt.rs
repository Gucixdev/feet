//! M1 tests 1 and 2: bytes give the expected grid, and no input can break the parser.

use feet::vt::grid::{self, Color, Row, Style, SPACER};
use feet::vt::term::{Event, Modes, Term};

/// What the sink was told, as text.
#[derive(Debug, PartialEq)]
enum Told {
    Row(String),
    Clear,
}

fn feed(term: &mut Term, bytes: &[u8]) -> Vec<Told> {
    let mut told = Vec::new();
    term.feed(bytes, &mut |event| {
        told.push(match event {
            Event::Row(row) => Told::Row(row.text()),
            Event::Clear => Told::Clear,
        })
    });
    told
}

fn term(cols: usize, rows: usize, bytes: &str) -> Term {
    let mut t = Term::new(cols, rows);
    feed(&mut t, bytes.as_bytes());
    t
}

fn screen(t: &Term) -> Vec<String> {
    t.grid().lines.iter().map(Row::text).collect()
}

fn cursor(t: &Term) -> (usize, usize) {
    (t.grid().cursor.x, t.grid().cursor.y)
}

fn style(t: &Term, x: usize, y: usize) -> Style {
    t.grid().lines[y].cells[x].style
}

#[test]
fn t1_utf8_with_invalid_bytes() {
    assert_eq!(screen(&term(20, 1, "zażółć €𝄞"))[0], "zażółć €𝄞");
    let cases: [(&[u8], &str); 7] = [
        (b"a\xffb", "a\u{FFFD}b"),
        (b"a\xc3(b", "a\u{FFFD}(b"),
        (b"\xc0\xaf", "\u{FFFD}\u{FFFD}"),                         // overlong
        (b"\xed\xa0\x80", "\u{FFFD}\u{FFFD}\u{FFFD}"),             // a surrogate
        (b"\xf4\x90\x80\x80", "\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}"), // past U+10FFFF
        (b"\xe2\x82x", "\u{FFFD}x"),                               // cut short
        (b"\xe2\x82\x1b[1mx", "\u{FFFD}x"),                        // cut short by ESC
    ];
    for (bytes, want) in cases {
        let mut t = Term::new(20, 1);
        feed(&mut t, bytes);
        assert_eq!(screen(&t)[0], want, "{bytes:?}");
    }
}

#[test]
fn t1_wide_and_combining() {
    let t = term(10, 2, "a世b");
    assert_eq!(cursor(&t), (4, 0));
    assert_eq!(t.grid().lines[0].cells[2].ch, SPACER);
    // Overwriting either half of a wide character removes both.
    assert_eq!(screen(&term(10, 1, "世\x1b[1Gx"))[0], "x");
    assert_eq!(screen(&term(10, 1, "世\x1b[2Gx"))[0], " x");
    // No room in the last column: the character goes to the next line.
    let t = term(3, 2, "ab世");
    assert_eq!(screen(&t), ["ab", "世"]);
    assert!(t.grid().lines[0].wraps);
    // A combining mark joins the character before it, also after a wide one and in the last column.
    let t = term(10, 1, "e\u{301}世\u{301}x");
    assert_eq!(screen(&t)[0], "e\u{301}世\u{301}x");
    assert_eq!(cursor(&t), (4, 0));
    assert_eq!(screen(&term(2, 2, "ab\u{301}"))[0], "ab\u{301}");
    // Nothing to join: dropped.
    assert_eq!(screen(&term(4, 1, "\u{301}a"))[0], "a");
}

#[test]
fn t1_cursor_movement_and_saving() {
    assert_eq!(cursor(&term(20, 10, "\x1b[5;7H")), (6, 4));
    assert_eq!(cursor(&term(20, 10, "\x1b[5;7f")), (6, 4));
    assert_eq!(cursor(&term(20, 10, "\x1b[99;99H")), (19, 9));
    assert_eq!(cursor(&term(20, 10, "\x1b[5;7H\x1b[2A\x1b[3C")), (9, 2));
    assert_eq!(cursor(&term(20, 10, "\x1b[5;7H\x1b[2B\x1b[3D")), (3, 6));
    assert_eq!(cursor(&term(20, 10, "\x1b[5;7H\x1b[E")), (0, 5));
    assert_eq!(cursor(&term(20, 10, "\x1b[5;7H\x1b[2F")), (0, 2));
    assert_eq!(cursor(&term(20, 10, "\x1b[5;7H\x1b[12G\x1b[9d")), (11, 8));
    assert_eq!(cursor(&term(20, 10, "abc\r")), (0, 0));
    assert_eq!(cursor(&term(20, 10, "abc\n")), (3, 1));
    assert_eq!(cursor(&term(20, 10, "abc\x08")), (2, 0));
    assert_eq!(cursor(&term(20, 10, "abc\x1bE")), (0, 1));
    // BS from the "wrap is pending" state goes to the column before the last.
    assert_eq!(cursor(&term(4, 2, "abcd\x08")), (2, 0));
    // ESC 7 / ESC 8 and CSI s / CSI u bring back position and style.
    for (save, restore) in [("\x1b7", "\x1b8"), ("\x1b[s", "\x1b[u")] {
        let t = term(20, 10, &format!("\x1b[3;4H\x1b[1m{save}\x1b[m\x1b[8;8H{restore}x"));
        assert_eq!(cursor(&t), (4, 2));
        assert_eq!(style(&t, 3, 2).attrs, grid::BOLD);
    }
}

#[test]
fn t1_erasing() {
    let full = "abcde\r\nfghij\r\nklmno\x1b[2;3H";
    assert_eq!(screen(&term(5, 3, &format!("{full}\x1b[J"))), ["abcde", "fg", ""]);
    assert_eq!(screen(&term(5, 3, &format!("{full}\x1b[1J"))), ["", "   ij", "klmno"]);
    assert_eq!(screen(&term(5, 3, &format!("{full}\x1b[2J"))), ["", "", ""]);
    assert_eq!(screen(&term(5, 3, &format!("{full}\x1b[K"))), ["abcde", "fg", "klmno"]);
    assert_eq!(screen(&term(5, 3, &format!("{full}\x1b[1K"))), ["abcde", "   ij", "klmno"]);
    assert_eq!(screen(&term(5, 3, &format!("{full}\x1b[2K"))), ["abcde", "", "klmno"]);
    assert_eq!(screen(&term(5, 3, &format!("{full}\x1b[2X"))), ["abcde", "fg  j", "klmno"]);
    // Erased cells take the background colour and nothing else.
    let t = term(5, 1, "\x1b[1;31;44m\x1b[2K");
    assert_eq!(style(&t, 4, 0), Style { bg: Color::Index(4), ..Style::default() });
}

#[test]
fn t1_clearing_the_history() {
    // What the real `clear` sends: only its CSI 3 J touches the history.
    let mut t = term(10, 2, "one\r\ntwo\r\n");
    assert_eq!(feed(&mut t, b"\x1b[H\x1b[2J\x1b[3J"), [Told::Clear]);
    // What `clear -x` and Ctrl+L send blanks the screen and keeps the history, as in xterm.
    let mut t = term(10, 2, "one\r\ntwo");
    assert_eq!(feed(&mut t, b"\x1b[H\x1b[2J"), []);
    assert_eq!(screen(&t), ["", ""]);
    // A full reset blanks the screen and leaves the history alone.
    let mut t = term(10, 2, "one\r\ntwo");
    assert_eq!(feed(&mut t, b"\x1bc"), []);
    assert_eq!(screen(&t), ["", ""]);
    // Erasing below the cursor from the top left corner is not a clear.
    let mut t = term(10, 2, "one\r\ntwo");
    assert_eq!(feed(&mut t, b"\x1b[H\x1b[J"), []);
    // CSI 2 J on the alternate screen leaves the history alone.
    let mut t = term(10, 2, "\x1b[?1049h");
    assert_eq!(feed(&mut t, b"\x1b[H\x1b[2J"), []);
}

#[test]
fn t1_inserting_and_deleting() {
    assert_eq!(screen(&term(6, 1, "abcdef\x1b[3G\x1b[2@"))[0], "ab  cd");
    assert_eq!(screen(&term(6, 1, "abcdef\x1b[3G\x1b[2P"))[0], "abef");
    let full = "1\r\n2\r\n3\r\n4\x1b[2H";
    assert_eq!(screen(&term(3, 4, &format!("{full}\x1b[L"))), ["1", "", "2", "3"]);
    assert_eq!(screen(&term(3, 4, &format!("{full}\x1b[2M"))), ["1", "4", "", ""]);
    // Insert mode (CSI 4 h) and REP, both advertised by the xterm-256color terminfo entry.
    assert_eq!(screen(&term(8, 1, "abc\x1b[2G\x1b[4hXY\x1b[4lZ"))[0], "aXYZc");
    assert_eq!(screen(&term(8, 1, "-\x1b[4b|"))[0], "-----|");
    // Deleted rows did not scroll off: they do not enter the history.
    let mut t = term(3, 4, "1\r\n2\r\n3\r\n4\x1b[H");
    assert_eq!(feed(&mut t, b"\x1b[2M\x1b[2T"), []);
}

#[test]
fn t1_scroll_regions() {
    let mut t = term(3, 4, "1\r\n2\r\n3\r\n4");
    assert_eq!(feed(&mut t, b"\r\n5"), [Told::Row("1".into())]);
    assert_eq!(screen(&t), ["2", "3", "4", "5"]);
    // A region that starts below the top loses its rows for good.
    assert_eq!(feed(&mut t, b"\x1b[2;3r\x1b[3H\nX"), []);
    assert_eq!(screen(&t), ["2", "4", "X", "5"]);
    // A region at the top feeds the history; rows under it stay.
    assert_eq!(feed(&mut t, b"\x1b[1;2r\x1b[2H\n"), [Told::Row("2".into())]);
    assert_eq!(screen(&t), ["4", "", "X", "5"]);
    // RI at the top of the region scrolls down; SU and SD scroll the region.
    assert_eq!(screen(&term(3, 3, "1\r\n2\r\n3\x1b[H\x1bM")), ["", "1", "2"]);
    assert_eq!(screen(&term(3, 3, "1\r\n2\r\n3\x1b[2S")), ["3", "", ""]);
    assert_eq!(screen(&term(3, 3, "1\r\n2\r\n3\x1b[2T")), ["", "", "1"]);
    // DECSTBM puts the cursor home.
    assert_eq!(cursor(&term(9, 9, "\x1b[5;5H\x1b[2;4r")), (0, 0));
}

#[test]
fn t1_wrapping_and_modes() {
    let mut t = term(4, 2, "abcdef");
    assert_eq!(screen(&t), ["abcd", "ef"]);
    assert!(t.grid().lines[0].wraps);
    assert_eq!(feed(&mut t, b"ghi"), [Told::Row("abcd".into())]);
    // The wrap waits for the next character.
    assert_eq!(cursor(&term(4, 2, "abcd")), (3, 0));
    // Without autowrap the last column is overwritten.
    assert_eq!(screen(&term(4, 2, "\x1b[?7labcdef")), ["abcf", ""]);
    assert_eq!(screen(&term(4, 2, "\x1b[?7labc世")), ["ab世", ""]);

    let on = term(4, 2, "\x1b[?25l\x1b[?2004h\x1b[?1000;1002;1006h").modes();
    assert_eq!(
        on,
        Modes {
            cursor_visible: false,
            bracketed_paste: true,
            mouse_click: true,
            mouse_drag: true,
            mouse_sgr: true,
            ..Modes::default()
        }
    );
    let off = term(4, 2, "\x1b[?25l\x1b[?2004h\x1b[?1000h\x1b[?25h\x1b[?2004l\x1b[?1000l").modes();
    assert_eq!(off, Modes::default());
}

#[test]
fn t1_alternate_screen() {
    let mut t = term(5, 2, "main\x1b[1;3H");
    let told = feed(&mut t, b"\x1b[?1049h\x1b[Halt\r\n1\r\n2\r\n3\x1b[2J\x1b[2S");
    assert_eq!(told, [], "nothing from the alternate screen is passed on");
    assert!(t.on_alternate());
    feed(&mut t, b"\x1b[?1049l");
    assert_eq!(screen(&t), ["main", ""]);
    assert_eq!(cursor(&t), (2, 0));
    for mode in [47, 1047] {
        let mut t = term(5, 1, "main");
        assert_eq!(feed(&mut t, format!("\x1b[?{mode}h\r\na\r\nb\x1b[?{mode}l").as_bytes()), []);
        assert_eq!(screen(&t), ["main"]);
    }
    // 1048 saves and restores the cursor alone.
    assert_eq!(cursor(&term(5, 2, "ab\x1b[?1048h\r\ncd\x1b[?1048l")), (2, 0));
}

#[test]
fn t1_tab_stops() {
    assert_eq!(cursor(&term(40, 1, "\t")), (8, 0));
    assert_eq!(cursor(&term(40, 1, "ab\t\t")), (16, 0));
    assert_eq!(cursor(&term(40, 1, "\x1b[3I")), (24, 0));
    assert_eq!(cursor(&term(40, 1, "\x1b[21G\x1b[2Z")), (8, 0));
    // HTS sets a stop, TBC removes one or all.
    assert_eq!(cursor(&term(40, 1, "\x1b[4G\x1bH\r\t")), (3, 0));
    assert_eq!(cursor(&term(40, 1, "\x1b[9G\x1b[g\r\t")), (16, 0));
    assert_eq!(cursor(&term(40, 1, "\x1b[3g\t")), (39, 0));
}

#[test]
fn t1_sgr_colours_and_attributes() {
    let of = |sgr: &str| style(&term(4, 1, &format!("\x1b[{sgr}mx")), 0, 0);
    let all = grid::BOLD
        | grid::DIM
        | grid::ITALIC
        | grid::UNDERLINE
        | grid::BLINK
        | grid::REVERSE
        | grid::HIDDEN
        | grid::STRIKE;
    assert_eq!(of("1;2;3;4;5;7;8;9").attrs, all);
    assert_eq!(of("1;2;3;4;5;7;8;9;22;23;24;25;27;28;29").attrs, 0);
    assert_eq!(of("4:3").attrs, grid::UNDERLINE);
    assert_eq!(of("4;4:0").attrs, 0);
    assert_eq!(of("1;31;42;0"), Style::default());
    assert_eq!(of("31").fg, Color::Index(1));
    assert_eq!(of("97").fg, Color::Index(15));
    assert_eq!(of("44").bg, Color::Index(4));
    assert_eq!(of("100").bg, Color::Index(8));
    assert_eq!(of("31;42;39;49"), Style::default());
    for sgr in ["38;5;200", "38:5:200"] {
        assert_eq!(of(sgr).fg, Color::Index(200), "{sgr}");
    }
    for sgr in ["48;2;1;2;3", "48:2:1:2:3", "48:2::1:2:3"] {
        assert_eq!(of(sgr).bg, Color::Rgb(1, 2, 3), "{sgr}");
    }
    assert_eq!(of("38;5;7;1").attrs, grid::BOLD);
    // The numbers of an underline colour, or of a cut-off colour, are not attributes.
    assert_eq!(of("58;5;1"), Style::default());
    assert_eq!(of("38;2;1;4"), Style::default());
}

#[test]
fn t1_line_drawing_and_resets() {
    assert_eq!(screen(&term(8, 1, "\x1b(0lqk\x1b(Bq"))[0], "┌─┐q");
    assert_eq!(screen(&term(8, 1, "\x1b)0\x0eq\x0fq"))[0], "─q");
    let t = term(8, 3, "\x1b[?25l\x1b[4h\x1b[2;3r\x1b[1m\x1b[!px");
    assert_eq!(t.modes(), Modes::default());
    assert_eq!((t.grid().top, t.grid().bottom), (0, 2));
    assert_eq!(style(&t, 0, 0), Style::default());
}

#[test]
fn t1_replies() {
    let mut t = term(20, 10, "\x1b[3;5H\x1b[6n");
    assert_eq!(t.take_replies(), b"\x1b[3;5R");
    feed(&mut t, b"\x1b[5n");
    assert_eq!(t.take_replies(), b"\x1b[0n");
    feed(&mut t, b"\x1b[c\x1b[0c");
    assert_eq!(t.take_replies(), b"\x1b[?62;22c\x1b[?62;22c");
    // Secondary DA is not answered, and a flood of queries cannot grow the buffer without end.
    feed(&mut t, b"\x1b[>c");
    assert_eq!(t.take_replies(), b"");
    feed(&mut t, &b"\x1b[6n".repeat(10_000));
    assert!(t.take_replies().len() <= 1024);
}

#[test]
fn t1_osc_title_and_directory() {
    assert_eq!(term(9, 1, "\x1b]0;hello\x07").title(), "hello");
    assert_eq!(term(9, 1, "\x1b]2;zażółć\x1b\\").title(), "zażółć");
    let t = term(9, 1, "\x1b]7;file://host/a%20dir/b\x1b\\");
    assert_eq!(t.osc7_dir().unwrap().as_os_str(), "/a dir/b");
    assert_eq!(term(9, 1, "\x1b]7;file://host/a%0Ab\x07").osc7_dir(), None);
    assert_eq!(term(9, 1, "\x1b]7;not-a-url\x07").osc7_dir(), None);
    // Title read-back (CSI 21 t) and clipboard read (OSC 52) get no answer.
    let mut t = term(9, 1, "\x1b]0;rm -rf\x07\x1b[21t\x1b[20t\x1b]52;c;?\x07");
    assert_eq!(t.take_replies(), b"");
    assert_eq!(screen(&t)[0], "");
}

#[test]
fn t1_unknown_and_oversized_sequences_are_ignored() {
    for junk in [
        "\x1b[>4;2m",
        "\x1b[?u",
        "\x1b[=5u",
        "\x1b[1$}",
        "\x1b[5 q",
        "\x1b%G",
        "\x1bP+q544e\x1b\\",
        "\x1b_hidden\x1b\\",
        "\x1b^hidden\x1b\\",
        "\x1b]999;x\x07",
        "\x1b[1;2?m",
        "\x1b[1 !!!p",
    ] {
        let t = term(9, 2, &format!("a{junk}b"));
        assert_eq!(screen(&t), ["ab", ""], "{junk:?}");
        assert_eq!(style(&t, 1, 0), Style::default(), "{junk:?}");
    }
    let many = "1;".repeat(100);
    assert_eq!(style(&term(9, 1, &format!("\x1b[{many}mx")), 0, 0), Style::default());
    assert_eq!(cursor(&term(9, 2, "\x1b[99999999999999999999B\x1b[4294967296C")), (8, 1));
    let long = "t".repeat(100_000);
    let t = term(9, 1, &format!("\x1b]0;{long}\x07ok"));
    assert_eq!((t.title(), screen(&t)[0].as_str()), ("", "ok"));
}

#[test]
fn t1_resize() {
    let mut t = term(6, 4, "1\r\n2\r\n3\r\n4");
    let mut gone = Vec::new();
    t.resize(6, 2, &mut |e| {
        if let Event::Row(r) = e {
            gone.push(r.text())
        }
    });
    assert_eq!(gone, ["1", "2"]);
    assert_eq!(screen(&t), ["3", "4"]);
    // Blank lines under the cursor go first, and text cut off by a narrower screen is kept.
    let mut t = term(6, 4, "abcdef");
    t.resize(3, 2, &mut |e| panic!("{e:?}"));
    assert_eq!(screen(&t), ["abcdef", ""]);
    t.resize(1_000_000, 0, &mut |_| {});
    assert_eq!((t.grid().cols, t.grid().rows()), (1000, 1));
}

#[test]
fn t1_rows_render_back_to_the_same_cells() {
    let source = "\x1b[1;38;5;100mbold\x1b[0;48;2;9;8;7m 世e\u{301} \x1b[0;4;91;103mu\x1b[0m end";
    let first = term(40, 1, source);
    let mut bytes = Vec::new();
    first.grid().lines[0].render(&mut bytes);
    let mut again = Term::new(40, 1);
    feed(&mut again, &bytes);
    assert_eq!(again.grid().lines[0], first.grid().lines[0]);
}

/// A fixed-seed generator (xorshift64*).
struct Random(u64);

impl Random {
    fn next(&mut self, below: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % below
    }

    /// Bytes in which control sequences, UTF-8 and broken pieces of both are common.
    fn stream(&mut self, len: usize) -> Vec<u8> {
        #[rustfmt::skip]
        const PIECES: [&str; 28] = [
            "\x1b", "\x1b[", "\x1b]", "\x1bP", "\x1b\\", "\x07", "\x18", "\r", "\n", "\t", "\x08", "\x0e", "?", ";",
            ":", "0", "1", "5", "38", "99999", "世", "e\u{301}", "\x1b[?1049h", "\x1b[?1049l", "\x1b[2J",
            "\x1b(0", "\x1b[?7l", "]0;",
        ];
        const FINALS: &[u8] = b"@ABCDEFGHIJKLMPSTXZ`abcdefghlmnpqrsu78 !$'>=<";
        let mut out = Vec::new();
        while out.len() < len {
            match self.next(5) {
                0 => out.push(self.next(256) as u8),
                1 | 2 => out.extend_from_slice(PIECES[self.next(PIECES.len())].as_bytes()),
                3 => out.push(FINALS[self.next(FINALS.len())]),
                _ => out.push(b' ' + self.next(95) as u8),
            }
        }
        out
    }
}

#[test]
fn t2_random_bytes_never_panic() {
    let mut random = Random(0x5eed_f00d);
    for round in 0..600 {
        let mut t = Term::new(1 + random.next(30), random.next(12));
        for _ in 0..8 {
            let bytes = match round % 2 {
                0 => random.stream(600),
                _ => (0..600).map(|_| random.next(256) as u8).collect(),
            };
            feed(&mut t, &bytes);
            t.resize(random.next(40), random.next(15), &mut |_| {});
            let grid = t.grid();
            assert!(grid.cursor.x < grid.cols && grid.cursor.y < grid.rows());
            assert!(grid.top <= grid.bottom && grid.bottom < grid.rows());
            assert!(grid.lines.iter().all(|l| l.cells.len() >= grid.cols));
            let _ = t.snapshot_rows();
        }
    }
}

#[test]
fn t2_any_split_gives_the_same_result() {
    let mut random = Random(0x1234_5678);
    for round in 0..40 {
        let (cols, rows) = (2 + random.next(20), 1 + random.next(8));
        let bytes = random.stream(500);
        let mut whole = Term::new(cols, rows);
        let told = feed(&mut whole, &bytes);
        for cut in 0..=bytes.len() {
            let mut halves = Term::new(cols, rows);
            let mut halves_told = feed(&mut halves, &bytes[..cut]);
            halves_told.extend(feed(&mut halves, &bytes[cut..]));
            assert!(halves == whole && halves_told == told, "round {round}, cut at {cut}: {bytes:?}");
        }
    }
}

//! Rewrapping when a pane changes its width: lines are put together again and cut at the new width.

use feet::pane;
use feet::scrollback::Scrollback;
use feet::store::Session;
use feet::vt::grid::{Row, Style, DIM};
use feet::vt::term::{Event, Term};

/// What left a screen: the text of each row and whether it goes on in the next one.
type Gone = Vec<(String, bool)>;

fn keep(gone: &mut Gone) -> impl FnMut(Event<'_>) + '_ {
    |event| {
        if let Event::Row(row) = event {
            gone.push((row.text(), row.wraps));
        }
    }
}

fn term(cols: usize, rows: usize, bytes: &str) -> Term {
    let mut term = Term::new(cols, rows);
    term.feed(bytes.as_bytes(), &mut |_| {});
    term
}

fn screen(term: &Term) -> Vec<String> {
    term.grid().lines.iter().map(Row::text).collect()
}

fn cursor(term: &Term) -> (usize, usize) {
    (term.grid().cursor.x, term.grid().cursor.y)
}

#[test]
fn a_narrower_screen_cuts_lines_again_and_the_cursor_stays_on_its_character() {
    let mut t = term(10, 4, "abcdefgh\r\nxy");
    let mut gone = Gone::new();
    t.reflow(5, 4, &mut keep(&mut gone));
    assert_eq!(screen(&t), ["abcde", "fgh", "xy", ""]);
    assert_eq!(cursor(&t), (2, 2));
    assert!(t.grid().lines[0].wraps && !t.grid().lines[1].wraps);
    assert_eq!(gone, []);
}

#[test]
fn a_wider_screen_joins_what_had_wrapped() {
    let mut t = term(5, 4, "abcdefgh\r\nxy");
    assert_eq!(screen(&t), ["abcde", "fgh", "xy", ""]);
    t.reflow(10, 4, &mut |_| {});
    assert_eq!(screen(&t), ["abcdefgh", "xy", "", ""]);
    assert_eq!(cursor(&t), (2, 1));
    // And writing goes on where it left off.
    t.feed(b"z", &mut |_| {});
    assert_eq!(screen(&t)[1], "xyz");
}

#[test]
fn what_no_longer_fits_goes_to_the_history_from_the_top() {
    let mut t = term(10, 3, "0123456789ABCDEFGHIJ\r\nlast");
    let mut gone = Gone::new();
    t.reflow(5, 3, &mut keep(&mut gone));
    assert_eq!(screen(&t), ["ABCDE", "FGHIJ", "last"]);
    assert_eq!(gone, [("01234".to_string(), true), ("56789".to_string(), true)]);
    assert_eq!(cursor(&t), (4, 2));
    // A wider screen again does not take anything back out of the history: it would then be there twice.
    gone.clear();
    t.reflow(20, 3, &mut keep(&mut gone));
    assert_eq!(screen(&t), ["ABCDEFGHIJ", "last", ""]);
    assert_eq!(gone, []);
}

#[test]
fn a_wide_character_is_never_cut_and_leaves_no_space_behind() {
    // Four columns: "abc", then the wide one does not fit and goes down whole.
    let mut t = term(4, 3, "abc\u{3042}d");
    assert_eq!(screen(&t), ["abc", "\u{3042}d", ""]);
    t.reflow(10, 3, &mut |_| {});
    assert_eq!(screen(&t)[0], "abc\u{3042}d");
    assert_eq!(cursor(&t), (6, 0));
    t.reflow(2, 8, &mut |_| {});
    assert_eq!(screen(&t)[..4], ["ab", "c", "\u{3042}", "d"]);
}

#[test]
fn the_cursor_at_the_end_of_a_full_line_stays_there() {
    let mut t = term(8, 3, "abcd");
    t.reflow(4, 3, &mut |_| {});
    t.feed(b"e", &mut |_| {});
    assert_eq!(screen(&t), ["abcd", "e", ""]);
    // A cursor to the right of the text stays where it is on its line.
    let mut t = term(20, 3, "ab\x1b[10G");
    t.reflow(30, 3, &mut |_| {});
    assert_eq!(cursor(&t), (9, 0));
}

#[test]
fn the_screen_under_the_alternate_one_is_rewrapped_too() {
    let mut t = term(10, 4, "abcdefgh\r\n$ vi\x1b[?1049hFULL SCREEN");
    t.reflow(5, 4, &mut |_| {});
    assert!(t.on_alternate());
    t.feed(b"\x1b[?1049l", &mut |_| {});
    assert_eq!(screen(&t), ["abcde", "fgh", "$ vi", ""]);
    assert_eq!(cursor(&t), (4, 2));
}

#[test]
fn the_history_is_rewrapped_as_whole_lines() {
    let mut back = Scrollback::new(100, 1 << 20);
    let style = Style::default();
    let wrapped = |text: &str| {
        let mut row = Row::plain(text, style);
        row.wraps = true;
        row
    };
    for row in [wrapped("abcd"), wrapped("efgh"), Row::plain("ij", style), Row::plain("", style), wrapped("klmn")]
    {
        back.push(&row);
    }
    let texts = |back: &Scrollback| -> Vec<(String, bool)> {
        (0..back.len()).map(|i| back.row(i).unwrap()).map(|r| (r.text(), r.wraps)).collect()
    };
    let s = |t: &str, w: bool| (t.to_string(), w);
    back.reflow(6);
    assert_eq!(texts(&back), [s("abcdef", true), s("ghij", false), s("", false), s("klmn", true)]);
    back.reflow(20);
    assert_eq!(texts(&back), [s("abcdefghij", false), s("", false), s("klmn", true)]);
    back.reflow(2);
    assert_eq!(back.len(), 8);
    assert_eq!(texts(&back)[4], s("ij", false));
}

#[test]
fn saved_wrapped_lines_are_put_together_again_at_another_width() {
    let dir = std::env::temp_dir().join(format!("feet-reflow-{}", std::process::id()));
    let records = {
        let session = Session::open(&dir, "s").unwrap();
        let (mut store, _) = session.pane(0).unwrap();
        let mut first = Row::plain("abcde", Style::default());
        first.wraps = true;
        let mut third = Row::plain("12345", Style::default());
        third.wraps = true;
        let mark = Row::plain("── restored x ──", Style { attrs: DIM, ..Style::default() });
        for row in [first, Row::plain("fg", Style::default()), third, mark] {
            store.push(&row).unwrap();
        }
        store.sync().unwrap();
        store.history().unwrap()
    };
    std::fs::remove_dir_all(&dir).unwrap();
    let mut t = Term::new(12, 6);
    t.feed(&pane::replay(&records, 12), &mut |_| {});
    // The line saved last was cut short; what follows it must not be joined to it.
    assert_eq!(screen(&t)[..3], ["abcdefg", "12345", "── restored"]);
}

/// Every line is at least as wide as the screen, no wide character is cut and the cursor is on the screen.
fn sound(term: &Term, after: &str) {
    let grid = term.grid();
    let (cols, rows) = (grid.cols, grid.rows());
    assert!(grid.cursor.x < cols && grid.cursor.y < rows, "{after}: cursor {:?}", grid.cursor);
    for (y, line) in grid.lines.iter().enumerate() {
        assert!(line.cells.len() >= cols, "{after}: line {y} is short");
        let cells = &line.cells[..cols];
        assert_ne!(cells[0].ch, '\0', "{after}: line {y} begins with the right half of a character");
        for x in 0..cols {
            let wide = cells[x].ch >= '\u{3000}';
            let followed = cells.get(x + 1).is_some_and(|c| c.ch == '\0');
            // The alternate screen is not rewrapped: a narrower one may leave half a character past its edge,
            // which is not shown.
            if !(term.on_alternate() && x == cols - 1) {
                assert_eq!(wide, followed, "{after}: line {y} column {x}");
            }
        }
    }
}

#[test]
fn random_output_and_random_sizes_keep_the_screen_sound() {
    let pieces = [
        "a",
        "bb ",
        "\u{3042}",
        "e\u{301}",
        "\r\n",
        "\r",
        "\n",
        "\t",
        "\x1b[2J",
        "\x1b[3J",
        "\x1b[H",
        "\x1b[5;9H",
        "\x1b[K",
        "\x1b[1K",
        "\x1b[3@",
        "\x1b[2P",
        "\x1b[L",
        "\x1b[M",
        "\x1b[2;4r",
        "\x1b[r",
        "\x1b[?1049h",
        "\x1b[?1049l",
        "\x1b7",
        "\x1b8",
        "\x1b[?7l",
        "\x1b[?7h",
        "\x1b[7m",
        "\x1b[0m",
        "long long long long text ",
    ];
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % below as u64) as usize
    };
    for round in 0..300 {
        let mut term = Term::new(2 + next(20), 1 + next(8));
        let mut back = Scrollback::new(50, 1 << 20);
        for step in 0..80 {
            if next(8) == 0 {
                let (cols, rows) = (2 + next(20), 1 + next(8));
                back.reflow(cols);
                term.reflow(cols, rows, &mut |event| match event {
                    Event::Row(row) => back.push(row),
                    Event::Clear => back.clear(),
                });
            } else {
                term.feed(pieces[next(pieces.len())].as_bytes(), &mut |event| match event {
                    Event::Row(row) => back.push(row),
                    Event::Clear => back.clear(),
                });
            }
            sound(&term, &format!("round {round} step {step}"));
        }
    }
}

#[test]
fn rewrapping_loses_no_text() {
    // Numbered words over many lines; whatever the widths, the history and the screen together keep them all.
    let words: Vec<String> = (0..400).map(|n| format!("w{n} ")).collect();
    let mut term = Term::new(40, 6);
    let mut back = Scrollback::new(10_000, 1 << 24);
    let sink = |back: &mut Scrollback, term: &mut Term, bytes: &[u8]| {
        term.feed(bytes, &mut |event| {
            if let Event::Row(row) = event {
                back.push(row);
            }
        });
    };
    for (n, word) in words.iter().enumerate() {
        sink(&mut back, &mut term, word.as_bytes());
        if n % 37 == 36 {
            let cols = [7, 13, 80, 2, 31][(n / 37) % 5];
            back.reflow(cols);
            term.reflow(cols, 6, &mut |event| {
                if let Event::Row(row) = event {
                    back.push(row);
                }
            });
        }
    }
    let rows = (0..back.len()).map(|i| back.row(i).unwrap()).chain(term.grid().lines.iter().cloned());
    let text: String = rows
        .map(|row| {
            let cells: String = row.cells.iter().map(|c| c.ch).collect();
            match row.wraps {
                true => cells,
                false => cells.trim_end().to_string(),
            }
        })
        .collect();
    assert_eq!(text.trim_end(), words.concat().trim_end());
}

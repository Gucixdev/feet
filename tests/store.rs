//! M1 tests 3 and 9 on the store itself: reading back, damaged files, clearing, limits, compaction.

mod common;

use std::path::PathBuf;

use common::{files, files_containing, logical_rows, Dirs};
use feet::store::{self, Layout, Store, MAX_BYTES, MAX_ROWS};
use feet::vt::grid::{self, Cell, Color, Row, Style};
use feet::vt::term::Term;

fn row(text: &str) -> Row {
    Row::plain(text, Style::default())
}

fn open(dirs: &Dirs) -> Store {
    Store::open(&dirs.store(), "s").unwrap().0
}

fn push(store: &mut Store, texts: &[&str]) {
    for text in texts {
        store.push(&row(text)).unwrap();
    }
    store.flush().unwrap();
}

fn load(dirs: &Dirs) -> store::Saved {
    store::load(&dirs.store(), "s").unwrap()
}

fn history_files(dirs: &Dirs) -> Vec<PathBuf> {
    let mut found = files(&dirs.session("s"));
    found.retain(|f| f.file_name().unwrap().to_str().unwrap().starts_with("history."));
    found.sort();
    found
}

/// Rows as the emulator makes them: styles, wide and combining characters, a wrapped line, a blank one.
fn varied_rows() -> Vec<Row> {
    let mut term = Term::new(12, 12);
    let text = "plain\r\n\x1b[1;3;31;48;5;200mstyled\x1b[0m tail\r\n\x1b[38;2;1;2;3m世界 e\u{301}\x1b[0m\r\n\r\n\
                a line that wraps\r\n\x1b[44m    \x1b[0m";
    term.feed(text.as_bytes(), &mut |_| {});
    term.snapshot_rows().into_iter().cloned().collect()
}

/// What has to come back: the cells without the blank ones at the end, and the wrap flag.
fn essence(row: &Row) -> (Vec<Cell>, bool) {
    (row.trimmed().to_vec(), row.wraps)
}

#[test]
fn t3_the_store_reads_back_what_it_wrote() {
    let dirs = Dirs::new();
    let rows = varied_rows();
    assert!(rows.iter().any(|r| r.wraps) && rows.iter().any(Row::is_blank));
    let layout = Layout { dir: Some("/some/where else".into()), title: "title ✓".into() };
    let mut store = open(&dirs);
    for r in &rows {
        store.push(r).unwrap();
    }
    store.write_screen(&rows.iter().collect::<Vec<_>>()).unwrap();
    store.write_layout(&layout).unwrap();
    store.sync().unwrap();
    drop(store);

    let saved = load(&dirs);
    let history: Vec<_> = saved.history.iter().map(|r| essence(&r.row())).collect();
    let want: Vec<_> = rows.iter().map(essence).collect();
    assert_eq!(history, want);
    assert_eq!(saved.screen.iter().map(essence).collect::<Vec<_>>(), want);
    assert_eq!(saved.layout, Some(layout));
}

/// Rows with single ones, a pair, long runs and blanks, flushed one at a time so counts are updated in place.
fn mixed_texts() -> Vec<String> {
    let mut texts = Vec::new();
    for i in 0..12 {
        texts.push(format!("row {i}"));
        texts.extend(std::iter::repeat_n(format!("again {i}"), i % 5));
        texts.extend(std::iter::repeat_n(String::new(), i % 3));
    }
    texts
}

#[test]
fn t3_a_history_cut_or_damaged_at_any_byte_loads_as_a_prefix() {
    let dirs = Dirs::new();
    let texts = mixed_texts();
    let mut store = open(&dirs);
    for (i, text) in texts.iter().enumerate() {
        store.push(&row(text)).unwrap();
        // Some rows are flushed alone and some in groups.
        if i % 4 != 0 {
            store.flush().unwrap();
        }
    }
    store.flush().unwrap();
    drop(store);
    assert_eq!(logical_rows(&load(&dirs)), texts);

    let [path] = &history_files(&dirs)[..] else { panic!("one segment expected") };
    let whole = std::fs::read(path).unwrap();
    let check = |bytes: &[u8], what: &str| {
        std::fs::write(path, bytes).unwrap();
        let rows = logical_rows(&load(&dirs));
        assert!(texts.starts_with(&rows), "{what}: {rows:?}");
        rows.len()
    };
    let mut longest = 0;
    for len in 0..=whole.len() {
        let got = check(&whole[..len], &format!("cut at {len}"));
        assert!(got >= longest, "cutting later lost rows at {len}");
        longest = got;
        // Writing goes on after the damage and nothing odd comes back.
        let mut store = open(&dirs);
        push(&mut store, &["new"]);
        drop(store);
        let rows = logical_rows(&load(&dirs));
        assert_eq!(rows.last().map(String::as_str), Some("new"), "cut at {len}");
        assert_eq!(rows[..rows.len() - 1], texts[..got], "cut at {len}");
        // Leave only the file under test behind.
        std::fs::write(path, &whole).unwrap();
        assert_eq!(history_files(&dirs).len(), 1, "cut at {len}");
    }
    assert_eq!(longest, texts.len());
    for at in 0..whole.len() {
        let mut bytes = whole.clone();
        bytes[at] ^= 0x41;
        std::fs::write(path, &bytes).unwrap();
        let rows = logical_rows(&load(&dirs));
        // A damaged repeat count falls back to the count before it, which shortens one run and keeps the rest.
        // Anything else cuts the history off.
        let mut want = texts.iter();
        assert!(rows.iter().all(|r| want.any(|w| w == r)), "byte {at}: {rows:?}");
    }
}

#[test]
fn t3_screen_and_layout_cut_at_any_byte_do_not_spoil_the_session() {
    let dirs = Dirs::new();
    let mut store = open(&dirs);
    push(&mut store, &["history"]);
    store.write_screen(&[&row("screen")]).unwrap();
    store.write_layout(&Layout { dir: Some("/d".into()), title: "t".into() }).unwrap();
    drop(store);
    for path in [dirs.session("s").join("layout"), dirs.session("s").join("panes/0/screen")] {
        let whole = std::fs::read(&path).unwrap();
        for len in 0..whole.len() {
            std::fs::write(&path, &whole[..len]).unwrap();
            let rows = logical_rows(&load(&dirs));
            assert_eq!(rows[0], "history");
        }
        for at in 0..whole.len() {
            let mut bytes = whole.clone();
            bytes[at] ^= 0xFF;
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(logical_rows(&load(&dirs))[0], "history");
        }
        std::fs::write(&path, &whole).unwrap();
    }
    // Garbage of every sort.
    let history = &history_files(&dirs)[0];
    for garbage in [vec![], vec![0xFF; 100_000], b"FTHS\x01\0\0\0".to_vec(), vec![0; 1 << 16]] {
        for path in [history, &dirs.session("s").join("layout"), &dirs.session("s").join("panes/0/screen")] {
            std::fs::write(path, &garbage).unwrap();
        }
        assert_eq!(logical_rows(&load(&dirs)), Vec::<String>::new());
        let mut store = open(&dirs);
        push(&mut store, &["on we go"]);
        drop(store);
        assert_eq!(logical_rows(&load(&dirs)), ["on we go"]);
    }
}

#[test]
fn t3_stored_text_cannot_carry_control_characters() {
    let dirs = Dirs::new();
    let mut store = open(&dirs);
    // The emulator never makes such cells; a file written by somebody else could hold them.
    push(&mut store, &["a\x1b]0;x\x07b\r\n\u{9b}c"]);
    drop(store);
    let saved = load(&dirs);
    let mut shown = Vec::new();
    saved.history[0].row().render(&mut shown);
    assert!(!shown.iter().any(|&b| b < 0x20), "{shown:?}");
    assert!(!saved.history[0].row().text().contains('\u{9b}'));
}

#[test]
fn t3_no_row_is_lost_or_shown_twice() {
    let dirs = Dirs::new();
    let mut store = open(&dirs);
    push(&mut store, &["1", "2", "3"]);
    let screen = [row("4"), row("5"), row("6"), row("7")];
    store.write_screen(&screen.iter().collect::<Vec<_>>()).unwrap();
    assert_eq!(logical_rows(&load(&dirs)), ["1", "2", "3", "4", "5", "6", "7"]);
    // Two rows scroll off before the next snapshot: they are in the history and leave the old screen.
    push(&mut store, &["4", "5"]);
    assert_eq!(logical_rows(&load(&dirs)), ["1", "2", "3", "4", "5", "6", "7"]);
    // More rows than the old screen had: nothing of it is left.
    push(&mut store, &["6", "7", "8", "9"]);
    assert_eq!(logical_rows(&load(&dirs)), ["1", "2", "3", "4", "5", "6", "7", "8", "9"]);
    // The numbering goes on over a restart.
    drop(store);
    let mut store = open(&dirs);
    store.write_screen(&[&row("10"), &row("11")]).unwrap();
    push(&mut store, &["10"]);
    drop(store);
    assert_eq!(logical_rows(&load(&dirs)).join(" "), "1 2 3 4 5 6 7 8 9 10 11");
}

#[test]
fn t3_a_screen_newer_than_the_history_is_shown_whole() {
    // After a power cut the synced screen can be ahead of the history.
    let dirs = Dirs::new();
    let mut store = open(&dirs);
    push(&mut store, &["1", "2", "3"]);
    store.write_screen(&[&row("4")]).unwrap();
    drop(store);
    let path = &history_files(&dirs)[0];
    let whole = std::fs::read(path).unwrap();
    std::fs::write(path, &whole[..whole.len() - 1]).unwrap();
    assert_eq!(logical_rows(&load(&dirs)), ["1", "2", "4"]);
    // Rows saved from now on are numbered after the screen's.
    let mut store = open(&dirs);
    push(&mut store, &["4"]);
    drop(store);
    assert_eq!(logical_rows(&load(&dirs)), ["1", "2", "4"]);
}

#[test]
fn t3_clear_removes_every_trace_at_once() {
    let dirs = Dirs::new();
    let mut store = open(&dirs);
    push(&mut store, &["SECRET in history"]);
    store.write_screen(&[&row("SECRET on screen")]).unwrap();
    // What a crash in the middle of an earlier write would leave behind.
    std::fs::write(dirs.session("s").join("panes/0/screen.tmp"), "SECRET in a leftover").unwrap();
    // A row not written yet, then the clear.
    store.push(&row("SECRET pending")).unwrap();
    store.clear().unwrap();
    assert_eq!(files_containing(&dirs.store(), "SECRET"), Vec::<PathBuf>::new());
    push(&mut store, &["after"]);
    assert_eq!(files_containing(&dirs.store(), "SECRET"), Vec::<PathBuf>::new());
    assert_eq!(logical_rows(&load(&dirs)), ["after"]);
    // A row equal to the one before a clear is saved anew, not counted onto what is gone.
    store.clear().unwrap();
    push(&mut store, &["after"]);
    drop(store);
    assert_eq!(logical_rows(&load(&dirs)), ["after"]);
}

#[test]
fn t3_the_oldest_rows_go_first_at_the_row_limit() {
    let dirs = Dirs::new();
    let mut store = open(&dirs);
    let total = MAX_ROWS + 12_345;
    for i in 0..total {
        store.push(&row(&i.to_string())).unwrap();
    }
    store.flush().unwrap();
    drop(store);
    let rows = logical_rows(&load(&dirs));
    assert!(rows.len() <= MAX_ROWS && rows.len() > MAX_ROWS - 5001, "{}", rows.len());
    let first = total - rows.len();
    assert!(rows.iter().enumerate().all(|(i, r)| *r == (first + i).to_string()));
}

#[test]
fn t3_the_oldest_rows_go_first_at_the_byte_limit() {
    let dirs = Dirs::new();
    let mut store = open(&dirs);
    // Every cell in another colour makes a heavy row.
    let mut heavy = row(&"x".repeat(1000));
    for (i, cell) in heavy.cells.iter_mut().enumerate() {
        cell.style.fg = Color::Rgb(i as u8, (i >> 8) as u8, 0);
    }
    for i in 0..6000u16 {
        heavy.cells[0].style.bg = Color::Rgb(i as u8, (i >> 8) as u8, 1);
        store.push(&heavy).unwrap();
    }
    store.flush().unwrap();
    drop(store);
    let size: u64 = history_files(&dirs).iter().map(|f| std::fs::metadata(f).unwrap().len()).sum();
    assert!(size <= MAX_BYTES && size > MAX_BYTES / 2, "{size}");
    let saved = load(&dirs);
    assert_eq!(saved.history.last().unwrap().row().cells[0].style.bg, Color::Rgb(111, 23, 1));
}

#[test]
fn t3_names_lock_list_and_wipe() {
    for bad in ["", ".", "..", "a/b", "/a", ".a", "-a", "a b", "a\0", "ż"] {
        assert!(!store::valid_name(bad), "{bad:?}");
    }
    assert!(store::valid_name("Work_2.old-x"));
    let dirs = Dirs::new();
    assert!(Store::open(&dirs.store(), "../escape").is_err());
    assert!(store::wipe(&dirs.store(), "..").is_err());
    assert!(store::list(&dirs.store()).unwrap().is_empty());
    let first = open(&dirs);
    assert!(Store::open(&dirs.store(), "s").is_err());
    assert!(store::wipe(&dirs.store(), "s").is_err());
    assert!(store::list(&dirs.store()).unwrap()[0].running);
    drop(first);
    assert!(!store::list(&dirs.store()).unwrap()[0].running);
    store::wipe(&dirs.store(), "s").unwrap();
    assert!(store::list(&dirs.store()).unwrap().is_empty());
    assert!(store::wipe(&dirs.store(), "s").is_err());
}

/// What a restore shows: each row's text and whether it is dim.
fn restored_rows(dirs: &Dirs) -> Vec<(String, bool)> {
    let saved = load(dirs);
    store::restored(&saved.history)
        .map(|r| (r.text(), r.cells.first().is_some_and(|c| c.style.attrs & grid::DIM != 0)))
        .collect()
}

fn plain(text: &str) -> (String, bool) {
    (text.to_string(), false)
}

#[test]
fn t9_ten_thousand_identical_rows_take_a_few_records() {
    for flush_each in [false, true] {
        let dirs = Dirs::new();
        let mut store = open(&dirs);
        for i in 0..10_000 {
            store.push(&row("same old line")).unwrap();
            if flush_each {
                store.flush().unwrap();
            }
            // Over a restart the run goes on in the same record.
            if i == 5000 {
                store.flush().unwrap();
                drop(store);
                store = open(&dirs);
            }
        }
        store.flush().unwrap();
        drop(store);
        let saved = load(&dirs);
        assert_eq!(saved.history.len(), 1);
        assert_eq!(saved.history[0].count, 10_000);
        let size: u64 = history_files(&dirs).iter().map(|f| std::fs::metadata(f).unwrap().len()).sum();
        assert!(size < 200, "{size} bytes");
        assert_eq!(restored_rows(&dirs), [plain("same old line"), ("(repeated 10000 times)".into(), true)]);
    }
}

#[test]
fn t9_blank_runs_become_one_and_different_rows_all_stay() {
    let dirs = Dirs::new();
    let mut store = open(&dirs);
    // Two alike stay two; three are counted. Blank rows of any number become one.
    push(&mut store, &["two", "two", "three", "three", "three", "", "", "", "", "x", "", "y"]);
    // Rows that differ in one character, in style only, or in wrapping only are not merged.
    push(&mut store, &["abc", "abd", "abc", "abd"]);
    let bold = Row::plain("abd", Style { attrs: grid::BOLD, ..Style::default() });
    let mut wrapped = row("abd");
    wrapped.wraps = true;
    for r in [&bold, &row("abd"), &bold, &wrapped, &row("abd")] {
        store.push(r).unwrap();
    }
    // Trailing blank cells are not stored, so rows that differ only in them are the same row.
    push(&mut store, &["pad", "pad  ", "pad      "]);
    drop(store);
    let mut want: Vec<_> = ["two", "two", "three"].map(plain).to_vec();
    want.push(("(repeated 3 times)".into(), true));
    want.extend(
        ["", "x", "", "y", "abc", "abd", "abc", "abd", "abd", "abd", "abd", "abd", "abd", "pad"].map(plain),
    );
    want.push(("(repeated 3 times)".into(), true));
    assert_eq!(restored_rows(&dirs), want);
}

#[test]
fn t9_compaction_keeps_the_row_numbering() {
    let dirs = Dirs::new();
    let mut store = open(&dirs);
    push(&mut store, &["a", "a", "a"]);
    let screen = [row("a"), row("a"), row("b")];
    store.write_screen(&screen.iter().collect::<Vec<_>>()).unwrap();
    // One more "a" scrolls off. It makes no new record, but it is one more row all the same.
    push(&mut store, &["a"]);
    drop(store);
    let saved = load(&dirs);
    assert_eq!(saved.history.len(), 1);
    assert_eq!(logical_rows(&saved), ["a", "a", "a", "a", "a", "b"]);
}

#[test]
fn t9_a_torn_count_update_keeps_the_older_count() {
    let dirs = Dirs::new();
    let mut store = open(&dirs);
    push(&mut store, &["a"]);
    for _ in 0..4 {
        push(&mut store, &["a"]);
    }
    drop(store);
    let path = &history_files(&dirs)[0];
    let whole = std::fs::read(path).unwrap();
    // The record ends in two count slots of eight bytes. Spoiling either leaves the other.
    let mut counts = Vec::new();
    for slot in [whole.len() - 16, whole.len() - 8] {
        let mut bytes = whole.clone();
        bytes[slot] ^= 0x55;
        std::fs::write(path, bytes).unwrap();
        counts.push(load(&dirs).history[0].count);
    }
    counts.sort();
    assert_eq!(counts, [4, 5]);
}

#[test]
fn t9_the_row_limit_counts_stored_rows() {
    let dirs = Dirs::new();
    let mut store = open(&dirs);
    for i in 0..30_000 {
        for _ in 0..3 {
            store.push(&row(&i.to_string())).unwrap();
        }
    }
    store.flush().unwrap();
    drop(store);
    let saved = load(&dirs);
    assert_eq!(saved.history.len(), 30_000);
    assert_eq!(logical_rows(&saved).len(), 90_000);
}

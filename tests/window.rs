//! `feet window` from end to end: the real program and the real server, a pretend compositor.
#![cfg(feature = "window")]

mod common;
mod desktop;

use std::path::PathBuf;
use std::time::Duration;

use common::{files_containing, Dirs, BIN};
use desktop::*;

fn setup() -> (Dirs, Desktop) {
    let dirs = Dirs::new();
    use_fixture_font(&dirs);
    let desktop = Desktop::new(&dirs);
    (dirs, desktop)
}

/// `feet window SESSION -- sh -c SCRIPT`, on screen and listening.
fn window(dirs: &Dirs, desktop: &Desktop, session: &str, script: &str) -> (Process, Client) {
    let process = Process::start(dirs, &["window", session, "--", "/bin/sh", "-c", script]);
    let mut client = desktop.accept();
    client.ready();
    (process, client)
}

/// A script whose terminal input ends up in `file`, line by line, until Ctrl+D.
fn collect(before: &str, file: &std::path::Path) -> String {
    format!("{before} cat > '{}'; exec sleep 100", file.display())
}

fn wait_for_file(client: &mut Client, file: &std::path::Path, want: &str) {
    let read = || std::fs::read_to_string(file).unwrap_or_default();
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while read() != want {
        assert!(std::time::Instant::now() < end, "the program got {:?}, not {want:?}", read());
        client.pump(Duration::from_millis(20));
    }
}

fn wait_for_start(client: &mut Client, file: &std::path::Path) {
    client.wait_until("the program to start", |_| file.exists());
}

fn listed(dirs: &Dirs) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dirs.store().join("windows"))
        .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    names.sort();
    names
}

fn running(dirs: &Dirs, session: &str) -> bool {
    let mut command = std::process::Command::new(BIN);
    command.arg("list");
    dirs.env(&mut command);
    let out = String::from_utf8(command.output().unwrap().stdout).unwrap();
    out.lines().any(|l| l.starts_with(&format!("{session}\trunning")))
}

fn server_pid(dirs: &Dirs, session: &str) -> u32 {
    let lock = dirs.runtime.join("feet").join(format!("{session}.lock"));
    std::fs::read_to_string(lock).unwrap().trim().parse().unwrap()
}

/// The dots of the fixture's `A`, as the window draws it.
fn letter_a(frame: &Frame) -> bool {
    frame.cell(0, 0).iter().filter(|d| **d).count() > 10
}

#[test]
fn the_window_shows_the_session_in_the_theme_with_the_bitmap_font() {
    let (dirs, desktop) = setup();
    let (process, mut client) = window(&dirs, &desktop, "shows", "printf 'A g'; exec sleep 100");
    client.wait_until("the text", |c| c.frame.count(GREEN, 12..18, 0..13) > 0);
    assert_eq!((client.title.as_str(), client.app_id.as_str()), ("feet: shows", "feet.shows"));
    assert_eq!((client.frame.width, client.frame.height), (80 * CW, 24 * CH));
    let frame = client.frame.clone();
    // The A is dots of the foreground colour on the background, with nothing in between, and the cell after it is
    // empty.
    assert!(letter_a(&frame));
    let green = frame.count(GREEN, 0..6, 0..13);
    assert_eq!(green + frame.count(BLACK, 0..6, 0..13), 6 * 13);
    assert_eq!(frame.count(BLACK, 6..12, 0..13), 6 * 13);
    assert!(frame.cell(2, 0) != frame.cell(0, 0), "g is not A");
    assert_eq!(frame.count(BLACK, 0..480, 13..312), 480 * 299);
    // The cursor of the focused window is a block of the accent colour.
    client.wait_until("the block cursor", |c| c.frame.count(GREEN, 18..24, 0..13) == 6 * 13);
    assert_eq!(process.errors(), "");
}

#[test]
fn keys_reach_the_program_as_the_keymap_says_and_repeat_while_held() {
    let (dirs, desktop) = setup();
    let out = dirs.work.join("typed");
    let (_process, mut client) = window(&dirs, &desktop, "typing", &collect("", &out));
    wait_for_start(&mut client, &out);
    client.type_text("echo 42 ");
    // Polish letters are on AltGr, and Shift gives capitals.
    client.key(code::A, ALTGR);
    client.key(code::X, SHIFT);
    client.type_text("\n");
    wait_for_file(&mut client, &out, "echo 42 ąX\n");

    // Held for well past the delay of 200 ms, at 25 a second.
    client.key_state(code::X, true);
    client.pump_for(Duration::from_millis(600));
    client.key_state(code::X, false);
    client.pump_for(Duration::from_millis(300));
    client.type_text("\n");
    client.key(code::D, CTRL);
    let end = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let text = std::fs::read_to_string(&out).unwrap();
        if text.lines().count() == 2 {
            let held = text.lines().nth(1).unwrap();
            assert!(held.chars().all(|c| c == 'x') && (5..=14).contains(&held.len()), "{held:?}");
            break;
        }
        assert!(std::time::Instant::now() < end, "no second line: {text:?}");
        client.pump(Duration::from_millis(20));
    }
}

#[test]
fn terminators_keys_split_move_the_focus_and_close() {
    let (dirs, desktop) = setup();
    let (_process, mut client) = window(&dirs, &desktop, "splits", "exec sleep 100");

    // Side by side: one line from top to bottom near the middle.
    client.key(code::E, CTRL | SHIFT);
    client.wait_until("a vertical border", |c| c.frame.vertical_lines().len() == 1);
    let x = client.frame.vertical_lines()[0];
    assert!((230..=250).contains(&x), "{x}");

    // One above the other, in the new pane on the right.
    client.key(code::O, CTRL | SHIFT);
    client.wait_until("a horizontal border on the right", |c| c.frame.horizontal_lines(x + 1..480).len() == 1);
    let y = client.frame.horizontal_lines(x + 1..480)[0];
    assert!(client.frame.horizontal_lines(0..x).is_empty());
    // The lower pane has the focus: the line beside it is bright, the one beside the upper pane is not.
    assert_eq!(client.frame.at(x, y + 20), GREEN);
    assert_eq!(client.frame.at(x, y - 20), DARK_GREEN);

    client.key(code::UP, ALT);
    client
        .wait_until("the focus above", |c| c.frame.at(x, y - 20) == GREEN && c.frame.at(x, y + 20) == DARK_GREEN);
    client.key(code::LEFT, ALT);
    client.wait_until("the focus on the left", |c| {
        c.frame.count(GREEN, x..x + 1, 0..312) == 312 && c.frame.at(x + 40, y) == DARK_GREEN
    });
    client.key(code::RIGHT, ALT);
    client.wait_until("the focus on the right again", |c| c.frame.at(x + 40, y) == GREEN);

    // Closing the focused pane, then the next: one pane and no line is left.
    client.key(code::W, CTRL | SHIFT);
    client.wait_until("one border", |c| c.frame.horizontal_lines(x + 1..480).is_empty());
    client.key(code::W, CTRL | SHIFT);
    client.wait_until("no border", |c| c.frame.vertical_lines().is_empty());
}

#[test]
fn a_selection_is_copied_and_the_clipboard_pastes() {
    let (dirs, desktop) = setup();
    let out = dirs.work.join("pasted");
    // A program cannot set the clipboard by printing, nor read it.
    let before = r"printf 'AAAAAA\r\n\033]52;c;aGk=\007\033]52;c;?\007';";
    let (_process, mut client) = window(&dirs, &desktop, "clip", &collect(before, &out));
    wait_for_start(&mut client, &out);
    client.wait_until("the text", |c| letter_a(&c.frame));
    client.pump_for(Duration::from_millis(200));
    assert_eq!(client.selection_count, [0, 0]);

    // Four cells of the first row.
    client.drag((1, 5), (3 * CW + 2, 5));
    client.wait_until("a primary selection", |c| c.selections[Board::Primary as usize].is_some());
    assert_eq!(client.paste_from_program(Board::Primary).as_deref(), Some("AAAA"));
    assert_eq!(client.selections[Board::Clipboard as usize], None);
    // It is shown black on green.
    client.wait_until("the selection on screen", |c| c.frame.count(GREEN, 0..24, 0..13) > 4 * 40);
    assert!(client.frame.count(BLACK, 0..24, 0..13) > 0);

    client.key(code::C, CTRL | SHIFT);
    client.wait_until("a clipboard selection", |c| c.selections[Board::Clipboard as usize].is_some());
    assert_eq!(client.paste_from_program(Board::Clipboard).as_deref(), Some("AAAA"));

    let offer = client.offer(Board::Clipboard);
    client.key(code::V, CTRL | SHIFT);
    client.supply(offer, "from the clipboard\nżółw");
    client.pump_for(Duration::from_millis(300));
    client.type_text("\n");
    wait_for_file(&mut client, &out, "from the clipboard\nżółw\n");

    let offer = client.offer(Board::Primary);
    client.point(100, 100);
    client.click(MIDDLE_BUTTON);
    client.supply(offer, "from the middle");
    client.pump_for(Duration::from_millis(300));
    client.type_text("\n");
    wait_for_file(&mut client, &out, "from the clipboard\nżółw\nfrom the middle\n");
}

#[test]
fn the_wheel_scrolls_and_a_new_size_rewraps() {
    let (dirs, desktop) = setup();
    // A line of 60 and then more lines than the screen has, then the same long line again at the end.
    let script = "a=AAAAAAAAAA; l=$a$a$a$a$a$a; echo $l; seq 40; printf '\\033[2J\\033[H%s\\n' $l; exec sleep 100";
    let (_process, mut client) = window(&dirs, &desktop, "wheel", script);
    let row_is_a = |c: &Client, column: u32, row: u32| c.frame.cell(column, row) == c.frame.cell(0, 0);
    client.wait_until("the long line", |c| letter_a(&c.frame) && row_is_a(c, 59, 0));
    // Nothing of it is on the second row, where only the cursor is.
    assert_eq!(client.frame.count(BLACK, 6..480, 13..26), 474 * 13);

    // At 40 columns the 60 characters take two rows; at 20, three. Wide again, one.
    client.configure(40 * CW as i32, 24 * CH as i32);
    client.wait_until("two rows", |c| c.frame.width == 240 && row_is_a(c, 0, 1) && row_is_a(c, 19, 1));
    assert!(!row_is_a(&client, 20, 1));
    client.configure(20 * CW as i32, 24 * CH as i32);
    client.wait_until("three rows", |c| c.frame.width == 120 && row_is_a(c, 19, 2));
    client.configure(80 * CW as i32, 24 * CH as i32);
    client.wait_until("one row", |c| c.frame.width == 480 && row_is_a(c, 59, 0) && !row_is_a(c, 0, 1));

    // Up shows the scroll mark at the top right, in the colours of a selection.
    let mark = |c: &Client| c.frame.count(GREEN, 420..480, 0..13) > 200;
    assert!(!mark(&client));
    client.point(100, 100);
    client.wheel(-1);
    client.wait_until("the scroll mark", mark);
    client.wheel(1);
    client.wait_until("the end again", |c| !mark(c) && row_is_a(c, 59, 0));
    // So do Shift+PageUp, and typing brings the end back.
    client.key(code::PAGE_UP, SHIFT);
    client.wait_until("the scroll mark", mark);
    client.type_text("x");
    client.wait_until("the end again", |c| !mark(c));
}

#[test]
fn a_border_is_dragged_with_the_mouse() {
    let (dirs, desktop) = setup();
    let (_process, mut client) = window(&dirs, &desktop, "drag", "exec sleep 100");
    client.key(code::E, CTRL | SHIFT);
    client.wait_until("a border", |c| c.frame.vertical_lines().len() == 1);
    let x = client.frame.vertical_lines()[0];
    client.point(x, 100);
    client.wait_until("the resize pointer", |c| c.cursor_shape == 30);
    client.point(x + 30, 100);
    client.wait_until("the text pointer", |c| c.cursor_shape == 9);
    client.drag((x, 100), (x + 90, 100));
    client.wait_until("the border moved", |c| {
        c.frame.vertical_lines().first().is_some_and(|&now| (x + 84..=x + 96).contains(&now))
    });
}

#[test]
fn closing_the_window_keeps_the_session_and_forgets_the_window() {
    let (dirs, desktop) = setup();
    let (mut process, mut client) = window(&dirs, &desktop, "keep", "exec sleep 100");
    wait_for("the window in the list", || listed(&dirs) == ["keep"]);
    client.close();
    assert!(process.wait().success(), "{}", process.errors());
    assert_eq!(listed(&dirs), [""; 0]);
    assert!(running(&dirs, "keep"));
    // Without a name the first free one of default, default-2, ... is taken.
    let first = Process::start(&dirs, &["window"]);
    let mut first_client = desktop.accept();
    first_client.ready();
    let second = Process::start(&dirs, &["window"]);
    let mut second_client = desktop.accept();
    second_client.ready();
    assert_eq!((first_client.app_id.as_str(), second_client.app_id.as_str()), ("feet.default", "feet.default-2"));
    // The command line names the session, so that whoever starts the window again from it, as a compositor that
    // restores its windows does, gets the same one.
    let said = std::fs::read(format!("/proc/{}/cmdline", second.child.id())).unwrap();
    assert!(said.ends_with(b"\0window\0default-2\0"), "{}", String::from_utf8_lossy(&said));
    // The session stays taken through that.
    let mut third = Process::start(&dirs, &["window", "default-2"]);
    assert!(!third.wait().success());
    assert!(third.errors().contains("already"), "{}", third.errors());
    // The server it started does not keep it taken once the window is gone.
    drop(first);
    let again = Process::start(&dirs, &["window", "default"]);
    desktop.accept().ready();
    drop((again, second));
}

#[test]
fn after_power_off_one_command_reopens_the_windows_with_their_history() {
    let (dirs, desktop) = setup();
    let (mut a, mut a_client) = window(&dirs, &desktop, "alpha", "printf 'AAAAAA\\n'; exec sleep 100");
    let (mut b, mut b_client) = window(&dirs, &desktop, "beta", "printf 'gggggg\\n'; exec sleep 100");
    a_client.wait_until("alpha's text", |c| letter_a(&c.frame));
    b_client.wait_until("beta's text", |c| c.frame.count(GREEN, 0..36, 0..13) > 20);
    let glyph_a = a_client.frame.cell(0, 0);
    let glyph_g = b_client.frame.cell(0, 0);
    a_client.configure(600, 390);
    a_client.wait_until("the new size", |c| c.frame.width == 600);
    wait_for("both in the list", || listed(&dirs) == ["alpha", "beta"]);
    wait_for("the history on disk", || {
        !files_containing(&dirs.store(), "AAAAAA").is_empty()
            && !files_containing(&dirs.store(), "gggggg").is_empty()
    });
    a_client.pump_for(Duration::from_millis(1500));

    // Nothing is told: windows and servers are killed outright.
    let servers = [server_pid(&dirs, "alpha"), server_pid(&dirs, "beta")];
    a.signal("KILL");
    b.signal("KILL");
    for pid in servers {
        signal_process(pid, "KILL");
    }
    a.wait();
    b.wait();
    assert_eq!(listed(&dirs), ["alpha", "beta"]);

    let mut reopen = Process::start(&dirs, &["reopen"]);
    assert!(reopen.wait().success(), "{}", reopen.errors());
    let mut clients = [desktop.accept(), desktop.accept()];
    for client in &mut clients {
        client.ready();
    }
    clients.sort_by(|x, y| x.app_id.cmp(&y.app_id));
    let [mut alpha, mut beta] = clients;
    assert_eq!((alpha.app_id.as_str(), beta.app_id.as_str()), ("feet.alpha", "feet.beta"));
    // Each with its own history above the restored line, and the first at its own size.
    alpha.wait_until("alpha's history", |c| c.frame.width == 600 && c.frame.cell(0, 0) == glyph_a);
    beta.wait_until("beta's history", |c| c.frame.width == 480 && c.frame.cell(0, 0) == glyph_g);

    // With everything open there is nothing to reopen.
    let mut again = Process::start(&dirs, &["reopen"]);
    assert!(again.wait().success());
    assert!(desktop.nobody_comes());
}

#[test]
fn only_the_user_or_the_end_of_a_session_takes_a_window_off_the_list() {
    let (dirs, desktop) = setup();
    // The server is told to end, as at power off.
    let (mut told, mut told_client) = window(&dirs, &desktop, "told", "exec sleep 100");
    wait_for("it in the list", || listed(&dirs) == ["told"]);
    signal_process(server_pid(&dirs, "told"), "TERM");
    told_client.wait_until("the window to go", |c| c.gone);
    told.wait();
    assert_eq!(listed(&dirs), ["told"]);

    // The window is told to end.
    let (mut term, _term_client) = window(&dirs, &desktop, "term", "exec sleep 100");
    wait_for("it in the list", || listed(&dirs) == ["term", "told"]);
    term.signal("TERM");
    term.wait();
    assert_eq!(listed(&dirs), ["term", "told"]);

    // The compositor goes away.
    let (mut lost, lost_client) = window(&dirs, &desktop, "lost", "exec sleep 100");
    wait_for("it in the list", || listed(&dirs).len() == 3);
    drop(lost_client);
    lost.wait();
    assert_eq!(listed(&dirs).len(), 3);

    // The program in the only pane ends by itself: nothing to come back to.
    let (mut ends, mut ends_client) = window(&dirs, &desktop, "ends", "sleep 1");
    ends_client.wait_until("the window to go", |c| c.gone);
    assert!(ends.wait().success(), "{}", ends.errors());
    assert_eq!(listed(&dirs), ["lost", "term", "told"]);

    // Wiping a session forgets its window.
    for verb in ["kill", "wipe"] {
        let mut command = std::process::Command::new(BIN);
        command.args([verb, "lost"]);
        dirs.env(&mut command);
        assert!(command.status().unwrap().success(), "{verb}");
    }
    assert_eq!(listed(&dirs), ["term", "told"]);
}

#[test]
fn a_missing_font_is_said_and_another_one_is_used() {
    let (dirs, desktop) = setup();
    let config: PathBuf = dirs.config.join("feet/config");
    std::fs::write(&config, "font = /nonexistent/font.bdf\n").unwrap();
    let (process, mut client) = window(&dirs, &desktop, "font", "printf 'hello'; exec sleep 100");
    client.wait_until("the message", |c| c.frame.pixels.contains(&0xffff_3355));
    assert!(process.errors().contains("/nonexistent/font.bdf"), "{}", process.errors());
    assert!(client.frame.width > 0 && client.frame.pixels.iter().any(|&p| p != BLACK));
}

#[test]
fn a_session_has_one_window_and_an_unsaved_one_is_not_listed() {
    let (dirs, desktop) = setup();
    let (_first, _client) = window(&dirs, &desktop, "once", "exec sleep 100");
    let mut second = Process::start(&dirs, &["window", "once"]);
    assert!(!second.wait().success());
    assert!(second.errors().contains("already"), "{}", second.errors());

    let process = Process::start(&dirs, &["window", "unsaved", "--no-persist"]);
    let mut client = desktop.accept();
    client.ready();
    client.pump_for(Duration::from_millis(300));
    assert_eq!(listed(&dirs), ["once"]);
    drop(process);
}

#[test]
fn as_the_terminal_of_a_desktop_feet_alone_opens_a_window() {
    let (dirs, desktop) = setup();
    let process = Process::start(&dirs, &[]);
    let mut client = desktop.accept();
    client.ready();
    assert_eq!(client.app_id, "feet.default");
    drop(process);
}

#[test]
fn a_command_after_e_has_a_window_of_its_own_and_ends_with_it() {
    let (dirs, desktop) = setup();
    let out = dirs.work.join("out");
    // What follows the command is its own, also when it looks like an option of feet.
    let script = format!("printf '%s|' \"$@\" >'{}'; exec sleep 100", out.display());
    let args = ["-e", "/bin/sh", "-c", &script, "sh", "--no-persist", "-e", "a b"];
    let mut process = Process::start(&dirs, &args);
    let mut client = desktop.accept();
    client.ready();
    wait_for_file(&mut client, &out, "--no-persist|-e|a b|");
    assert_eq!(client.app_id, "feet");
    // Whoever starts the window again from its command line, as a restoring compositor does, gets the command.
    let said = std::fs::read(format!("/proc/{}/cmdline", process.child.id())).unwrap();
    assert!(said.ends_with(b"\0--no-persist\0-e\0a b\0"), "{}", String::from_utf8_lossy(&said));

    // A second one is a session of its own.
    let second_out = dirs.work.join("second");
    let script = format!("echo two >'{}'; exec sleep 100", second_out.display());
    let second = Process::start(&dirs, &["-e", "/bin/sh", "-c", &script]);
    let mut second_client = desktop.accept();
    second_client.ready();
    wait_for_file(&mut second_client, &second_out, "two\n");

    let pid = server_pid(&dirs, "cmd-1");
    client.close();
    assert!(process.wait().success(), "{}", process.errors());
    wait_for("the program's server to end", || !std::path::Path::new(&format!("/proc/{pid}/exe")).exists());
    // Nothing of it was saved or listed.
    assert_eq!(listed(&dirs), [""; 0]);
    assert!(!dirs.session("cmd-1").exists());

    // A window that is killed takes its program with it all the same.
    let pid = server_pid(&dirs, "cmd-2");
    drop(second);
    wait_for("the second server to end", || !std::path::Path::new(&format!("/proc/{pid}/exe")).exists());
}

#[test]
fn e_without_a_command_is_refused() {
    let (dirs, _desktop) = setup();
    let mut process = Process::start(&dirs, &["-e"]);
    assert_eq!(process.wait().code(), Some(2));
    assert!(process.errors().contains("no command after -e"), "{}", process.errors());
}

#[test]
fn on_an_output_of_scale_2_every_dot_is_two_pixels_wide_and_high() {
    let (dirs, mut desktop) = setup();
    desktop.output = true;
    let (_process, mut client) = window(&dirs, &desktop, "scale", "printf 'A'; exec sleep 100");
    client.wait_until("the text", |c| letter_a(&c.frame));
    let small = client.frame.clone();
    client.set_scale(2);
    client.wait_until("a buffer twice the size", |c| {
        c.scale == 2 && c.frame.width == 960 && c.frame.height == 624 && c.frame.count(GREEN, 0..12, 0..26) > 0
    });
    for y in 0..13 {
        for x in 0..6 {
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                assert_eq!(client.frame.at(2 * x + dx, 2 * y + dy), small.at(x, y), "dot {x} {y}");
            }
        }
    }
}

//! Control from the command line, and search across panes, running sessions and saved ones.

mod common;

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{files, Dirs, Feet, BIN};

/// A server of its own on a terminal this size, with nobody attached.
fn serve(dirs: &Dirs, session: &str, cols: u32, rows: u32) {
    let mut command = Command::new(BIN);
    command.args(["server", "--session", session, "--width", &cols.to_string()]);
    command.args(["--height", &rows.to_string(), "--cell", "1x1"]);
    dirs.env(&mut command);
    let mut server = command.stdin(Stdio::null()).stdout(Stdio::piped()).spawn().unwrap();
    let mut word = String::new();
    BufReader::new(server.stdout.take().unwrap()).read_line(&mut word).unwrap();
    assert_eq!(word.trim_end(), "ready");
    // The test's directories end it; this only reaps it.
    std::thread::spawn(move || server.wait());
}

struct Said {
    code: i32,
    out: String,
    err: String,
}

fn feet_in(dirs: &Dirs, env: &[(&str, &str)], args: &[&str]) -> Said {
    let mut command = Command::new(BIN);
    command.args(args);
    dirs.env(&mut command);
    command.envs(env.iter().copied()).stdin(Stdio::null());
    let output = command.output().unwrap();
    Said {
        code: output.status.code().unwrap(),
        out: String::from_utf8(output.stdout).unwrap(),
        err: String::from_utf8(output.stderr).unwrap(),
    }
}

/// Runs a command that has to work and returns what it printed.
fn feet(dirs: &Dirs, args: &[&str]) -> String {
    let said = feet_in(dirs, &[], args);
    assert_eq!(said.code, 0, "{args:?}: {}", said.err);
    said.out
}

fn wait_for(what: &str, mut get: impl FnMut() -> String, mut done: impl FnMut(&str) -> bool) -> String {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let got = get();
        if done(&got) {
            return got;
        }
        assert!(Instant::now() < end, "not seen: {what}. Last:\n{got}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Types a line into a pane and waits until the pane shows `expect`.
fn run_in(dirs: &Dirs, session: &str, pane: &str, line: &str, expect: &str) -> String {
    feet(dirs, &["send", "-s", session, "-p", pane, "--enter", "--", line]);
    let capture = || feet(dirs, &["capture", "-s", session, "-p", pane]);
    wait_for(expect, capture, |screen| screen.lines().any(|l| l == expect))
}

/// The panes of a session as `feet panes` lists them: id, whether it has the focus, size.
fn panes(dirs: &Dirs, session: &str) -> Vec<(String, bool, String)> {
    let listed = feet(dirs, &["panes", "-s", session]);
    let one = |line: &str| {
        let fields: Vec<&str> = line.split('\t').collect();
        (fields[0].to_string(), fields[1] == "*", fields[2].to_string())
    };
    listed.lines().map(one).collect()
}

fn pane(id: &str, focused: bool, size: &str) -> (String, bool, String) {
    (id.into(), focused, size.into())
}

#[test]
fn panes_are_split_focused_and_closed_from_the_command_line() {
    let dirs = Dirs::new();
    serve(&dirs, "ctl", 81, 24);
    assert_eq!(panes(&dirs, "ctl"), [pane("0", true, "81x24")]);

    assert_eq!(feet(&dirs, &["split", "-s", "ctl"]), "1\n");
    assert_eq!(panes(&dirs, "ctl"), [pane("0", false, "40x24"), pane("1", true, "40x24")]);
    assert_eq!(feet(&dirs, &["split", "-s", "ctl", "-p", "0", "--stacked"]), "2\n");
    assert_eq!(
        panes(&dirs, "ctl"),
        [pane("0", false, "40x12"), pane("2", true, "40x11"), pane("1", false, "40x24")]
    );

    assert_eq!(feet(&dirs, &["focus", "-s", "ctl", "1"]), "");
    assert!(panes(&dirs, "ctl")[2].1);
    // Closing another pane leaves the focus where it is.
    assert_eq!(feet(&dirs, &["close", "-s", "ctl", "-p", "2"]), "");
    assert_eq!(panes(&dirs, "ctl"), [pane("0", false, "40x24"), pane("1", true, "40x24")]);
    // Without -p it is the focused one.
    assert_eq!(feet(&dirs, &["close", "-s", "ctl"]), "");
    assert_eq!(panes(&dirs, "ctl"), [pane("0", true, "81x24")]);
}

#[test]
fn text_is_sent_to_a_pane_and_captured_from_it() {
    let dirs = Dirs::new();
    serve(&dirs, "ctl", 40, 6);
    run_in(&dirs, "ctl", "0", "PS1='$ '", "$");
    run_in(&dirs, "ctl", "0", "echo mark-$((6*7))", "mark-42");
    // Without --enter nothing is run; the words are joined by a space.
    feet(&dirs, &["send", "-s", "ctl", "echo", "not-yet"]);
    let capture = || feet(&dirs, &["capture", "-s", "ctl"]);
    wait_for("the typed words", capture, |s| s.ends_with("$ echo not-yet\n"));
    feet(&dirs, &["send", "-s", "ctl", "--enter", ""]);
    wait_for("their output", capture, |s| s.lines().any(|l| l == "not-yet"));

    run_in(&dirs, "ctl", "0", "seq -f line-%g 30", "line-30");
    let screen = capture();
    assert!(!screen.lines().any(|l| l == "mark-42"), "{screen}");
    let whole = feet(&dirs, &["capture", "-s", "ctl", "--history"]);
    assert!(whole.lines().any(|l| l == "mark-42") && whole.lines().any(|l| l == "line-1"), "{whole}");
    // A line longer than the pane comes out as the one line it is.
    let long = "x".repeat(100);
    run_in(&dirs, "ctl", "0", "printf '%0100d\\n' 0 | tr 0 x", &long);
}

#[test]
fn inside_a_pane_the_session_and_the_pane_are_those_one_is_in() {
    let dirs = Dirs::new();
    serve(&dirs, "ctl", 81, 24);
    feet(&dirs, &["split", "-s", "ctl"]);
    feet(&dirs, &["focus", "-s", "ctl", "0"]);
    let inside = [("FEET_SESSION", "ctl"), ("FEET_PANE", "1")];
    assert_eq!(feet_in(&dirs, &inside, &["send", "meant-for-one"]).code, 0);
    let capture = |pane| feet(&dirs, &["capture", "-s", "ctl", "-p", pane]);
    wait_for("the text in pane 1", || capture("1"), |s| s.contains("meant-for-one"));
    assert!(!capture("0").contains("meant-for-one"));
    // The number of the pane one is in means nothing in another session.
    serve(&dirs, "other", 80, 24);
    assert_eq!(feet_in(&dirs, &inside, &["send", "-s", "other", "meant-for-other"]).code, 0);
    let other = || feet(&dirs, &["capture", "-s", "other"]);
    wait_for("the text in the other session", other, |s| s.contains("meant-for-other"));
    // The programs of a pane are told which they are.
    run_in(&dirs, "ctl", "0", "echo at-$FEET_SESSION-$FEET_PANE", "at-ctl-0");
}

#[test]
fn what_cannot_be_done_is_said_and_changes_nothing() {
    let dirs = Dirs::new();
    let refused = |args: &[&str], why: &str| {
        let said = feet_in(&dirs, &[], args);
        assert_ne!(said.code, 0, "{args:?}");
        assert!(said.err.contains(why), "{args:?} said {:?}", said.err);
        assert_eq!(said.out, "");
    };
    refused(&["panes", "-s", "nobody"], "not running");
    refused(&["send", "-s", "nobody", "text"], "not running");
    // Asking does not start a server.
    assert!(!dirs.session("nobody").exists());

    // Two panes of two columns and the border between them need five.
    serve(&dirs, "ctl", 4, 3);
    for args in [["capture", "-s", "ctl", "-p", "7"], ["close", "-s", "ctl", "-p", "7"]] {
        refused(&args, "no pane 7");
    }
    refused(&["focus", "-s", "ctl", "7"], "no pane 7");
    refused(&["split", "-s", "ctl"], "too small");
    assert_eq!(panes(&dirs, "ctl"), [pane("0", true, "4x3")]);
    refused(&["focus", "-s", "ctl"], "usage");
    refused(&["send", "-s", "ctl"], "usage");
    refused(&["capture", "-s", "ctl", "-p", "x"], "usage");
}

#[test]
fn control_does_not_disturb_whoever_is_attached() {
    let dirs = Dirs::new();
    let mut client = Feet::start(&dirs, &["attach", "ctl", "--", "/bin/sh", "-c", "echo up; exec sh"]);
    client.wait_for("up");
    feet(&dirs, &["split", "-s", "ctl"]);
    client.wait_until(|c| c.screen(80, 24).iter().filter(|l| l.contains('│')).count() == 24);
    feet(&dirs, &["send", "-s", "ctl", "--enter", "echo shown-$((6*7))"]);
    client.wait_for("shown-42");
}

#[test]
fn closing_the_only_pane_ends_the_session_and_keeps_what_is_saved() {
    let dirs = Dirs::new();
    serve(&dirs, "ctl", 80, 24);
    run_in(&dirs, "ctl", "0", "echo kept-$((6*7))", "kept-42");
    feet(&dirs, &["close", "-s", "ctl"]);
    wait_for("the end", || feet(&dirs, &["list"]), |l| l.contains("saved") && !l.contains("running"));
    assert!(feet(&dirs, &["search", "kept-42"]).contains("kept-42"));
}

/// The lines of a search as session, pane and text; the line numbers are checked to be numbers.
fn found(dirs: &Dirs, args: &[&str]) -> Vec<(String, String, String)> {
    let one = |line: &str| {
        let mut parts = line.splitn(4, ':');
        let (session, pane) = (parts.next().unwrap(), parts.next().unwrap());
        assert!(parts.next().unwrap().parse::<u64>().unwrap() > 0, "{line}");
        let text = parts.next().unwrap().strip_prefix(' ').unwrap();
        (session.to_string(), pane.to_string(), text.to_string())
    };
    feet(dirs, args).lines().map(one).collect()
}

fn hit(session: &str, pane: &str, text: &str) -> (String, String, String) {
    (session.into(), pane.into(), text.into())
}

#[test]
fn search_goes_through_every_pane_of_running_and_saved_sessions() {
    let dirs = Dirs::new();
    serve(&dirs, "alive", 81, 5);
    feet(&dirs, &["split", "-s", "alive"]);
    for pane in ["0", "1"] {
        run_in(&dirs, "alive", pane, "PS1='$ '", "$");
    }
    // The needle is put together by the shell, so that the typed line does not hold it.
    run_in(&dirs, "alive", "0", "echo Nee''dle in-zero", "Needle in-zero");
    // Off the screen, into the history.
    run_in(&dirs, "alive", "0", "seq 20", "20");
    run_in(&dirs, "alive", "1", "echo nee''dle in-one", "needle in-one");
    serve(&dirs, "gone", 40, 5);
    run_in(&dirs, "gone", "0", "PS1='$ '", "$");
    run_in(&dirs, "gone", "0", "echo nee''dle in-saved", "needle in-saved");
    feet(&dirs, &["kill", "gone"]);

    // In small letters the case does not matter.
    assert_eq!(
        found(&dirs, &["search", "needle in"]),
        [
            hit("alive", "0", "Needle in-zero"),
            hit("alive", "1", "needle in-one"),
            hit("gone", "0", "needle in-saved"),
        ]
    );
    // With a capital it does.
    assert_eq!(found(&dirs, &["search", "Needle"]), [hit("alive", "0", "Needle in-zero")]);
    assert_eq!(found(&dirs, &["search", "needle in", "gone"]), [hit("gone", "0", "needle in-saved")]);

    let nothing = feet_in(&dirs, &[], &["search", "haystack-only"]);
    assert_eq!((nothing.code, nothing.out.as_str(), nothing.err.as_str()), (1, "", ""));
    let unknown = feet_in(&dirs, &[], &["search", "needle", "nobody"]);
    assert_eq!(unknown.code, 2);
    assert!(unknown.err.contains("no session"), "{}", unknown.err);
    // Searching starts no server and brings nothing back.
    assert!(feet(&dirs, &["list"]).lines().any(|l| l.starts_with("gone\tsaved")));
}

#[test]
fn search_finds_a_line_that_wraps_in_a_saved_session_too() {
    let dirs = Dirs::new();
    serve(&dirs, "wrap", 20, 5);
    run_in(&dirs, "wrap", "0", "PS1='$ '", "$");
    let long = format!("{}-across-the-edge", "a".repeat(15));
    run_in(&dirs, "wrap", "0", "printf '%015d-across-the-edge\\n' 0 | tr 0 a", &long);
    assert_eq!(found(&dirs, &["search", "a-across-the-edge"]), [hit("wrap", "0", &long)]);
    run_in(&dirs, "wrap", "0", "seq 20", "20");
    assert_eq!(found(&dirs, &["search", "a-across-the-edge"]), [hit("wrap", "0", &long)]);
    feet(&dirs, &["kill", "wrap"]);
    assert_eq!(found(&dirs, &["search", "a-across-the-edge"]), [hit("wrap", "0", &long)]);
}

#[test]
fn nothing_printed_for_the_command_line_can_steer_a_terminal() {
    let dirs = Dirs::new();
    serve(&dirs, "evil", 80, 24);
    // U+009B is a control sequence introducer to some terminals; ESC in a directory's name is one to all.
    let name = dirs.work.join("dir\x1b[2Jname");
    std::fs::create_dir(&name).unwrap();
    run_in(&dirs, "evil", "0", "PS1='$ '", "$");
    run_in(&dirs, "evil", "0", "printf 'bad\\302\\2332Jtext\\n'; cd dir*name; echo mo''ved", "moved");
    let capture = feet(&dirs, &["capture", "-s", "evil"]);
    let search = feet(&dirs, &["search", "bad"]);
    let listed = wait_for("the directory", || feet(&dirs, &["panes", "-s", "evil"]), |l| l.contains("2Jname"));
    feet(&dirs, &["kill", "evil"]);
    let saved = feet(&dirs, &["list"]);
    assert!(saved.contains("2Jname"), "{saved}");
    for text in [capture, search, listed, saved] {
        assert!(!text.chars().any(|c| c.is_control() && c != '\n' && c != '\t'), "{text:?}");
    }
}

/// Kills the server of a session as the power going off would, and waits until it is gone.
fn pull_the_plug(dirs: &Dirs, session: &str) {
    // Longer than the time between two snapshots and between two syncs.
    std::thread::sleep(Duration::from_millis(1500));
    let pid = std::fs::read_to_string(dirs.runtime.join(format!("feet/{session}.lock"))).unwrap();
    let kill = format!("kill -9 {}", pid.trim());
    assert!(Command::new("/bin/sh").args(["-c", &kill]).status().unwrap().success());
    wait_for("the end", || feet(dirs, &["list"]), |l| !l.contains("running"));
}

/// The lines of a pane's whole history that begin with `old-`.
fn old_lines(dirs: &Dirs, session: &str) -> Vec<String> {
    let all = feet(dirs, &["capture", "-s", session, "--history"]);
    all.lines().filter(|l| l.starts_with("old-")).map(str::to_string).collect()
}

/// The rows a restore puts back on the screen can still be scrolled to after they have left it, and after the
/// screen was erased or reset.
#[test]
fn what_was_on_the_screen_before_a_restore_can_still_be_scrolled_to() {
    let want: Vec<String> = (1..=40).map(|i| format!("old-{i}")).collect();
    for (session, then) in [
        ("scrolled", "seq 1 100 | sed s/^/new-/"),
        ("erased", "printf '\\033[H\\033[2J'"),
        ("reset", "printf '\\033c'"),
    ] {
        let dirs = Dirs::new();
        serve(&dirs, session, 80, 24);
        run_in(&dirs, session, "0", "seq 1 40 | sed s/^/old-/", "old-40");
        pull_the_plug(&dirs, session);
        serve(&dirs, session, 80, 24);
        assert_eq!(old_lines(&dirs, session), want, "{session}: right after the restore");
        run_in(&dirs, session, "0", &format!("{then}; echo end-$((6*7))"), "end-42");
        assert_eq!(old_lines(&dirs, session), want, "{session}: after more");
        // Nor are they saved a second time.
        pull_the_plug(&dirs, session);
        serve(&dirs, session, 80, 24);
        assert_eq!(old_lines(&dirs, session), want, "{session}: after another restore");
    }
}

/// What `capture --ansi` shows once the screen ends with `last`.
fn screen(dirs: &Dirs, session: &str, last: &str) -> String {
    let capture = || feet(dirs, &["capture", "-s", session, "--ansi"]);
    wait_for(last, capture, |screen| screen.ends_with(last))
}

#[test]
fn a_session_is_started_without_anybody_showing_it_in_a_size_asked_for() {
    let dirs = Dirs::new();
    let script = "printf '\\033[1;31mred\\033[0m plain\\n  \\033[44m  \\033[0m\\nabcdefghijKL\\033[?25l'; exec sleep 100";
    assert_eq!(feet(&dirs, &["start", "s", "--size", "10x6", "--no-persist", "--", "/bin/sh", "-c", script]), "");
    // Row by row, as the screen has it, with the colours.
    let shown = screen(&dirs, "s", "KL\n");
    assert_eq!(shown, "\x1b[0;1;31mred\x1b[0m plain\n  \x1b[0;44m  \x1b[0m\nabcdefghij\nKL\n");
    // Without them it is text, and a wrapped line is one.
    assert_eq!(feet(&dirs, &["capture", "-s", "s"]), "red plain\n\nabcdefghijKL\n");
    assert_eq!(feet(&dirs, &["cursor", "-s", "s"]), "2 3 hidden\n");
    assert_eq!(panes(&dirs, "s"), [pane("0", true, "10x6")]);

    let again = feet_in(&dirs, &[], &["start", "s", "--", "true"]);
    assert_eq!(again.code, 1);
    assert!(again.err.contains("running already"), "{}", again.err);
    assert_eq!(files(&dirs.state), Vec::<std::path::PathBuf>::new());
}

#[test]
fn a_session_nobody_shows_is_resized_from_the_command_line() {
    let dirs = Dirs::new();
    feet(&dirs, &["start", "--size", "20x5"]);
    run_in(&dirs, "default", "0", "stty size", "5 20");
    feet(&dirs, &["resize", "33x7"]);
    run_in(&dirs, "default", "0", "clear; stty size", "7 33");
    assert!(feet(&dirs, &["cursor"]).ends_with(" shown\n"));

    // A terminal that shows it gives it its size.
    let mut attached = Feet::start(&dirs, &["attach"]);
    wait_for("the attached size", || feet(&dirs, &["panes"]), |listed| listed.contains("80x24"));
    let refused = feet_in(&dirs, &[], &["resize", "33x7"]);
    assert_eq!(refused.code, 1);
    assert!(refused.err.contains("sets its size"), "{}", refused.err);
    attached.kill();

    for args in [&["resize"][..], &["resize", "0x5"], &["resize", "5"], &["start", "--size", "5x"], &["cursor", "x"]] {
        assert_eq!(feet_in(&dirs, &[], args).code, 2, "{args:?}");
    }
}

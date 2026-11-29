//! M1 tests 4 to 9 on a real pseudo-terminal, and the command line.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::Duration;

use common::*;
use feet::store;

/// Longer than the interval between screen snapshots.
const SETTLE: Duration = Duration::from_millis(600);

fn numbered(count: usize) -> Vec<String> {
    (1..=count).map(|i| format!("line {i}")).collect()
}

fn load(dirs: &Dirs, session: &str) -> store::Saved {
    store::load(&dirs.store(), session).unwrap()
}

#[test]
fn t4_killed_after_the_output_nothing_is_lost_or_doubled() {
    let dirs = Dirs::new();
    let mut feet = Feet::script(&dirs, "s", "seq -f 'line %g' 5000; sleep 60");
    feet.wait_for("line 5000\r\n");
    feet.pump_for(SETTLE);
    feet.kill();
    assert_eq!(restored_on_next_start(&dirs, "s"), numbered(5000));
    // And once more: restoring added nothing twice.
    let again = restored_on_next_start(&dirs, "s");
    let lines: Vec<&String> = again.iter().filter(|l| l.starts_with("line ")).collect();
    assert_eq!(lines, numbered(5000).iter().collect::<Vec<_>>());
}

#[test]
fn t4_killed_during_the_output_an_unbroken_prefix_is_left() {
    const TOTAL: usize = 20_000;
    for seen in [10, 30, 700, 2500, 9000] {
        let dirs = Dirs::new();
        let script = format!("i=0; while [ $i -lt {TOTAL} ]; do i=$((i+1)); echo \"line $i\"; done; sleep 60");
        let mut feet = Feet::script(&dirs, "s", &script);
        feet.wait_for(&format!("line {seen}\r\n"));
        feet.kill();
        let stored = logical_rows(&load(&dirs, "s"));
        assert!(stored.len() < TOTAL, "not killed during the output");
        let restored = restored_on_next_start(&dirs, "s");
        assert_eq!(restored, stored);
        assert_unbroken_prefix(&restored, &numbered(TOTAL));
        // Everything shown is saved, but for what the last 200 ms had put on the screen.
        assert!(restored.len() + 24 >= seen, "{} lines left of the {seen} seen", restored.len());
    }
}

#[test]
fn t5_cleared_text_is_gone_from_disk_and_stays_gone() {
    // The real program: `clear` sends CSI H, CSI 2 J, CSI 3 J.
    for clear in ["clear"] {
        let dirs = Dirs::new();
        let script = format!(
            "echo MARK-one-$((6*7)); seq -f 'filler %g' 100; echo MARK-two-$((6*7)); echo ready; \
             while [ ! -e go ]; do sleep 0.05; done; {clear}; echo after-$((6*7)); \
             while [ ! -e stop ]; do sleep 0.05; done"
        );
        let mut feet = Feet::script(&dirs, "s", &script);
        feet.wait_for("ready\r\n");
        feet.pump_for(SETTLE);
        // Both markers are on disk first, one in the history and one on the screen.
        assert!(!files_containing(&dirs.store(), "MARK-one-42").is_empty(), "{clear}");
        assert!(!files_containing(&dirs.store(), "MARK-two-42").is_empty(), "{clear}");
        std::fs::write(dirs.work.join("go"), "").unwrap();
        feet.wait_for("after-42");
        // At once: the clear had to reach the disk before what followed it was shown.
        feet.kill();
        assert_eq!(files_containing(&dirs.store(), "MARK-"), Vec::<std::path::PathBuf>::new(), "{clear}");
        assert_eq!(files_containing(&dirs.store(), "filler "), Vec::<std::path::PathBuf>::new(), "{clear}");
        let restored = restored_on_next_start(&dirs, "s");
        assert!(restored.iter().all(|l| !l.contains("MARK-") && !l.contains("filler")), "{clear}: {restored:?}");
    }
}

#[test]
fn t5_clear_x_keeps_the_history() {
    let dirs = Dirs::new();
    // The real `clear -x`: CSI H, CSI 2 J. What had scrolled off stays; only the screen is blanked.
    let script = "echo MARK-old-$((6*7)); seq -f 'filler %g' 100; clear -x; echo after-$((6*7)); sleep 60";
    let mut feet = Feet::script(&dirs, "s", script);
    feet.wait_for("after-42");
    feet.pump_for(SETTLE);
    feet.kill();
    let restored = restored_on_next_start(&dirs, "s");
    assert_eq!(restored.first().map(String::as_str), Some("MARK-old-42"), "{restored:?}");
    assert!(restored.iter().any(|l| l == "filler 1") && restored.iter().any(|l| l == "after-42"), "{restored:?}");
}

#[test]
fn t5_what_follows_a_clear_is_saved() {
    let dirs = Dirs::new();
    let mut feet = Feet::script(&dirs, "s", "echo old; clear; seq -f 'line %g' 100; sleep 60");
    feet.wait_for("line 100\r\n");
    feet.pump_for(SETTLE);
    feet.kill();
    assert_eq!(restored_on_next_start(&dirs, "s"), numbered(100));
}

#[test]
fn t6_the_alternate_screen_is_never_written() {
    let dirs = Dirs::new();
    let script = "echo PRIMARY-$((6*7)); printf '\\033[?1049h'; i=0; \
                  while [ $i -lt 100 ]; do i=$((i+1)); echo ALT-$((6*7))-$i; done; echo inside; \
                  while [ ! -e go ]; do sleep 0.05; done; printf '\\033[?1049l'; echo back; sleep 60";
    let mut feet = Feet::script(&dirs, "s", script);
    feet.wait_for("inside\r\n");
    feet.pump_for(SETTLE);
    assert!(!files_containing(&dirs.store(), "PRIMARY-42").is_empty());
    assert_eq!(files_containing(&dirs.store(), "ALT-42"), Vec::<std::path::PathBuf>::new());
    std::fs::write(dirs.work.join("go"), "").unwrap();
    feet.wait_for("back\r\n");
    feet.pump_for(SETTLE);
    feet.kill();
    assert_eq!(files_containing(&dirs.store(), "ALT-42"), Vec::<std::path::PathBuf>::new());
    assert_eq!(restored_on_next_start(&dirs, "s"), ["PRIMARY-42", "back"]);
}

#[test]
fn t7_directories_are_0700_and_files_0600_whatever_the_umask() {
    for umask in ["000", "022", "277"] {
        let dirs = Dirs::new();
        let args = ["run", "--session", "s", "--", "/bin/sh", "-c", "seq 100; clear; seq 100"];
        // Twice, so that files that exist already are covered too.
        for _ in 0..2 {
            assert!(Feet::start_with_umask(&dirs, umask, &args).wait_exit().success(), "umask {umask}");
        }
        let session = dirs.session("s");
        let pane = session.join("panes/0");
        let directories =
            [dirs.store(), dirs.store().join("sessions"), session.clone(), session.join("panes"), pane.clone()];
        for path in &directories {
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o700, "umask {umask}: {path:?} is {mode:o}");
        }
        let found = files(&dirs.store());
        for wanted in [session.join("layout"), pane.join("screen")] {
            assert!(found.contains(&wanted), "{wanted:?} is missing from {found:?}");
        }
        assert!(found.iter().any(|f| f.file_name().unwrap().to_str().unwrap().starts_with("history.")));
        for path in &found {
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o600, "umask {umask}: {path:?} is {mode:o}");
        }
    }
}

#[test]
fn t8_a_restored_shell_starts_in_the_saved_directory_or_at_home() {
    let dirs = Dirs::new();
    let sub = dirs.work.join("a dir");
    let mut feet = Feet::script(&dirs, "s", "mkdir 'a dir' && cd 'a dir' && echo moved; sleep 60");
    feet.wait_for("moved\r\n");
    feet.pump_for(SETTLE);
    feet.kill();

    // No command: the restored session starts $SHELL.
    let mut feet = Feet::start(&dirs, &["run", "--session", "s"]);
    feet.send(b"echo \"second=$(pwd -P)\"; exit\r");
    feet.wait_for(&format!("second={}\r\n", sub.display()));
    assert!(feet.wait_exit().success());
    let lines = shown(&feet.output);
    // By the start of the line: input typed before feet set the outer terminal to raw mode is echoed by it.
    let at = |start: &str| lines.iter().position(|l| l.starts_with(start)).unwrap_or_else(|| panic!("{start}"));
    assert!(at("moved") < at("── restored ") && at("── restored ") < at("second="), "{lines:?}");

    std::fs::remove_dir(&sub).unwrap();
    let mut feet = Feet::start(&dirs, &["run", "--session", "s"]);
    feet.send(b"echo \"third=$(pwd -P)\"; exit\r");
    feet.wait_for(&format!("third={}\r\n", dirs.home.display()));
    assert!(feet.wait_exit().success());
}

#[test]
fn t8_a_directory_changed_without_output_is_followed() {
    let dirs = Dirs::new();
    let mut feet = Feet::script(&dirs, "s", "echo start; sleep 0.8; cd /; sleep 60");
    feet.wait_for("start\r\n");
    feet.pump_for(Duration::from_millis(2500));
    feet.kill();
    assert_eq!(load(&dirs, "s").layout.unwrap().dir.unwrap().as_os_str(), "/");
}

/// Lines with runs of identical and of blank ones in between: what the script below prints.
fn repetitive(blocks: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for i in 1..=blocks {
        lines.push(format!("line {i}"));
        if i % 10 == 0 {
            lines.extend(std::iter::repeat_n("same".to_string(), 30));
            lines.extend(std::iter::repeat_n(String::new(), 30));
        }
    }
    lines
}

#[test]
fn t9_killed_during_repetitive_output_the_counts_stay_exact() {
    const BLOCKS: usize = 4000;
    for seen in [20, 400, 1500] {
        let dirs = Dirs::new();
        let script = format!(
            "i=0; while [ $i -lt {BLOCKS} ]; do i=$((i+1)); echo \"line $i\"; if [ $((i%10)) -eq 0 ]; then \
             j=0; while [ $j -lt 30 ]; do echo same; j=$((j+1)); done; \
             j=0; while [ $j -lt 30 ]; do echo; j=$((j+1)); done; fi; done; sleep 60"
        );
        let mut feet = Feet::script(&dirs, "s", &script);
        feet.wait_for(&format!("line {seen}\r\n"));
        feet.kill();
        let want = repetitive(BLOCKS);
        let rows = logical_rows(&load(&dirs, "s"));
        assert!(rows.len() < want.len(), "not killed during the output");
        assert_unbroken_prefix(&rows, &want);
        // The next start loses nothing of it: the same rows are there, and its restored line after them.
        restored_on_next_start(&dirs, "s");
        let after = logical_rows(&load(&dirs, "s"));
        assert_eq!(after[..rows.len()], rows[..]);
        assert!(after[rows.len()].starts_with("── restored "), "{:?}", &after[rows.len()..]);
    }
}

#[test]
fn t9_ten_thousand_identical_lines_take_a_few_records() {
    let dirs = Dirs::new();
    let mut feet = Feet::script(&dirs, "s", "yes tick | head -n 10000; echo done; sleep 60");
    feet.wait_for("done\r\n");
    feet.pump_for(SETTLE);
    feet.kill();
    let saved = load(&dirs, "s");
    assert!(saved.history.len() <= 2, "{} records", saved.history.len());
    let size: u64 = files(&dirs.store()).iter().map(|f| std::fs::metadata(f).unwrap().len()).sum();
    assert!(size < 4096, "{size} bytes");
    assert_eq!(restored_on_next_start(&dirs, "s"), ["tick", "(repeated 10000 times)", "done"]);
}

#[test]
fn sigterm_saves_and_exit_codes_pass_through() {
    let dirs = Dirs::new();
    let mut feet = Feet::script(&dirs, "s", "echo last words; sleep 60");
    feet.wait_for("last words\r\n");
    feet.terminate();
    assert_eq!(logical_rows(&load(&dirs, "s")), ["last words"]);
    assert_eq!(Feet::script(&dirs, "t", "exit 7").wait_exit().code(), Some(7));
}

#[test]
fn closing_the_terminal_saves_what_was_shown() {
    let dirs = Dirs::new();
    let mut feet = Feet::script(&dirs, "s", "echo first; sleep 0.5; echo last words; sleep 60");
    feet.wait_for("last words\r\n");
    // At once: the next screen snapshot is not due yet.
    feet.hang_up();
    assert_eq!(logical_rows(&load(&dirs, "s")), ["first", "last words"]);
}

#[test]
fn input_reaches_the_program_and_a_resize_does_too() {
    let dirs = Dirs::new();
    let script = "stty size; read x; echo \"got $x\"; stty size";
    let mut feet = Feet::script(&dirs, "s", script);
    feet.wait_for("24 80\r\n");
    feet.resize(100, 30);
    feet.pump_for(SETTLE);
    feet.send(b"hello\r");
    feet.wait_for("got hello\r\n");
    feet.wait_for("30 100\r\n");
    assert!(feet.wait_exit().success());
}

fn feet_command(dirs: &Dirs, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(BIN);
    command.args(args);
    dirs.env(&mut command);
    command.output().unwrap()
}

#[test]
fn run_without_a_terminal() {
    let dirs = Dirs::new();
    let out = feet_command(&dirs, &["run", "--session", "s", "--", "/bin/sh", "-c", "echo piped"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"piped\r\n");
    assert_eq!(logical_rows(&load(&dirs, "s")), ["piped"]);
}

#[test]
fn list_and_wipe() {
    let dirs = Dirs::new();
    assert_eq!(feet_command(&dirs, &["list"]).stdout, b"");
    let mut running = Feet::script(&dirs, "busy", "echo up; sleep 60");
    running.wait_for("up\r\n");
    assert!(Feet::script(&dirs, "done", "echo bye").wait_exit().success());
    let work = dirs.work.display();
    let listed = String::from_utf8(feet_command(&dirs, &["list"]).stdout).unwrap();
    assert_eq!(listed, format!("busy\trunning\t{work}\ndone\tsaved\t{work}\n"));

    // A running session is not wiped, and not run a second time.
    for args in [&["wipe", "busy"][..], &["run", "--session", "busy", "--", "true"]] {
        let out = feet_command(&dirs, args);
        assert!(!out.status.success(), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("running"), "{out:?}");
    }
    assert!(feet_command(&dirs, &["wipe", "done"]).status.success());
    assert!(!dirs.session("done").exists());
    assert!(!feet_command(&dirs, &["wipe", "done"]).status.success());
    running.kill();
    assert!(feet_command(&dirs, &["wipe", "busy"]).status.success());
    assert_eq!(files(&dirs.store()), Vec::<std::path::PathBuf>::new());
}

#[test]
fn bad_session_names_and_arguments_are_refused() {
    let dirs = Dirs::new();
    let long = "n".repeat(65);
    for name in ["", ".", "..", "../x", "a/b", "/abs", ".hidden", "-x", "a b", "a\nb", long.as_str()] {
        for args in [&["run", "--session", name, "--", "true"][..], &["wipe", name]] {
            assert_eq!(feet_command(&dirs, args).status.code(), Some(2), "{args:?}");
        }
    }
    for args in [&[][..], &["nope"], &["run", "--nope"], &["run", "--"], &["list", "x"], &["wipe"]] {
        assert_eq!(feet_command(&dirs, args).status.code(), Some(2), "{args:?}");
    }
    assert_eq!(files(&dirs.state), Vec::<std::path::PathBuf>::new());
}

#[test]
fn a_command_that_cannot_start_changes_nothing() {
    let dirs = Dirs::new();
    assert!(Feet::script(&dirs, "s", "echo kept").wait_exit().success());
    let before = logical_rows(&load(&dirs, "s"));
    let out = feet_command(&dirs, &["run", "--session", "s", "--", "/no/such/program"]);
    assert!(!out.status.success());
    assert_eq!(logical_rows(&load(&dirs, "s")), before);
}

#[test]
fn no_persist_writes_nothing() {
    let dirs = Dirs::new();
    let args = ["run", "--session", "s", "--no-persist", "--", "/bin/sh", "-c", "seq 100"];
    assert!(Feet::start(&dirs, &args).wait_exit().success());
    assert_eq!(std::fs::read_dir(&dirs.state).unwrap().count(), 0);
}

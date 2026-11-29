//! M2: the server, the client, splits, detach and attach. Everything runs on real pseudo-terminals.

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{files_containing, Dirs, Feet};

/// The default prefix key, Ctrl+B.
const P: &str = "\x02";
const LEFT: &str = "\x1b[D";
const RIGHT: &str = "\x1b[C";
const UP: &str = "\x1b[A";
const DOWN: &str = "\x1b[B";

fn attach(dirs: &Dirs, session: &str) -> Feet {
    let mut feet = Feet::start(dirs, &["attach", session]);
    // The client has drawn once the alternate screen is on; keys sent earlier could meet a cooked terminal.
    feet.wait_for("\x1b[?1049h");
    feet
}

fn prefix(feet: &mut Feet, key: &str) {
    feet.send(format!("{P}{key}").as_bytes());
    // A person is slower than this; it keeps one key's effect apart from the next.
    feet.pump_for(Duration::from_millis(150));
}

fn typed(feet: &mut Feet, line: &str) {
    feet.send(format!("{line}\r").as_bytes());
}

/// Has the shell in the focused pane write the output of `command` to a new file, and returns it.
fn ask(feet: &mut Feet, dirs: &Dirs, command: &str) -> String {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file = dirs.home.join(format!("answer-{n}"));
    let path = file.display();
    typed(feet, &format!("{{ {command}; }} > {path}.part; mv {path}.part {path}"));
    feet.wait_until(|_| file.exists());
    std::fs::read_to_string(file).unwrap().trim().to_string()
}

fn pane_size(feet: &mut Feet, dirs: &Dirs) -> String {
    ask(feet, dirs, "stty size")
}

fn wait_screen(feet: &mut Feet, cols: usize, rows: usize, needle: &str) {
    feet.wait_until(|feet| feet.screen(cols, rows).iter().any(|l| l.contains(needle)));
}

/// Prints `PREFIX-1` to `PREFIX-n`. The prefix is put together by the shell, so the echo of the command line
/// does not hold it.
fn print_lines(feet: &mut Feet, prefix: &str, n: usize) {
    let (a, b) = prefix.split_at(1);
    typed(feet, &format!("i=0; while [ $i -lt {n} ]; do i=$((i+1)); echo {a}''{b}-$i; done"));
}

/// Waits until the store of `session` holds `needle`.
fn wait_saved(feet: &mut Feet, dirs: &Dirs, session: &str, needle: &str) {
    let dir = dirs.session(session);
    feet.wait_until(|_| !files_containing(&dir, needle).is_empty());
}

fn pane_holding(dirs: &Dirs, session: &str, needle: &str) -> Vec<String> {
    let panes = dirs.session(session).join("panes");
    let mut ids: Vec<String> = files_containing(&panes, needle)
        .iter()
        .map(|f| f.strip_prefix(&panes).unwrap().iter().next().unwrap().to_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

fn server_pid(dirs: &Dirs, session: &str) -> u32 {
    let text = std::fs::read_to_string(dirs.runtime.join(format!("feet/{session}.lock"))).unwrap();
    text.trim().parse().unwrap()
}

fn alive(pid: u32) -> bool {
    // A zombie is not alive.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| !stat.rsplit(')').next().unwrap().trim_start().starts_with('Z'))
}

fn signal(signal: &str, pids: &[u32]) {
    let list: Vec<String> = pids.iter().map(u32::to_string).collect();
    let status = Command::new("/bin/sh").arg("-c").arg(format!("kill -{signal} {}", list.join(" "))).status();
    assert!(status.unwrap().success());
}

fn wait_gone(pid: u32) {
    let end = Instant::now() + Duration::from_secs(30);
    while alive(pid) {
        assert!(Instant::now() < end, "process {pid} did not end");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn feet_command(dirs: &Dirs, args: &[&str]) -> (bool, String, String) {
    let mut command = Command::new(common::BIN);
    command.args(args);
    dirs.env(&mut command);
    let out = command.output().unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (out.status.success(), text(&out.stdout), text(&out.stderr))
}

#[test]
fn m2_killing_the_client_leaves_programs_running_and_attach_shows_the_screen() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    typed(&mut feet, "echo MARK-''ONE");
    typed(&mut feet, "(i=0; while :; do i=$((i+1)); echo $i > count; sleep 0.02; done) &");
    let shell: u32 = ask(&mut feet, &dirs, "echo $$").parse().unwrap();
    wait_screen(&mut feet, 80, 24, "MARK-ONE");
    feet.kill();

    let count = || std::fs::read_to_string(dirs.work.join("count")).unwrap_or_default().trim().parse::<u32>();
    std::thread::sleep(Duration::from_millis(200));
    let before = count().unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert!(count().unwrap_or(before + 1) > before, "the program stopped");
    assert!(alive(shell));

    let mut again = attach(&dirs, "s");
    wait_screen(&mut again, 80, 24, "MARK-ONE");
    assert_eq!(ask(&mut again, &dirs, "echo $$"), shell.to_string(), "not the same shell");
    assert!(feet_command(&dirs, &["list"]).1.starts_with("s\trunning\t"));
}

#[test]
fn m2_a_terminal_that_goes_away_or_stops_reading_does_not_hold_the_programs() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    let shell: u32 = ask(&mut feet, &dirs, "echo $$").parse().unwrap();
    // The client is stopped: it reads nothing. The program must still get its output written.
    typed(&mut feet, "sleep 0.3; seq 1 200000; echo done > flood");
    std::thread::sleep(Duration::from_millis(100));
    signal("STOP", &[feet.id()]);
    let end = Instant::now() + Duration::from_secs(60);
    while !dirs.work.join("flood").exists() {
        assert!(Instant::now() < end, "the program is held up by the client");
        std::thread::sleep(Duration::from_millis(20));
    }
    signal("CONT", &[feet.id()]);
    wait_screen(&mut feet, 80, 24, "200000");
    feet.hang_up();
    assert!(alive(shell));
    let mut again = attach(&dirs, "s");
    assert_eq!(ask(&mut again, &dirs, "echo $$"), shell.to_string());
}

#[test]
fn m2_splits_focus_and_closing() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    assert_eq!(pane_size(&mut feet, &dirs), "24 80");
    let tty_a = ask(&mut feet, &dirs, "tty");

    // Side by side: 80 columns are 40, one border, 39.
    prefix(&mut feet, "e");
    assert_eq!(pane_size(&mut feet, &dirs), "24 39");
    let tty_b = ask(&mut feet, &dirs, "tty");
    feet.wait_until(|feet| feet.screen(80, 24).iter().all(|l| l.chars().nth(40) == Some('│')));
    prefix(&mut feet, LEFT);
    assert_eq!(pane_size(&mut feet, &dirs), "24 40");
    assert_eq!(ask(&mut feet, &dirs, "tty"), tty_a);
    prefix(&mut feet, RIGHT);
    assert_eq!(ask(&mut feet, &dirs, "tty"), tty_b);

    // One above the other, in the right half: 24 rows are 12, one border, 11.
    prefix(&mut feet, "o");
    assert_eq!(pane_size(&mut feet, &dirs), "11 39");
    let tty_c = ask(&mut feet, &dirs, "tty");
    assert!(tty_c != tty_b && tty_c != tty_a && tty_b != tty_a, "{tty_a} {tty_b} {tty_c}");
    wait_screen(&mut feet, 80, 24, "├───");
    prefix(&mut feet, UP);
    assert_eq!(pane_size(&mut feet, &dirs), "12 39");
    prefix(&mut feet, DOWN);
    assert_eq!(ask(&mut feet, &dirs, "tty"), tty_c);
    prefix(&mut feet, LEFT);
    assert_eq!(ask(&mut feet, &dirs, "tty"), tty_a);
    // Back to the right: the pane used last on that side.
    prefix(&mut feet, RIGHT);
    assert_eq!(ask(&mut feet, &dirs, "tty"), tty_c);

    // Closing gives the room back.
    prefix(&mut feet, UP);
    prefix(&mut feet, "w");
    assert_eq!(ask(&mut feet, &dirs, "tty"), tty_c);
    assert_eq!(pane_size(&mut feet, &dirs), "24 39");
    prefix(&mut feet, "x");
    assert_eq!(ask(&mut feet, &dirs, "tty"), tty_a);
    assert_eq!(pane_size(&mut feet, &dirs), "24 80");
    feet.wait_until(|feet| feet.screen(80, 24).iter().all(|l| !l.contains('│')));
}

#[test]
fn m2_panes_follow_the_size_of_the_terminal_and_resize_keys() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    prefix(&mut feet, "%");
    feet.resize(100, 30);
    feet.pump_for(Duration::from_millis(300));
    // 99 columns shared: 50 and 49.
    assert_eq!(pane_size(&mut feet, &dirs), "30 49");
    // Ctrl+arrows move the border next to the focused pane.
    prefix(&mut feet, "\x1b[1;5D");
    prefix(&mut feet, "\x1b[1;5D");
    assert_eq!(pane_size(&mut feet, &dirs), "30 51");
    prefix(&mut feet, "\t");
    assert_eq!(pane_size(&mut feet, &dirs), "30 48");
}

#[test]
fn m2_each_pane_has_its_own_history_and_clear_touches_only_one() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    print_lines(&mut feet, "alpha", 60);
    wait_saved(&mut feet, &dirs, "s", "alpha-60");
    prefix(&mut feet, "e");
    print_lines(&mut feet, "beta", 60);
    wait_saved(&mut feet, &dirs, "s", "beta-60");
    assert_eq!(pane_holding(&dirs, "s", "alpha-1"), ["0"]);
    assert_eq!(pane_holding(&dirs, "s", "beta-1"), ["1"]);
    // What the real `clear` sends.
    typed(&mut feet, r"printf '\033[H\033[2J\033[3J'");
    feet.wait_until(|_| files_containing(&dirs.session("s"), "beta-").is_empty());
    assert_eq!(pane_holding(&dirs, "s", "alpha-1"), ["0"]);
}

#[test]
fn m2_scrolling_back_through_a_pane() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    print_lines(&mut feet, "line", 200);
    wait_screen(&mut feet, 80, 24, "line-200");
    prefix(&mut feet, "[");
    feet.send(b"g");
    feet.wait_until(|feet| feet.screen(80, 24).iter().any(|l| l == "line-1"));
    feet.send(b"q");
    wait_screen(&mut feet, 80, 24, "line-200");
    // Page up from the prefix.
    prefix(&mut feet, "\x1b[5~");
    feet.wait_until(|feet| {
        let screen = feet.screen(80, 24);
        screen.iter().any(|l| l == "line-170") && !screen.iter().any(|l| l == "line-200")
    });
    // A key that scrolling has no use for goes back to the bottom.
    feet.send(b"q");
    assert_eq!(ask(&mut feet, &dirs, "echo back"), "back");
}

#[test]
fn m2_a_killed_server_restores_layout_history_and_directories() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    let places: Vec<PathBuf> = ["d0", "d1", "d2"].iter().map(|d| dirs.work.join(d)).collect();
    for place in &places {
        std::fs::create_dir(place).unwrap();
    }
    let setup = |feet: &mut Feet, i: usize, name: &str| {
        typed(feet, &format!("cd {}", places[i].display()));
        print_lines(feet, name, 60);
        wait_saved(feet, &dirs, "s", &format!("{name}-60"));
    };
    setup(&mut feet, 0, "alpha");
    prefix(&mut feet, "e");
    setup(&mut feet, 1, "beta");
    prefix(&mut feet, "o");
    setup(&mut feet, 2, "gamma");
    let sizes = [
        {
            prefix(&mut feet, LEFT);
            pane_size(&mut feet, &dirs)
        },
        {
            prefix(&mut feet, RIGHT);
            pane_size(&mut feet, &dirs)
        },
    ];
    // Longer than the second between syncs and the half second between directory lookups.
    feet.pump_for(Duration::from_millis(1500));
    let server = server_pid(&dirs, "s");
    signal("KILL", &[server]);
    wait_gone(server);
    assert!(!feet.wait_exit().success(), "the client of a dead server must not report success");

    let mut feet = attach(&dirs, "s");
    // Every pane shows its old output and the restored line.
    for name in ["alpha-60", "beta-60", "gamma-60"] {
        wait_screen(&mut feet, 80, 24, name);
    }
    let restored = |feet: &Feet| feet.screen(80, 24).iter().map(|l| l.matches("restored").count()).sum::<usize>();
    feet.wait_until(|feet| restored(feet) == 3);
    // The same layout, the same focus, each shell in its directory.
    assert_eq!(pane_size(&mut feet, &dirs), sizes[1]);
    assert_eq!(ask(&mut feet, &dirs, "pwd"), places[2].to_str().unwrap());
    prefix(&mut feet, UP);
    assert_eq!(ask(&mut feet, &dirs, "pwd"), places[1].to_str().unwrap());
    prefix(&mut feet, LEFT);
    assert_eq!(ask(&mut feet, &dirs, "pwd"), places[0].to_str().unwrap());
    assert_eq!(pane_size(&mut feet, &dirs), sizes[0]);
    // The whole history of a pane can be scrolled to.
    prefix(&mut feet, "[");
    feet.send(b"g");
    feet.wait_until(|feet| feet.screen(80, 24).iter().any(|l| l.starts_with("alpha-1 ")));
}

/// What happens at power off: the shells are hung up and the server is told to end, in either order.
#[test]
fn m2_shells_dying_just_before_the_server_do_not_lose_their_panes() {
    for pause in [0, 300] {
        let dirs = Dirs::new();
        let mut feet = attach(&dirs, "s");
        print_lines(&mut feet, "alpha", 5);
        let a: u32 = ask(&mut feet, &dirs, "echo $$").parse().unwrap();
        prefix(&mut feet, "e");
        print_lines(&mut feet, "beta", 5);
        let b: u32 = ask(&mut feet, &dirs, "echo $$").parse().unwrap();
        feet.pump_for(Duration::from_millis(700));
        let server = server_pid(&dirs, "s");
        if pause == 0 {
            signal("HUP", &[a, b]);
            signal("TERM", &[server]);
        } else {
            signal("HUP", &[a, b]);
            std::thread::sleep(Duration::from_millis(pause));
            signal("TERM", &[server]);
        }
        wait_gone(server);
        feet.wait_exit();
        let mut feet = attach(&dirs, "s");
        wait_screen(&mut feet, 80, 24, "alpha-5");
        wait_screen(&mut feet, 80, 24, "beta-5");
        assert_eq!(pane_size(&mut feet, &dirs), "24 39", "pause {pause}");
    }
}

#[test]
fn m2_a_shell_that_exits_closes_its_pane_and_the_last_one_ends_the_session() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    typed(&mut feet, "echo FIRST-''PANE");
    prefix(&mut feet, "e");
    print_lines(&mut feet, "gone", 60);
    wait_saved(&mut feet, &dirs, "s", "gone-60");
    typed(&mut feet, "exit");
    feet.wait_until(|feet| feet.screen(80, 24).iter().all(|l| !l.contains('│')));
    assert_eq!(pane_size(&mut feet, &dirs), "24 80");
    // After a while what was saved of the closed pane is removed: nothing can scroll back to it.
    feet.wait_until(|_| files_containing(&dirs.session("s"), "gone-").is_empty());
    typed(&mut feet, "exit");
    assert!(feet.wait_exit().success());
    feet.wait_until_dead(|| feet_command(&dirs, &["list"]).1.starts_with("s\tsaved\t"));
    // The session is still there with what the last pane showed.
    let mut feet = attach(&dirs, "s");
    wait_screen(&mut feet, 80, 24, "FIRST-PANE");
    wait_screen(&mut feet, 80, 24, "restored");
    assert_eq!(pane_size(&mut feet, &dirs), "24 80");
}

#[test]
fn m2_detach_and_the_prefix_key() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    // Without the prefix everything goes to the program, also Ctrl+O, Ctrl+E and Ctrl+W.
    typed(&mut feet, "cat -v");
    feet.pump_for(Duration::from_millis(300));
    typed(&mut feet, &format!("x\x0f\x05y{P}{P}z"));
    wait_screen(&mut feet, 80, 24, "x^O^Ey^Bz");
    // Pasted text may hold the prefix key; it is text.
    feet.send(b"\x04");
    typed(&mut feet, r"printf '\033[?2004h'; cat -v");
    feet.wait_for("\x1b[?2004h");
    feet.send(format!("\x1b[200~p{P}d\x1b[201~\r").as_bytes());
    wait_screen(&mut feet, 80, 24, "^[[200~p^Bd^[[201~");
    feet.send(b"\x04");
    let shell: u32 = ask(&mut feet, &dirs, "echo $$").parse().unwrap();
    feet.send(format!("{P}d").as_bytes());
    assert!(feet.wait_exit().success());
    // The terminal is left as it was found.
    for off in ["\x1b[?1049l", "\x1b[?25h"] {
        assert!(common::find(&feet.output, off.as_bytes()), "{off:?}");
    }
    assert!(alive(shell));
    let mut again = attach(&dirs, "s");
    assert_eq!(ask(&mut again, &dirs, "echo $$"), shell.to_string());
    // A second client takes the session over, and the first one is told.
    let mut third = attach(&dirs, "s");
    assert!(again.wait_exit().success());
    assert!(common::find(&again.output, b"attached elsewhere"));
    assert_eq!(ask(&mut third, &dirs, "echo $$"), shell.to_string());
}

#[test]
fn m2_programs_get_answers_and_cursor_key_modes() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    let reply = ask(
        &mut feet,
        &dirs,
        r"stty raw -echo min 0 time 20; printf '\033[6n' > /dev/tty; dd bs=64 count=1 2>/dev/null | od -An -c; stty sane",
    );
    let reply: String = reply.split_whitespace().collect();
    assert!(reply.starts_with("033[") && reply.ends_with('R'), "{reply}");
    // A program that wants application cursor keys gets them: the terminal outside is told.
    typed(&mut feet, r"printf '\033[?1h'");
    feet.wait_for("\x1b[?1h");
    prefix(&mut feet, "e");
    feet.wait_for("\x1b[?1l");
}

#[test]
fn m2_kill_ends_the_session_and_keeps_what_was_saved() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    typed(&mut feet, "echo KEPT-''LINE");
    let shell: u32 = ask(&mut feet, &dirs, "echo $$").parse().unwrap();
    let server = server_pid(&dirs, "s");
    assert!(!feet_command(&dirs, &["wipe", "s"]).0, "a running session must not be wiped");
    let (ok, _, err) = feet_command(&dirs, &["kill", "s"]);
    assert!(ok, "{err}");
    wait_gone(server);
    wait_gone(shell);
    assert!(feet.wait_exit().success());
    assert!(!files_containing(&dirs.session("s"), "KEPT-LINE").is_empty());
    assert!(!feet_command(&dirs, &["kill", "s"]).0, "there is nothing left to kill");
}

#[test]
fn m2_no_persist_writes_nothing() {
    let dirs = Dirs::new();
    let mut feet = Feet::start(&dirs, &["attach", "s", "--no-persist"]);
    feet.wait_for("\x1b[?1049h");
    prefix(&mut feet, "e");
    print_lines(&mut feet, "secret", 60);
    wait_screen(&mut feet, 80, 24, "secret-60");
    feet.pump_for(Duration::from_millis(800));
    assert!(common::files(&dirs.state).is_empty(), "{:?}", common::files(&dirs.state));
}

#[test]
fn m2_run_does_not_take_over_a_session_with_splits() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    prefix(&mut feet, "e");
    assert!(!{ feet_command(&dirs, &["run", "--session", "s", "--", "true"]).0 }, "while running");
    assert!(feet_command(&dirs, &["kill", "s"]).0);
    feet.wait_exit();
    let layout = std::fs::read(dirs.session("s").join("layout")).unwrap();
    let (ok, _, err) = feet_command(&dirs, &["run", "--session", "s", "--", "true"]);
    assert!(!ok && err.contains("2 panes"), "{err}");
    assert_eq!(std::fs::read(dirs.session("s").join("layout")).unwrap(), layout);
}

#[test]
fn m2_the_socket_is_private_and_another_user_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    assert_eq!(ask(&mut feet, &dirs, "echo up"), "up");
    let dir = dirs.runtime.join("feet");
    let socket = dir.join("s.sock");
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&socket), 0o600);

    // The permissions alone would keep another user out. They are opened up so that the server's own check is
    // what is tested. `unshare` gives a user namespace in which user 1 is a different user outside it (from
    // /etc/subuid); the directory is entered first, as the path to it is closed to that user.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o711)).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).unwrap();
    let probe = "import socket\ns = socket.socket(socket.AF_UNIX)\ns.connect('s.sock')\ns.settimeout(2)\n\
                 try:\n    print('closed' if s.recv(1) == b'' else 'data')\nexcept socket.timeout:\n    print('open')\n";
    let connect_as = |switch: &str| {
        let script = format!("cd \"$1\" && exec {switch} /usr/bin/python3 -I -c \"$2\"");
        let out = Command::new("/usr/bin/unshare")
            .args(["--user", "--map-root-user", "--map-auto", "/bin/sh", "-c", &script, "sh"])
            .arg(&dir)
            .arg(probe)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "this test needs unshare, python3 and a range in /etc/subuid: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_eq!(connect_as(""), "open", "the same user is let in");
    assert_eq!(connect_as("/usr/bin/setpriv --reuid=1 --regid=1 --clear-groups"), "closed");
    // The server is none the worse.
    assert_eq!(ask(&mut feet, &dirs, "echo still"), "still");
}

#[test]
fn m2_a_runtime_directory_that_cannot_be_trusted_is_refused() {
    let dirs = Dirs::new();
    // Somebody else's directory reached through a link.
    let elsewhere = dirs.work.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, dirs.runtime.join("feet")).unwrap();
    let mut feet = Feet::start(&dirs, &["attach", "s"]);
    assert!(!feet.wait_exit().success());
    assert!(common::files(&elsewhere).is_empty());
    // No runtime directory at all: said plainly.
    let mut command = Command::new(common::BIN);
    command.args(["attach", "s"]);
    dirs.env(&mut command);
    command.env_remove("XDG_RUNTIME_DIR");
    let out = command.output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("XDG_RUNTIME_DIR"));
}

#[test]
fn m2_the_prefix_key_and_the_shell_come_from_the_config() {
    let dirs = Dirs::new();
    std::fs::create_dir_all(dirs.config.join("feet")).unwrap();
    let shell = dirs.work.join("myshell");
    std::fs::write(&shell, "#!/bin/sh\nMYSHELL=yes exec /bin/sh \"$@\"\n").unwrap();
    std::fs::set_permissions(&shell, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let config = format!("# a comment\nprefix = C-a\nnonsense = 1\nshell = {}\n", shell.display());
    std::fs::write(dirs.config.join("feet/config"), config).unwrap();
    let mut feet = attach(&dirs, "s");
    assert!(common::find(&feet.output, b"config line 3"), "a bad line is reported");
    assert_eq!(ask(&mut feet, &dirs, "echo $MYSHELL"), "yes");
    feet.send(b"\x01e");
    feet.pump_for(Duration::from_millis(200));
    assert_eq!(pane_size(&mut feet, &dirs), "24 39");
    feet.send(b"\x01d");
    assert!(feet.wait_exit().success());
}

#[test]
fn m2_a_terminal_too_small_for_the_panes_does_no_harm() {
    let dirs = Dirs::new();
    let mut feet = attach(&dirs, "s");
    for key in ["e", "o", "e", "o"] {
        prefix(&mut feet, key);
    }
    typed(&mut feet, "printf '\\343\\201\\202\\343\\201\\202\\343\\201\\202\\n'");
    for (cols, rows) in [(1, 1), (3, 2), (2, 40), (200, 1), (7, 3), (80, 24)] {
        feet.resize(cols, rows);
        feet.pump_for(Duration::from_millis(150));
    }
    // Every pane is still there and the focused one answers.
    assert_eq!(pane_size(&mut feet, &dirs).split(' ').count(), 2);
    for _ in 0..4 {
        prefix(&mut feet, "w");
    }
    assert_eq!(pane_size(&mut feet, &dirs), "24 80");
}

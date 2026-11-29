//! Temporary directories, and a harness that runs the feet binary on a real pseudo-terminal.
#![allow(dead_code)] // each test file uses its own part

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

use feet::pty::{self, Pty};
use feet::store::Saved;
use feet::vt::term::{Event, Term};

/// A directory made for one test and removed with it, holding everything feet may touch.
pub struct Dirs {
    base: PathBuf,
    pub state: PathBuf,
    pub runtime: PathBuf,
    pub home: PathBuf,
    pub work: PathBuf,
    pub config: PathBuf,
}

impl Dirs {
    pub fn new() -> Dirs {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let mut temp = std::env::temp_dir();
        if !temp.is_absolute() {
            temp = "/tmp".into();
        }
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
        // Short: the path of a Unix socket under here has to fit into 108 bytes.
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("ft-{}-{count}-{}", std::process::id(), nanos % 1_000_000_000);
        let base = temp.join(name);
        // create_dir fails when the directory exists, so what is removed later is only what was made here.
        std::fs::create_dir(&base).unwrap();
        let base = base.canonicalize().unwrap();
        let make = |name: &str| {
            let dir = base.join(name);
            std::fs::create_dir(&dir).unwrap();
            dir
        };
        Dirs {
            state: make("state"),
            runtime: make("run"),
            home: make("home"),
            work: make("work"),
            config: make("config"),
            base,
        }
    }

    /// Where feet keeps its files.
    pub fn store(&self) -> PathBuf {
        self.state.join("feet")
    }

    pub fn session(&self, name: &str) -> PathBuf {
        self.store().join("sessions").join(name)
    }

    /// Ends the servers this test started. Their process ids are in the lock files in its runtime directory.
    fn end_servers(&self) {
        for path in files(&self.runtime) {
            let Some(name) = path.file_name().and_then(|n| n.to_str()?.strip_suffix(".lock")) else { continue };
            let mut command = Command::new(BIN);
            command.args(["kill", name]);
            self.env(&mut command);
            let _ = command.output();
            let pid = std::fs::read_to_string(&path).unwrap_or_default();
            let Ok(pid) = pid.trim().parse::<u32>() else { continue };
            // Only a process that still runs with this test's directories is killed.
            let ours = |bytes: Vec<u8>| find(&bytes, self.base.as_os_str().as_encoded_bytes());
            if std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(ours) {
                let _ = Command::new("/bin/sh").arg("-c").arg(format!("kill -9 {pid}")).status();
            }
        }
    }

    pub fn env(&self, command: &mut Command) {
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .env("LANG", "C.UTF-8")
            .env("TERM", "xterm-256color")
            .current_dir(&self.work);
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        self.end_servers();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

pub const BIN: &str = env!("CARGO_BIN_EXE_feet");
const PATIENCE: Duration = Duration::from_secs(60);

/// A running feet and everything it has written to its terminal.
pub struct Feet {
    /// None once the terminal feet runs in has been closed.
    pty: Option<Pty>,
    child: Child,
    pub output: Vec<u8>,
}

impl Feet {
    pub fn start(dirs: &Dirs, args: &[&str]) -> Feet {
        let mut command = Command::new(BIN);
        command.args(args);
        Feet::spawn(dirs, command)
    }

    pub fn start_with_umask(dirs: &Dirs, umask: &str, args: &[&str]) -> Feet {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", &format!("umask {umask}; exec \"$0\" \"$@\""), BIN]).args(args);
        Feet::spawn(dirs, command)
    }

    /// `feet run --session SESSION -- sh -c SCRIPT`
    pub fn script(dirs: &Dirs, session: &str, script: &str) -> Feet {
        Feet::start(dirs, &["run", "--session", session, "--", "/bin/sh", "-c", script])
    }

    fn spawn(dirs: &Dirs, mut command: Command) -> Feet {
        dirs.env(&mut command);
        let (pty, child) = Pty::spawn(command, 80, 24).unwrap();
        Feet { pty: Some(pty), child, output: Vec::new() }
    }

    fn pty(&self) -> &Pty {
        self.pty.as_ref().expect("the terminal is closed")
    }

    /// Closes the terminal feet runs in, as when its window goes away, and waits for feet to end.
    pub fn hang_up(&mut self) {
        self.pty = None;
        let end = Instant::now() + PATIENCE;
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < end, "feet did not end");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Reads for at most `wait`. False once the other side is closed.
    fn pump(&mut self, wait: Duration) -> bool {
        let mut fds = [pty::pollfd { fd: self.pty().fd(), events: pty::POLLIN, revents: 0 }];
        pty::poll(&mut fds, wait.as_millis() as i32).unwrap();
        if fds[0].revents == 0 {
            return true;
        }
        let mut buf = [0; 4096];
        match self.pty().read(&mut buf) {
            Ok(0) => false,
            Ok(n) => {
                self.output.extend_from_slice(&buf[..n]);
                true
            }
            Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
        }
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// What a terminal of this size shows after all the output so far.
    pub fn screen(&self, cols: usize, rows: usize) -> Vec<String> {
        let mut term = Term::new(cols, rows);
        term.feed(&self.output, &mut |_| {});
        term.grid().lines[..].iter().map(|r| r.text()).collect()
    }

    /// Reads output until `done` says so.
    pub fn wait_until(&mut self, mut done: impl FnMut(&Feet) -> bool) {
        let end = Instant::now() + PATIENCE;
        while !done(self) {
            if Instant::now() > end {
                let tail = &self.output[self.output.len().saturating_sub(600)..];
                let screen = self.screen(80, 24).join("\n");
                panic!("not seen. Screen:\n{screen}\nOutput ends: {:?}", String::from_utf8_lossy(tail));
            }
            if self.pty.is_none() || !self.pump(Duration::from_millis(50)) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// Like `wait_until`, for after feet has ended.
    pub fn wait_until_dead(&self, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + PATIENCE;
        while !done() {
            assert!(Instant::now() < end, "not seen after feet ended");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn pump_for(&mut self, time: Duration) {
        let end = Instant::now() + time;
        while Instant::now() < end {
            if !self.pump(Duration::from_millis(20)) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// Reads until `needle` has appeared in the output.
    pub fn wait_for(&mut self, needle: &str) {
        let end = Instant::now() + PATIENCE;
        let mut searched = 0;
        loop {
            if find(&self.output[searched..], needle.as_bytes()) {
                return;
            }
            searched = self.output.len().saturating_sub(needle.len());
            let open = self.pump(Duration::from_millis(100));
            if (!open && !find(&self.output[searched..], needle.as_bytes())) || Instant::now() > end {
                let tail = &self.output[self.output.len().saturating_sub(600)..];
                panic!("no {needle:?} in the output, which ends: {:?}", String::from_utf8_lossy(tail));
            }
        }
    }

    pub fn send(&mut self, bytes: &[u8]) {
        assert_eq!(self.pty().write(bytes).unwrap(), bytes.len());
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.pty().resize(cols, rows).unwrap();
        // TIOCSWINSZ on the master signals the foreground group of the pty, which feet is.
    }

    /// Reads until feet has ended by itself.
    pub fn wait_exit(&mut self) -> ExitStatus {
        let end = Instant::now() + PATIENCE;
        while self.pump(Duration::from_millis(100)) {
            assert!(Instant::now() < end, "feet did not end");
        }
        self.child.wait().unwrap()
    }

    /// SIGKILL.
    pub fn kill(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    pub fn terminate(&mut self) -> ExitStatus {
        let status = Command::new("/bin/sh").arg("-c").arg(format!("kill -TERM {}", self.child.id())).status();
        assert!(status.unwrap().success());
        self.wait_exit()
    }
}

impl Drop for Feet {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn find(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// The lines a terminal shows for `output`: its scrollback, then its screen.
pub fn shown(output: &[u8]) -> Vec<String> {
    let mut term = Term::new(80, 24);
    let mut lines = Vec::new();
    term.feed(output, &mut |event| match event {
        Event::Row(row) => lines.push(row.text()),
        Event::Clear => {}
    });
    lines.extend(term.grid().lines.iter().map(|r| r.text()));
    lines
}

/// What a second start of `session` shows before its restored line, without the blank lines it begins with.
pub fn restored_on_next_start(dirs: &Dirs, session: &str) -> Vec<String> {
    let mut feet = Feet::start(dirs, &["run", "--session", session, "--", "/bin/sh", "-c", ":"]);
    assert!(feet.wait_exit().success());
    let lines = shown(&feet.output);
    let marker = lines.iter().position(|l| l.starts_with("── restored ")).expect("no restored line");
    lines[..marker].iter().skip_while(|l| l.is_empty()).cloned().collect()
}

/// Every saved row as text, one per row that scrolled off or is on the saved screen, whatever the compaction.
pub fn logical_rows(saved: &Saved) -> Vec<String> {
    let history = saved.history.iter().flat_map(|r| std::iter::repeat_n(r.row().text(), r.count as usize));
    history.chain(saved.screen.iter().map(|r| r.text())).collect()
}

/// Panics unless `got` is `want` cut off somewhere, where the last line may be cut off itself.
pub fn assert_unbroken_prefix(got: &[String], want: &[String]) {
    assert!(got.len() <= want.len(), "{} lines restored, {} printed", got.len(), want.len());
    for (i, line) in got.iter().enumerate() {
        let partial = i + 1 == got.len() && want[i].starts_with(line);
        assert!(*line == want[i] || partial, "line {i} is {line:?}, not {:?}", want[i]);
    }
}

pub fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return found };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.push(path);
        }
    }
    found
}

/// The files under `dir` whose bytes contain `needle`. A file renamed away while looking is skipped.
pub fn files_containing(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let holds = |p: &PathBuf| std::fs::read(p).is_ok_and(|bytes| find(&bytes, needle.as_bytes()));
    files(dir).into_iter().filter(holds).collect()
}

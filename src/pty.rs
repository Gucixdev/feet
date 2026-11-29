//! The system calls: pseudo-terminals, the child process, the terminal outside, signals, the clock, and who is
//! at the other end of a socket.
//! All `unsafe` in feet is in this file.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

pub use libc::{pollfd, POLLERR, POLLHUP, POLLIN, POLLOUT};

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// The master side of a pseudo-terminal. It does not block.
pub struct Pty {
    master: File,
}

fn window(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 }
}

impl Pty {
    /// Starts `command` on a new pseudo-terminal, as the leader of a session that has it as its terminal.
    pub fn spawn(mut command: Command, cols: u16, rows: u16) -> io::Result<(Pty, Child)> {
        let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
        // SAFETY: posix_openpt takes flags and no pointers.
        let fd = check(unsafe { libc::posix_openpt(flags) })?;
        // SAFETY: fd was just opened and nothing else owns it.
        let master = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let mut name = [0 as libc::c_char; 128];
        // SAFETY: fd is an open pty master; ptsname_r writes at most name.len() bytes into name.
        unsafe {
            check(libc::grantpt(fd))?;
            check(libc::unlockpt(fd))?;
            let error = libc::ptsname_r(fd, name.as_mut_ptr(), name.len());
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error));
            }
        }
        let path: Vec<u8> = name.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
        let path = PathBuf::from(<std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(path));
        // std opens with O_CLOEXEC, so the child keeps only the three copies made below.
        let slave = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY).open(path)?;
        let pty = Pty { master };
        pty.resize(cols, rows)?;
        set_nonblocking(fd)?;
        command.stdin(Stdio::from(slave.try_clone()?));
        command.stdout(Stdio::from(slave.try_clone()?));
        command.stderr(Stdio::from(slave));
        // SAFETY: between fork and exec the closure makes only async-signal-safe calls (setsid, ioctl, signal),
        // allocates nothing and takes no lock.
        unsafe {
            command.pre_exec(|| {
                check(libc::setsid())?;
                check(libc::ioctl(0, libc::TIOCSCTTY, 0))?;
                for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGPIPE] {
                    libc::signal(signal, libc::SIG_DFL);
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        // `command` is dropped here and with it this process's handles on the slave.
        Ok((pty, child))
    }

    pub fn fd(&self) -> RawFd {
        self.master.as_raw_fd()
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.master).read(buf)
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        (&self.master).write(buf)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let size = window(cols, rows);
        // SAFETY: TIOCSWINSZ reads one winsize through the pointer, which is valid for the whole call.
        check(unsafe { libc::ioctl(self.fd(), libc::TIOCSWINSZ, &size) }).map(drop)
    }

    /// The directory of the leader of the foreground process group, if it can be read. It cannot when there is
    /// no such process any more or it belongs to another user.
    pub fn foreground_dir(&self) -> Option<PathBuf> {
        // SAFETY: tcgetpgrp takes a file descriptor and no pointers.
        let group = unsafe { libc::tcgetpgrp(self.fd()) };
        if group <= 0 {
            return None;
        }
        std::fs::read_link(format!("/proc/{group}/cwd")).ok()
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: F_GETFL and F_SETFL pass integers only.
    unsafe {
        let flags = check(libc::fcntl(fd, libc::F_GETFL))?;
        check(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK))?;
    }
    Ok(())
}

/// Columns and rows of the terminal on `fd`, or None when it is not a terminal or reports no size.
pub fn terminal_size(fd: RawFd) -> Option<(u16, u16)> {
    let mut size = window(0, 0);
    // SAFETY: TIOCGWINSZ writes one winsize through the pointer, which is valid for the whole call.
    let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == 0;
    (ok && size.ws_col > 0 && size.ws_row > 0).then_some((size.ws_col, size.ws_row))
}

/// The terminal on a descriptor in raw mode; dropping this puts the old settings back.
pub struct RawMode {
    fd: RawFd,
    before: libc::termios,
}

impl RawMode {
    pub fn enable(fd: RawFd) -> io::Result<RawMode> {
        // SAFETY: termios is a plain C struct of integers, for which all zeros is a valid value.
        let mut before: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: tcgetattr writes one termios through a valid pointer.
        check(unsafe { libc::tcgetattr(fd, &mut before) })?;
        let mut raw = before;
        // SAFETY: both calls work on the one termios behind a valid pointer.
        check(unsafe {
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(fd, libc::TCSANOW, &raw)
        })?;
        Ok(RawMode { fd, before })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // SAFETY: tcsetattr only reads the termios behind the pointer. A failure cannot be handled here.
        unsafe { libc::tcsetattr(self.fd, libc::TCSADRAIN, &self.before) };
    }
}

/// poll(2). An interrupted wait returns as if nothing was ready.
pub fn poll(fds: &mut [pollfd], timeout_ms: i32) -> io::Result<()> {
    // SAFETY: the pointer and the length come from one slice, borrowed mutably for the whole call.
    match check(unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) }) {
        Err(e) if e.kind() == io::ErrorKind::Interrupted => {
            fds.iter_mut().for_each(|f| f.revents = 0);
            Ok(())
        }
        other => other.map(drop),
    }
}

static RESIZED: AtomicBool = AtomicBool::new(false);
static TOLD_TO_END: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(signal: libc::c_int) {
    if signal == libc::SIGWINCH {
        RESIZED.store(true, Ordering::Relaxed);
    } else {
        TOLD_TO_END.store(true, Ordering::Relaxed);
    }
}

/// Notes SIGWINCH, SIGHUP, SIGINT and SIGTERM for `resized` and `told_to_end`.
pub fn catch_signals() -> io::Result<()> {
    for signal in [libc::SIGWINCH, libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
        // SAFETY: sigaction is a plain C struct for which zeros mean no flags and an empty mask. The handler only
        // stores to atomics, which is async-signal-safe.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            check(libc::sigaction(signal, &action, std::ptr::null_mut()))?;
        }
    }
    Ok(())
}

/// Whether the terminal outside changed size since the last call.
pub fn resized() -> bool {
    RESIZED.swap(false, Ordering::Relaxed)
}

pub fn told_to_end() -> bool {
    TOLD_TO_END.load(Ordering::Relaxed)
}

/// The user this process runs as.
pub fn uid() -> u32 {
    // SAFETY: geteuid takes nothing and cannot fail.
    unsafe { libc::geteuid() }
}

/// The user at the other end of a Unix socket, as the kernel saw it when the connection was made.
pub fn peer_uid(socket: &impl AsRawFd) -> io::Result<u32> {
    let mut who = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED writes at most `len` bytes, one ucred, through the pointer; both pointers are valid for
    // the whole call.
    check(unsafe {
        let value = std::ptr::from_mut(&mut who).cast();
        libc::getsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, value, &mut len)
    })?;
    Ok(who.uid)
}

/// Leaves the session and with it the terminal this process was started from: what happens to that terminal
/// no longer reaches it. A process that leads a group already stays where it is.
pub fn leave_terminal() {
    // SAFETY: setsid takes nothing; its one failure changes nothing.
    unsafe { libc::setsid() };
}

/// Lets go of what this process was started with: /dev/null takes the place of standard input and output, and
/// `log` that of standard error.
pub fn detach_stdio(log: &File) -> io::Result<()> {
    let null = OpenOptions::new().read(true).write(true).open("/dev/null")?;
    for (fd, to) in [(0, &null), (1, &null), (2, log)] {
        // SAFETY: both arguments are descriptors; dup2 replaces `fd` in one step and takes no pointers.
        check(unsafe { libc::dup2(to.as_raw_fd(), fd) })?;
    }
    Ok(())
}

/// The local time as `YYYY-MM-DD HH:MM`.
pub fn local_time() -> String {
    // SAFETY: time accepts a null pointer. tm is a plain C struct (its one pointer may be null), and localtime_r
    // writes only through the two pointers given, both valid for the call.
    let tm = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    };
    let (year, month) = (tm.tm_year + 1900, tm.tm_mon + 1);
    format!("{year:04}-{month:02}-{:02} {:02}:{:02}", tm.tm_mday, tm.tm_hour, tm.tm_min)
}

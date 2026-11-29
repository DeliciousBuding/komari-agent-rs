// terminal/unix.rs — Unix PTY stub via raw POSIX FFI (posix_openpt / fork / execvp).
//
// References:
//   - komari-agent-go/terminal/terminal_unix.go (creack/pty model)
//   - docs/architecture.md (permissions and resource boundaries)
//
// Builds only on `#[cfg(target_family = "unix")]` when `feature = "terminal"`.

use std::ffi::{CStr, CString};
use std::io;
use std::os::raw::{c_char, c_int, c_ulong, c_void};
use std::os::unix::io::RawFd;

use super::{Terminal, TerminalErr};

// ── Constants ───────────────────────────────────────────────────────────────

/// `TIOCSWINSZ` ioctl request code (Linux vs macOS/FreeBSD).
#[cfg(target_os = "linux")]
const TIOCSWINSZ: c_ulong = 0x5414;
#[cfg(not(target_os = "linux"))]
const TIOCSWINSZ: c_ulong = 0x8008_7467; // macOS / FreeBSD

/// `WNOHANG` for waitpid — return immediately if child has not exited.
const WNOHANG: c_int = 1;
const SIGHUP: c_int = 1;
const SIGKILL: c_int = 9;

const O_RDWR: c_int = 0o2;
#[cfg(target_os = "linux")]
const O_NOCTTY: c_int = 0o100;
#[cfg(not(target_os = "linux"))]
const O_NOCTTY: c_int = 0x20000; // macOS / FreeBSD

/// `fcntl` command: get file status flags.
const F_GETFL: c_int = 3;
/// `fcntl` command: set file status flags.
#[cfg(target_os = "linux")]
const F_SETFL: c_int = 4;
#[cfg(not(target_os = "linux"))]
const F_SETFL: c_int = 4;
/// File status flag: non-blocking I/O.
#[cfg(target_os = "linux")]
const O_NONBLOCK: c_int = 0o4000;
#[cfg(not(target_os = "linux"))]
const O_NONBLOCK: c_int = 0x0004; // macOS / FreeBSD

#[repr(C)]
struct Winsize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

// ── FFI ─────────────────────────────────────────────────────────────────────
//
// We use #[link_name] for POSIX functions whose names would collide with
// the Terminal trait methods (read / write / close / open).

unsafe extern "C" {
    fn posix_openpt(flags: c_int) -> c_int;
    fn grantpt(fd: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    /// Returns a pointer to a static buffer (not thread-safe — we are ST).
    fn ptsname(fd: c_int) -> *mut c_char;
    fn fork() -> c_int;
    fn setsid() -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, arg: *mut Winsize) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn execvp(file: *const c_char, argv: *const *const c_char) -> c_int;
    fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
    fn _exit(status: c_int) -> !;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;

    #[link_name = "read"]
    fn sys_read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    #[link_name = "write"]
    fn sys_write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    #[link_name = "close"]
    fn sys_close(fd: c_int) -> c_int;
    #[link_name = "open"]
    fn sys_open(pathname: *const c_char, flags: c_int, ...) -> c_int;
}

// ── UnixTerminal ────────────────────────────────────────────────────────────

/// A Unix pseudo-terminal wrapping a child shell process.
///
/// Created via [`UnixTerminal::spawn`], which forks a child, opens the PTY
/// slave, and execs the requested shell.  I/O is routed through the PTY
/// master file descriptor.
pub struct UnixTerminal {
    /// PTY master file descriptor (-1 after close).
    pty_fd: RawFd,
    /// PID of the child shell process (0 after reap).
    child_pid: c_int,
}

impl UnixTerminal {
    /// `EAGAIN` errno value (resource temporarily unavailable).
    #[cfg(target_os = "linux")]
    const EAGAIN: c_int = 11;
    #[cfg(not(target_os = "linux"))]
    const EAGAIN: c_int = 35; // macOS / FreeBSD

    /// `EWOULDBLOCK` errno value.  On Linux it equals `EAGAIN`; on BSDs it
    /// is a distinct value (same as EAGAIN in practice on macOS).
    #[cfg(target_os = "linux")]
    const EWOULDBLOCK: c_int = 11;
    #[cfg(not(target_os = "linux"))]
    const EWOULDBLOCK: c_int = 35;

    /// Spawn a new Unix PTY with the given shell.
    ///
    /// On success returns a fully-initialised `UnixTerminal` ready for
    /// bidirectional I/O.  The child process is already running.
    pub fn spawn(shell: &str) -> Result<Self, TerminalErr> {
        // ── 1. Open PTY master ──────────────────────────────────────────
        let pty_fd = unsafe { posix_openpt(O_RDWR | O_NOCTTY) };
        if pty_fd < 0 {
            return Err(TerminalErr::PtyOpen("posix_openpt"));
        }

        // Set the master fd non-blocking so a single-threaded agent can poll
        // both the WebSocket and the PTY without one blocking the other.
        // Failure to set non-blocking is non-fatal (degrades to blocking).
        unsafe {
            let flags = fcntl(pty_fd, F_GETFL, 0);
            if flags >= 0 {
                fcntl(pty_fd, F_SETFL, flags | O_NONBLOCK);
            }
        }

        // ── 2. Grant / unlock the slave ─────────────────────────────────
        if unsafe { grantpt(pty_fd) } < 0 {
            unsafe { sys_close(pty_fd) };
            return Err(TerminalErr::PtyOpen("grantpt"));
        }
        if unsafe { unlockpt(pty_fd) } < 0 {
            unsafe { sys_close(pty_fd) };
            return Err(TerminalErr::PtyOpen("unlockpt"));
        }

        // ── 3. Resolve slave device name ────────────────────────────────
        let slave_ptr = unsafe { ptsname(pty_fd) };
        if slave_ptr.is_null() {
            unsafe { sys_close(pty_fd) };
            return Err(TerminalErr::PtyOpen("ptsname returned null"));
        }
        let slave_name = unsafe { CStr::from_ptr(slave_ptr) };

        // ── 4. Set initial window size (80×24) ──────────────────────────
        let ws = Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            ioctl(pty_fd, TIOCSWINSZ, &ws as *const Winsize as *mut Winsize);
        }

        // ── 5. Fork ─────────────────────────────────────────────────────
        let shell_c =
            CString::new(shell).map_err(|_| TerminalErr::Exec("shell path contains NUL byte"))?;
        let shell_ptr = shell_c.as_ptr();
        let argv: [*const c_char; 2] = [shell_ptr, std::ptr::null()];

        let pid = unsafe { fork() };
        if pid < 0 {
            unsafe { sys_close(pty_fd) };
            return Err(TerminalErr::Fork("fork() returned -1"));
        }

        if pid == 0 {
            // ── CHILD ───────────────────────────────────────────────────
            unsafe {
                setsid();
                let slave_fd = sys_open(slave_name.as_ptr(), O_RDWR);
                if slave_fd >= 0 {
                    dup2(slave_fd, 0); // stdin
                    dup2(slave_fd, 1); // stdout
                    dup2(slave_fd, 2); // stderr
                    if slave_fd > 2 {
                        sys_close(slave_fd);
                    }
                }
                sys_close(pty_fd); // child doesn't need the master
                execvp(shell_ptr, argv.as_ptr());
                _exit(127);
            }
        }

        // ── PARENT ──────────────────────────────────────────────────────
        Ok(UnixTerminal {
            pty_fd,
            child_pid: pid,
        })
    }
}

impl Terminal for UnixTerminal {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, TerminalErr> {
        if self.pty_fd < 0 {
            return Err(TerminalErr::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                "PTY already closed",
            )));
        }
        let n = unsafe { sys_read(self.pty_fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            // EAGAIN / EWOULDBLOCK on a non-blocking PTY → no output this poll.
            if matches!(
                err.raw_os_error(),
                Some(libc_eagain) if libc_eagain == Self::EAGAIN || libc_eagain == Self::EWOULDBLOCK
            ) {
                return Err(TerminalErr::Io(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "PTY read would block",
                )));
            }
            Err(TerminalErr::Io(err))
        } else {
            Ok(n as usize)
        }
    }

    fn write(&mut self, data: &[u8]) -> Result<usize, TerminalErr> {
        if self.pty_fd < 0 {
            return Err(TerminalErr::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                "PTY already closed",
            )));
        }
        let n = unsafe { sys_write(self.pty_fd, data.as_ptr().cast::<c_void>(), data.len()) };
        if n < 0 {
            Err(TerminalErr::Io(io::Error::last_os_error()))
        } else {
            Ok(n as usize)
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalErr> {
        if self.pty_fd < 0 {
            return Err(TerminalErr::Resize("PTY already closed"));
        }
        let ws = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let ret = unsafe {
            ioctl(
                self.pty_fd,
                TIOCSWINSZ,
                &ws as *const Winsize as *mut Winsize,
            )
        };
        if ret < 0 {
            Err(TerminalErr::Resize("ioctl TIOCSWINSZ failed"))
        } else {
            Ok(())
        }
    }

    fn close(&mut self) -> Result<(), TerminalErr> {
        if self.pty_fd >= 0 {
            unsafe {
                sys_close(self.pty_fd);
            }
            self.pty_fd = -1;
        }
        if self.child_pid <= 0 {
            return Ok(());
        }
        let pid = self.child_pid;
        let mut status: c_int = 0;

        // First check if closing the PTY master already caused the shell to exit.
        let mut reaped = unsafe { waitpid(pid, &mut status, WNOHANG) };
        if reaped == 0 {
            // Send SIGHUP to the child's process group (setsid() made pid the leader).
            unsafe {
                kill(-pid, SIGHUP);
                kill(pid, SIGHUP);
            }
            for _ in 0..20 {
                std::thread::sleep(std::time::Duration::from_millis(10));
                reaped = unsafe { waitpid(pid, &mut status, WNOHANG) };
                if reaped != 0 {
                    break;
                }
            }
        }
        if reaped == 0 {
            // Escalate to SIGKILL so a wedged shell cannot remain as a zombie.
            unsafe {
                kill(-pid, SIGKILL);
                kill(pid, SIGKILL);
            }
            for _ in 0..50 {
                std::thread::sleep(std::time::Duration::from_millis(10));
                reaped = unsafe { waitpid(pid, &mut status, WNOHANG) };
                if reaped != 0 {
                    break;
                }
            }
        }
        // Only clear child_pid once reaped (or ECHILD / error indicates gone).
        if reaped != 0 {
            self.child_pid = 0;
        }
        Ok(())
    }
}

impl Drop for UnixTerminal {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

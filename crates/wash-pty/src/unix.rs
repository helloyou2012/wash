//! Unix pseudo-terminal backend (`openpty` + `setsid`/`TIOCSCTTY`).
//!
//! Layout:
//!
//! * the **master** fd is shared between the reader thread (output) and the
//!   session's `write`/`resize`/`kill` methods, so input and output are
//!   serviced concurrently by construction;
//! * a **waiter** thread reaps the root child, records its exit status, and
//!   kills any surviving members of the child's process group so the slave
//!   side closes and the reader reaches EOF;
//! * the **reader** thread polls the master (bounded wait so shutdown is
//!   observable), drains output into the event hub, and — only after EOF —
//!   waits for the recorded exit status and emits `Exited`.
//!
//! Because `Exited` is emitted by the reader after EOF, every byte produced
//! before termination is delivered before `Exited`.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use nix::pty::{openpty, Winsize};
use parking_lot::{Condvar, Mutex};

use crate::config::PtyConfig;
use crate::error::PtyError;
use crate::event::Emitter;

/// macOS's `openpty(3)` is not thread-safe (it races on the internal
/// `ptsname` buffer and fails intermittently with a bogus errno when called
/// concurrently). Serializing allocation is cheap and makes concurrent
/// `PtySession::spawn` calls reliable on every Unix.
static OPENPTY_LOCK: Mutex<()> = Mutex::new(());

/// How long the reader waits between checks of the shutdown flag.
const POLL_TIMEOUT_MS: libc::c_int = 50;
/// Number of consecutive idle polls allowed after shutdown before the reader
/// gives up waiting for EOF (protects `Drop` from a process outside the
/// session's process group holding the slave open).
const SHUTDOWN_IDLE_LIMIT: u32 = 4;

/// Shared handle to the PTY master.
struct Master {
    fd: OwnedFd,
}

impl Master {
    fn raw(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// Exit status recorded by the waiter thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitStatus {
    Pending,
    Done(Option<i32>),
}

struct ExitState {
    status: Mutex<WaitStatus>,
    cv: Condvar,
}

impl ExitState {
    fn new() -> Self {
        Self {
            status: Mutex::new(WaitStatus::Pending),
            cv: Condvar::new(),
        }
    }

    fn set(&self, code: Option<i32>) {
        let mut guard = self.status.lock();
        if matches!(*guard, WaitStatus::Pending) {
            *guard = WaitStatus::Done(code);
            self.cv.notify_all();
        }
    }

    fn get(&self) -> Option<Option<i32>> {
        match *self.status.lock() {
            WaitStatus::Pending => None,
            WaitStatus::Done(code) => Some(code),
        }
    }

    /// Wait up to `timeout` for the status to be recorded.
    fn wait_for(&self, timeout: Duration) -> Option<Option<i32>> {
        let mut guard = self.status.lock();
        match *guard {
            WaitStatus::Pending => {}
            WaitStatus::Done(code) => return Some(code),
        }
        let _ = self.cv.wait_for(&mut guard, timeout);
        match *guard {
            WaitStatus::Pending => None,
            WaitStatus::Done(code) => Some(code),
        }
    }
}

pub(crate) struct Platform {
    master: Arc<Master>,
    pid: u32,
    emitter: Arc<Emitter>,
    shutdown: Arc<AtomicBool>,
    write_lock: Mutex<()>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Platform {
    pub(crate) fn spawn(config: PtyConfig, emitter: Arc<Emitter>) -> Result<Self, PtyError> {
        let config = config.normalized();
        let winsize = Winsize {
            ws_col: config.cols,
            ws_row: config.rows,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = {
            let _guard = OPENPTY_LOCK.lock();
            openpty(Some(&winsize), None)
                .map_err(|e| PtyError::new(format!("openpty failed: {}", e)))?
        };
        let master = Arc::new(Master { fd: pty.master });

        let mut cmd = Command::new(&config.program);
        cmd.args(&config.args);
        if let Some(cwd) = &config.cwd {
            cmd.current_dir(cwd);
        }
        if let Some(env) = &config.env {
            cmd.env_clear();
            cmd.envs(env.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())));
        }

        // Three independent handles on the slave for stdin/stdout/stderr.
        let slave_in = pty
            .slave
            .try_clone()
            .map_err(|e| PtyError::new(format!("failed to duplicate pty slave: {}", e)))?;
        let slave_out = pty
            .slave
            .try_clone()
            .map_err(|e| PtyError::new(format!("failed to duplicate pty slave: {}", e)))?;
        cmd.stdin(Stdio::from(slave_in));
        cmd.stdout(Stdio::from(slave_out));
        cmd.stderr(Stdio::from(pty.slave));

        // SAFETY: the closure runs in the forked child before exec and only
        // calls async-signal-safe libc functions.
        unsafe {
            cmd.pre_exec(|| {
                // New session: the child becomes session leader and process
                // group leader, with pid == pgid == sid.
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                // Acquire the slave (now fd 0) as the controlling terminal.
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    // If another controlling terminal is somehow already
                    // attached, fail loudly rather than running untethered.
                    return Err(io::Error::last_os_error());
                }
                // Reset dispositions that the parent may have ignored or
                // changed. Ignored signals survive exec, so make sure the
                // terminal's child starts from defaults.
                for sig in [
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTSTP,
                    libc::SIGTTIN,
                    libc::SIGTTOU,
                    libc::SIGPIPE,
                    libc::SIGCHLD,
                ] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                Ok(())
            });
        }

        let mut child = cmd.spawn().map_err(|e| {
            PtyError::new(format!(
                "failed to spawn '{}': {}",
                config.program.to_string_lossy(),
                e
            ))
        })?;
        let pid = child.id();

        let exit_state = Arc::new(ExitState::new());
        let shutdown = Arc::new(AtomicBool::new(false));

        // Waiter thread: reap the root process and clean up descendants.
        let wait_exit = exit_state.clone();
        let wait_emitter = emitter.clone();
        let waiter = thread::Builder::new()
            .name("wash-pty-waiter".into())
            .spawn(move || {
                let status = child.wait();
                let code = match status {
                    Ok(s) => s.code(),
                    Err(_) => None,
                };
                // The root process is gone: terminate whatever remains in its
                // process group (background jobs, grandchildren) so the
                // session lifetime is bounded by the root process and the
                // slave side of the PTY is released.
                kill_process_group(pid);
                wait_exit.set(code);
                wait_emitter.mark_exited();
            })
            .map_err(|e| {
                // Failed to start the reaper: do not leak the child.
                let _ = kill_process_group_raw(pid);
                PtyError::new(format!("failed to start waiter thread: {}", e))
            })?;

        // Reader thread: continuously drain master output.
        let read_master = master.clone();
        let read_emitter = emitter.clone();
        let read_exit = exit_state.clone();
        let read_shutdown = shutdown.clone();
        let reader = match thread::Builder::new()
            .name("wash-pty-reader".into())
            .spawn(move || {
                reader_loop(read_master, read_emitter, read_exit, read_shutdown);
            }) {
            Ok(handle) => handle,
            Err(e) => {
                // Kill the child; the waiter will finish on its own.
                let _ = kill_process_group(pid);
                let _ = waiter.join();
                return Err(PtyError::new(format!(
                    "failed to start reader thread: {}",
                    e
                )));
            }
        };

        Ok(Self {
            master,
            pid,
            emitter,
            shutdown,
            write_lock: Mutex::new(()),
            threads: Mutex::new(vec![reader, waiter]),
        })
    }

    pub(crate) fn write(&self, bytes: &[u8]) -> Result<(), PtyError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let _guard = self.write_lock.lock();
        let fd = self.master.raw();
        let mut offset = 0usize;
        while offset < bytes.len() {
            let remaining = &bytes[offset..];
            let n = unsafe {
                libc::write(
                    fd,
                    remaining.as_ptr() as *const libc::c_void,
                    remaining.len(),
                )
            };
            if n > 0 {
                offset += n as usize;
                continue;
            }
            if n == 0 {
                return Err(PtyError::new("write to pty returned zero bytes"));
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                // A blocking fd should not return EAGAIN, but stay robust if
                // the fd was made non-blocking externally.
                Some(libc::EAGAIN) => {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                _ => return Err(PtyError::new(format!("failed to write to pty: {}", err))),
            }
        }
        Ok(())
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        let ws = Winsize {
            ws_col: cols.max(1),
            ws_row: rows.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe { libc::ioctl(self.master.raw(), libc::TIOCSWINSZ, &ws) };
        if rc == -1 {
            return Err(PtyError::new(format!(
                "failed to resize pty: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    pub(crate) fn kill(&self) -> Result<(), PtyError> {
        self.shutdown.store(true, Ordering::Release);
        if self.emitter.is_exited() {
            // The waiter has already reaped the root process and killed its
            // process group; do not signal a possibly-recycled pid.
            return Ok(());
        }
        let rc = unsafe { libc::kill(-(self.pid as i32), libc::SIGKILL) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            // Process group is gone; try the root pid directly (covers a child
            // that changed its process group) and treat "already gone" as ok.
            let rc2 = unsafe { libc::kill(self.pid as i32, libc::SIGKILL) };
            if rc2 == 0 {
                return Ok(());
            }
            let err2 = io::Error::last_os_error();
            if err2.raw_os_error() == Some(libc::ESRCH) || self.emitter.is_exited() {
                return Ok(());
            }
            return Err(PtyError::new(format!(
                "failed to kill pty process: {}",
                err2
            )));
        }
        Err(PtyError::new(format!(
            "failed to kill pty process group: {}",
            err
        )))
    }

    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    /// Best-effort termination invoked from `Drop` of the session handle.
    pub(crate) fn terminate(&self) {
        let _ = self.kill();
    }
}

impl Drop for Platform {
    fn drop(&mut self) {
        // Make sure the child is gone and the reader is not polling forever.
        self.shutdown.store(true, Ordering::Release);
        if !self.emitter.is_exited() {
            let _ = kill_process_group_raw(self.pid);
        }
        let handles = std::mem::take(&mut *self.threads.lock());
        for handle in handles {
            let _ = handle.join();
        }
    }
}

fn kill_process_group(pid: u32) {
    let _ = kill_process_group_raw(pid);
}

fn kill_process_group_raw(pid: u32) -> bool {
    // Child called setsid(), so its pgid equals its pid.
    let pg_rc = unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    let pid_rc = unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    pg_rc == 0 || pid_rc == 0
}

fn reader_loop(
    master: Arc<Master>,
    emitter: Arc<Emitter>,
    exit_state: Arc<ExitState>,
    shutdown: Arc<AtomicBool>,
) {
    let fd = master.raw();
    let mut buf = vec![0u8; 16 * 1024];
    let mut shutdown_idle = 0u32;

    'read: loop {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, POLL_TIMEOUT_MS) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if rc == 0 {
            if shutdown.load(Ordering::Acquire) {
                shutdown_idle += 1;
                if shutdown_idle >= SHUTDOWN_IDLE_LIMIT {
                    break;
                }
            }
            continue;
        }
        shutdown_idle = 0;

        if pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            // Drain all currently available bytes before polling again.
            loop {
                let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                if n > 0 {
                    emitter.data(buf[..n as usize].to_vec());
                    continue;
                }
                if n == 0 {
                    // EOF: slave side fully closed.
                    break 'read;
                }
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::EINTR) => continue,
                    Some(libc::EAGAIN) => break, // nothing more right now
                    // EIO on the master means the slave was closed.
                    Some(libc::EIO) => break 'read,
                    _ => break 'read,
                }
            }
            // If the peer hung up and no data was pending, the read above
            // returned 0/EIO and we already jumped to 'read's end. A POLLHUP
            // with no POLLIN may still leave data buffered; the inner loop
            // handled that. Fall through to poll again.
        } else if pfd.revents & libc::POLLNVAL != 0 {
            break;
        }
    }

    // Wait for the waiter thread to record the exit status. If the session
    // was torn down without a status arriving, do not block forever.
    let code = loop {
        if let Some(code) = exit_state.get() {
            break code;
        }
        if shutdown.load(Ordering::Acquire) {
            match exit_state.wait_for(Duration::from_millis(500)) {
                Some(code) => break code,
                None => break None,
            }
        }
        let _ = exit_state.wait_for(Duration::from_millis(50));
    };

    emitter.exited(code);
}

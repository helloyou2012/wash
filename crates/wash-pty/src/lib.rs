//! `wash-pty` — pseudo-terminal sessions for wash.
//!
//! This is Layer 3 of the architecture: it turns a child process into a
//! terminal-backed session whose output is continuously drained on a
//! dedicated reader thread and delivered to subscribers as [`PtyEvent`]s.
//!
//! * **Windows**: native ConPTY (`CreatePseudoConsole` / `ResizePseudoConsole`
//!   / `ClosePseudoConsole`) with `CreateProcessW` +
//!   `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` and a Job Object so descendants die
//!   with the session. No wrapper crates.
//! * **Unix**: `openpty(3)` + `setsid()` + `TIOCSCTTY`. The child is a session
//!   and process-group leader; input and output are serviced concurrently by
//!   separate threads, and the whole process group is killed when the root
//!   process exits or the session is dropped.
//!
//! # Event delivery
//!
//! Every subscriber created with [`PtySession::subscribe`] receives every
//! event emitted from that moment on; the primary subscription returned by
//! [`PtySession::take_receiver`] is created before the child starts and
//! therefore sees output from the very first byte. Events are ordered:
//! all `Data` chunks precede the single terminal `Exited` event.
//!
//! # Example
//!
//! ```no_run
//! use wash_pty::{PtyConfig, PtyEvent, PtySession};
//! use std::time::Duration;
//!
//! let mut session = PtySession::spawn(
//!     PtyConfig::new("/bin/sh").args(["-c", "echo hello"]),
//! )
//! .expect("spawn pty");
//! let rx = session.take_receiver();
//! while let Ok(ev) = rx.recv_timeout(Duration::from_secs(5)) {
//!     match ev {
//!         PtyEvent::Data(bytes) => print!("{}", String::from_utf8_lossy(&bytes)),
//!         PtyEvent::Exited { code } => {
//!             eprintln!("exited: {:?}", code);
//!             break;
//!         }
//!     }
//! }
//! ```

mod config;
mod error;
mod event;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

pub use config::{PtyConfig, PtyEvent, Waker};
pub use error::PtyError;

use std::sync::Arc;

use crossbeam_channel::Receiver;

use event::Emitter;

struct Inner {
    platform: platform::Platform,
    emitter: Arc<Emitter>,
}

/// A running pseudo-terminal session.
///
/// Dropping the session kills the root process and its descendants and
/// releases all handles; the background threads finish promptly.
pub struct PtySession {
    inner: Arc<Inner>,
}

impl PtySession {
    /// Start `config.program` behind a new pseudo-terminal of the requested
    /// size. The reader thread begins draining output before this returns, so
    /// the child cannot block on a full output pipe even if the caller has not
    /// yet started consuming events.
    pub fn spawn(config: PtyConfig) -> Result<Self, PtyError> {
        let config = config.normalized();
        // The primary subscription is registered before any thread starts,
        // guaranteeing that no early output is lost.
        let emitter = Emitter::new(config.waker.clone());
        let platform = platform::Platform::spawn(config, emitter.clone())?;
        Ok(Self {
            inner: Arc::new(Inner { platform, emitter }),
        })
    }

    /// Take the primary event receiver that existed before the child started.
    /// The first call returns that receiver; later calls fall back to a fresh
    /// subscription. If the primary receiver was never taken, all buffered
    /// events are still available from it.
    pub fn take_receiver(&mut self) -> Receiver<PtyEvent> {
        match self.inner.emitter.take_primary() {
            Some(rx) => rx,
            None => self.inner.emitter.subscribe(),
        }
    }

    /// Create an additional subscriber. It receives all events emitted from
    /// now on (and `Exited` immediately if the session has already ended).
    pub fn subscribe(&self) -> Receiver<PtyEvent> {
        self.inner.emitter.subscribe()
    }

    /// Write bytes to the terminal's input (the child's stdin). Blocks until
    /// all bytes have been queued. Safe to call from any thread; calls are
    /// serialized so chunks from concurrent writers never interleave.
    pub fn write(&self, bytes: &[u8]) -> Result<(), PtyError> {
        self.inner.platform.write(bytes)
    }

    /// Resize the pseudo-terminal and notify the child (`SIGWINCH` on Unix,
    /// `ResizePseudoConsole` on Windows). Zero dimensions are clamped to 1.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        self.inner.platform.resize(cols.max(1), rows.max(1))
    }

    /// Terminate the root process and all descendants. Idempotent; returns
    /// `Ok(())` if the processes are already gone.
    pub fn kill(&self) -> Result<(), PtyError> {
        self.inner.platform.kill()
    }

    /// Process id of the root child.
    pub fn pid(&self) -> u32 {
        self.inner.platform.pid()
    }

    /// True once the root process has been reaped.
    pub fn is_exited(&self) -> bool {
        self.inner.emitter.is_exited()
    }
}

impl std::fmt::Debug for PtySession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtySession")
            .field("pid", &self.pid())
            .field("exited", &self.is_exited())
            .finish()
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // Kill eagerly here: the Inner value is dropped only after the
        // background threads release their references, and we must not rely
        // on the child having exited by itself.
        self.inner.platform.terminate();
    }
}

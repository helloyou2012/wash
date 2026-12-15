//! Fan-out event hub shared by the backend threads and every subscriber.
//!
//! `crossbeam_channel` receivers created from one sender compete for
//! messages. Subscribers of a terminal must each see *every* event, so the
//! hub owns one sender per subscriber and clones the event into each queue.
//! The primary subscription is created before any backend thread starts, so
//! a receiver obtained with `take_receiver()` can never miss early output.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::Mutex;

use crate::config::{PtyEvent, Waker};

pub(crate) struct Emitter {
    senders: Mutex<Vec<Sender<PtyEvent>>>,
    primary: Mutex<Option<Receiver<PtyEvent>>>,
    /// Last exit code, stored when `Exited` is emitted so late subscribers
    /// can still observe termination.
    exit_code: Mutex<Option<Option<i32>>>,
    waker: Option<Waker>,
    exited: AtomicBool,
    exit_sent: AtomicBool,
}

impl Emitter {
    /// Create the emitter together with its primary subscription.
    pub(crate) fn new(waker: Option<Waker>) -> Arc<Self> {
        let (tx, rx) = unbounded();
        Arc::new(Self {
            senders: Mutex::new(vec![tx]),
            primary: Mutex::new(Some(rx)),
            exit_code: Mutex::new(None),
            waker,
            exited: AtomicBool::new(false),
            exit_sent: AtomicBool::new(false),
        })
    }

    /// Take the primary receiver created at spawn time. Returns `None` only
    /// if it was already taken.
    pub(crate) fn take_primary(&self) -> Option<Receiver<PtyEvent>> {
        self.primary.lock().take()
    }

    /// Register a new subscriber that receives every event emitted from now
    /// on. Late subscribers do not see past output, but if the session has
    /// already exited they immediately receive the terminal `Exited` event.
    pub(crate) fn subscribe(&self) -> Receiver<PtyEvent> {
        let (tx, rx) = unbounded();
        let mut senders = self.senders.lock();
        if self.exit_sent.load(Ordering::Acquire) {
            let _ = tx.send(PtyEvent::Exited {
                code: self.exit_code.lock().unwrap_or(None),
            });
            // Keep `senders` empty: the session is over.
            let _ = &mut senders;
        } else {
            senders.push(tx);
        }
        rx
    }

    /// Emit an output chunk, then wake the UI. Data is dropped if there are
    /// no live subscribers.
    pub(crate) fn data(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let event = PtyEvent::Data(bytes);
        self.broadcast(&event, false);
        self.wake();
    }

    /// Emit the terminal `Exited` event exactly once, then wake the UI.
    pub(crate) fn exited(&self, code: Option<i32>) {
        if self
            .exit_sent
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        *self.exit_code.lock() = Some(code);
        self.exited.store(true, Ordering::Release);
        let event = PtyEvent::Exited { code };
        self.broadcast(&event, true);
        self.wake();
    }

    /// Record that the root process has exited before the reader has noticed
    /// EOF. Does not emit anything.
    pub(crate) fn mark_exited(&self) {
        self.exited.store(true, Ordering::Release);
    }

    /// True once the root process has been reaped.
    pub(crate) fn is_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    fn broadcast(&self, event: &PtyEvent, terminal: bool) {
        let mut senders = self.senders.lock();
        if terminal {
            // No event can follow Exited; release subscriber channels.
            let all = std::mem::take(&mut *senders);
            for tx in all {
                let _ = tx.send(event.clone());
            }
        } else {
            senders.retain(|tx| tx.send(event.clone()).is_ok());
        }
    }

    fn wake(&self) {
        if let Some(waker) = &self.waker {
            waker();
        }
    }
}

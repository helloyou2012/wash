//! Integration tests for `wash-pty` driven purely through the public API.
//!
//! Every wait is bounded by a timeout so a regression fails the suite instead
//! of hanging it.

#![cfg(unix)]

use std::ffi::OsString;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use wash_pty::{PtyConfig, PtyEvent, PtySession};

const T: Duration = Duration::from_secs(10);

fn drain_until_exit(rx: &Receiver<PtyEvent>, timeout: Duration) -> (Vec<u8>, Option<i32>) {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(PtyEvent::Data(d)) => out.extend_from_slice(&d),
            Ok(PtyEvent::Exited { code }) => return (out, code),
            Err(e) => panic!(
                "did not receive Exited within {:?}: {:?}; collected so far: {:?}",
                timeout,
                e,
                String::from_utf8_lossy(&out)
            ),
        }
    }
}

fn recv_until_contains(rx: &Receiver<PtyEvent>, needle: &[u8], timeout: Duration) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    while !contains(&out, needle) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(PtyEvent::Data(d)) => out.extend_from_slice(&d),
            Ok(PtyEvent::Exited { code }) => panic!(
                "exited ({:?}) before receiving {:?}; collected: {:?}",
                code,
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&out)
            ),
            Err(e) => panic!(
                "timed out waiting for {:?}: {:?}; collected: {:?}",
                String::from_utf8_lossy(needle),
                e,
                String::from_utf8_lossy(&out)
            ),
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn pid_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

fn wait_until_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    !pid_alive(pid)
}

#[test]
fn output_then_exit_in_order() {
    let mut session =
        PtySession::spawn(PtyConfig::new("/bin/sh").args(["-c", "printf hello; exit 3"]))
            .expect("spawn");
    let rx = session.take_receiver();
    let (out, code) = drain_until_exit(&rx, T);
    assert_eq!(out, b"hello");
    assert_eq!(code, Some(3));
    // Exited is terminal: nothing is delivered after it.
    match rx.recv_timeout(Duration::from_millis(200)) {
        Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {}
        Ok(ev) => panic!("unexpected event after Exited: {:?}", ev),
    }
    // The hub closes channels after Exited, so a timeout or disconnect is fine.
    assert!(session.is_exited());
}

#[test]
fn zero_exit_code() {
    let mut session =
        PtySession::spawn(PtyConfig::new("/bin/sh").args(["-c", "exit 0"])).expect("spawn");
    let rx = session.take_receiver();
    let (out, code) = drain_until_exit(&rx, T);
    assert!(out.is_empty());
    assert_eq!(code, Some(0));
}

#[test]
fn echo_roundtrip_and_kill() {
    let mut session = PtySession::spawn(PtyConfig::new("/bin/cat")).expect("spawn");
    let rx = session.take_receiver();
    session.write(b"abc\n").expect("write");
    let out = recv_until_contains(&rx, b"abc", T);
    assert!(contains(&out, b"abc"));
    assert!(!session.is_exited());
    session.kill().expect("kill");
    let (_, code) = drain_until_exit(&rx, T);
    // Killed by SIGKILL → no numeric exit code.
    assert_eq!(code, None);
    // Drain any remaining data events is handled inside drain_until_exit.
    assert!(session.is_exited());
    // Killing again is harmless.
    session.kill().expect("second kill is idempotent");
}

#[test]
fn missing_program_is_an_error() {
    let err = PtySession::spawn(PtyConfig::new("/nonexistent/wash-pty/does-not-exist"))
        .expect_err("spawn should fail");
    assert!(
        err.message().contains("failed to spawn"),
        "unexpected message: {}",
        err
    );
    assert!(!err.to_string().is_empty());
}

#[test]
fn resize_updates_child_winsize() {
    let mut session = PtySession::spawn(
        PtyConfig::new("/bin/sh")
            .args(["-c", "read line; stty size; exit 0"])
            .size(80, 24),
    )
    .expect("spawn");
    let rx = session.take_receiver();
    // Give the shell a moment to reach `read`, then resize and release it.
    std::thread::sleep(Duration::from_millis(150));
    session.resize(100, 40).expect("resize");
    session.write(b"\n").expect("write");
    let (out, code) = drain_until_exit(&rx, T);
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("40 100"), "output was: {:?}", text);
    assert_eq!(code, Some(0));
}

#[test]
fn cwd_and_env_are_applied() {
    let dir = tempfile::tempdir().expect("tempdir");
    let expected = std::fs::canonicalize(dir.path()).expect("canonicalize");
    let env: Vec<(OsString, OsString)> = vec![
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("FOO".into(), "bar".into()),
    ];
    let mut session = PtySession::spawn(
        PtyConfig::new("/bin/sh")
            .args(["-c", "pwd; echo \"$FOO\"; echo \"${HOME:-unset}\"; exit 0"])
            .cwd(dir.path())
            .env(env),
    )
    .expect("spawn");
    let rx = session.take_receiver();
    let (out, code) = drain_until_exit(&rx, T);
    let text = String::from_utf8_lossy(&out).replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines.first().copied(),
        Some(expected.to_string_lossy().as_ref()),
        "output: {:?}",
        text
    );
    assert!(lines.contains(&"bar"), "output: {:?}", text);
    // The child got *exactly* our environment, not the parent's.
    assert!(
        lines.contains(&"unset"),
        "HOME leaked into child env: {:?}",
        text
    );
    assert_eq!(code, Some(0));
}

#[test]
fn waker_fires_for_data_and_exit() {
    let count = Arc::new(AtomicUsize::new(0));
    let waker_count = count.clone();
    let mut session = PtySession::spawn(
        PtyConfig::new("/bin/sh")
            .args(["-c", "printf wake; exit 0"])
            .on_event(Arc::new(move || {
                waker_count.fetch_add(1, Ordering::SeqCst);
            })),
    )
    .expect("spawn");
    let rx = session.take_receiver();
    let (out, code) = drain_until_exit(&rx, T);
    assert_eq!(out, b"wake");
    assert_eq!(code, Some(0));
    // At least one call for the data chunk and one for Exited.
    let fired = count.load(Ordering::SeqCst);
    assert!(fired >= 2, "waker fired only {} times", fired);
}

#[test]
fn large_output_is_drained_without_deadlock() {
    // 100_000 lines of "x\n" → 200_000 bytes on the wire (the PTY turns \n
    // into \r\n, so the reader sees 300_000 bytes). Nothing is consumed until
    // after the child has produced everything, exercising the reader thread.
    let mut session =
        PtySession::spawn(PtyConfig::new("/bin/sh").args(["-c", "yes x | head -n 100000"]))
            .expect("spawn");
    let rx = session.take_receiver();
    std::thread::sleep(Duration::from_millis(200));
    let (out, code) = drain_until_exit(&rx, Duration::from_secs(20));
    let x_count = out.iter().filter(|&&b| b == b'x').count();
    assert_eq!(x_count, 100_000, "got {} bytes total", out.len());
    assert_eq!(code, Some(0));
}

#[test]
fn drop_kills_root_process() {
    let session = PtySession::spawn(PtyConfig::new("/bin/sleep").arg("30")).expect("spawn");
    let pid = session.pid();
    std::thread::sleep(Duration::from_millis(100));
    assert!(pid_alive(pid), "sleep should be running");
    drop(session);
    assert!(
        wait_until_dead(pid, Duration::from_secs(3)),
        "child survived session drop"
    );
}

#[test]
fn descendants_are_cleaned_up_when_root_exits() {
    let mut session =
        PtySession::spawn(PtyConfig::new("/bin/sh").args(["-c", "sleep 30 & echo $!; exit 0"]))
            .expect("spawn");
    let rx = session.take_receiver();
    let (out, code) = drain_until_exit(&rx, T);
    assert_eq!(code, Some(0));
    let text = String::from_utf8_lossy(&out);
    let child_pid: u32 = text
        .split(|c: char| !c.is_ascii_digit())
        .find(|s| !s.is_empty())
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("could not parse background pid from {:?}", text));
    assert!(
        wait_until_dead(child_pid, Duration::from_secs(3)),
        "background descendant {} survived root exit",
        child_pid
    );
}

#[test]
fn subscribers_receive_all_events() {
    // The shell blocks on `read` so the secondary subscription is in place
    // before any output is produced.
    let mut session =
        PtySession::spawn(PtyConfig::new("/bin/sh").args(["-c", "read line; printf done; exit 0"]))
            .expect("spawn");
    let primary = session.take_receiver();
    let secondary = session.subscribe();
    std::thread::sleep(Duration::from_millis(100));
    session.write(b"\n").expect("write");

    let (out1, code1) = drain_until_exit(&primary, T);
    let (out2, code2) = drain_until_exit(&secondary, T);
    assert!(contains(&out1, b"done"));
    assert!(contains(&out2, b"done"));
    assert_eq!(code1, Some(0));
    assert_eq!(code2, Some(0));
}

#[test]
fn late_subscriber_gets_exited_immediately() {
    let mut session =
        PtySession::spawn(PtyConfig::new("/bin/sh").args(["-c", "exit 7"])).expect("spawn");
    let rx = session.take_receiver();
    let (_, code) = drain_until_exit(&rx, T);
    assert_eq!(code, Some(7));
    let late = session.subscribe();
    match late.recv_timeout(Duration::from_secs(2)) {
        Ok(PtyEvent::Exited { code }) => assert_eq!(code, Some(7)),
        other => panic!(
            "expected immediate Exited for late subscriber, got {:?}",
            other
        ),
    }
}

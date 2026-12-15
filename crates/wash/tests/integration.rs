// Cross-layer integration tests. The PTY/shell interactions here assume a
// Unix host (`/bin/sh`-style shell utilities are not needed, but the test
// commands and the PTY echo behaviour are exercised on Unix CI).
#![cfg(unix)]

//! Cross-layer integration tests: shell engine → PTY → VT terminal, plus the
//! non-GUI `wash` command line.

use std::ffi::OsString;
use std::time::{Duration, Instant};

use wash_pty::{PtyConfig, PtyEvent, PtySession};
use wash_vt::Terminal;

/// Run `wash` with `args` inside a real PTY, feed all output through the VT
/// terminal and return the rendered screen text plus the exit code.
fn run_in_pty(args: &[&str]) -> (String, Option<i32>, Vec<u8>) {
    let exe = env!("CARGO_BIN_EXE_wash");
    let config = PtyConfig::new(exe)
        .args(args.iter().map(OsString::from))
        .size(100, 30);
    let mut session = PtySession::spawn(config).expect("spawn PTY session");
    let events = session.take_receiver();
    let mut terminal = Terminal::new(100, 30);
    let mut raw = Vec::new();
    let mut exit = None;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let now = Instant::now();
        if now >= deadline {
            panic!(
                "timed out waiting for the child; output so far:\n{}",
                String::from_utf8_lossy(&raw)
            );
        }
        match events.recv_timeout(deadline - now) {
            Ok(PtyEvent::Data(bytes)) => {
                raw.extend_from_slice(&bytes);
                terminal.feed(&bytes);
            }
            Ok(PtyEvent::Exited { code }) => {
                exit = code;
                break;
            }
            Err(err) => panic!(
                "PTY event channel closed/timed out ({err}); output so far:\n{}",
                String::from_utf8_lossy(&raw)
            ),
        }
    }
    let screen = (0..terminal.rows())
        .map(|y| {
            terminal
                .row(y)
                .iter()
                .filter(|c| !c.is_spacer())
                .map(|c| c.symbol.as_str())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    (screen, exit, raw)
}

#[test]
fn shell_expansion_and_echo_reach_the_terminal_grid() {
    let (screen, code, _raw) = run_in_pty(&[
        "--shell",
        "-c",
        "greeting=world; echo \"hello $greeting\"; exit 3",
    ]);
    assert_eq!(code, Some(3), "rendered screen:\n{screen}");
    assert!(screen.contains("hello world"), "rendered screen:\n{screen}");
}

#[test]
fn shell_pipeline_and_loop_render_multiple_lines() {
    let (screen, code, _raw) = run_in_pty(&[
        "--shell",
        "-c",
        "printf '%s\\n' foo bar | while read line; do echo \"[$line]\"; done",
    ]);
    assert_eq!(code, Some(0), "rendered screen:\n{screen}");
    assert!(
        screen.contains("[foo]") && screen.contains("[bar]"),
        "rendered screen:\n{screen}"
    );
}

#[test]
fn shell_function_and_arithmetic_work_through_the_pty() {
    let (screen, code, _raw) = run_in_pty(&[
        "--shell",
        "-c",
        "fact() { if [ \"$1\" -le 1 ]; then echo 1; else echo $(( $1 * $(fact $(( $1 - 1 ))) )); fi; }; fact 5",
    ]);
    assert_eq!(code, Some(0), "rendered screen:\n{screen}");
    assert!(screen.contains("120"), "rendered screen:\n{screen}");
}

#[test]
fn shell_reports_syntax_errors_and_nonzero_status() {
    let (screen, code, _raw) = run_in_pty(&["--shell", "-c", "if true; then echo hi"]);
    assert!(
        matches!(code, Some(c) if c != 0),
        "expected non-zero exit, got {code:?}; screen:\n{screen}"
    );
}

#[test]
fn in_process_shell_capture_matches_expectations() {
    let mut shell = wash_shell::Shell::new();
    let (code, out, err) = shell
        .capture("x=abc; echo \"${x^^}-$(printf '%s' def)-$((2+3*4))\"")
        .expect("eval");
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
    assert_eq!(String::from_utf8_lossy(&out).trim_end(), "ABC-def-14");
}

#[test]
fn cli_help_and_version_work_without_gpui() {
    let exe = env!("CARGO_BIN_EXE_wash");
    let out = std::process::Command::new(exe)
        .arg("--version")
        .output()
        .expect("run wash --version");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("wash "));
    let out = std::process::Command::new(exe)
        .arg("--help")
        .output()
        .expect("run wash --help");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("--shell"));
}

#[cfg(feature = "inprocess-tools")]
#[test]
fn inprocess_tools_run_without_external_path() {
    let mut shell = wash_shell::Shell::new();
    let (code, out, err) = shell
        .capture(
            "PATH=/nonexistent; printf 'b\\na\\nb\\n' | sort | uniq -c; echo hello | sed 's/hello/bye/'; echo '1 2' | awk '{ print $1 + $2 }'",
        )
        .expect("eval");
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("1 a") && text.contains("2 b"), "stdout: {text}");
    assert!(text.contains("bye"), "stdout: {text}");
    assert!(text.lines().any(|l| l.trim() == "3"), "stdout: {text}");
}

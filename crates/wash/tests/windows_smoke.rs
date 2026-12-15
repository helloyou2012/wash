//! Windows-only smoke tests for the ConPTY → wash-vt → shell pipeline.
//!
//! These run on `windows-latest` in CI. They are gated to Windows so Unix
//! hosts do not attempt to launch `.exe` binaries.
#![cfg(windows)]

use std::ffi::OsString;
use std::time::{Duration, Instant};

use wash_pty::{PtyConfig, PtyEvent, PtySession};
use wash_vt::Terminal;

/// Run `wash --shell -c <script>` inside ConPTY and return the rendered screen
/// text plus the exit code.
fn run_in_conpty(script: &str) -> (String, Option<i32>) {
    let exe = env!("CARGO_BIN_EXE_wash");
    let config = PtyConfig::new(exe)
        .args([OsString::from("--shell"), OsString::from("-c"), OsString::from(script)])
        .size(100, 30);
    let mut session = PtySession::spawn(config).expect("spawn ConPTY session");
    let events = session.take_receiver();
    let mut terminal = Terminal::new(100, 30);
    let exit: Option<i32>;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let now = Instant::now();
        assert!(now < deadline, "timed out waiting for the child to exit");
        match events.recv_timeout(deadline - now) {
            Ok(PtyEvent::Data(bytes)) => terminal.feed(&bytes),
            Ok(PtyEvent::Exited { code }) => {
                exit = code;
                break;
            }
            Err(err) => panic!("ConPTY event channel failed: {err}"),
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
    (screen, exit)
}

#[test]
fn shell_echo_through_conpty() {
    let (screen, code) = run_in_conpty("echo hello from wash; exit 5");
    assert_eq!(code, Some(5), "screen:\n{screen}");
    assert!(screen.contains("hello from wash"), "screen:\n{screen}");
}

#[test]
fn shell_pipeline_and_inprocess_tools_through_conpty() {
    let (screen, code) = run_in_conpty(
        "printf 'b\\na\\nb\\n' | sort | uniq -c; echo done",
    );
    assert_eq!(code, Some(0), "screen:\n{screen}");
    assert!(screen.contains("2 b"), "screen:\n{screen}");
    assert!(screen.contains("done"), "screen:\n{screen}");
}

#[test]
fn shell_syntax_error_exits_nonzero() {
    let (screen, code) = run_in_conpty("if true; then echo hi");
    assert!(
        matches!(code, Some(c) if c != 0),
        "expected non-zero exit, got {code:?}; screen:\n{screen}"
    );
}

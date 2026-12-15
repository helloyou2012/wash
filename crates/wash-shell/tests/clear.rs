//! Portable tests for the `clear` / `cls` builtins.

use wash_shell::Shell;

#[test]
fn clear_and_cls_emit_screen_and_scrollback_erase() {
    for cmd in ["clear", "cls"] {
        let mut sh = Shell::new();
        let (code, out, err) = sh.capture(cmd).expect("eval");
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert_eq!(out, b"\x1b[2J\x1b[3J\x1b[H", "command: {cmd}");
    }
}

#[test]
fn clear_is_reported_as_builtin() {
    let mut sh = Shell::new();
    let (code, out, _) = sh.capture("type -t clear; type -t cls").expect("eval");
    assert_eq!(code, 0);
    assert_eq!(String::from_utf8_lossy(&out), "builtin\nbuiltin\n");
}

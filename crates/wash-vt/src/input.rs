//! Encoding of keyboard, paste and mouse input into the byte sequences a
//! program running under the terminal expects.
//!
//! The encoder is driven by the terminal's current [`Modes`] (application
//! cursor keys, bracketed paste, mouse tracking) so the UI can call it on the
//! UI thread and write the result straight to the PTY.

use bitflags::bitflags;

use crate::cell::{MouseMode, Modes};

bitflags! {
    /// Modifier keys held during an input event.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
    pub struct Modifiers: u8 {
        const SHIFT = 1;
        const ALT = 2;
        const CTRL = 4;
    }
}

/// A logical key, independent of keyboard layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
}

/// One key event. `text` carries the text produced by the keyboard for
/// `Key::Char` (already adjusted for layout, shift and dead keys); when
/// absent the character in `Key::Char` is used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyInput {
    pub key: Key,
    pub modifiers: Modifiers,
    pub text: Option<String>,
}

impl KeyInput {
    pub fn new(key: Key, modifiers: Modifiers) -> Self {
        Self {
            key,
            modifiers,
            text: None,
        }
    }

    pub fn char(c: char, modifiers: Modifiers) -> Self {
        Self::new(Key::Char(c), modifiers)
    }
}

/// xterm modifier parameter: 1 + shift(1) + alt(2) + ctrl(4).
fn modifier_param(m: Modifiers) -> u8 {
    let mut n = 1u8;
    if m.contains(Modifiers::SHIFT) {
        n += 1;
    }
    if m.contains(Modifiers::ALT) {
        n += 2;
    }
    if m.contains(Modifiers::CTRL) {
        n += 4;
    }
    n
}

fn alt_prefix(m: Modifiers, out: &mut Vec<u8>) {
    if m.contains(Modifiers::ALT) {
        out.push(0x1b);
    }
}

/// Map Ctrl+<c> to its control byte, if the combination has one.
fn ctrl_byte(c: char) -> Option<u8> {
    match c {
        '@' | ' ' | '2' => Some(0x00),
        'a'..='z' => Some(c as u8 - b'a' + 1),
        'A'..='Z' => Some(c as u8 - b'A' + 1),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '7' | '-' => Some(0x1f),
        '?' | '8' => Some(0x7f),
        // Ctrl+/ and Ctrl+. are commonly reported as 0x1f / 0x00 in xterm.
        '/' => Some(0x1f),
        _ => None,
    }
}

fn cursor_final(key: &Key) -> Option<char> {
    Some(match key {
        Key::Up => 'A',
        Key::Down => 'B',
        Key::Right => 'C',
        Key::Left => 'D',
        Key::Home => 'H',
        Key::End => 'F',
        _ => return None,
    })
}

fn tilde_code(key: &Key) -> Option<u8> {
    Some(match key {
        Key::Insert => 2,
        Key::Delete => 3,
        Key::PageUp => 5,
        Key::PageDown => 6,
        Key::F5 => 15,
        Key::F6 => 17,
        Key::F7 => 18,
        Key::F8 => 19,
        Key::F9 => 20,
        Key::F10 => 21,
        Key::F11 => 23,
        Key::F12 => 24,
        _ => return None,
    })
}

fn fkey_ss3(key: &Key) -> Option<char> {
    Some(match key {
        Key::F1 => 'P',
        Key::F2 => 'Q',
        Key::F3 => 'R',
        Key::F4 => 'S',
        _ => return None,
    })
}

/// Encode a key event for the program on the other end of the PTY.
///
/// * printable characters are sent as UTF-8 (an ESC prefix is added for Alt);
/// * Ctrl+letter and the usual Ctrl+symbol combinations produce control bytes;
/// * cursor keys follow DECCKM (application vs. normal mode);
/// * modified cursor/function keys use the xterm `CSI 1;<mod>` encoding.
pub fn encode_key(input: &KeyInput, modes: &Modes) -> Vec<u8> {
    let m = input.modifiers;
    let mut out = Vec::with_capacity(8);
    match &input.key {
        Key::Char(c) => {
            let c = *c;
            if m.contains(Modifiers::CTRL) {
                if let Some(byte) = ctrl_byte(c) {
                    alt_prefix(m, &mut out);
                    out.push(byte);
                    return out;
                }
            }
            alt_prefix(m, &mut out);
            match &input.text {
                Some(text) if !text.is_empty() => out.extend_from_slice(text.as_bytes()),
                _ => {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
            }
            out
        }
        Key::Enter => {
            alt_prefix(m, &mut out);
            out.push(b'\r');
            out
        }
        Key::Tab => {
            alt_prefix(m, &mut out);
            if m.contains(Modifiers::SHIFT) {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                out.push(b'\t');
            }
            out
        }
        Key::Backspace => {
            alt_prefix(m, &mut out);
            out.push(0x7f);
            out
        }
        Key::Escape => {
            alt_prefix(m, &mut out);
            out.push(0x1b);
            out
        }
        _ => {
            encode_special(input, modes, &mut out);
            out
        }
    }
}

fn encode_special(input: &KeyInput, modes: &Modes, out: &mut Vec<u8>) {
    let m = input.modifiers;
    // Modifiers that affect special keys are Shift, Alt and Ctrl. Meta/Alt is
    // encoded as part of the xterm modifier parameter, not as an ESC prefix.
    let mods = modifier_param(m);
    let has_mod = mods > 1;

    if let Some(final_ch) = cursor_final(&input.key) {
        if has_mod {
            // Both modes accept CSI 1;<mod><final>; application mode uses SS3
            // when unmodified only (xterm-compatible).
            out.extend_from_slice(format!("\x1b[1;{}{}", mods, final_ch).as_bytes());
        } else if modes.application_cursor {
            out.extend_from_slice(b"\x1bO");
            out.push(final_ch as u8);
        } else {
            out.extend_from_slice(b"\x1b[");
            out.push(final_ch as u8);
        }
        return;
    }
    if let Some(code) = tilde_code(&input.key) {
        if has_mod {
            out.extend_from_slice(format!("\x1b[{};{}~", code, mods).as_bytes());
        } else {
            out.extend_from_slice(format!("\x1b[{}~", code).as_bytes());
        }
        return;
    }
    if let Some(final_ch) = fkey_ss3(&input.key) {
        if has_mod {
            out.extend_from_slice(format!("\x1b[1;{}{}", mods, final_ch).as_bytes());
        } else {
            out.extend_from_slice(b"\x1bO");
            out.push(final_ch as u8);
        }
    }
}

/// Encode pasted text. Newlines are normalized to CR (the terminal "Enter"
/// key), and when `bracketed` is set the payload is wrapped in the bracketed
/// paste markers so the program can distinguish it from typed input.
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                normalized.push('\r');
            }
            '\n' => normalized.push('\r'),
            other => normalized.push(other),
        }
    }
    let mut out = Vec::with_capacity(normalized.len() + 12);
    if bracketed {
        out.extend_from_slice(b"\x1b[200~");
    }
    out.extend_from_slice(normalized.as_bytes());
    if bracketed {
        out.extend_from_slice(b"\x1b[201~");
    }
    out
}

/// Mouse button for [`MouseInput`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    None,
}

/// Kind of mouse event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

/// A mouse event in zero-based cell coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseInput {
    pub button: MouseButton,
    pub action: MouseAction,
    pub col: usize,
    pub row: usize,
    pub modifiers: Modifiers,
}

fn button_code(b: MouseButton) -> u8 {
    match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::None => 3,
    }
}

fn mod_bits(m: Modifiers) -> u8 {
    let mut b = 0;
    if m.contains(Modifiers::SHIFT) {
        b |= 4;
    }
    if m.contains(Modifiers::ALT) {
        b |= 8;
    }
    if m.contains(Modifiers::CTRL) {
        b |= 16;
    }
    b
}

/// Encode a mouse event according to the active mouse tracking mode and
/// encoding (legacy X10 or SGR 1006). Returns `None` when the event must not
/// be reported (tracking disabled, release/motion not covered by the mode, or
/// legacy coordinates out of range).
pub fn encode_mouse(input: &MouseInput, modes: &Modes) -> Option<Vec<u8>> {
    let mode = modes.mouse_mode;
    if mode == MouseMode::None {
        return None;
    }
    // Filter by tracking mode.
    match input.action {
        MouseAction::Press => {}
        MouseAction::Release => {
            if mode == MouseMode::X10 {
                return None;
            }
        }
        MouseAction::Motion => match mode {
            MouseMode::None | MouseMode::X10 => return None,
            MouseMode::ButtonEvent => {
                if input.button == MouseButton::None {
                    return None;
                }
            }
            MouseMode::AnyEvent => {}
        },
    }

    let mods = mod_bits(input.modifiers);
    if modes.mouse_sgr {
        // SGR 1006: CSI < Cb ; Cx ; Cy (M|m). Cb never includes the 32 offset.
        let mut cb = match input.action {
            MouseAction::Release => button_code(input.button),
            _ => button_code(input.button),
        };
        if input.action == MouseAction::Motion {
            cb = cb.saturating_add(32);
        }
        // A release without a known button uses code 3.
        cb += mods;
        let final_ch = if input.action == MouseAction::Release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{};{};{}{}", cb, input.col + 1, input.row + 1, final_ch).into_bytes());
    }

    // Legacy X10-compatible encoding: CSI M Cb Cx Cy with 32 added.
    let cb = if input.action == MouseAction::Release {
        3 + mods
    } else {
        let mut b = button_code(input.button) + mods;
        if input.action == MouseAction::Motion {
            b = b.saturating_add(32);
        }
        b
    };
    // Coordinates must fit in a single byte after the +32 offset.
    if input.col + 1 + 32 > 255 || input.row + 1 + 32 > 255 {
        return None;
    }
    let cb = cb + 32;
    Some(vec![
        0x1b,
        b'[',
        b'M',
        cb,
        (input.col + 1 + 32) as u8,
        (input.row + 1 + 32) as u8,
    ])
}

/// Encode a focus-in / focus-out notification (mode ?1004). The caller is
/// responsible for checking [`Modes::focus_events`] before sending.
pub fn encode_focus(focused: bool) -> Vec<u8> {
    if focused {
        b"\x1b[I".to_vec()
    } else {
        b"\x1b[O".to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normal() -> Modes {
        Modes::default()
    }

    fn app() -> Modes {
        Modes {
            application_cursor: true,
            ..Modes::default()
        }
    }

    #[test]
    fn plain_characters_utf8() {
        assert_eq!(encode_key(&KeyInput::char('a', Modifiers::empty()), &normal()), b"a");
        assert_eq!(encode_key(&KeyInput::char('é', Modifiers::empty()), &normal()), "é".as_bytes());
        assert_eq!(encode_key(&KeyInput::char('中', Modifiers::empty()), &normal()), "中".as_bytes());
        assert_eq!(encode_key(&KeyInput::char('A', Modifiers::SHIFT), &normal()), b"A");
    }

    #[test]
    fn text_field_takes_precedence() {
        let mut input = KeyInput::char('a', Modifiers::empty());
        input.text = Some("ä".into());
        assert_eq!(encode_key(&input, &normal()), "ä".as_bytes());
        // Alt prefixes the text.
        input.modifiers = Modifiers::ALT;
        assert_eq!(encode_key(&input, &normal()), "\x1bä".as_bytes());
    }

    #[test]
    fn ctrl_letters_and_symbols() {
        for (c, expect) in [('a', 0x01), ('c', 0x03), ('d', 0x04), ('z', 0x1a), ('A', 0x01)] {
            assert_eq!(
                encode_key(&KeyInput::char(c, Modifiers::CTRL), &normal()),
                vec![expect],
                "ctrl+{}",
                c
            );
        }
        let cases = [('[', 0x1b), ('\\', 0x1c), (']', 0x1d), ('^', 0x1e), ('_', 0x1f), (' ', 0x00), ('@', 0x00), ('?', 0x7f)];
        for (c, expect) in cases {
            assert_eq!(
                encode_key(&KeyInput::char(c, Modifiers::CTRL), &normal()),
                vec![expect],
                "ctrl+{:?}",
                c
            );
        }
    }

    #[test]
    fn alt_prefixes() {
        assert_eq!(encode_key(&KeyInput::char('x', Modifiers::ALT), &normal()), b"\x1bx");
        assert_eq!(encode_key(&KeyInput::char('c', Modifiers::ALT | Modifiers::CTRL), &normal()), b"\x1b\x03");
        assert_eq!(encode_key(&KeyInput::new(Key::Enter, Modifiers::ALT), &normal()), b"\x1b\r");
    }

    #[test]
    fn simple_control_keys() {
        let n = normal();
        assert_eq!(encode_key(&KeyInput::new(Key::Enter, Modifiers::empty()), &n), b"\r");
        assert_eq!(encode_key(&KeyInput::new(Key::Tab, Modifiers::empty()), &n), b"\t");
        assert_eq!(encode_key(&KeyInput::new(Key::Tab, Modifiers::SHIFT), &n), b"\x1b[Z");
        assert_eq!(encode_key(&KeyInput::new(Key::Backspace, Modifiers::empty()), &n), vec![0x7f]);
        assert_eq!(encode_key(&KeyInput::new(Key::Escape, Modifiers::empty()), &n), vec![0x1b]);
    }

    #[test]
    fn arrows_follow_cursor_mode() {
        let n = normal();
        let a = app();
        assert_eq!(encode_key(&KeyInput::new(Key::Up, Modifiers::empty()), &n), b"\x1b[A");
        assert_eq!(encode_key(&KeyInput::new(Key::Down, Modifiers::empty()), &a), b"\x1bOB");
        assert_eq!(encode_key(&KeyInput::new(Key::Right, Modifiers::empty()), &n), b"\x1b[C");
        assert_eq!(encode_key(&KeyInput::new(Key::Left, Modifiers::empty()), &a), b"\x1bOD");
        assert_eq!(encode_key(&KeyInput::new(Key::Home, Modifiers::empty()), &n), b"\x1b[H");
        assert_eq!(encode_key(&KeyInput::new(Key::End, Modifiers::empty()), &a), b"\x1bOF");
    }

    #[test]
    fn modified_arrows() {
        let n = normal();
        assert_eq!(
            encode_key(&KeyInput::new(Key::Up, Modifiers::CTRL), &n),
            b"\x1b[1;5A"
        );
        assert_eq!(
            encode_key(&KeyInput::new(Key::Up, Modifiers::SHIFT), &n),
            b"\x1b[1;2A"
        );
        assert_eq!(
            encode_key(&KeyInput::new(Key::Left, Modifiers::ALT), &n),
            b"\x1b[1;3D"
        );
        assert_eq!(
            encode_key(&KeyInput::new(Key::Right, Modifiers::CTRL | Modifiers::ALT), &n),
            b"\x1b[1;7C"
        );
        // Modified keys always use CSI, even in application cursor mode.
        assert_eq!(
            encode_key(&KeyInput::new(Key::Down, Modifiers::CTRL), &app()),
            b"\x1b[1;5B"
        );
    }

    #[test]
    fn editing_and_paging_keys() {
        let n = normal();
        assert_eq!(encode_key(&KeyInput::new(Key::Insert, Modifiers::empty()), &n), b"\x1b[2~");
        assert_eq!(encode_key(&KeyInput::new(Key::Delete, Modifiers::empty()), &n), b"\x1b[3~");
        assert_eq!(encode_key(&KeyInput::new(Key::PageUp, Modifiers::empty()), &n), b"\x1b[5~");
        assert_eq!(encode_key(&KeyInput::new(Key::PageDown, Modifiers::empty()), &n), b"\x1b[6~");
        assert_eq!(encode_key(&KeyInput::new(Key::Delete, Modifiers::CTRL), &n), b"\x1b[3;5~");
        assert_eq!(encode_key(&KeyInput::new(Key::PageUp, Modifiers::SHIFT), &n), b"\x1b[5;2~");
    }

    #[test]
    fn function_keys() {
        let n = normal();
        let expected: [(Key, &[u8]); 12] = [
            (Key::F1, b"\x1bOP"),
            (Key::F2, b"\x1bOQ"),
            (Key::F3, b"\x1bOR"),
            (Key::F4, b"\x1bOS"),
            (Key::F5, b"\x1b[15~"),
            (Key::F6, b"\x1b[17~"),
            (Key::F7, b"\x1b[18~"),
            (Key::F8, b"\x1b[19~"),
            (Key::F9, b"\x1b[20~"),
            (Key::F10, b"\x1b[21~"),
            (Key::F11, b"\x1b[23~"),
            (Key::F12, b"\x1b[24~"),
        ];
        for (k, bytes) in expected {
            assert_eq!(encode_key(&KeyInput::new(k, Modifiers::empty()), &n), bytes);
        }
        assert_eq!(encode_key(&KeyInput::new(Key::F1, Modifiers::SHIFT), &n), b"\x1b[1;2P");
        assert_eq!(encode_key(&KeyInput::new(Key::F5, Modifiers::CTRL), &n), b"\x1b[15;5~");
        assert_eq!(encode_key(&KeyInput::new(Key::F12, Modifiers::ALT), &n), b"\x1b[24;3~");
    }

    #[test]
    fn paste_normalization_and_brackets() {
        assert_eq!(encode_paste("abc", false), b"abc");
        assert_eq!(encode_paste("a\nb", false), b"a\rb");
        assert_eq!(encode_paste("a\r\nb\rc\nd", false), b"a\rb\rc\rd");
        assert_eq!(encode_paste("hi", true), b"\x1b[200~hi\x1b[201~");
        assert_eq!(encode_paste("x\ny", true), b"\x1b[200~x\ry\x1b[201~");
        assert_eq!(encode_paste("", true), b"\x1b[200~\x1b[201~");
    }

    fn mouse_modes(mode: MouseMode, sgr: bool) -> Modes {
        Modes {
            mouse_mode: mode,
            mouse_sgr: sgr,
            ..Modes::default()
        }
    }

    #[test]
    fn mouse_disabled_or_filtered() {
        let ev = MouseInput {
            button: MouseButton::Left,
            action: MouseAction::Press,
            col: 0,
            row: 0,
            modifiers: Modifiers::empty(),
        };
        assert_eq!(encode_mouse(&ev, &mouse_modes(MouseMode::None, true)), None);
        // X10 reports presses only.
        let x10 = mouse_modes(MouseMode::X10, false);
        assert!(encode_mouse(&ev, &x10).is_some());
        let release = MouseInput {
            action: MouseAction::Release,
            ..ev
        };
        assert_eq!(encode_mouse(&release, &x10), None);
        let motion = MouseInput {
            button: MouseButton::None,
            action: MouseAction::Motion,
            ..ev
        };
        assert_eq!(encode_mouse(&motion, &x10), None);
        // Button-event mode ignores motion without a held button.
        let btn = mouse_modes(MouseMode::ButtonEvent, true);
        assert_eq!(encode_mouse(&motion, &btn), None);
        let drag = MouseInput {
            button: MouseButton::Left,
            ..motion
        };
        assert!(encode_mouse(&drag, &btn).is_some());
        // Any-event mode reports everything.
        let any = mouse_modes(MouseMode::AnyEvent, true);
        assert!(encode_mouse(&motion, &any).is_some());
    }

    #[test]
    fn mouse_sgr_encoding() {
        let m = mouse_modes(MouseMode::ButtonEvent, true);
        let press = |button, action, col, row, modifiers| MouseInput {
            button,
            action,
            col,
            row,
            modifiers,
        };
        assert_eq!(
            encode_mouse(&press(MouseButton::Left, MouseAction::Press, 0, 0, Modifiers::empty()), &m).unwrap(),
            b"\x1b[<0;1;1M"
        );
        assert_eq!(
            encode_mouse(&press(MouseButton::Left, MouseAction::Press, 10, 5, Modifiers::empty()), &m).unwrap(),
            b"\x1b[<0;11;6M"
        );
        assert_eq!(
            encode_mouse(&press(MouseButton::Left, MouseAction::Release, 10, 5, Modifiers::empty()), &m).unwrap(),
            b"\x1b[<0;11;6m"
        );
        assert_eq!(
            encode_mouse(&press(MouseButton::Right, MouseAction::Press, 1, 1, Modifiers::CTRL), &m).unwrap(),
            b"\x1b[<18;2;2M"
        );
        assert_eq!(
            encode_mouse(&press(MouseButton::Middle, MouseAction::Press, 1, 1, Modifiers::SHIFT | Modifiers::ALT), &m).unwrap(),
            b"\x1b[<13;2;2M"
        );
        // Scroll wheel is reported through "buttons" 64/65 by callers by
        // using repeated presses with no button: code 3 is not a wheel, so
        // use AnyEvent motion to check the +32 flag.
        let a = mouse_modes(MouseMode::AnyEvent, true);
        assert_eq!(
            encode_mouse(&press(MouseButton::None, MouseAction::Motion, 2, 3, Modifiers::empty()), &a).unwrap(),
            b"\x1b[<35;3;4M"
        );
        assert_eq!(
            encode_mouse(&press(MouseButton::Left, MouseAction::Motion, 2, 3, Modifiers::empty()), &a).unwrap(),
            b"\x1b[<32;3;4M"
        );
    }

    #[test]
    fn mouse_legacy_encoding() {
        let m = mouse_modes(MouseMode::X10, false);
        let ev = MouseInput {
            button: MouseButton::Left,
            action: MouseAction::Press,
            col: 0,
            row: 0,
            modifiers: Modifiers::empty(),
        };
        assert_eq!(encode_mouse(&ev, &m).unwrap(), vec![0x1b, b'[', b'M', 32, 33, 33]);
        let ev = MouseInput {
            button: MouseButton::Right,
            action: MouseAction::Press,
            col: 4,
            row: 2,
            modifiers: Modifiers::CTRL,
        };
        // cb = 2 (right) + 16 (ctrl) + 32 = 50, col = 5+32 = 37, row = 3+32 = 35.
        assert_eq!(encode_mouse(&ev, &m).unwrap(), vec![0x1b, b'[', b'M', 50, 37, 35]);
        // Releases in button-event mode use button code 3 with the legacy
        // encoding.
        let m_drag = mouse_modes(MouseMode::ButtonEvent, false);
        let rel = MouseInput {
            action: MouseAction::Release,
            ..ev
        };
        assert_eq!(encode_mouse(&rel, &m_drag).unwrap()[3], 3 + 16 + 32);
        // Out-of-range coordinates are dropped for legacy encoding.
        let far = MouseInput {
            col: 300,
            row: 0,
            button: MouseButton::Left,
            action: MouseAction::Press,
            modifiers: Modifiers::empty(),
        };
        assert_eq!(encode_mouse(&far, &m), None);
        // ... but SGR handles them.
        assert!(encode_mouse(&far, &mouse_modes(MouseMode::X10, true)).is_some());
    }

    #[test]
    fn focus_encoding() {
        assert_eq!(encode_focus(true), b"\x1b[I");
        assert_eq!(encode_focus(false), b"\x1b[O");
    }
}

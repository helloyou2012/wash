//! Control-sequence handlers: CSI, ESC, OSC and C0 controls.
//!
//! `vte` turns the byte stream into `Perform` callbacks; [`Performer`]
//! forwards them to the methods here, which translate them into operations
//! on [`Terminal`].

use base64::Engine as _;
use vte::Params;

use crate::cell::{
    Attrs, Cell, ClipboardSelection, Color, CursorShape, MouseMode, TermEvent,
};
use crate::terminal::{Charset, Pen, Terminal};

/// Adapter handed to `vte::Parser::advance`.
pub(crate) struct Performer<'a> {
    pub(crate) term: &'a mut Terminal,
}

impl vte::Perform for Performer<'_> {
    fn print(&mut self, c: char) {
        self.term.print_char(c);
    }

    fn execute(&mut self, byte: u8) {
        self.term.execute(byte);
    }

    fn hook(&mut self, _params: &Params, _intermediates: &[u8], _ignore: bool, _action: char) {
        // DCS is not used; its payload is discarded by `put` below.
    }

    fn put(&mut self, _byte: u8) {}

    fn unhook(&mut self) {}

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        self.term.osc(params);
    }

    fn csi_dispatch(
        &mut self,
        params: &Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        if ignore {
            return;
        }
        self.term.csi(params, intermediates, action);
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if !ignore {
            self.term.esc(intermediates, byte);
        }
    }
}

fn param(items: &[&[u16]], idx: usize, default: u16) -> u16 {
    items
        .get(idx)
        .and_then(|p| p.first().copied())
        .unwrap_or(default)
}

/// A movement/editing count: a missing or zero parameter means 1.
fn count(items: &[&[u16]], idx: usize) -> usize {
    let v = param(items, idx, 1);
    if v == 0 {
        1
    } else {
        v as usize
    }
}

/// A movement/position parameter: a missing or zero parameter means `default`.
fn arg_or(items: &[&[u16]], idx: usize, default: u16) -> usize {
    let v = param(items, idx, default);
    if v == 0 {
        default as usize
    } else {
        v as usize
    }
}

impl Terminal {
    // -----------------------------------------------------------------
    // C0 / C1 controls
    // -----------------------------------------------------------------

    pub(crate) fn execute(&mut self, byte: u8) {
        match byte {
            0x07 => self.events.push(TermEvent::Bell),
            0x08 => self.backspace(),
            0x09 => self.tab_forward(1),
            0x0A..=0x0C => self.linefeed(),
            0x0D => self.carriage_return(),
            0x0E => self.active_charset = 1, // SO: select G1
            0x0F => self.active_charset = 0, // SI: select G0
            0x84 => self.index(),
            0x85 => {
                self.carriage_return();
                self.index();
            }
            0x88 => self.set_tab_stop(),
            0x8D => self.reverse_index(),
            0x8E | 0x8F => {} // SS2 / SS3: single shift of G2/G3 unsupported
            _ => {}
        }
    }

    fn set_tab_stop(&mut self) {
        if self.cursor_x < self.tab_stops.len() {
            self.tab_stops[self.cursor_x] = true;
        }
    }

    // -----------------------------------------------------------------
    // ESC sequences
    // -----------------------------------------------------------------

    pub(crate) fn esc(&mut self, intermediates: &[u8], byte: u8) {
        match (intermediates.first().copied(), byte) {
            (None, b'7') => self.save_cursor(),
            (None, b'8') => self.restore_cursor(),
            (None, b'D') => self.index(),
            (None, b'E') => {
                self.carriage_return();
                self.index();
            }
            (None, b'H') => self.set_tab_stop(),
            (None, b'M') => self.reverse_index(),
            (None, b'c') => self.reset(),
            (None, b'=') => self.modes.application_keypad = true,
            (None, b'>') => self.modes.application_keypad = false,
            (None, b'Z') => self.push_da1(),
            (Some(b'('), d) => self.charsets[0] = charset_from(d),
            (Some(b')'), d) => self.charsets[1] = charset_from(d),
            (Some(b'#'), b'8') => self.decaln(),
            _ => {}
        }
    }

    /// DECALN (`ESC # 8`): fill the screen with `E` and reset margins.
    fn decaln(&mut self) {
        let cols = self.cols;
        let rows = self.rows;
        let mut e = Cell::blank();
        e.symbol.clear();
        e.symbol.push('E');
        for screen in [&mut self.primary, &mut self.alt] {
            for line in &mut screen.lines {
                line.cells = vec![e.clone(); cols];
                line.wrapped = false;
            }
        }
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.pending_wrap = false;
        self.mark_all();
    }

    // -----------------------------------------------------------------
    // CSI
    // -----------------------------------------------------------------

    pub(crate) fn csi(&mut self, params: &Params, intermediates: &[u8], action: char) {
        let items: Vec<&[u16]> = params.iter().collect();
        let private = intermediates.first().copied() == Some(b'?');
        let secondary = intermediates.first().copied() == Some(b'>');
        let eq = intermediates.first().copied() == Some(b'=');
        let has_inter = |b: u8| intermediates.contains(&b);

        match action {
            'A' => self.cursor_up(count(&items, 0)),
            'B' => self.cursor_down(count(&items, 0)),
            'C' => self.cursor_forward(count(&items, 0)),
            'D' => self.cursor_back(count(&items, 0)),
            'E' => self.cursor_next_line(count(&items, 0)),
            'F' => self.cursor_prev_line(count(&items, 0)),
            'G' | '`' => self.cursor_to_column(arg_or(&items, 0, 1) - 1),
            'H' | 'f' => {
                let row = arg_or(&items, 0, 1) - 1;
                let col = arg_or(&items, 1, 1) - 1;
                self.cursor_position(row, col);
            }
            'I' => self.tab_forward(count(&items, 0)),
            'J' => self.erase_display(param(&items, 0, 0)),
            'K' => self.erase_line(param(&items, 0, 0)),
            'L' => self.insert_lines(count(&items, 0)),
            'M' => self.delete_lines(count(&items, 0)),
            'P' => self.delete_chars(count(&items, 0)),
            'S' => {
                let n = count(&items, 0);
                self.scroll_up_region(self.scroll_top, self.scroll_bottom, n);
            }
            'T' => {
                // With multiple parameters this is xterm's highlight-mouse
                // sequence, not SD; only the single-parameter form scrolls.
                if items.len() <= 1 {
                    let n = count(&items, 0);
                    self.scroll_down_region(self.scroll_top, self.scroll_bottom, n);
                }
            }
            'X' => self.erase_chars(count(&items, 0)),
            'Z' => self.tab_backward(count(&items, 0)),
            '@' => self.insert_chars(count(&items, 0)),
            'a' => self.cursor_forward(count(&items, 0)), // HPR
            'b' => self.repeat_last(count(&items, 0)),
            'c' => {
                if secondary {
                    self.push_da2();
                } else if eq {
                    self.push_da3();
                } else {
                    self.push_da1();
                }
            }
            'd' => {
                let row = arg_or(&items, 0, 1) - 1;
                self.cursor_to_row(row);
            }
            'e' => self.cursor_down(count(&items, 0)), // VPR
            'g' => self.tab_clear(param(&items, 0, 0)),
            'h' => self.set_modes(&items, private, true, secondary),
            'l' => self.set_modes(&items, private, false, secondary),
            'm' => {
                if !(private || secondary || eq) && !has_inter(b'!') {
                    self.apply_sgr(&items);
                }
            }
            'n' => self.device_status_report(&items, private),
            'q' => {
                if has_inter(b' ') {
                    self.decscusr(param(&items, 0, 0));
                }
            }
            'r' => {
                if !private && !has_inter(b'!') && !has_inter(b'$') {
                    self.set_margins(&items);
                }
            }
            's' => {
                if intermediates.is_empty() {
                    let all_zero = items
                        .iter()
                        .all(|p| p.iter().all(|&v| v == 0));
                    if all_zero {
                        self.save_cursor();
                    }
                }
            }
            'u' => {
                if intermediates.is_empty() {
                    self.restore_cursor();
                }
            }
            'p' => {
                if has_inter(b'!') {
                    self.soft_reset();
                } else if has_inter(b'$') {
                    self.report_mode(&items, private);
                }
            }
            _ => {}
        }
    }

    fn set_margins(&mut self, items: &[&[u16]]) {
        let rows = self.rows;
        let top = arg_or(items, 0, 1);
        let bottom = arg_or(items, 1, rows as u16).min(rows);
        if top >= 1 && top < bottom {
            self.set_scroll_region(top - 1, bottom - 1);
        }
    }

    fn tab_clear(&mut self, mode: u16) {
        match mode {
            0 => {
                if self.cursor_x < self.tab_stops.len() {
                    self.tab_stops[self.cursor_x] = false;
                }
            }
            3 => self.tab_stops.fill(false),
            _ => {}
        }
    }

    // -----------------------------------------------------------------
    // Modes
    // -----------------------------------------------------------------

    fn set_modes(&mut self, items: &[&[u16]], private: bool, enable: bool, secondary: bool) {
        if secondary {
            return; // xterm modifyOtherKeys / resource modes are ignored
        }
        for item in items {
            let mode = item.first().copied().unwrap_or(0);
            if private {
                self.set_private_mode(mode, enable);
            } else {
                self.set_ansi_mode(mode, enable);
            }
        }
    }

    fn set_ansi_mode(&mut self, mode: u16, enable: bool) {
        match mode {
            4 => self.modes.insert = enable,
            20 => self.modes.newline_mode = enable,
            _ => {}
        }
    }

    fn set_private_mode(&mut self, mode: u16, enable: bool) {
        match mode {
            1 => self.modes.application_cursor = enable,
            5 => {
                if self.modes.reverse_video != enable {
                    self.modes.reverse_video = enable;
                    self.mark_all();
                }
            }
            6 => {
                self.modes.origin = enable;
                self.cursor_home();
            }
            7 => {
                self.modes.autowrap = enable;
                if !enable {
                    self.pending_wrap = false;
                }
            }
            9 => {
                if enable {
                    self.modes.mouse_mode = MouseMode::X10;
                } else if self.modes.mouse_mode == MouseMode::X10 {
                    self.modes.mouse_mode = MouseMode::None;
                }
            }
            12 => {
                self.modes.cursor_blink = enable;
                self.cursor_style.blink = enable;
            }
            25 => {
                if self.modes.cursor_visible != enable {
                    self.modes.cursor_visible = enable;
                    let y = self.cursor_y;
                    self.mark_row(y);
                }
            }
            47 => {
                if enable {
                    self.enter_alt_screen(false, false);
                } else {
                    self.leave_alt_screen(false, false);
                }
            }
            1000 => {
                if enable {
                    self.modes.mouse_mode = MouseMode::X10;
                } else if self.modes.mouse_mode == MouseMode::X10 {
                    self.modes.mouse_mode = MouseMode::None;
                }
            }
            1002 => {
                if enable {
                    self.modes.mouse_mode = MouseMode::ButtonEvent;
                } else if self.modes.mouse_mode == MouseMode::ButtonEvent {
                    self.modes.mouse_mode = MouseMode::None;
                }
            }
            1003 => {
                if enable {
                    self.modes.mouse_mode = MouseMode::AnyEvent;
                } else if self.modes.mouse_mode == MouseMode::AnyEvent {
                    self.modes.mouse_mode = MouseMode::None;
                }
            }
            1004 => self.modes.focus_events = enable,
            1005 => {} // UTF-8 mouse encoding is not supported
            1006 => self.modes.mouse_sgr = enable,
            1015 => {} // urxvt encoding is not supported
            1007 => self.modes.alternate_scroll = enable,
            1047 => {
                if enable {
                    self.enter_alt_screen(true, false);
                } else {
                    self.leave_alt_screen(true, false);
                }
            }
            1048 => {
                if enable {
                    self.save_cursor();
                } else {
                    self.restore_cursor();
                }
            }
            1049 => {
                if enable {
                    self.enter_alt_1049();
                } else {
                    self.leave_alt_1049();
                }
            }
            2004 => self.modes.bracketed_paste = enable,
            2026 => self.modes.synchronized_output = enable,
            _ => {}
        }
    }

    fn mode_status(&self, mode: u16, private: bool) -> u16 {
        let enabled = if private {
            match mode {
                1 => Some(self.modes.application_cursor),
                5 => Some(self.modes.reverse_video),
                6 => Some(self.modes.origin),
                7 => Some(self.modes.autowrap),
                12 => Some(self.modes.cursor_blink),
                25 => Some(self.modes.cursor_visible),
                47 | 1047 | 1049 => Some(self.modes.alternate_screen),
                1000 | 9 => Some(self.modes.mouse_mode == MouseMode::X10),
                1002 => Some(self.modes.mouse_mode == MouseMode::ButtonEvent),
                1003 => Some(self.modes.mouse_mode == MouseMode::AnyEvent),
                1004 => Some(self.modes.focus_events),
                1006 => Some(self.modes.mouse_sgr),
                1007 => Some(self.modes.alternate_scroll),
                2004 => Some(self.modes.bracketed_paste),
                2026 => Some(self.modes.synchronized_output),
                _ => None,
            }
        } else {
            match mode {
                4 => Some(self.modes.insert),
                20 => Some(self.modes.newline_mode),
                _ => None,
            }
        };
        match enabled {
            Some(true) => 1,
            Some(false) => 2,
            None => 0,
        }
    }

    fn report_mode(&mut self, items: &[&[u16]], private: bool) {
        let mode = param(items, 0, 0);
        let status = self.mode_status(mode, private);
        if private {
            self.responses
                .extend_from_slice(format!("\x1b[?{};{}$y", mode, status).as_bytes());
        } else {
            self.responses
                .extend_from_slice(format!("\x1b[{};{}$y", mode, status).as_bytes());
        }
    }

    // -----------------------------------------------------------------
    // SGR
    // -----------------------------------------------------------------

    fn apply_sgr(&mut self, items: &[&[u16]]) {
        if items.is_empty() {
            self.pen = Pen::default();
            return;
        }
        let mut i = 0;
        while i < items.len() {
            let group = items[i];
            i += 1;
            let Some(&code) = group.first() else {
                continue;
            };
            match code {
                0 => self.pen = Pen::default(),
                1 => self.pen.attrs.insert(Attrs::BOLD),
                2 => self.pen.attrs.insert(Attrs::DIM),
                3 => self.pen.attrs.insert(Attrs::ITALIC),
                4 => {
                    // `4` and `4:1` select a single underline; `4:0` turns
                    // underline off; 4:2..4:5 select the styled variants.
                    let sub = group.get(1).copied().unwrap_or(1);
                    self.pen.attrs.remove(Attrs::ANY_UNDERLINE);
                    let flag = match sub {
                        0 => None,
                        2 => Some(Attrs::DOUBLE_UNDERLINE),
                        3 => Some(Attrs::CURLY_UNDERLINE),
                        4 => Some(Attrs::DOTTED_UNDERLINE),
                        5 => Some(Attrs::DASHED_UNDERLINE),
                        _ => Some(Attrs::UNDERLINE),
                    };
                    if let Some(flag) = flag {
                        self.pen.attrs.insert(flag);
                    }
                }
                5 => self.pen.attrs.insert(Attrs::BLINK),
                6 => self.pen.attrs.insert(Attrs::RAPID_BLINK),
                7 => self.pen.attrs.insert(Attrs::REVERSE),
                8 => self.pen.attrs.insert(Attrs::HIDDEN),
                9 => self.pen.attrs.insert(Attrs::STRIKETHROUGH),
                21 => {
                    self.pen.attrs.remove(Attrs::ANY_UNDERLINE);
                    self.pen.attrs.insert(Attrs::DOUBLE_UNDERLINE);
                }
                22 => self.pen.attrs.remove(Attrs::BOLD | Attrs::DIM),
                23 => self.pen.attrs.remove(Attrs::ITALIC),
                24 => self.pen.attrs.remove(Attrs::ANY_UNDERLINE),
                25 => self.pen.attrs.remove(Attrs::BLINK | Attrs::RAPID_BLINK),
                27 => self.pen.attrs.remove(Attrs::REVERSE),
                28 => self.pen.attrs.remove(Attrs::HIDDEN),
                29 => self.pen.attrs.remove(Attrs::STRIKETHROUGH),
                30..=37 => self.pen.fg = Color::Indexed((code - 30) as u8),
                39 => self.pen.fg = Color::Default,
                40..=47 => self.pen.bg = Color::Indexed((code - 40) as u8),
                49 => self.pen.bg = Color::Default,
                53 => self.pen.attrs.insert(Attrs::OVERLINE),
                55 => self.pen.attrs.remove(Attrs::OVERLINE),
                59 => self.pen.ul_color = Color::Default,
                90..=97 => self.pen.fg = Color::Indexed((code - 90 + 8) as u8),
                100..=107 => self.pen.bg = Color::Indexed((code - 100 + 8) as u8),
                38 | 48 | 58 => {
                    let color = if group.len() > 1 {
                        parse_colon_color(group)
                    } else {
                        parse_semicolon_color(items, &mut i)
                    };
                    if let Some(c) = color {
                        match code {
                            38 => self.pen.fg = c,
                            48 => self.pen.bg = c,
                            _ => self.pen.ul_color = c,
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // -----------------------------------------------------------------
    // DSR / DA
    // -----------------------------------------------------------------

    fn push_da1(&mut self) {
        self.responses.extend_from_slice(b"\x1b[?62;c");
    }

    fn push_da2(&mut self) {
        self.responses.extend_from_slice(b"\x1b[>0;10;1c");
    }

    fn push_da3(&mut self) {
        self.responses.extend_from_slice(b"\x1bP!|00000000\x1b\\");
    }

    fn device_status_report(&mut self, items: &[&[u16]], private: bool) {
        let mode = param(items, 0, 0);
        if private {
            match mode {
                6 => {
                    let (row, col) = self.cursor_report();
                    self.responses
                        .extend_from_slice(format!("\x1b[?{};{}R", row, col).as_bytes());
                }
                15 => self.responses.extend_from_slice(b"\x1b[?13n"),
                _ => {}
            }
        } else {
            match mode {
                5 => self.responses.extend_from_slice(b"\x1b[0n"),
                6 => {
                    let (row, col) = self.cursor_report();
                    self.responses
                        .extend_from_slice(format!("\x1b[{};{}R", row, col).as_bytes());
                }
                _ => {}
            }
        }
    }

    fn cursor_report(&self) -> (usize, usize) {
        let row = if self.modes.origin {
            self.cursor_y.saturating_sub(self.scroll_top) + 1
        } else {
            self.cursor_y + 1
        };
        (row, self.cursor_x + 1)
    }

    fn decscusr(&mut self, style: u16) {
        let (shape, blink, explicit) = match style {
            0 => (CursorShape::Block, true, false),
            1 => (CursorShape::Block, true, true),
            2 => (CursorShape::Block, false, true),
            3 => (CursorShape::Underline, true, true),
            4 => (CursorShape::Underline, false, true),
            5 => (CursorShape::Bar, true, true),
            6 => (CursorShape::Bar, false, true),
            _ => return,
        };
        self.cursor_style.shape = shape;
        self.cursor_style.blink = blink;
        if explicit {
            self.modes.cursor_blink = blink;
        }
    }

    // -----------------------------------------------------------------
    // OSC
    // -----------------------------------------------------------------

    pub(crate) fn osc(&mut self, params: &[&[u8]]) {
        let Some(&first) = params.first() else {
            return;
        };
        match first {
            b"0" | b"2" => {
                let raw = join_params(&params[1..], b';');
                let title = String::from_utf8_lossy(&raw).into_owned();
                self.set_title(title);
            }
            b"1" => {
                // Icon name: accepted and ignored (the title is what the UI
                // shows).
            }
            b"7" => {
                if let Some(raw) = params.get(1) {
                    if let Some(dir) = parse_file_url(raw) {
                        self.set_cwd(dir);
                    }
                }
            }
            b"8" => {
                let id_bytes = params.get(1).copied().unwrap_or(b"");
                let uri_bytes = if params.len() > 2 {
                    join_params(&params[2..], b';')
                } else {
                    Vec::new()
                };
                let id = parse_link_id(id_bytes);
                let uri = String::from_utf8_lossy(&uri_bytes).into_owned();
                if uri.is_empty() {
                    self.current_link = None;
                    self.events.push(TermEvent::Hyperlink { uri: None, id });
                } else {
                    self.current_link = self.intern_hyperlink(&uri, id.as_deref());
                    self.events.push(TermEvent::Hyperlink {
                        uri: Some(uri),
                        id,
                    });
                }
            }
            b"52" => {
                let sel_bytes = params.get(1).copied().unwrap_or(b"c");
                let selection = match sel_bytes.first().copied() {
                    Some(b'p') => ClipboardSelection::Primary,
                    Some(b's') | Some(b'7') => ClipboardSelection::Select,
                    _ => ClipboardSelection::Clipboard,
                };
                let payload = params.get(2).copied().unwrap_or(b"");
                if payload == b"?" {
                    self.events.push(TermEvent::ClipboardQuery { selection });
                } else if let Some(data) = decode_base64(payload) {
                    let data = String::from_utf8_lossy(&data).into_owned();
                    self.events.push(TermEvent::ClipboardStore { selection, data });
                }
            }
            _ => {}
        }
    }
}

/// Extract the hyperlink id from OSC 8 parameters. Parameters are a
/// colon-separated list of `key=value` pairs; `id=...` is the only key that
/// has standard meaning. An unrecognised non-empty parameter is preserved
/// verbatim as the id.
fn parse_link_id(raw: &[u8]) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(raw);
    for part in text.split(':') {
        if let Some(value) = part.strip_prefix("id=") {
            return if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            };
        }
    }
    Some(text.into_owned())
}

fn charset_from(designator: u8) -> Charset {
    match designator {
        b'0' => Charset::DecSpecial,
        _ => Charset::Ascii,
    }
}

/// Parse a colon-separated extended color group: `[38, 5, n]`,
/// `[38, 2, r, g, b]` or `[38, 2, colorspace, r, g, b]`.
fn parse_colon_color(group: &[u16]) -> Option<Color> {
    match group.get(1).copied()? {
        5 => {
            let n = group.get(2).copied().unwrap_or(0).min(255) as u8;
            Some(Color::Indexed(n))
        }
        2 => {
            let (r, g, b) = if group.len() >= 6 {
                (group[3], group[4], group[5])
            } else {
                (
                    group.get(2).copied().unwrap_or(0),
                    group.get(3).copied().unwrap_or(0),
                    group.get(4).copied().unwrap_or(0),
                )
            };
            Some(Color::Rgb(
                r.min(255) as u8,
                g.min(255) as u8,
                b.min(255) as u8,
            ))
        }
        _ => None,
    }
}

/// Parse the semicolon form of an extended color starting at `items[*i]`
/// (`5;n` or `2;r;g;b`), advancing `*i` past the consumed parameters.
fn parse_semicolon_color(items: &[&[u16]], i: &mut usize) -> Option<Color> {
    let kind = items.get(*i).and_then(|p| p.first().copied())?;
    match kind {
        5 => {
            let n = items.get(*i + 1).and_then(|p| p.first().copied());
            match n {
                Some(n) => {
                    *i += 2;
                    Some(Color::Indexed(n.min(255) as u8))
                }
                None => {
                    *i = items.len();
                    None
                }
            }
        }
        2 => {
            let r = items.get(*i + 1).and_then(|p| p.first().copied());
            let g = items.get(*i + 2).and_then(|p| p.first().copied());
            let b = items.get(*i + 3).and_then(|p| p.first().copied());
            match (r, g, b) {
                (Some(r), Some(g), Some(b)) => {
                    *i += 4;
                    Some(Color::Rgb(
                        r.min(255) as u8,
                        g.min(255) as u8,
                        b.min(255) as u8,
                    ))
                }
                _ => {
                    *i = items.len();
                    None
                }
            }
        }
        _ => {
            // Unknown color kind: skip the kind parameter only.
            None
        }
    }
}

fn join_params(params: &[&[u8]], sep: u8) -> Vec<u8> {
    let mut out = Vec::new();
    for (idx, p) in params.iter().enumerate() {
        if idx > 0 {
            out.push(sep);
        }
        out.extend_from_slice(p);
    }
    out
}

/// Decode a `file://` URL from OSC 7 into a local path, percent-decoding
/// the path component. Returns `None` for non-file URLs.
fn parse_file_url(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let rest = text.strip_prefix("file://")?;
    // Strip the authority (hostname, usually empty): the path starts at the
    // first '/'.
    let idx = rest.find('/')?;
    let path = &rest[idx..];
    let decoded = percent_decode(path);
    Some(String::from_utf8_lossy(&decoded).into_owned())
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1]);
            let lo = hex_val(bytes[i + 2]);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode an OSC 52 base64 payload, tolerating embedded whitespace and
/// missing padding.
fn decode_base64(payload: &[u8]) -> Option<Vec<u8>> {
    let clean: Vec<u8> = payload
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.is_empty() {
        return Some(Vec::new());
    }
    if let Ok(data) = base64::engine::general_purpose::STANDARD.decode(&clean) {
        return Some(data);
    }
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(&clean)
        .ok()
}

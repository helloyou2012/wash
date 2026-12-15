//! Behavioural integration tests for `wash-vt`, exercising the public API
//! through the byte-level parser the same way the UI does.

use wash_vt::{
    encode_focus, encode_key, encode_mouse, encode_paste, Attrs, ClipboardSelection, Color,
    CursorShape, Key, KeyInput, Modifiers, Modes, MouseAction, MouseButton, MouseInput, MouseMode,
    TermEvent, Terminal,
};

fn cleared(cols: usize, rows: usize) -> Terminal {
    let mut t = Terminal::new(cols, rows);
    let _ = t.take_dirty();
    t
}

fn cleared_scrollback(cols: usize, rows: usize, limit: usize) -> Terminal {
    let mut t = Terminal::with_scrollback(cols, rows, limit);
    let _ = t.take_dirty();
    t
}

fn feed(t: &mut Terminal, s: &str) {
    t.feed(s.as_bytes());
}

/// Text of a row, omitting wide-character spacers.
fn text(t: &Terminal, y: usize) -> String {
    t.row(y)
        .iter()
        .filter(|c| !c.is_spacer())
        .map(|c| {
            if c.symbol.is_empty() {
                " ".to_string()
            } else {
                c.symbol.to_string()
            }
        })
        .collect()
}

fn cursor_xy(t: &Terminal) -> (usize, usize) {
    let c = t.cursor();
    (c.x, c.y)
}

fn take_text(t: &mut Terminal, y: usize) -> String {
    text(t, y)
}

// =====================================================================
// Cursor movement
// =====================================================================

#[test]
fn cup_and_hvp_positions() {
    let mut t = cleared(10, 5);
    feed(&mut t, "\x1b[2;3H");
    assert_eq!(cursor_xy(&t), (2, 1));
    feed(&mut t, "\x1b[4;7f");
    assert_eq!(cursor_xy(&t), (6, 3));
    // Missing parameters default to 1; explicit 0 also means 1.
    feed(&mut t, "\x1b[H");
    assert_eq!(cursor_xy(&t), (0, 0));
    feed(&mut t, "\x1b[0;0H");
    assert_eq!(cursor_xy(&t), (0, 0));
    feed(&mut t, "\x1b[99;99H");
    assert_eq!(cursor_xy(&t), (9, 4));
    feed(&mut t, "\x1b[;5H");
    assert_eq!(cursor_xy(&t), (4, 0));
}

#[test]
fn relative_cursor_movements_and_defaults() {
    let mut t = cleared(10, 6);
    feed(&mut t, "\x1b[3;4H"); // (3,2)
    feed(&mut t, "\x1b[2A");
    assert_eq!(cursor_xy(&t), (3, 0));
    feed(&mut t, "\x1b[A"); // default 1, clamps at top
    assert_eq!(cursor_xy(&t), (3, 0));
    feed(&mut t, "\x1b[2B");
    assert_eq!(cursor_xy(&t), (3, 2));
    feed(&mut t, "\x1b[0B"); // 0 means 1
    assert_eq!(cursor_xy(&t), (3, 3));
    feed(&mut t, "\x1b[3C");
    assert_eq!(cursor_xy(&t), (6, 3));
    feed(&mut t, "\x1b[C");
    assert_eq!(cursor_xy(&t), (7, 3));
    feed(&mut t, "\x1b[20C");
    assert_eq!(cursor_xy(&t), (9, 3));
    feed(&mut t, "\x1b[2D");
    assert_eq!(cursor_xy(&t), (7, 3));
    feed(&mut t, "\x1b[D");
    assert_eq!(cursor_xy(&t), (6, 3));
    feed(&mut t, "\x1b[99D");
    assert_eq!(cursor_xy(&t), (0, 3));
    feed(&mut t, "\x1b[99B");
    assert_eq!(cursor_xy(&t), (0, 5));
}

#[test]
fn cnl_cpl_cha_vpa_hpa_vpr_hpr() {
    let mut t = cleared(10, 6);
    feed(&mut t, "\x1b[3;5H");
    feed(&mut t, "\x1b[2E"); // CNL: down 2, col 0
    assert_eq!(cursor_xy(&t), (0, 4));
    feed(&mut t, "\x1b[1F"); // CPL: up 1, col 0
    assert_eq!(cursor_xy(&t), (0, 3));
    feed(&mut t, "\x1b[6G"); // CHA
    assert_eq!(cursor_xy(&t), (5, 3));
    feed(&mut t, "\x1b[8`"); // HPA
    assert_eq!(cursor_xy(&t), (7, 3));
    feed(&mut t, "\x1b[2d"); // VPA
    assert_eq!(cursor_xy(&t), (7, 1));
    feed(&mut t, "\x1b[2a"); // HPR
    assert_eq!(cursor_xy(&t), (9, 1));
    feed(&mut t, "\x1b[3e"); // VPR
    assert_eq!(cursor_xy(&t), (9, 4));
    feed(&mut t, "\x1b[G");
    assert_eq!(cursor_xy(&t), (0, 4));
}

#[test]
fn cr_lf_bs_and_vt_ff() {
    let mut t = cleared(6, 4);
    feed(&mut t, "abc\rX");
    assert_eq!(text(&t, 0), "Xbc   ");
    feed(&mut t, "\x08\x08Y");
    // Backspace to col 0 then col 0 again (clamps), writes Y.
    assert_eq!(text(&t, 0), "Ybc   ");
    feed(&mut t, "\n");
    assert_eq!(cursor_xy(&t), (1, 1)); // LF keeps column
    feed(&mut t, "Z\x0bW\x0cQ");
    // VT and FF act like LF (keep column, move down one line).
    assert_eq!(cursor_xy(&t), (4, 3));
    assert_eq!(text(&t, 1), " Z    ");
    assert_eq!(text(&t, 2), "  W   ");
    assert_eq!(text(&t, 3), "   Q  ");
    // LF at the bottom scrolls the screen.
    feed(&mut t, "\x0c");
    assert_eq!(text(&t, 0), " Z    ");
    assert_eq!(text(&t, 3), "      ");
    assert_eq!(cursor_xy(&t), (4, 3));
}

#[test]
fn backspace_snaps_to_wide_lead_cell() {
    let mut t = cleared(6, 1);
    feed(&mut t, "中x");
    assert_eq!(cursor_xy(&t), (3, 0));
    feed(&mut t, "\x1b[2G"); // col 2 = spacer of 中
    feed(&mut t, "\x08");
    assert_eq!(cursor_xy(&t), (0, 0));
}

#[test]
fn tabs_forward_backward_and_stops() {
    let mut t = cleared(20, 2);
    feed(&mut t, "\t");
    assert_eq!(cursor_xy(&t), (8, 0));
    feed(&mut t, "\t");
    assert_eq!(cursor_xy(&t), (16, 0));
    feed(&mut t, "\t");
    assert_eq!(cursor_xy(&t), (19, 0)); // clamps to last column
    feed(&mut t, "\x1b[1G");
    feed(&mut t, "\x1b[2I"); // CHT: forward 2 tab stops
    assert_eq!(cursor_xy(&t), (16, 0));
    feed(&mut t, "\x1b[Z"); // CBT: back 1 stop
    assert_eq!(cursor_xy(&t), (8, 0));
    feed(&mut t, "\x1b[3Z");
    assert_eq!(cursor_xy(&t), (0, 0));
}

#[test]
fn hts_and_tbc() {
    let mut t = cleared(20, 1);
    feed(&mut t, "\x1b[5G\x1bH"); // set tab stop at column 4 (0-based)
    feed(&mut t, "\x1b[1G\t");
    assert_eq!(cursor_xy(&t), (4, 0));
    // TBC 0 clears the stop at the cursor column.
    feed(&mut t, "\x1b[g");
    feed(&mut t, "\x1b[1G\t");
    assert_eq!(cursor_xy(&t), (8, 0));
    // TBC 3 clears all explicit and default stops.
    feed(&mut t, "\x1b[3g");
    feed(&mut t, "\x1b[1G\t");
    assert_eq!(cursor_xy(&t), (19, 0));
}

#[test]
fn origin_mode_with_scroll_region() {
    let mut t = cleared(10, 8);
    feed(&mut t, "\x1b[3;6r"); // rows 2..=5 (0-based)
    feed(&mut t, "\x1b[?6h");
    // Home is the top of the scroll region.
    assert_eq!(cursor_xy(&t), (0, 2));
    feed(&mut t, "\x1b[1;1H");
    assert_eq!(cursor_xy(&t), (0, 2));
    feed(&mut t, "\x1b[3;4H");
    assert_eq!(cursor_xy(&t), (3, 4));
    feed(&mut t, "\x1b[99;1H");
    assert_eq!(cursor_xy(&t), (0, 5)); // clamped to scroll_bottom
    feed(&mut t, "\x1b[2d"); // VPA relative to region
    assert_eq!(cursor_xy(&t), (0, 3));
    // CPR is relative to the origin while DECOM is active.
    let _ = t.take_responses();
    feed(&mut t, "\x1b[6n");
    assert_eq!(t.take_responses(), b"\x1b[2;1R");
    // Leaving origin mode homes the cursor absolutely.
    feed(&mut t, "\x1b[?6l");
    assert_eq!(cursor_xy(&t), (0, 0));
    let _ = t.take_responses();
    feed(&mut t, "\x1b[1;1H\x1b[6n");
    assert_eq!(t.take_responses(), b"\x1b[1;1R");
}

#[test]
fn scroll_region_invalid_forms_ignored() {
    let mut t = cleared(10, 5);
    feed(&mut t, "\x1b[3;5H");
    feed(&mut t, "\x1b[4;2r"); // top >= bottom: ignored
    feed(&mut t, "\x1b[5;99r"); // bottom clamps to 5, top == bottom -> ignored
    assert_eq!(cursor_xy(&t), (4, 2));
    // A valid region homes the cursor.
    feed(&mut t, "\x1b[2;4r");
    assert_eq!(cursor_xy(&t), (0, 0));
}

#[test]
fn decsc_restores_position_and_pen() {
    let mut t = cleared(10, 5);
    feed(&mut t, "\x1b[3;4H\x1b[31;1m\x1b7");
    assert_eq!(cursor_xy(&t), (3, 2));
    feed(&mut t, "\x1b[1;1H\x1b[0;32mZ");
    feed(&mut t, "\x1b8");
    assert_eq!(cursor_xy(&t), (3, 2));
    feed(&mut t, "Q");
    let c = t.cell(3, 2).unwrap();
    assert_eq!(c.symbol.as_str(), "Q");
    assert_eq!(c.fg, Color::Indexed(1));
    assert!(c.attrs.contains(Attrs::BOLD));
}

#[test]
fn csi_s_and_u_save_restore() {
    let mut t = cleared(10, 5);
    feed(&mut t, "\x1b[4;5H\x1b[s\x1b[1;1H\x1b[u");
    assert_eq!(cursor_xy(&t), (4, 3));
}

#[test]
fn cursor_visibility_mode() {
    let mut t = cleared(10, 3);
    let _ = t.take_dirty();
    feed(&mut t, "\x1b[?25l");
    assert!(!t.cursor().visible);
    assert!(!t.modes().cursor_visible);
    let d = t.take_dirty();
    assert!(!d.full);
    assert!(d.contains(0));
    feed(&mut t, "\x1b[?25h");
    assert!(t.cursor().visible);
    let d = t.take_dirty();
    assert!(d.contains(0));
}

#[test]
fn decscusr_cursor_styles() {
    let mut t = cleared(10, 3);
    let style = t.cursor_style();
    assert_eq!(style.shape, CursorShape::Block);
    assert!(style.blink);
    let cases = [
        (1u16, CursorShape::Block, true),
        (2, CursorShape::Block, false),
        (3, CursorShape::Underline, true),
        (4, CursorShape::Underline, false),
        (5, CursorShape::Bar, true),
        (6, CursorShape::Bar, false),
        (0, CursorShape::Block, true),
    ];
    for (n, shape, blink) in cases {
        feed(&mut t, &format!("\x1b[{} q", n));
        let s = t.cursor_style();
        assert_eq!(s.shape, shape, "style {}", n);
        assert_eq!(s.blink, blink, "style {}", n);
    }
    // Unknown values leave the style unchanged.
    feed(&mut t, "\x1b[5 q");
    feed(&mut t, "\x1b[99 q");
    assert_eq!(t.cursor_style().shape, CursorShape::Bar);
}

// =====================================================================
// Erasing and editing
// =====================================================================

#[test]
fn erase_display_modes() {
    let mut t = cleared(5, 3);
    feed(&mut t, "abcde\r\nfghij\r\nklmno");
    // ED 0: cursor to end.
    feed(&mut t, "\x1b[2;3H\x1b[0J");
    assert_eq!(text(&t, 0), "abcde");
    assert_eq!(text(&t, 1), "fg   ");
    assert_eq!(text(&t, 2), "     ");
    // ED 1: start to cursor inclusive.
    feed(&mut t, "\x1b[1;1H\x1b[2Jabcde\r\nfghij\r\nklmno\x1b[2;2H\x1b[1J");
    assert_eq!(text(&t, 0), "     ");
    assert_eq!(text(&t, 1), "  hij");
    assert_eq!(text(&t, 2), "klmno");
    // ED 2: whole screen, cursor stays.
    feed(&mut t, "\x1b[3;4H\x1b[2J");
    assert_eq!(text(&t, 0), "     ");
    assert_eq!(text(&t, 1), "     ");
    assert_eq!(text(&t, 2), "     ");
    assert_eq!(cursor_xy(&t), (3, 2));
}

#[test]
fn erase_display_mode3_clears_scrollback_only_in_full() {
    let mut t = cleared_scrollback(4, 2, 100);
    for i in 0..6 {
        feed(&mut t, &format!("L{}\r\n", i));
    }
    assert!(t.scrollback_len() > 0);
    feed(&mut t, "\x1b[3J");
    assert_eq!(t.scrollback_len(), 0);
    assert_eq!(t.scroll_offset(), 0);
    assert_eq!(text(&t, 0), "    ");
}

#[test]
fn erase_line_modes() {
    let mut t = cleared(6, 2);
    feed(&mut t, "abcdef\x1b[2;1H123456");
    feed(&mut t, "\x1b[2;3H\x1b[0K");
    assert_eq!(text(&t, 1), "12    ");
    feed(&mut t, "\x1b[2;3H\x1b[1K");
    assert_eq!(text(&t, 1), "      ");
    feed(&mut t, "\x1b[2;1Hxyz\x1b[2K");
    assert_eq!(text(&t, 1), "      ");
    assert_eq!(text(&t, 0), "abcdef");
}

#[test]
fn erase_chars_counts() {
    let mut t = cleared(8, 1);
    feed(&mut t, "abcdefgh\x1b[1;3H\x1b[3X");
    assert_eq!(text(&t, 0), "ab   fgh");
    assert_eq!(cursor_xy(&t), (2, 0)); // ECH does not move the cursor
    assert_eq!(cursor_xy(&t), (2, 0)); // ECH leaves the cursor in place
    feed(&mut t, "\x1b[1;6H\x1b[X"); // default count 1 blanks 'f'
    assert_eq!(text(&t, 0), "ab    gh");
}

#[test]
fn insert_and_delete_chars() {
    let mut t = cleared(6, 1);
    feed(&mut t, "abcdef\x1b[1;3H\x1b[2@");
    assert_eq!(text(&t, 0), "ab  cd");
    feed(&mut t, "\x1b[2P");
    assert_eq!(text(&t, 0), "abcd  ");
    // ICH beyond the right edge truncates; DCH beyond the line clamps.
    feed(&mut t, "\x1b[1;1H\x1b[99@");
    assert_eq!(text(&t, 0), "      ");
    feed(&mut t, "\x1b[1;1Hxy\x1b[1;1H\x1b[2P");
    assert_eq!(text(&t, 0), "      ");
    assert_eq!(cursor_xy(&t), (0, 0));
}

#[test]
fn insert_mode_shifts_text() {
    let mut t = cleared(6, 1);
    feed(&mut t, "abcde\x1b[1;1H\x1b[4h");
    assert!(t.modes().insert);
    feed(&mut t, "XY");
    assert_eq!(text(&t, 0), "XYabcd");
    feed(&mut t, "\x1b[4l");
    assert!(!t.modes().insert);
    feed(&mut t, "Z");
    assert_eq!(text(&t, 0), "XYZbcd");
}

#[test]
fn insert_and_delete_lines_in_region() {
    let mut t = cleared(5, 5);
    feed(&mut t, "r0\r\nr1\r\nr2\r\nr3\r\nr4");
    feed(&mut t, "\x1b[2;4r"); // region rows 1..=3
    feed(&mut t, "\x1b[2;1H\x1b[L"); // insert 1 line at top of region
    assert_eq!(text(&t, 0), "r0   ");
    assert_eq!(text(&t, 1), "     ");
    assert_eq!(text(&t, 2), "r1   ");
    assert_eq!(text(&t, 3), "r2   ");
    assert_eq!(text(&t, 4), "r4   ");
    feed(&mut t, "\x1b[2M"); // delete 2 lines at top of region
    assert_eq!(text(&t, 1), "r2   ");
    assert_eq!(text(&t, 2), "     ");
    assert_eq!(text(&t, 3), "     ");
    assert_eq!(text(&t, 4), "r4   ");
    // Cursor below the region: IL/DL are no-ops.
    feed(&mut t, "\x1b[5;1H\x1b[2L");
    assert_eq!(text(&t, 4), "r4   ");
    assert_eq!(text(&t, 1), "r2   ");
}

#[test]
fn rep_repeats_last_printed_char() {
    let mut t = cleared(10, 2);
    feed(&mut t, "a\x1b[3b");
    assert_eq!(text(&t, 0), "aaaa      ");
    // REP uses the last graphic character, not intermediate control output.
    feed(&mut t, "\r\n\x1b[31mX\x1b[2b");
    assert_eq!(text(&t, 1), "XXX       ");
    let c = t.cell(2, 1).unwrap();
    assert_eq!(c.fg, Color::Indexed(1));
    // REP with no prior printable character is a no-op.
    let mut fresh = cleared(5, 1);
    feed(&mut fresh, "\x1b[3b");
    assert_eq!(text(&fresh, 0), "     ");
}

#[test]
fn erase_uses_current_background_bce() {
    let mut t = cleared(5, 2);
    feed(&mut t, "abcde\x1b[44m\x1b[1;3H\x1b[K");
    let c = t.cell(3, 0).unwrap();
    assert_eq!(c.bg, Color::Indexed(4));
    assert_eq!(c.symbol.as_str(), " ");
    // The blank cells created by scrolling also adopt the current bg.
    feed(&mut t, "\r\nx\r\n");
    let bottom = t.cell(0, 1).unwrap();
    assert_eq!(bottom.bg, Color::Indexed(4));
}

#[test]
fn erase_display_clears_split_wide_characters() {
    let mut t = cleared(6, 2);
    feed(&mut t, "a中b");
    // Erase from the spacer (column 2) onwards: the lead at column 1 must go.
    feed(&mut t, "\x1b[1;3H\x1b[K");
    let row = t.row(0);
    assert_eq!(row[0].symbol.as_str(), "a");
    assert_eq!(row[1].width, 1);
    assert_eq!(row[1].symbol.as_str(), " ");
    assert_eq!(row[2].width, 1);

    let mut t = cleared(6, 1);
    feed(&mut t, "a中b\x1b[1;1H\x1b[2X"); // erase columns 0..1: a + lead of 中
    assert_eq!(t.row(0)[0].symbol.as_str(), " ");
    assert_eq!(t.row(0)[1].width, 1);
    assert_eq!(t.row(0)[2].width, 1);
    assert_eq!(t.row(0)[3].symbol.as_str(), "b");
}

// =====================================================================
// Scrolling
// =====================================================================

#[test]
fn reverse_index_and_ind_nel() {
    let mut t = cleared_scrollback(4, 3, 100);
    feed(&mut t, "a\r\nb\r\nc");
    feed(&mut t, "\x1b[1;1H\x1bM"); // RI at top: content moves down
    assert_eq!(text(&t, 0), "    ");
    assert_eq!(text(&t, 1), "a   ");
    assert_eq!(text(&t, 2), "b   ");
    assert_eq!(cursor_xy(&t), (0, 0));
    // IND moves down keeping column.
    feed(&mut t, "\x1b[2;3H\x1bD");
    assert_eq!(cursor_xy(&t), (2, 2));
    // NEL moves to column 0 of the next line (scrolling at bottom).
    feed(&mut t, "\x1bE");
    assert_eq!(cursor_xy(&t), (0, 2));
    assert_eq!(text(&t, 0), "a   ");
    assert_eq!(text(&t, 1), "b   ");
    assert_eq!(text(&t, 2), "    ");
}

#[test]
fn scroll_down_region_never_pushes_history() {
    let mut t = cleared_scrollback(4, 2, 100);
    feed(&mut t, "a\r\nb");
    let _ = t.take_dirty();
    feed(&mut t, "\x1b[1T"); // SD
    assert_eq!(t.scrollback_len(), 0);
    let d = t.take_dirty();
    assert!(!d.full);
    assert!(d.contains(0) && d.contains(1));
}

#[test]
fn newline_mode_makes_lf_carriage_return() {
    let mut t = cleared(6, 2);
    feed(&mut t, "abc\x1b[20h\nx");
    assert_eq!(cursor_xy(&t), (1, 1));
    assert_eq!(text(&t, 1), "x     ");
}

#[test]
fn linefeed_does_not_reset_column_by_default() {
    let mut t = cleared(6, 2);
    feed(&mut t, "abc\nx");
    assert_eq!(cursor_xy(&t), (4, 1));
    assert_eq!(text(&t, 1), "   x  ");
}

// =====================================================================
// Wide characters and combining marks
// =====================================================================

#[test]
fn overwrite_wide_lead_clears_spacer() {
    let mut t = cleared(6, 1);
    feed(&mut t, "中x\rA");
    let row = t.row(0);
    assert_eq!(row[0].symbol.as_str(), "A");
    assert_eq!(row[1].width, 1);
    assert_eq!(row[2].symbol.as_str(), "x");
}

#[test]
fn overwrite_wide_partner_clears_the_other_half() {
    let mut t = cleared(6, 1);
    feed(&mut t, "中\r\x1b[2GZ"); // cursor column 1 = spacer
    let row = t.row(0);
    assert_eq!(row[0].width, 1);
    assert_eq!(row[0].symbol.as_str(), " ");
    assert_eq!(row[1].symbol.as_str(), "Z");
    assert_eq!(row[1].width, 1);
}

#[test]
fn wide_char_overwrites_another_wide_chars_partner() {
    let mut t = cleared(6, 1);
    feed(&mut t, "中文字");
    // Cells: 中(0,1) 文(2,3) 字(4,5). Write wide at column 1.
    feed(&mut t, "\x1b[1;2H語");
    let row = t.row(0);
    assert_eq!(row[0].width, 1);
    assert_eq!(row[1].symbol.as_str(), "語");
    assert_eq!(row[1].width, 2);
    assert_eq!(row[2].width, 0);
    assert_eq!(row[3].width, 1); // 文's spacer was at 3, blanked
    assert_eq!(row[3].symbol.as_str(), " ");
}

#[test]
fn wide_char_wraps_when_one_column_left() {
    let mut t = cleared(5, 2);
    feed(&mut t, "abcd中");
    assert_eq!(text(&t, 0), "abcd ");
    assert_eq!(text(&t, 1), "中   ");
    assert_eq!(t.cell(0, 1).unwrap().width, 2);
    assert_eq!(t.cell(1, 1).unwrap().width, 0);
    assert_eq!(cursor_xy(&t), (2, 1));
}

#[test]
fn wide_char_at_last_column_without_autowrap_blanks() {
    let mut t = cleared(5, 2);
    feed(&mut t, "\x1b[?7labcd中");
    assert_eq!(text(&t, 0), "abcd ");
    assert_eq!(text(&t, 1), "     ");
    assert_eq!(cursor_xy(&t), (4, 0));
}

#[test]
fn combining_mark_at_wrap_start_attaches_to_previous_line() {
    let mut t = cleared(4, 2);
    // "abcde" wraps: e lands on row 1 col 0, then the combining acute follows.
    feed(&mut t, "abcde\u{0301}");
    assert_eq!(t.cell(0, 1).unwrap().symbol.as_str(), "e\u{0301}");
    assert_eq!(cursor_xy(&t), (1, 1));
}

#[test]
fn combining_mark_without_previous_cell_is_ignored() {
    let mut t = cleared(4, 2);
    feed(&mut t, "\u{0301}a");
    assert_eq!(text(&t, 0), "a   ");
    assert_eq!(cursor_xy(&t), (1, 0));
}

#[test]
fn symbols_are_not_unbounded_by_combining_marks() {
    let mut t = cleared(4, 1);
    feed(&mut t, "a");
    for _ in 0..500 {
        feed(&mut t, "\u{0301}");
    }
    assert!(t.cell(0, 0).unwrap().symbol.len() <= 128);
    assert!(t.cell(0, 0).unwrap().symbol.starts_with('a'));
}

// =====================================================================
// SGR
// =====================================================================

fn cell_style(t: &mut Terminal, sgr: &str) -> (Color, Color, Color, Attrs) {
    feed(t, "\r\x1b[2K\x1b[0m");
    feed(t, &format!("{}\u{2588}", sgr));
    let c = t.cell(0, 0).unwrap().clone();
    (c.fg, c.bg, c.ul_color, c.attrs)
}

#[test]
fn sgr_basic_colors() {
    let mut t = cleared(4, 1);
    let _ = t.take_dirty();
    assert_eq!(cell_style(&mut t, "\x1b[31m").0, Color::Indexed(1));
    assert_eq!(cell_style(&mut t, "\x1b[0;37m").0, Color::Indexed(7));
    assert_eq!(cell_style(&mut t, "\x1b[32m").0, Color::Indexed(2));
    assert_eq!(cell_style(&mut t, "\x1b[90m").0, Color::Indexed(8));
    assert_eq!(cell_style(&mut t, "\x1b[97m").0, Color::Indexed(15));
    assert_eq!(cell_style(&mut t, "\x1b[44m").1, Color::Indexed(4));
    assert_eq!(cell_style(&mut t, "\x1b[47m").1, Color::Indexed(7));
    assert_eq!(cell_style(&mut t, "\x1b[100m").1, Color::Indexed(8));
    assert_eq!(cell_style(&mut t, "\x1b[107m").1, Color::Indexed(15));
    assert_eq!(cell_style(&mut t, "\x1b[31;44m").0, Color::Indexed(1));
    assert_eq!(cell_style(&mut t, "\x1b[31;44;39m").0, Color::Default);
    assert_eq!(cell_style(&mut t, "\x1b[31;44;49m").1, Color::Default);
}

#[test]
fn sgr_attributes_toggle() {
    let mut t = cleared(4, 1);
    assert_eq!(cell_style(&mut t, "\x1b[1m").3, Attrs::BOLD);
    assert_eq!(cell_style(&mut t, "\x1b[2m").3, Attrs::DIM);
    assert_eq!(cell_style(&mut t, "\x1b[1;2;22m").3, Attrs::empty());
    assert_eq!(cell_style(&mut t, "\x1b[3m").3, Attrs::ITALIC);
    assert_eq!(cell_style(&mut t, "\x1b[3;23m").3, Attrs::empty());
    assert_eq!(cell_style(&mut t, "\x1b[5m").3, Attrs::BLINK);
    assert_eq!(cell_style(&mut t, "\x1b[6m").3, Attrs::RAPID_BLINK);
    assert_eq!(cell_style(&mut t, "\x1b[5;6;25m").3, Attrs::empty());
    assert_eq!(cell_style(&mut t, "\x1b[7m").3, Attrs::REVERSE);
    assert_eq!(cell_style(&mut t, "\x1b[7;27m").3, Attrs::empty());
    assert_eq!(cell_style(&mut t, "\x1b[8m").3, Attrs::HIDDEN);
    assert_eq!(cell_style(&mut t, "\x1b[8;28m").3, Attrs::empty());
    assert_eq!(cell_style(&mut t, "\x1b[9m").3, Attrs::STRIKETHROUGH);
    assert_eq!(cell_style(&mut t, "\x1b[9;29m").3, Attrs::empty());
    assert_eq!(cell_style(&mut t, "\x1b[53m").3, Attrs::OVERLINE);
    assert_eq!(cell_style(&mut t, "\x1b[53;55m").3, Attrs::empty());
    assert_eq!(
        cell_style(&mut t, "\x1b[1;3;4;7m").3,
        Attrs::BOLD | Attrs::ITALIC | Attrs::UNDERLINE | Attrs::REVERSE
    );
    assert_eq!(cell_style(&mut t, "\x1b[1;3;4;7;0m").3, Attrs::empty());
}

#[test]
fn sgr_underline_styles() {
    let mut t = cleared(4, 1);
    assert_eq!(cell_style(&mut t, "\x1b[4m").3, Attrs::UNDERLINE);
    assert_eq!(cell_style(&mut t, "\x1b[4;4:0m").3, Attrs::empty());
    assert_eq!(cell_style(&mut t, "\x1b[4:3;4:0m").3, Attrs::empty());
    assert_eq!(cell_style(&mut t, "\x1b[4:2m").3, Attrs::DOUBLE_UNDERLINE);
    assert_eq!(cell_style(&mut t, "\x1b[4:3m").3, Attrs::CURLY_UNDERLINE);
    assert_eq!(cell_style(&mut t, "\x1b[4:4m").3, Attrs::DOTTED_UNDERLINE);
    assert_eq!(cell_style(&mut t, "\x1b[4:5m").3, Attrs::DASHED_UNDERLINE);
    assert_eq!(cell_style(&mut t, "\x1b[4:1m").3, Attrs::UNDERLINE);
    assert_eq!(cell_style(&mut t, "\x1b[21m").3, Attrs::DOUBLE_UNDERLINE);
    assert_eq!(cell_style(&mut t, "\x1b[4:3;24m").3, Attrs::empty());
    assert_eq!(cell_style(&mut t, "\x1b[4:9m").3, Attrs::UNDERLINE);
}

#[test]
fn sgr_extended_colors_semicolon_form() {
    let mut t = cleared(4, 1);
    assert_eq!(cell_style(&mut t, "\x1b[38;5;196m").0, Color::Indexed(196));
    assert_eq!(cell_style(&mut t, "\x1b[48;5;21m").1, Color::Indexed(21));
    assert_eq!(
        cell_style(&mut t, "\x1b[38;2;10;20;30m").0,
        Color::Rgb(10, 20, 30)
    );
    assert_eq!(
        cell_style(&mut t, "\x1b[48;2;255;128;0m").1,
        Color::Rgb(255, 128, 0)
    );
    assert_eq!(cell_style(&mut t, "\x1b[58;5;33m").2, Color::Indexed(33));
    assert_eq!(cell_style(&mut t, "\x1b[58;2;1;2;3m").2, Color::Rgb(1, 2, 3));
    assert_eq!(cell_style(&mut t, "\x1b[58;5;33;59m").2, Color::Default);
    // A 256-color value followed by more attributes keeps parsing.
    assert_eq!(
        cell_style(&mut t, "\x1b[38;5;9;1m").3,
        Attrs::BOLD
    );
    assert_eq!(
        cell_style(&mut t, "\x1b[1;38;5;9m").0,
        Color::Indexed(9)
    );
    // Values above 255 clamp.
    assert_eq!(cell_style(&mut t, "\x1b[38;5;300m").0, Color::Indexed(255));
    assert_eq!(
        cell_style(&mut t, "\x1b[38;2;300;0;0m").0,
        Color::Rgb(255, 0, 0)
    );
}

#[test]
fn sgr_extended_colors_colon_form() {
    let mut t = cleared(4, 1);
    assert_eq!(cell_style(&mut t, "\x1b[38:5:196m").0, Color::Indexed(196));
    assert_eq!(cell_style(&mut t, "\x1b[48:5:4m").1, Color::Indexed(4));
    assert_eq!(
        cell_style(&mut t, "\x1b[38:2::10:20:30m").0,
        Color::Rgb(10, 20, 30)
    );
    assert_eq!(
        cell_style(&mut t, "\x1b[38:2:10:20:30m").0,
        Color::Rgb(10, 20, 30)
    );
    assert_eq!(
        cell_style(&mut t, "\x1b[48:2::1:2:3m").1,
        Color::Rgb(1, 2, 3)
    );
    assert_eq!(
        cell_style(&mut t, "\x1b[58:2::4:5:6m").2,
        Color::Rgb(4, 5, 6)
    );
    assert_eq!(
        cell_style(&mut t, "\x1b[1;38:2::7:8:9;4:3m").3,
        Attrs::BOLD | Attrs::CURLY_UNDERLINE
    );
}

#[test]
fn sgr_state_persists_across_lines_and_resets() {
    let mut t = cleared(6, 2);
    feed(&mut t, "\x1b[1;31mab\r\ncd\x1b[0mef");
    assert_eq!(t.cell(0, 1).unwrap().fg, Color::Indexed(1));
    assert!(t.cell(0, 1).unwrap().attrs.contains(Attrs::BOLD));
    assert_eq!(t.cell(2, 1).unwrap().fg, Color::Default);
    assert_eq!(t.cell(2, 1).unwrap().attrs, Attrs::empty());
    // `CSI m` with no parameters is a reset.
    feed(&mut t, "\x1b[31m\x1b[mX");
    assert_eq!(t.cell(3, 1).unwrap().fg, Color::Default);
}

#[test]
fn sgr_does_not_rewrite_existing_cells() {
    let mut t = cleared(4, 1);
    feed(&mut t, "a\x1b[31mb\x1b[0mc");
    assert_eq!(t.cell(0, 0).unwrap().fg, Color::Default);
    assert_eq!(t.cell(1, 0).unwrap().fg, Color::Indexed(1));
    assert_eq!(t.cell(2, 0).unwrap().fg, Color::Default);
}

#[test]
fn sgr_initially_empty_parameters_and_unknown_codes() {
    let mut t = cleared(4, 1);
    // Unknown codes are ignored; malformed extended colors do not consume
    // following unrelated parameters in a way that breaks parsing.
    let (fg, _bg, _ul, attrs) = cell_style(&mut t, "\x1b[1;38;9;4m");
    // 38 with an unknown color-space selector is ignored; 9 and 4 are then
    // interpreted as SGR 9 (strikethrough) and SGR 4 (underline).
    assert_eq!(attrs, Attrs::BOLD | Attrs::UNDERLINE | Attrs::STRIKETHROUGH);
    assert_eq!(fg, Color::Default);
    // Truncated truecolor at end of sequence does not panic.
    let _ = cell_style(&mut t, "\x1b[38;2;1;2m");
    let _ = cell_style(&mut t, "\x1b[38m");
    let _ = cell_style(&mut t, "\x1b[38;5m");
}

// =====================================================================
// Alternate screen
// =====================================================================

#[test]
fn alt_screen_1049_preserves_primary_and_restores_cursor() {
    let mut t = cleared_scrollback(6, 3, 100);
    feed(&mut t, "p1\r\np2\x1b[2;3H\x1b[32m");
    // Enter alt: cleared, cursor homed.
    feed(&mut t, "\x1b[?1049h");
    assert!(t.modes().alternate_screen);
    assert_eq!(cursor_xy(&t), (0, 0));
    assert_eq!(text(&t, 0), "      ");
    assert_eq!(t.max_scroll_offset(), 0);
    feed(&mut t, "alt\r\ntext");
    assert_eq!(text(&t, 0), "alt   ");
    assert_eq!(text(&t, 1), "text  ");
    // Scrolling the alt screen must not add history.
    for _ in 0..5 {
        feed(&mut t, "\r\nline");
    }
    assert_eq!(t.scrollback_len(), 0);
    // Leave alt: primary restored, cursor and pen restored.
    feed(&mut t, "\x1b[?1049l");
    assert!(!t.modes().alternate_screen);
    assert_eq!(text(&t, 0), "p1    ");
    assert_eq!(text(&t, 1), "p2    ");
    assert_eq!(cursor_xy(&t), (2, 1));
    feed(&mut t, "X");
    assert_eq!(t.cell(2, 1).unwrap().fg, Color::Indexed(2));
    // Entering alt again starts from a cleared grid.
    feed(&mut t, "\x1b[?1049h");
    assert_eq!(text(&t, 0), "      ");
    assert_eq!(text(&t, 1), "      ");
    assert_eq!(cursor_xy(&t), (0, 0));
}

#[test]
fn alt_screen_47_and_1047_and_1048() {
    let mut t = cleared(6, 2);
    feed(&mut t, "main\x1b[?47h");
    assert!(t.modes().alternate_screen);
    assert_eq!(text(&t, 0), "      ");
    feed(&mut t, "alt");
    assert_eq!(text(&t, 0), "alt   ");
    feed(&mut t, "\x1b[?47l");
    assert!(!t.modes().alternate_screen);
    assert_eq!(text(&t, 0), "main  ");

    // ?1047 clears the alt screen on exit.
    feed(&mut t, "\x1b[?1047h");
    assert_eq!(text(&t, 0), "      ");
    feed(&mut t, "temp");
    feed(&mut t, "\x1b[?1047l");
    assert_eq!(text(&t, 0), "main  ");
    feed(&mut t, "\x1b[?1047h");
    assert_eq!(text(&t, 0), "      ");

    // ?1048 saves/restores cursor without switching screens.
    let mut t = cleared(6, 2);
    feed(&mut t, "\x1b[2;4H\x1b[?1048h\x1b[1;1H\x1b[?1048l");
    assert_eq!(cursor_xy(&t), (3, 1));
    assert!(!t.modes().alternate_screen);
}

#[test]
fn alt_screen_switch_marks_full_dirty() {
    let mut t = cleared(6, 2);
    feed(&mut t, "x");
    let _ = t.take_dirty();
    feed(&mut t, "\x1b[?1049h");
    assert!(t.take_dirty().full);
    let _ = t.take_dirty();
    feed(&mut t, "\x1b[?1049l");
    assert!(t.take_dirty().full);
}

#[test]
fn scrollback_hidden_and_offset_reset_while_in_alt() {
    let mut t = cleared_scrollback(4, 2, 100);
    for i in 0..5 {
        feed(&mut t, &format!("L{}\r\n", i));
    }
    assert!(t.scrollback_len() >= 2);
    t.set_scroll_offset(2);
    feed(&mut t, "\x1b[?1049h");
    assert_eq!(t.scroll_offset(), 0);
    assert_eq!(t.max_scroll_offset(), 0);
    t.set_scroll_offset(5);
    assert_eq!(t.scroll_offset(), 0);
    feed(&mut t, "\x1b[?1049l");
    assert_eq!(t.scroll_offset(), 0);
    assert_eq!(t.max_scroll_offset(), t.scrollback_len());
}

#[test]
fn alt_screen_resize_adjusts_both_screens() {
    let mut t = cleared(6, 3);
    feed(&mut t, "main");
    feed(&mut t, "\x1b[?1049halt");
    t.resize(4, 2);
    assert_eq!(t.cols(), 4);
    assert_eq!(t.rows(), 2);
    assert_eq!(text(&t, 0), "alt ");
    feed(&mut t, "\x1b[?1049l");
    assert_eq!(text(&t, 0), "main");
}

// =====================================================================
// Charsets
// =====================================================================

#[test]
fn dec_special_graphics_g0() {
    let mut t = cleared(8, 1);
    feed(&mut t, "\x1b(0lqk\x1b(Bq");
    assert_eq!(text(&t, 0), "┌─┐q    ");
}

#[test]
fn charset_g1_with_shift_out_and_shift_in() {
    let mut t = cleared(8, 1);
    feed(&mut t, "\x1b)0a\x0ex\x0fy\x1b(0");
    // 'a' is ASCII; SO selects G1 (DEC graphics): x -> │; SI selects G0.
    assert_eq!(text(&t, 0), "a│y     ");
    // G0 is now DEC Special Graphics.
    feed(&mut t, "\x1b(B");
    feed(&mut t, "q");
    assert_eq!(t.cell(3, 0).unwrap().symbol.as_str(), "q");
}

#[test]
fn graphic_charset_maps_common_box_characters() {
    let mut t = cleared(10, 1);
    feed(&mut t, "\x1b(0jklmnq\x1b(B");
    assert_eq!(text(&t, 0), "┘┐┌└┼─    ");
}

// =====================================================================
// Modes
// =====================================================================

#[test]
fn private_modes_flags() {
    let mut t = cleared(10, 3);
    feed(&mut t, "\x1b[?1h\x1b[?2004h\x1b[?1004h\x1b[?1006h\x1b[?1007h\x1b[?2026h\x1b[?12h");
    let m = t.modes();
    assert!(m.application_cursor);
    assert!(m.bracketed_paste);
    assert!(m.focus_events);
    assert!(m.mouse_sgr);
    assert!(m.alternate_scroll);
    assert!(m.synchronized_output);
    assert!(m.cursor_blink);
    feed(&mut t, "\x1b[?1l\x1b[?2004l\x1b[?1004l\x1b[?1006l\x1b[?1007l\x1b[?2026l\x1b[?12l");
    let m = t.modes();
    assert!(!m.application_cursor);
    assert!(!m.bracketed_paste);
    assert!(!m.focus_events);
    assert!(!m.mouse_sgr);
    assert!(!m.alternate_scroll);
    assert!(!m.synchronized_output);
    assert!(!m.cursor_blink);
}

#[test]
fn mouse_tracking_modes() {
    let mut t = cleared(10, 3);
    feed(&mut t, "\x1b[?1000h");
    assert_eq!(t.modes().mouse_mode, MouseMode::X10);
    feed(&mut t, "\x1b[?1002h");
    assert_eq!(t.modes().mouse_mode, MouseMode::ButtonEvent);
    feed(&mut t, "\x1b[?1003h");
    assert_eq!(t.modes().mouse_mode, MouseMode::AnyEvent);
    // Disabling a mode that is not the active one leaves tracking on.
    feed(&mut t, "\x1b[?1000l");
    assert_eq!(t.modes().mouse_mode, MouseMode::AnyEvent);
    feed(&mut t, "\x1b[?1003l");
    assert_eq!(t.modes().mouse_mode, MouseMode::None);
    feed(&mut t, "\x1b[?1000h\x1b[?1000l");
    assert_eq!(t.modes().mouse_mode, MouseMode::None);
}

#[test]
fn application_keypad_mode_from_esc_equals() {
    let mut t = cleared(10, 3);
    feed(&mut t, "\x1b=");
    assert!(t.modes().application_keypad);
    feed(&mut t, "\x1b>");
    assert!(!t.modes().application_keypad);
}

#[test]
fn reverse_video_mode_marks_full_dirty() {
    let mut t = cleared(6, 2);
    feed(&mut t, "abc");
    let _ = t.take_dirty();
    feed(&mut t, "\x1b[?5h");
    assert!(t.modes().reverse_video);
    assert!(t.take_dirty().full);
    let _ = t.take_dirty();
    // Re-enabling an already-set mode is not structural.
    feed(&mut t, "\x1b[?5h");
    assert!(t.take_dirty().is_empty());
    feed(&mut t, "\x1b[?5l");
    assert!(!t.modes().reverse_video);
    assert!(t.take_dirty().full);
}

#[test]
fn autowrap_mode_toggle() {
    let mut t = cleared(4, 2);
    feed(&mut t, "\x1b[?7labcde");
    assert_eq!(text(&t, 0), "abce");
    assert_eq!(text(&t, 1), "    ");
    feed(&mut t, "\x1b[?7h\r\nxyz");
    assert_eq!(text(&t, 1), "xyz ");
}

#[test]
fn decstr_soft_reset_keeps_content_and_history() {
    let mut t = cleared_scrollback(6, 2, 100);
    for i in 0..4 {
        feed(&mut t, &format!("L{}\r\n", i));
    }
    feed(&mut t, "\x1b[?1049h");
    feed(&mut t, "\x1b[?25l\x1b[?7l\x1b[?1h\x1b[4h\x1b[31m\x1b[2;2r");
    let hist = t.scrollback_len();
    assert!(hist > 0);

    feed(&mut t, "\x1b[!p");
    let m = t.modes();
    assert!(m.cursor_visible);
    assert!(m.autowrap);
    assert!(!m.application_cursor);
    assert!(!m.insert);
    assert!(!m.alternate_screen);
    assert_eq!(t.scrollback_len(), hist);
    // Content of the primary screen is retained.
    assert!(!text(&t, 0).trim().is_empty());
    // Pen was reset: next char written has default colors.
    feed(&mut t, "\x1b[1;1HZ");
    let c = t.cell(0, 0).unwrap();
    assert_eq!(c.fg, Color::Default);
    // Scroll region was reset: LF at the bottom scrolls the full screen.
    feed(&mut t, "\x1b[2;1H\r\n");
    assert_eq!(t.scrollback_len(), hist + 1);
}

#[test]
fn ris_full_reset_clears_everything() {
    let mut t = cleared_scrollback(6, 2, 100);
    for i in 0..4 {
        feed(&mut t, &format!("L{}\r\n", i));
    }
    feed(&mut t, "\x1b]2;title\x07\x1b[31m\x1b[?2004h\x1b[?1049halt");
    feed(&mut t, "\x1bc");
    assert!(!t.modes().bracketed_paste);
    assert!(!t.modes().alternate_screen);
    assert_eq!(t.scrollback_len(), 0);
    assert_eq!(t.scroll_offset(), 0);
    assert_eq!(t.title(), "");
    assert_eq!(cursor_xy(&t), (0, 0));
    for y in 0..2 {
        assert_eq!(text(&t, y), "      ");
    }
    let _ = t.take_events();
    feed(&mut t, "\x1b[31mX");
    assert_eq!(t.cell(0, 0).unwrap().fg, Color::Indexed(1));
}

#[test]
fn decaln_fills_screen_with_e() {
    let mut t = cleared(4, 2);
    feed(&mut t, "ab\x1b[2;3r\x1b[2;2H\x1b#8");
    assert_eq!(text(&t, 0), "EEEE");
    assert_eq!(text(&t, 1), "EEEE");
    assert_eq!(cursor_xy(&t), (0, 0));
    // Margins were reset.
    feed(&mut t, "\x1b[1;1H\x1b[1S");
    assert_eq!(text(&t, 0), "EEEE");
    assert_eq!(text(&t, 1), "    ");
}

// =====================================================================
// OSC and events
// =====================================================================

#[test]
fn osc_title_bel_and_st_terminators() {
    let mut t = cleared(10, 2);
    feed(&mut t, "\x1b]2;hello world\x07");
    assert_eq!(t.title(), "hello world");
    assert_eq!(t.take_events(), vec![TermEvent::Title("hello world".into())]);
    // Setting the same title again emits no duplicate event.
    feed(&mut t, "\x1b]2;hello world\x1b\\");
    assert!(t.take_events().is_empty());
    // OSC 0 sets the title too; ST (ESC \) terminator works.
    feed(&mut t, "\x1b]0;a;b;c\x1b\\");
    assert_eq!(t.title(), "a;b;c");
    assert_eq!(t.take_events(), vec![TermEvent::Title("a;b;c".into())]);
    feed(&mut t, "\x1b]2;\x07");
    assert_eq!(t.title(), "");
    assert_eq!(t.take_events(), vec![TermEvent::Title(String::new())]);
}

#[test]
fn osc_7_working_directory() {
    let mut t = cleared(10, 2);
    feed(&mut t, "\x1b]7;file://host/tmp/my%20dir\x07");
    assert_eq!(t.current_dir(), Some("/tmp/my dir"));
    assert_eq!(
        t.take_events(),
        vec![TermEvent::WorkingDirectory("/tmp/my dir".into())]
    );
    feed(&mut t, "\x1b]7;file://host/tmp/my%20dir\x1b\\");
    assert!(t.take_events().is_empty());
    // Non-file URIs are ignored.
    feed(&mut t, "\x1b]7;http://example.com/x\x07");
    assert_eq!(t.current_dir(), Some("/tmp/my dir"));
    // UTF-8 percent escapes.
    feed(&mut t, "\x1b]7;file:///home/%E4%B8%AD%E6%96%87\x07");
    assert_eq!(t.current_dir(), Some("/home/中文"));
}

#[test]
fn osc_8_hyperlinks() {
    let mut t = cleared(10, 2);
    feed(&mut t, "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\ plain");
    let c = t.cell(0, 0).unwrap();
    let id = c.hyperlink.expect("hyperlink id");
    assert_eq!(t.hyperlink(id), Some("https://example.com"));
    assert_eq!(t.cell(3, 0).unwrap().hyperlink, Some(id));
    assert_eq!(t.cell(5, 0).unwrap().hyperlink, None);
    let events = t.take_events();
    assert_eq!(
        events,
        vec![
            TermEvent::Hyperlink {
                uri: Some("https://example.com".into()),
                id: None
            },
            TermEvent::Hyperlink {
                uri: None,
                id: None
            }
        ]
    );
    // Hyperlink ids are interned: reusing the URI yields the same id.
    feed(&mut t, "\x1b]8;id=abc;https://example.com/a;b\x07X\x1b]8;;\x07");
    let c = t.cell(0, 1).unwrap();
    let id2 = c.hyperlink.unwrap();
    assert_eq!(t.hyperlink(id2), Some("https://example.com/a;b"));
    let (uri, link_id) = t.hyperlink_info(id2).unwrap();
    assert_eq!(uri, "https://example.com/a;b");
    assert_eq!(link_id, Some("abc"));
    let events = t.take_events();
    assert!(matches!(
        &events[0],
        TermEvent::Hyperlink { uri: Some(u), id: Some(i) } if u == "https://example.com/a;b" && i == "abc"
    ));
    // A hyperlink stays attached across wrapped rows.
    let mut t = cleared(3, 2);
    feed(&mut t, "\x1b]8;;https://x\x07abcd\x1b]8;;\x07");
    let id = t.cell(0, 0).unwrap().hyperlink.unwrap();
    assert_eq!(t.cell(2, 0).unwrap().hyperlink, Some(id));
    assert_eq!(t.cell(0, 1).unwrap().hyperlink, Some(id));
    assert_eq!(t.cell(1, 1).unwrap().hyperlink, None);
}

#[test]
fn osc_52_clipboard_store_and_query() {
    let mut t = cleared(10, 2);
    feed(&mut t, "\x1b]52;c;aGVsbG8gd29ybGQ=\x07");
    assert_eq!(
        t.take_events(),
        vec![TermEvent::ClipboardStore {
            selection: ClipboardSelection::Clipboard,
            data: "hello world".into()
        }]
    );
    feed(&mut t, "\x1b]52;p;cHJpbWFyeQ==\x1b\\");
    assert_eq!(
        t.take_events(),
        vec![TermEvent::ClipboardStore {
            selection: ClipboardSelection::Primary,
            data: "primary".into()
        }]
    );
    feed(&mut t, "\x1b]52;s;c2Vs\x07");
    assert_eq!(
        t.take_events(),
        vec![TermEvent::ClipboardStore {
            selection: ClipboardSelection::Select,
            data: "sel".into()
        }]
    );
    feed(&mut t, "\x1b]52;c;?\x07");
    assert_eq!(
        t.take_events(),
        vec![TermEvent::ClipboardQuery {
            selection: ClipboardSelection::Clipboard
        }]
    );
    // Empty payload clears the selection.
    feed(&mut t, "\x1b]52;c;\x07");
    assert_eq!(
        t.take_events(),
        vec![TermEvent::ClipboardStore {
            selection: ClipboardSelection::Clipboard,
            data: String::new()
        }]
    );
    // Invalid base64 is ignored without emitting an event or panicking.
    feed(&mut t, "\x1b]52;c;!!!not-base64!!!\x07");
    assert!(t.take_events().is_empty());
}

#[test]
fn bell_and_ignored_oscs() {
    let mut t = cleared(10, 2);
    feed(&mut t, "\x07");
    assert_eq!(t.take_events(), vec![TermEvent::Bell]);
    // OSC 1 (icon) and unknown OSC codes are ignored.
    feed(&mut t, "\x1b]1;icon\x07\x1b]999;whatever\x07\x1b]133;A\x07");
    assert!(t.take_events().is_empty());
    assert_eq!(t.title(), "");
}

#[test]
fn huge_unterminated_osc_is_bounded_and_recovers() {
    let mut t = cleared(10, 2);
    // Well over the 64 KiB parser buffer; must not grow without bound and
    // must not panic.
    feed(&mut t, "\x1b]2;");
    let chunk = vec![b'A'; 8192];
    for _ in 0..32 {
        t.feed(&chunk);
    }
    feed(&mut t, "\x07");
    let _ = t.take_events();
    feed(&mut t, "ok");
    assert_eq!(text(&t, 0), "ok        ");
}

#[test]
fn dcs_and_other_strings_are_ignored() {
    let mut t = cleared(10, 2);
    feed(&mut t, "a\x1bPq#0;2;0;0;0#0~~\x1b\\b");
    assert_eq!(text(&t, 0), "ab        ");
    // APC (ESC _ ... ST) and PM (ESC ^ ... ST) payloads are discarded.
    feed(&mut t, "\r\x1b_apc data\x1b\\X\x1b^pm data\x1b\\Y");
    assert_eq!(text(&t, 0), "XY        ");
}

// =====================================================================
// Device responses
// =====================================================================

#[test]
fn device_attributes() {
    let mut t = cleared(10, 2);
    feed(&mut t, "\x1b[c");
    assert_eq!(t.take_responses(), b"\x1b[?62;c");
    feed(&mut t, "\x1b[0c");
    assert_eq!(t.take_responses(), b"\x1b[?62;c");
    feed(&mut t, "\x1b[>c");
    assert_eq!(t.take_responses(), b"\x1b[>0;10;1c");
    feed(&mut t, "\x1b[>0c");
    assert_eq!(t.take_responses(), b"\x1b[>0;10;1c");
    feed(&mut t, "\x1b[=c");
    assert_eq!(t.take_responses(), b"\x1bP!|00000000\x1b\\");
    // ESC Z (DECID) also answers with DA1.
    feed(&mut t, "\x1bZ");
    assert_eq!(t.take_responses(), b"\x1b[?62;c");
}

#[test]
fn device_status_reports() {
    let mut t = cleared(10, 5);
    feed(&mut t, "\x1b[3;4H\x1b[6n");
    assert_eq!(t.take_responses(), b"\x1b[3;4R");
    feed(&mut t, "\x1b[5n");
    assert_eq!(t.take_responses(), b"\x1b[0n");
    feed(&mut t, "\x1b[?6n");
    assert_eq!(t.take_responses(), b"\x1b[?3;4R");
    feed(&mut t, "\x1b[?15n");
    assert_eq!(t.take_responses(), b"\x1b[?13n");
    // Unknown DSR queries produce no response.
    feed(&mut t, "\x1b[99n\x1b[?99n");
    assert!(t.take_responses().is_empty());
    // CPR after a pending wrap reports the last column.
    let mut t = cleared(4, 2);
    feed(&mut t, "abcd\x1b[6n");
    assert_eq!(t.take_responses(), b"\x1b[1;4R");
}

#[test]
fn decrqm_reports_mode_status() {
    let mut t = cleared(10, 3);
    // ?25 is set by default, ?1 is reset, ?9999 is unrecognized.
    feed(&mut t, "\x1b[?25$p");
    assert_eq!(t.take_responses(), b"\x1b[?25;1$y");
    feed(&mut t, "\x1b[?1$p");
    assert_eq!(t.take_responses(), b"\x1b[?1;2$y");
    feed(&mut t, "\x1b[?9999$p");
    assert_eq!(t.take_responses(), b"\x1b[?9999;0$y");
    feed(&mut t, "\x1b[?1h\x1b[?25l\x1b[?2004h\x1b[?1003h\x1b[?1006h");
    feed(&mut t, "\x1b[?1$p\x1b[?25$p\x1b[?2004$p\x1b[?1003$p\x1b[?1006$p\x1b[?1000$p");
    assert_eq!(
        t.take_responses(),
        b"\x1b[?1;1$y\x1b[?25;2$y\x1b[?2004;1$y\x1b[?1003;1$y\x1b[?1006;1$y\x1b[?1000;2$y"
    );
    // ANSI modes (SM/RM) report without the '?' marker.
    feed(&mut t, "\x1b[4h\x1b[4$p\x1b[20$p");
    assert_eq!(t.take_responses(), b"\x1b[4;1$y\x1b[20;2$y");
}

// =====================================================================
// Dirty-row tracking
// =====================================================================

#[test]
fn printing_marks_only_the_affected_row() {
    let mut t = cleared(10, 5);
    feed(&mut t, "\x1b[4;1H"); // move cursor to row 3
    let _ = t.take_dirty();
    feed(&mut t, "x");
    let d = t.take_dirty();
    assert!(!d.full);
    assert_eq!(d.rows, vec![3]);
    assert!(t.take_dirty().is_empty());
    // Printing at the row start after CR stays on the same row.
    feed(&mut t, "\ry");
    assert_eq!(t.take_dirty().rows, vec![3]);
}

#[test]
fn cursor_movement_marks_old_and_new_rows() {
    let mut t = cleared(10, 5);
    feed(&mut t, "\x1b[4;1H");
    let _ = t.take_dirty();
    feed(&mut t, "\x1b[2;1H");
    let d = t.take_dirty();
    assert!(!d.full);
    assert_eq!(d.rows, vec![1, 3]);
    // Moving within the same row marks that row.
    feed(&mut t, "\x1b[2;5H");
    assert_eq!(t.take_dirty().rows, vec![1]);
}

#[test]
fn autowrap_dirty_marks_both_rows() {
    let mut t = cleared(4, 3);
    feed(&mut t, "abcd");
    let _ = t.take_dirty();
    feed(&mut t, "e"); // wraps from row 0 to row 1
    let d = t.take_dirty();
    assert!(!d.full);
    assert_eq!(d.rows, vec![0, 1]);
    // At the bottom, wrapping scrolls and dirties the whole viewport.
    feed(&mut t, "\x1b[3;1H");
    let _ = t.take_dirty();
    feed(&mut t, "wxyzQ");
    let d = t.take_dirty();
    assert_eq!(d.rows, vec![0, 1, 2]);
}

#[test]
fn erase_and_edit_operations_mark_only_their_rows() {
    let mut t = cleared(8, 5);
    feed(&mut t, "ab\r\ncd\r\nef\r\ngh\r\nij\x1b[2;1H");
    let _ = t.take_dirty();
    feed(&mut t, "\x1b[K");
    assert_eq!(t.take_dirty().rows, vec![1]);
    feed(&mut t, "\x1b[2;1H\x1b[2X");
    assert_eq!(t.take_dirty().rows, vec![1]);
    feed(&mut t, "\x1b[2;1H\x1b[1@");
    assert_eq!(t.take_dirty().rows, vec![1]);
    feed(&mut t, "\x1b[2;1H\x1b[1P");
    assert_eq!(t.take_dirty().rows, vec![1]);
    feed(&mut t, "\x1b[2J");
    assert_eq!(t.take_dirty().rows, vec![0, 1, 2, 3, 4]);
}

#[test]
fn scrolling_marks_the_region_rows() {
    let mut t = cleared(4, 4);
    feed(&mut t, "a\r\nb\r\nc\r\nd");
    feed(&mut t, "\x1b[2;3r\x1b[3;1H");
    let _ = t.take_dirty();
    feed(&mut t, "\n");
    let d = t.take_dirty();
    assert!(!d.full);
    assert_eq!(d.rows, vec![1, 2]);
}

// =====================================================================
// Robustness and parser streaming
// =====================================================================

#[test]
fn sequences_split_across_feed_calls() {
    let mut t = cleared(6, 2);
    for chunk in ["\x1b", "[", "3", "1", "m", "R", "\x1b", "]", "2", ";", "t", "i", "t", "l", "e", "\x07"] {
        feed(&mut t, chunk);
    }
    assert_eq!(t.cell(0, 0).unwrap().fg, Color::Indexed(1));
    assert_eq!(t.title(), "title");
}

#[test]
fn utf8_split_across_feed_calls() {
    let mut t = cleared(6, 2);
    let bytes = "中a".as_bytes();
    for &b in bytes {
        t.feed(&[b]);
    }
    assert_eq!(text(&t, 0), "中a   ");
    assert_eq!(t.cell(0, 0).unwrap().width, 2);
}

#[test]
fn invalid_utf8_does_not_panic_and_recovers() {
    let mut t = cleared(6, 2);
    t.feed(&[0xff, 0xfe, 0x80, 0x81]);
    feed(&mut t, "ok");
    assert!(text(&t, 0).contains("ok"));
    t.feed(&[0xc3, b'\n', b'a']);
}

#[test]
fn random_bytes_never_panic() {
    let mut t = Terminal::with_scrollback(20, 6, 50);
    let mut state: u64 = 0x1234_5678_9abc_def0;
    let mut chunk = Vec::with_capacity(97);
    for round in 0..400 {
        chunk.clear();
        for _ in 0..97 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let b = (state >> 33) as u8;
            // Bias towards escape and control bytes so control paths are hit.
            let b = match round % 4 {
                0 => b,
                1 => [0x1b, b'[', b'?', b']', b';', b'0', b'9', b'm'][(b as usize) % 8],
                2 => [0x1b, b'(', b'0', b')', b'#', b'8', 0x0e, 0x0f][(b as usize) % 8],
                _ => b & 0x3f,
            };
            chunk.push(b);
        }
        t.feed(&chunk);
        let d = t.take_dirty();
        let _ = d.is_empty();
        let _ = t.take_responses();
        let _ = t.take_events();
        // Keep the terminal in a valid state; occasionally exercise resize.
        if round % 40 == 0 {
            t.resize(1 + (round as usize % 30), 1 + (round as usize % 9));
        }
    }
}

#[test]
fn all_single_bytes_do_not_panic() {
    for b in 0u16..=255 {
        let mut t = cleared(8, 3);
        t.feed(&[b as u8]);
        t.feed(b"after");
    }
    // Every escape-introduced byte followed by a printable char.
    for b in 0x20u8..=0x7e {
        let mut t = cleared(8, 3);
        t.feed(&[0x1b, b]);
        t.feed(b"x");
        let mut t = cleared(8, 3);
        t.feed(&[0x1b, b'[', b'?', b]);
        t.feed(b"x");
        let mut t = cleared(8, 3);
        t.feed(&[0x1b, b']', b'2', b';', b]);
        t.feed(b"\x07x");
    }
}

#[test]
fn resize_to_zero_is_clamped_and_terminal_stays_usable() {
    let mut t = cleared(6, 2);
    feed(&mut t, "abc");
    t.resize(0, 0);
    assert_eq!((t.cols(), t.rows()), (1, 1));
    feed(&mut t, "Z");
    assert_eq!(t.cols(), 1);
}

#[test]
fn one_column_terminal_handles_wide_chars_and_wrapping() {
    let mut t = Terminal::new(1, 4);
    let _ = t.take_dirty();
    feed(&mut t, "ab中c");
    // Each narrow character wraps; the wide character is replaced by a blank
    // that consumes the single column.
    assert_eq!(text(&t, 0), "a");
    assert_eq!(text(&t, 1), "b");
    assert_eq!(text(&t, 2), " ");
    assert_eq!(text(&t, 3), "c");
    assert_eq!(t.cols(), 1);
    assert!(t.has_pending_wrap());
    // The terminal keeps working and scrolls at the bottom.
    feed(&mut t, "Z");
    assert_eq!(t.scrollback_len(), 1);
    assert_eq!(text(&t, 0), "b");
    assert_eq!(text(&t, 2), "c");
    assert_eq!(text(&t, 3), "Z");
}

#[test]
fn huge_csi_parameter_values_do_not_overflow() {
    let mut t = cleared(10, 4);
    feed(&mut t, "\x1b[999999999999999999;99999999999999999H");
    feed(&mut t, "\x1b[99999999A\x1b[99999999B\x1b[99999999C\x1b[99999999D");
    feed(&mut t, "\x1b[99999999@\x1b[99999999P\x1b[99999999L\x1b[99999999M");
    feed(&mut t, "\x1b[99999999S\x1b[99999999T\x1b[99999999X\x1b[99999999b");
    feed(&mut t, "\x1b[2;3r\x1b[2;1H\x1b[99999999L\x1b[99999999M");
    feed(&mut t, "ok");
    let _ = cursor_xy(&t);
    let _ = take_text(&mut t, 0);
}

// =====================================================================
// Input encoding round trip against the terminal's modes
// =====================================================================

#[test]
fn input_encoders_honour_terminal_modes() {
    let mut t = cleared(10, 3);
    let mut modes = t.modes();
    let k = |key: Key, modifiers: Modifiers| KeyInput::new(key, modifiers);
    assert_eq!(encode_key(&k(Key::Up, Modifiers::empty()), &modes), b"\x1b[A");
    feed(&mut t, "\x1b[?1h");
    modes = t.modes();
    assert_eq!(encode_key(&k(Key::Up, Modifiers::empty()), &modes), b"\x1bOA");
    // Bracketed paste follows mode ?2004.
    assert_eq!(encode_paste("a\nb", modes.bracketed_paste), b"a\rb");
    feed(&mut t, "\x1b[?2004h");
    modes = t.modes();
    assert_eq!(encode_paste("a\nb", modes.bracketed_paste), b"\x1b[200~a\rb\x1b[201~");
    // Mouse events only when tracking is on; SGR follows ?1006.
    let click = MouseInput {
        button: MouseButton::Left,
        action: MouseAction::Press,
        col: 2,
        row: 1,
        modifiers: Modifiers::empty(),
    };
    assert!(encode_mouse(&click, &modes).is_none());
    feed(&mut t, "\x1b[?1000h");
    modes = t.modes();
    assert_eq!(
        encode_mouse(&click, &modes).unwrap(),
        vec![0x1b, b'[', b'M', 32, 35, 34]
    );
    feed(&mut t, "\x1b[?1006h");
    modes = t.modes();
    assert_eq!(
        encode_mouse(&click, &modes).unwrap(),
        b"\x1b[<0;3;2M"
    );
    // Focus events are stateless encodings gated on ?1004 by the caller.
    feed(&mut t, "\x1b[?1004h");
    assert!(t.modes().focus_events);
    assert_eq!(encode_focus(true), b"\x1b[I");
    assert_eq!(encode_focus(false), b"\x1b[O");
}

#[test]
fn modes_type_has_expected_defaults_and_is_copy() {
    let m: Modes = Modes::default();
    let m2 = m;
    assert_eq!(m, m2);
    assert!(m.cursor_visible && m.autowrap);
    assert_eq!(m.mouse_mode, MouseMode::None);
}

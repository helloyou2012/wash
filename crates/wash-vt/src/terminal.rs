//! The cell grid and screen logic of the terminal emulator.
//!
//! `Terminal` owns two screens (primary and alternate), a bounded scrollback
//! ring for the primary screen, the cursor, pen (SGR state), modes, tab stops,
//! the OSC hyperlink table and the dirty-row tracker. Byte-level parsing lives
//! in [`crate::handler`]; this module implements the semantics those handlers
//! drive.

use std::collections::VecDeque;

use compact_str::CompactString;

use crate::cell::{
    Attrs, Cell, Color, Cursor, CursorStyle, Dirty, Modes, TermEvent,
};

/// Size of the OSC/DCS raw accumulation buffer inside `vte`. Payloads larger
/// than this are truncated by the parser, bounding memory for hostile output.
pub(crate) const OSC_BUF: usize = 64 * 1024;

/// Default number of lines kept in scrollback.
pub const DEFAULT_SCROLLBACK: usize = 10_000;

/// Upper limit of distinct OSC 8 hyperlink entries kept in the arena.
pub(crate) const MAX_HYPERLINKS: usize = 4096;

/// Default tab stop interval.
pub(crate) const TAB_WIDTH: usize = 8;

/// Maximum bytes accumulated in a single cell's symbol (combining marks).
const MAX_SYMBOL_BYTES: usize = 128;

/// One row of cells, plus whether it is a soft-wrapped continuation.
#[derive(Clone, Debug)]
pub(crate) struct Line {
    pub(crate) cells: Vec<Cell>,
    pub(crate) wrapped: bool,
}

impl Line {
    pub(crate) fn blank_with(cols: usize, erase: &Cell) -> Self {
        Self {
            cells: vec![erase.clone(); cols],
            wrapped: false,
        }
    }
}

/// Graphic rendition state (SGR).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pen {
    pub(crate) fg: Color,
    pub(crate) bg: Color,
    pub(crate) ul_color: Color,
    pub(crate) attrs: Attrs,
}

impl Default for Pen {
    fn default() -> Self {
        Self {
            fg: Color::Default,
            bg: Color::Default,
            ul_color: Color::Default,
            attrs: Attrs::empty(),
        }
    }
}

/// Character set selected into G0 or G1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum Charset {
    #[default]
    Ascii,
    DecSpecial,
}

/// Cursor state saved by DECSC (`ESC 7`), SCOSC (`CSI s`), DECSCUSR-less
/// save/restore and the alternate-screen transitions.
#[derive(Clone, Debug)]
pub(crate) struct SavedCursor {
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) pending_wrap: bool,
    pub(crate) pen: Pen,
    pub(crate) origin_mode: bool,
    pub(crate) charsets: [Charset; 2],
    pub(crate) active_charset: usize,
}

/// One of the two screens. The alternate screen keeps its own saved cursor
/// slot, mirroring xterm.
#[derive(Clone, Debug)]
pub(crate) struct Screen {
    pub(crate) lines: Vec<Line>,
    pub(crate) saved: Option<SavedCursor>,
}

impl Screen {
    fn new(cols: usize, rows: usize, erase: &Cell) -> Self {
        Self {
            lines: vec![Line::blank_with(cols, erase); rows],
            saved: None,
        }
    }
}

/// An interned OSC 8 hyperlink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hyperlink {
    pub(crate) uri: String,
    pub(crate) id: Option<String>,
}

/// The terminal emulator: grid state plus the byte-level parser.
pub struct Terminal {
    pub(crate) cols: usize,
    pub(crate) rows: usize,
    pub(crate) primary: Screen,
    pub(crate) alt: Screen,
    pub(crate) alt_active: bool,
    pub(crate) history: VecDeque<Line>,
    pub(crate) scrollback_limit: usize,
    pub(crate) scroll_offset: usize,
    pub(crate) cursor_x: usize,
    pub(crate) cursor_y: usize,
    pub(crate) pending_wrap: bool,
    pub(crate) pen: Pen,
    pub(crate) modes: Modes,
    pub(crate) scroll_top: usize,
    pub(crate) scroll_bottom: usize,
    pub(crate) tab_stops: Vec<bool>,
    pub(crate) title: String,
    pub(crate) current_dir: Option<String>,
    pub(crate) hyperlinks: Vec<Hyperlink>,
    pub(crate) current_link: Option<u16>,
    pub(crate) responses: Vec<u8>,
    pub(crate) events: Vec<TermEvent>,
    pub(crate) dirty_full: bool,
    pub(crate) dirty_rows: Vec<bool>,
    pub(crate) parser: Option<Box<vte::Parser<OSC_BUF>>>,
    pub(crate) charsets: [Charset; 2],
    pub(crate) active_charset: usize,
    pub(crate) cursor_style: CursorStyle,
    pub(crate) last_printed: Option<char>,
}

impl Terminal {
    /// Create a terminal with `cols` columns, `rows` rows and the default
    /// scrollback limit. Both dimensions are clamped to at least 1.
    pub fn new(cols: usize, rows: usize) -> Self {
        Self::with_scrollback(cols, rows, DEFAULT_SCROLLBACK)
    }

    /// Create a terminal with an explicit scrollback limit (number of lines).
    pub fn with_scrollback(cols: usize, rows: usize, scrollback: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let blank = Cell::blank();
        Self {
            cols,
            rows,
            primary: Screen::new(cols, rows, &blank),
            alt: Screen::new(cols, rows, &blank),
            alt_active: false,
            history: VecDeque::new(),
            scrollback_limit: scrollback,
            scroll_offset: 0,
            cursor_x: 0,
            cursor_y: 0,
            pending_wrap: false,
            pen: Pen::default(),
            modes: Modes::default(),
            scroll_top: 0,
            scroll_bottom: rows - 1,
            tab_stops: default_tab_stops(cols),
            title: String::new(),
            current_dir: None,
            hyperlinks: Vec::new(),
            current_link: None,
            responses: Vec::new(),
            events: Vec::new(),
            dirty_full: true,
            dirty_rows: vec![false; rows],
            parser: Some(Box::new(vte::Parser::<OSC_BUF>::new_with_size())),
            charsets: [Charset::Ascii; 2],
            active_charset: 0,
            cursor_style: CursorStyle::default(),
            last_printed: None,
        }
    }

    /// Feed bytes from the PTY/output stream into the state machine.
    ///
    /// Arbitrary byte sequences — including truncated escape sequences,
    /// invalid UTF-8 and random binary data — are handled without panicking.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut parser = self.parser.take().expect("vte parser is always present");
        {
            let mut performer = crate::handler::Performer { term: self };
            parser.advance(&mut performer, bytes);
        }
        self.parser = Some(parser);
    }

    // -----------------------------------------------------------------
    // Accessors
    // -----------------------------------------------------------------

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Viewport row `y`, taking the scroll offset into account: while the
    /// user is scrolled back, upper rows come from scrollback history.
    /// Returns an empty slice when `y >= rows`.
    pub fn row(&self, y: usize) -> &[Cell] {
        if y >= self.rows {
            return &[];
        }
        if self.scroll_offset == 0 || self.alt_active {
            return &self.active().lines[y].cells;
        }
        let hist_len = self.history.len();
        let offset = self.scroll_offset.min(hist_len);
        let start = hist_len - offset;
        let idx = start + y;
        if idx < hist_len {
            self.history[idx].cells.as_slice()
        } else {
            let grid_idx = idx - hist_len;
            self.active()
                .lines
                .get(grid_idx)
                .map(|l| l.cells.as_slice())
                .unwrap_or(&[])
        }
    }

    pub fn cell(&self, x: usize, y: usize) -> Option<&Cell> {
        self.row(y).get(x)
    }

    pub fn cursor(&self) -> Cursor {
        Cursor {
            x: self.cursor_x,
            y: self.cursor_y,
            visible: self.modes.cursor_visible,
        }
    }

    pub fn modes(&self) -> Modes {
        self.modes
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn current_dir(&self) -> Option<&str> {
        self.current_dir.as_deref()
    }

    /// Interned URI for a cell's hyperlink id.
    pub fn hyperlink(&self, id: u16) -> Option<&str> {
        self.hyperlinks.get(id as usize).map(|h| h.uri.as_str())
    }

    /// Hyperlink id + metadata pair, for UI tooltips.
    pub fn hyperlink_info(&self, id: u16) -> Option<(&str, Option<&str>)> {
        self.hyperlinks
            .get(id as usize)
            .map(|h| (h.uri.as_str(), h.id.as_deref()))
    }

    pub fn scrollback_len(&self) -> usize {
        self.history.len()
    }

    /// Number of lines the viewport is scrolled back from the bottom.
    pub fn scroll_offset(&self) -> usize {
        self.scroll_offset
    }

    /// Maximum scroll offset: the number of scrollback lines viewable.
    pub fn max_scroll_offset(&self) -> usize {
        if self.alt_active {
            0
        } else {
            self.history.len()
        }
    }

    /// Scroll the viewport back by `offset` lines (clamped). Marks the whole
    /// viewport dirty if the offset changed.
    pub fn set_scroll_offset(&mut self, offset: usize) {
        let clamped = offset.min(self.max_scroll_offset());
        if clamped != self.scroll_offset {
            self.scroll_offset = clamped;
            self.mark_all();
        }
    }

    /// Adjust the scroll offset by `delta`; positive values scroll up into
    /// history, negative values return towards the live output.
    pub fn scroll_lines(&mut self, delta: i32) {
        let current = self.scroll_offset as i64;
        let next = (current + delta as i64).clamp(0, self.max_scroll_offset() as i64);
        self.set_scroll_offset(next as usize);
    }

    /// Cursor shape/blink set by DECSCUSR.
    pub fn cursor_style(&self) -> CursorStyle {
        self.cursor_style
    }

    /// True if the next printable character will wrap to the next line first.
    pub fn has_pending_wrap(&self) -> bool {
        self.pending_wrap
    }

    /// Returns and clears the set of viewport rows changed since the last
    /// call. When `full` is set, `rows` lists every row.
    pub fn take_dirty(&mut self) -> Dirty {
        let full = self.dirty_full;
        let rows = if full {
            (0..self.rows).collect()
        } else {
            self.dirty_rows
                .iter()
                .enumerate()
                .filter_map(|(y, &d)| d.then_some(y))
                .collect()
        };
        self.dirty_full = false;
        self.dirty_rows.fill(false);
        Dirty { full, rows }
    }

    /// Bytes the terminal wants to send back to the PTY (DA/DSR/CPR/DECRQM
    /// responses). Drains the queue.
    pub fn take_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.responses)
    }

    /// Pending host notifications (title, bell, clipboard, OSC 8, cwd).
    /// Drains the queue.
    pub fn take_events(&mut self) -> Vec<TermEvent> {
        std::mem::take(&mut self.events)
    }

    /// The currently active screen.
    pub(crate) fn active(&self) -> &Screen {
        if self.alt_active {
            &self.alt
        } else {
            &self.primary
        }
    }

    pub(crate) fn active_mut(&mut self) -> &mut Screen {
        if self.alt_active {
            &mut self.alt
        } else {
            &mut self.primary
        }
    }

    /// Cell used by erase operations: blank, adopting the current background
    /// color ("background color erase", BCE). Attributes and foreground are
    /// reset.
    pub(crate) fn erase_cell(&self) -> Cell {
        Cell {
            symbol: CompactString::new(" "),
            fg: Color::Default,
            bg: self.pen.bg,
            ul_color: Color::Default,
            attrs: Attrs::empty(),
            width: 1,
            hyperlink: None,
        }
    }

    // -----------------------------------------------------------------
    // Dirty tracking
    // -----------------------------------------------------------------

    pub(crate) fn mark_row(&mut self, y: usize) {
        if !self.dirty_full && y < self.dirty_rows.len() {
            self.dirty_rows[y] = true;
        }
    }

    pub(crate) fn mark_rows(&mut self, start: usize, end_exclusive: usize) {
        if self.dirty_full {
            return;
        }
        let end = end_exclusive.min(self.dirty_rows.len());
        let start = start.min(end);
        self.dirty_rows[start..end].fill(true);
    }

    pub(crate) fn mark_all(&mut self) {
        self.dirty_full = true;
    }

    // -----------------------------------------------------------------
    // Resize and reset
    // -----------------------------------------------------------------

    /// Resize the terminal, preserving the top-left of each screen. This is
    /// not a reflowing resize: content is truncated/blank-padded only.
    /// Cursor positions are clamped, the scroll region is reset to the full
    /// screen, both screens and scrollback history are adjusted, and the
    /// whole viewport is marked dirty.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        let blank = Cell::blank();
        for screen in [&mut self.primary, &mut self.alt] {
            let old_lines = std::mem::take(&mut screen.lines);
            let mut it = old_lines.into_iter();
            let mut new_lines = Vec::with_capacity(rows);
            for _ in 0..rows {
                match it.next() {
                    Some(mut line) => {
                        resize_line(&mut line, cols, &blank);
                        new_lines.push(line);
                    }
                    None => new_lines.push(Line::blank_with(cols, &blank)),
                }
            }
            // Remaining old lines (when shrinking) are dropped.
            screen.lines = new_lines;
            if let Some(saved) = &mut screen.saved {
                saved.x = saved.x.min(cols - 1);
                saved.y = saved.y.min(rows - 1);
            }
        }
        for line in self.history.iter_mut() {
            resize_line(line, cols, &blank);
        }
        self.cols = cols;
        self.rows = rows;
        self.cursor_x = self.cursor_x.min(cols - 1);
        self.cursor_y = self.cursor_y.min(rows - 1);
        self.pending_wrap = false;
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        self.tab_stops = default_tab_stops(cols);
        self.scroll_offset = self.scroll_offset.min(self.max_scroll_offset());
        self.dirty_rows = vec![false; rows];
        self.mark_all();
    }

    /// Hard reset (RIS, `ESC c`): clears both screens and scrollback, resets
    /// cursor, pen, modes, margins, charsets and hyperlink state. The
    /// terminal's dimensions and scrollback limit are preserved.
    pub fn reset(&mut self) {
        let cols = self.cols;
        let rows = self.rows;
        let blank = Cell::blank();
        self.primary = Screen::new(cols, rows, &blank);
        self.alt = Screen::new(cols, rows, &blank);
        self.alt_active = false;
        self.history.clear();
        self.scroll_offset = 0;
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.pending_wrap = false;
        self.pen = Pen::default();
        self.modes = Modes::default();
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        self.tab_stops = default_tab_stops(cols);
        self.hyperlinks.clear();
        self.current_link = None;
        self.charsets = [Charset::Ascii; 2];
        self.active_charset = 0;
        self.cursor_style = CursorStyle::default();
        self.last_printed = None;
        self.title.clear();
        self.current_dir = None;
        self.events.clear();
        self.responses.clear();
        self.dirty_rows = vec![false; rows];
        self.mark_all();
    }

    /// Soft reset (DECSTR, `CSI ! p`). Resets modes, pen, margins, charsets
    /// and saved cursor, exits the alternate screen, but keeps screen
    /// contents and scrollback.
    pub(crate) fn soft_reset(&mut self) {
        let cols = self.cols;
        let rows = self.rows;
        self.modes = Modes::default();
        self.pen = Pen::default();
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        self.tab_stops = default_tab_stops(cols);
        self.charsets = [Charset::Ascii; 2];
        self.active_charset = 0;
        self.cursor_style = CursorStyle::default();
        self.pending_wrap = false;
        self.last_printed = None;
        self.current_link = None;
        self.primary.saved = None;
        self.alt.saved = None;
        self.alt_active = false;
        self.scroll_offset = 0;
        self.cursor_x = self.cursor_x.min(cols - 1);
        self.cursor_y = self.cursor_y.min(rows - 1);
        self.mark_all();
    }

    // -----------------------------------------------------------------
    // Cursor movement
    // -----------------------------------------------------------------

    pub(crate) fn move_cursor_to(&mut self, x: usize, y: usize) {
        let x = x.min(self.cols - 1);
        let y = y.min(self.rows - 1);
        if x == self.cursor_x && y == self.cursor_y {
            self.pending_wrap = false;
            return;
        }
        let old_y = self.cursor_y;
        self.cursor_x = x;
        self.cursor_y = y;
        self.pending_wrap = false;
        self.mark_row(old_y);
        self.mark_row(y);
    }

    /// Move to the home position: column 0, row 0 — or the top of the
    /// scroll region when origin mode is active.
    pub(crate) fn cursor_home(&mut self) {
        let y = if self.modes.origin { self.scroll_top } else { 0 };
        self.move_cursor_to(0, y);
    }

    /// Top/bottom limits for relative vertical movement.
    fn vertical_bounds(&self) -> (usize, usize) {
        if self.cursor_y >= self.scroll_top && self.cursor_y <= self.scroll_bottom {
            (self.scroll_top, self.scroll_bottom)
        } else {
            (0, self.rows - 1)
        }
    }

    pub(crate) fn cursor_up(&mut self, n: usize) {
        let (top, _) = self.vertical_bounds();
        let y = self.cursor_y.saturating_sub(n).max(top);
        self.move_cursor_to(self.cursor_x, y);
    }

    pub(crate) fn cursor_down(&mut self, n: usize) {
        let (_, bottom) = self.vertical_bounds();
        let y = self.cursor_y.saturating_add(n).min(bottom);
        self.move_cursor_to(self.cursor_x, y);
    }

    pub(crate) fn cursor_forward(&mut self, n: usize) {
        let x = self.cursor_x.saturating_add(n).min(self.cols - 1);
        self.move_cursor_to(x, self.cursor_y);
    }

    pub(crate) fn cursor_back(&mut self, n: usize) {
        let x = self.cursor_x.saturating_sub(n);
        self.move_cursor_to(x, self.cursor_y);
    }

    pub(crate) fn cursor_next_line(&mut self, n: usize) {
        let (_, bottom) = self.vertical_bounds();
        let y = self.cursor_y.saturating_add(n).min(bottom);
        self.move_cursor_to(0, y);
    }

    pub(crate) fn cursor_prev_line(&mut self, n: usize) {
        let (top, _) = self.vertical_bounds();
        let y = self.cursor_y.saturating_sub(n).max(top);
        self.move_cursor_to(0, y);
    }

    /// CHA / HPA: absolute column (1-based input already converted).
    pub(crate) fn cursor_to_column(&mut self, col0: usize) {
        self.move_cursor_to(col0, self.cursor_y);
    }

    /// VPA: absolute row, interpreted relative to the scroll region when
    /// origin mode is active.
    pub(crate) fn cursor_to_row(&mut self, row0: usize) {
        let y = if self.modes.origin {
            (self.scroll_top + row0).min(self.scroll_bottom)
        } else {
            row0.min(self.rows - 1)
        };
        self.move_cursor_to(self.cursor_x, y);
    }

    /// CUP / HVP: 0-based row and column, origin-aware.
    pub(crate) fn cursor_position(&mut self, row0: usize, col0: usize) {
        let x = col0.min(self.cols - 1);
        let y = if self.modes.origin {
            (self.scroll_top + row0).min(self.scroll_bottom)
        } else {
            row0.min(self.rows - 1)
        };
        self.move_cursor_to(x, y);
    }

    pub(crate) fn carriage_return(&mut self) {
        let old_y = self.cursor_y;
        self.pending_wrap = false;
        if self.cursor_x != 0 {
            self.cursor_x = 0;
            self.mark_row(old_y);
        }
    }

    pub(crate) fn backspace(&mut self) {
        self.pending_wrap = false;
        if self.cursor_x > 0 {
            let x = self.cursor_x - 1;
            // Stepping onto the trailing spacer of a wide character puts the
            // cursor on the lead cell instead, matching other terminals.
            let x = if self.active().lines[self.cursor_y].cells[x].is_spacer() && x > 0 {
                x - 1
            } else {
                x
            };
            let old_y = self.cursor_y;
            self.cursor_x = x;
            self.mark_row(old_y);
        }
    }

    pub(crate) fn tab_forward(&mut self, n: usize) {
        self.pending_wrap = false;
        let mut x = self.cursor_x;
        for _ in 0..n.max(1).min(self.cols) {
            let mut next = self.cols - 1;
            for (i, &stop) in self.tab_stops.iter().enumerate().skip(x + 1) {
                if stop {
                    next = i;
                    break;
                }
            }
            if next == x {
                break;
            }
            x = next;
        }
        if x != self.cursor_x {
            let old_y = self.cursor_y;
            self.cursor_x = x;
            self.mark_row(old_y);
        }
    }

    pub(crate) fn tab_backward(&mut self, n: usize) {
        self.pending_wrap = false;
        let mut x = self.cursor_x;
        for _ in 0..n.max(1).min(self.cols) {
            let mut prev = 0;
            for i in (0..x).rev() {
                if self.tab_stops[i] {
                    prev = i;
                    break;
                }
            }
            if prev == x {
                break;
            }
            x = prev;
        }
        if x != self.cursor_x {
            let old_y = self.cursor_y;
            self.cursor_x = x;
            self.mark_row(old_y);
        }
    }

    // -----------------------------------------------------------------
    // Scrolling
    // -----------------------------------------------------------------

    /// Line feed that respects the scroll region. Column is cleared only in
    /// newline mode.
    pub(crate) fn linefeed(&mut self) {
        self.pending_wrap = false;
        if self.modes.newline_mode {
            self.carriage_return();
        }
        if self.cursor_y == self.scroll_bottom {
            self.scroll_up_region(self.scroll_top, self.scroll_bottom, 1);
            self.mark_row(self.cursor_y);
        } else if self.cursor_y + 1 < self.rows {
            let old = self.cursor_y;
            self.cursor_y += 1;
            self.mark_row(old);
            self.mark_row(self.cursor_y);
        } else {
            self.mark_row(self.cursor_y);
        }
    }

    /// Reverse index (RI): move up one line, scrolling down at the top margin.
    pub(crate) fn reverse_index(&mut self) {
        self.pending_wrap = false;
        if self.cursor_y == self.scroll_top {
            self.scroll_down_region(self.scroll_top, self.scroll_bottom, 1);
            self.mark_row(self.cursor_y);
        } else if self.cursor_y > 0 {
            let old = self.cursor_y;
            self.cursor_y -= 1;
            self.mark_row(old);
            self.mark_row(self.cursor_y);
        } else {
            self.mark_row(self.cursor_y);
        }
    }

    /// Index (IND): line feed without carriage return.
    pub(crate) fn index(&mut self) {
        self.pending_wrap = false;
        if self.cursor_y == self.scroll_bottom {
            self.scroll_up_region(self.scroll_top, self.scroll_bottom, 1);
            self.mark_row(self.cursor_y);
        } else if self.cursor_y + 1 < self.rows {
            let old = self.cursor_y;
            self.cursor_y += 1;
            self.mark_row(old);
            self.mark_row(self.cursor_y);
        }
    }

    /// Scroll the region `[top, bottom]` up by `n` lines. When the region is
    /// the whole screen, the screen is the primary screen and scrollback is
    /// enabled, the lines leaving the top are pushed into scrollback.
    pub(crate) fn scroll_up_region(&mut self, top: usize, bottom: usize, n: usize) {
        if top > bottom || bottom >= self.rows {
            return;
        }
        let page = bottom - top + 1;
        let n = n.min(page);
        if n == 0 {
            return;
        }
        let cols = self.cols;
        let erase = self.erase_cell();
        let full_screen = top == 0 && bottom == self.rows - 1;
        let mut pushed = 0usize;
        if full_screen && !self.alt_active && self.scrollback_limit > 0 {
            for _ in 0..n {
                let line = self.active_mut().lines.remove(0);
                self.history.push_back(line);
                while self.history.len() > self.scrollback_limit {
                    self.history.pop_front();
                }
                pushed += 1;
            }
            for _ in 0..n {
                self.active_mut()
                    .lines
                    .push(Line::blank_with(cols, &erase));
            }
        } else {
            let lines = &mut self.active_mut().lines;
            lines[top..=bottom].rotate_left(n);
            let blank = Line::blank_with(cols, &erase);
            for slot in lines.iter_mut().take(bottom + 1).skip(bottom + 1 - n) {
                *slot = blank.clone();
            }
        }
        self.mark_rows(top, bottom + 1);
        if pushed > 0 && self.scroll_offset > 0 {
            // Keep the viewport anchored on the same historical text while
            // new output arrives.
            let new_offset = (self.scroll_offset + pushed).min(self.history.len());
            if new_offset != self.scroll_offset {
                self.scroll_offset = new_offset;
            }
            self.mark_all();
        }
    }

    /// Scroll the region `[top, bottom]` down by `n` lines. Lines pushed off
    /// the bottom are discarded (never pushed to scrollback).
    pub(crate) fn scroll_down_region(&mut self, top: usize, bottom: usize, n: usize) {
        if top > bottom || bottom >= self.rows {
            return;
        }
        let page = bottom - top + 1;
        let n = n.min(page);
        if n == 0 {
            return;
        }
        let cols = self.cols;
        let erase = self.erase_cell();
        {
            let lines = &mut self.active_mut().lines;
            lines[top..=bottom].rotate_right(n);
            let blank = Line::blank_with(cols, &erase);
            for slot in lines.iter_mut().take(top + n).skip(top) {
                *slot = blank.clone();
            }
        }
        self.mark_rows(top, bottom + 1);
    }

    /// DECSTBM. `top` and `bottom` are 0-based inclusive; invalid regions
    /// (top >= bottom or out of bounds) are ignored. On success the cursor
    /// moves to the home position.
    pub(crate) fn set_scroll_region(&mut self, top: usize, bottom: usize) {
        if top >= bottom || bottom >= self.rows {
            return;
        }
        self.scroll_top = top;
        self.scroll_bottom = bottom;
        self.cursor_home();
    }

    // -----------------------------------------------------------------
    // Printing
    // -----------------------------------------------------------------

    pub(crate) fn print_char(&mut self, ch: char) {
        let mapped = map_charset(self.charsets[self.active_charset], ch);
        let width = unicode_width::UnicodeWidthChar::width(mapped).unwrap_or(0);
        if width == 0 {
            self.combine_char(mapped);
            return;
        }
        let w: usize = if width >= 2 { 2 } else { 1 };
        let cols = self.cols;

        if self.pending_wrap {
            self.pending_wrap = false;
            if self.modes.autowrap {
                self.wrap_to_next_line();
            }
        }

        if w == 2 && self.cursor_x + 1 >= cols {
            if self.modes.autowrap && cols > 1 {
                self.wrap_to_next_line();
            }
            if self.cursor_x + 1 >= cols {
                // A double-width character cannot fit on this line: either
                // autowrap is off at the final column, or the terminal is
                // only one column wide. Replace the final cell with a blank.
                let y = self.cursor_y;
                let x = cols - 1;
                let erase = self.erase_cell();
                let cells = &mut self.active_mut().lines[y].cells;
                if x > 0 && cells[x].is_spacer() {
                    cells[x - 1] = erase.clone();
                }
                cells[x] = erase.clone();
                repair_wide(cells, &erase);
                self.mark_row(y);
                self.last_printed = Some(mapped);
                // On a one-column terminal with autowrap the blank consumed
                // the whole line; the next printable wraps/scrolls.
                if cols == 1 && self.modes.autowrap {
                    self.cursor_x = 0;
                    self.pending_wrap = true;
                }
                return;
            }
        }

        let y = self.cursor_y;
        let x = self.cursor_x;
        let pen = self.pen.clone();
        let link = self.current_link;
        let erase = self.erase_cell();
        let insert = self.modes.insert;

        let cells = &mut self.active_mut().lines[y].cells;
        if insert {
            // Shift `w` cells right starting at x.
            for i in (x + w..cols).rev() {
                cells[i] = cells[i - w].clone();
            }
            for cell in cells.iter_mut().skip(x).take(w) {
                *cell = erase.clone();
            }
        }

        // If the target cell is the trailing half of a wide character, the
        // leading half must be cleared too.
        if x > 0 && cells[x].is_spacer() {
            cells[x - 1] = erase.clone();
        }
        // If the target cell is the lead of a wide character, clear its
        // spacer; if writing a wide char, the spacer slot may hold the lead
        // of another wide char, whose spacer then becomes orphaned (repaired
        // below).
        if cells[x].is_wide() && x + 1 < cols {
            cells[x + 1] = erase.clone();
        }
        if w == 2 && x + 1 < cols && cells[x + 1].is_wide() && x + 2 < cols {
            cells[x + 2] = erase.clone();
        }

        cells[x] = Cell {
            symbol: CompactString::from_iter([mapped]),
            fg: pen.fg,
            bg: pen.bg,
            ul_color: pen.ul_color,
            attrs: pen.attrs,
            width: w as u8,
            hyperlink: link,
        };
        if w == 2 {
            cells[x + 1] = Cell {
                symbol: CompactString::new(" "),
                fg: pen.fg,
                bg: pen.bg,
                ul_color: pen.ul_color,
                attrs: pen.attrs,
                width: 0,
                hyperlink: link,
            };
        }
        repair_wide(cells, &erase);
        self.mark_row(y);
        self.last_printed = Some(mapped);

        let total = x + w;
        if total >= cols {
            if self.modes.autowrap {
                self.pending_wrap = true;
            }
            self.cursor_x = cols - 1;
        } else {
            self.cursor_x = total;
        }
    }

    /// Append a zero-width character (combining mark, variation selector,
    /// ZWJ) to the previously written cell.
    fn combine_char(&mut self, ch: char) {
        if self.cols == 0 {
            return;
        }
        let (target_y, target_x) = if self.pending_wrap {
            (self.cursor_y, self.cols - 1)
        } else if self.cursor_x > 0 {
            (self.cursor_y, self.cursor_x - 1)
        } else if self.cursor_y > 0 && self.active().lines[self.cursor_y - 1].wrapped {
            // Combining mark at the start of a soft-wrapped continuation
            // belongs to the last character of the previous line.
            (self.cursor_y - 1, self.cols - 1)
        } else {
            return;
        };
        let mut idx = target_x;
        {
            let line = &self.active().lines[target_y];
            if line.cells[idx].is_spacer() && idx > 0 {
                idx -= 1;
            }
        }
        {
            let cell = &mut self.active_mut().lines[target_y].cells[idx];
            if cell.symbol.len() + ch.len_utf8() > MAX_SYMBOL_BYTES {
                return;
            }
            cell.symbol.push(ch);
        }
        self.mark_row(target_y);
    }

    /// Move to column 0 of the following line, scrolling at the bottom margin.
    fn wrap_to_next_line(&mut self) {
        let old_y = self.cursor_y;
        self.pending_wrap = false;
        let scrolled = self.cursor_y == self.scroll_bottom;
        if scrolled {
            self.scroll_up_region(self.scroll_top, self.scroll_bottom, 1);
            // cursor_y stays at the bottom margin
        } else if self.cursor_y + 1 < self.rows {
            self.cursor_y += 1;
        }
        self.cursor_x = 0;
        self.mark_row(old_y);
        self.mark_row(self.cursor_y);
        // Mark the line we wrapped from as soft-wrapped. When the region
        // scrolled, that line moved up by one row (or, for a one-row screen,
        // into scrollback, where it is no longer reachable by index).
        if scrolled {
            if old_y > 0 {
                if let Some(line) = self.active_mut().lines.get_mut(old_y - 1) {
                    line.wrapped = true;
                }
            }
        } else if old_y != self.cursor_y {
            if let Some(line) = self.active_mut().lines.get_mut(old_y) {
                line.wrapped = true;
            }
        }
    }

    /// REP: repeat the last graphic character `n` times.
    pub(crate) fn repeat_last(&mut self, n: usize) {
        if let Some(c) = self.last_printed {
            for _ in 0..n {
                self.print_char(c);
            }
        }
    }

    // -----------------------------------------------------------------
    // Erasing and editing
    // -----------------------------------------------------------------

    /// Blank cells `[start, end)` on viewport row `y`, repairing wide
    /// characters split by the boundary.
    fn blank_range_on_row(&mut self, y: usize, start: usize, end: usize) {
        let cols = self.cols;
        let start = start.min(cols);
        let end = end.min(cols);
        if start >= end || y >= self.rows {
            return;
        }
        let erase = self.erase_cell();
        let cells = &mut self.active_mut().lines[y].cells;
        for cell in cells.iter_mut().take(end).skip(start) {
            *cell = erase.clone();
        }
        repair_wide(cells, &erase);
        self.mark_row(y);
    }

    /// ED (`CSI J`). Modes: 0 cursor→end, 1 start→cursor inclusive, 2 whole
    /// screen, 3 whole screen + scrollback. The cursor does not move.
    pub(crate) fn erase_display(&mut self, mode: u16) {
        match mode {
            0 => {
                self.blank_range_on_row(self.cursor_y, self.cursor_x, self.cols);
                for y in self.cursor_y + 1..self.rows {
                    self.blank_whole_row(y);
                }
            }
            1 => {
                for y in 0..self.cursor_y {
                    self.blank_whole_row(y);
                }
                self.blank_range_on_row(self.cursor_y, 0, self.cursor_x + 1);
            }
            2 => {
                for y in 0..self.rows {
                    self.blank_whole_row(y);
                }
            }
            3 => {
                for y in 0..self.rows {
                    self.blank_whole_row(y);
                }
                self.history.clear();
                self.scroll_offset = 0;
            }
            _ => {}
        }
    }

    fn blank_whole_row(&mut self, y: usize) {
        let cols = self.cols;
        let erase = self.erase_cell();
        if let Some(line) = self.active_mut().lines.get_mut(y) {
            line.cells = vec![erase; cols];
            line.wrapped = false;
        }
        self.mark_row(y);
    }

    /// EL (`CSI K`). 0 cursor→end of line, 1 start→cursor inclusive, 2 whole line.
    pub(crate) fn erase_line(&mut self, mode: u16) {
        match mode {
            0 => self.blank_range_on_row(self.cursor_y, self.cursor_x, self.cols),
            1 => self.blank_range_on_row(self.cursor_y, 0, self.cursor_x + 1),
            2 => self.blank_whole_row(self.cursor_y),
            _ => {}
        }
    }

    /// ECH (`CSI X`): erase `n` cells starting at the cursor; cursor stays.
    pub(crate) fn erase_chars(&mut self, n: usize) {
        let start = self.cursor_x;
        let end = start.saturating_add(n).min(self.cols);
        self.blank_range_on_row(self.cursor_y, start, end);
    }

    /// ICH (`CSI @`): insert `n` blank cells at the cursor, shifting right.
    pub(crate) fn insert_chars(&mut self, n: usize) {
        let n = n.min(self.cols);
        if n == 0 {
            return;
        }
        let cols = self.cols;
        let y = self.cursor_y;
        let x = self.cursor_x;
        let erase = self.erase_cell();
        let cells = &mut self.active_mut().lines[y].cells;
        // Do not split a wide character the cursor sits on.
        if cells[x].is_spacer() && x > 0 {
            cells[x - 1] = erase.clone();
        }
        for i in (x + n..cols).rev() {
            cells[i] = cells[i - n].clone();
        }
        for cell in cells.iter_mut().skip(x).take(n) {
            *cell = erase.clone();
        }
        repair_wide(cells, &erase);
        self.mark_row(y);
    }

    /// DCH (`CSI P`): delete `n` cells at the cursor, shifting left.
    pub(crate) fn delete_chars(&mut self, n: usize) {
        let n = n.min(self.cols);
        if n == 0 {
            return;
        }
        let cols = self.cols;
        let y = self.cursor_y;
        let x = self.cursor_x;
        let erase = self.erase_cell();
        let cells = &mut self.active_mut().lines[y].cells;
        if cells[x].is_spacer() && x > 0 {
            cells[x - 1] = erase.clone();
        }
        let count = n.min(cols - x);
        for i in x..cols - count {
            cells[i] = cells[i + count].clone();
        }
        for cell in cells.iter_mut().skip(cols - count) {
            *cell = erase.clone();
        }
        repair_wide(cells, &erase);
        self.mark_row(y);
    }

    /// IL (`CSI L`): insert `n` blank lines at the cursor row within the
    /// scroll region. Does nothing when the cursor is outside the region.
    pub(crate) fn insert_lines(&mut self, n: usize) {
        if self.cursor_y < self.scroll_top || self.cursor_y > self.scroll_bottom {
            return;
        }
        let top = self.cursor_y;
        let bottom = self.scroll_bottom;
        let page = bottom - top + 1;
        let n = n.min(page);
        if n == 0 {
            return;
        }
        let cols = self.cols;
        let erase = self.erase_cell();
        let lines = &mut self.active_mut().lines;
        lines[top..=bottom].rotate_right(n);
        let blank = Line::blank_with(cols, &erase);
        for slot in lines.iter_mut().take(top + n).skip(top) {
            *slot = blank.clone();
        }
        self.mark_rows(top, bottom + 1);
    }

    /// DL (`CSI M`): delete `n` lines at the cursor row within the scroll
    /// region, shifting lines below up and blanking the bottom. Deleted
    /// lines are discarded (not pushed to scrollback).
    pub(crate) fn delete_lines(&mut self, n: usize) {
        if self.cursor_y < self.scroll_top || self.cursor_y > self.scroll_bottom {
            return;
        }
        let top = self.cursor_y;
        let bottom = self.scroll_bottom;
        let page = bottom - top + 1;
        let n = n.min(page);
        if n == 0 {
            return;
        }
        let cols = self.cols;
        let erase = self.erase_cell();
        let lines = &mut self.active_mut().lines;
        lines[top..=bottom].rotate_left(n);
        let blank = Line::blank_with(cols, &erase);
        for slot in lines.iter_mut().take(bottom + 1).skip(bottom + 1 - n) {
            *slot = blank.clone();
        }
        self.mark_rows(top, bottom + 1);
    }

    // -----------------------------------------------------------------
    // Saved cursor and alternate screen
    // -----------------------------------------------------------------

    pub(crate) fn save_cursor(&mut self) {
        let saved = SavedCursor {
            x: self.cursor_x,
            y: self.cursor_y,
            pending_wrap: self.pending_wrap,
            pen: self.pen.clone(),
            origin_mode: self.modes.origin,
            charsets: self.charsets,
            active_charset: self.active_charset,
        };
        self.active_mut().saved = Some(saved);
    }

    pub(crate) fn restore_cursor(&mut self) {
        let Some(saved) = self.active().saved.clone() else {
            return;
        };
        let x = saved.x.min(self.cols - 1);
        let y = saved.y.min(self.rows - 1);
        let old_y = self.cursor_y;
        self.cursor_x = x;
        self.cursor_y = y;
        self.pending_wrap = saved.pending_wrap;
        self.pen = saved.pen;
        self.modes.origin = saved.origin_mode;
        self.charsets = saved.charsets;
        self.active_charset = saved.active_charset;
        self.mark_row(old_y);
        self.mark_row(y);
    }

    /// Enter the alternate screen. `clear` blanks the alternate grid,
    /// `save` stores the primary cursor in the alternate screen's saved slot
    /// (the ?1049 behaviour). The caller decides whether to home the cursor.
    pub(crate) fn enter_alt_screen(&mut self, clear: bool, save: bool) {
        if self.alt_active {
            return;
        }
        self.alt_active = true;
        self.modes.alternate_screen = true;
        self.scroll_offset = 0;
        self.pending_wrap = false;
        if clear {
            let cols = self.cols;
            let rows = self.rows;
            let erase = self.erase_cell();
            self.alt.lines = vec![Line::blank_with(cols, &erase); rows];
        }
        if save {
            let saved = SavedCursor {
                x: self.cursor_x,
                y: self.cursor_y,
                pending_wrap: self.pending_wrap,
                pen: self.pen.clone(),
                origin_mode: self.modes.origin,
                charsets: self.charsets,
                active_charset: self.active_charset,
            };
            self.alt.saved = Some(saved);
        }
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        // The alternate screen starts at its home position.
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.pending_wrap = false;
        self.mark_all();
    }

    /// Leave the alternate screen, optionally clearing it first. When
    /// `restore` is set, the cursor state saved by the matching enter is
    /// restored.
    pub(crate) fn leave_alt_screen(&mut self, clear: bool, restore: bool) {
        if !self.alt_active {
            return;
        }
        self.alt_active = false;
        self.modes.alternate_screen = false;
        self.scroll_offset = 0;
        self.pending_wrap = false;
        if clear {
            let cols = self.cols;
            let rows = self.rows;
            let erase = self.erase_cell();
            self.alt.lines = vec![Line::blank_with(cols, &erase); rows];
        }
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        if restore {
            // Restore from the primary screen's saved slot, where ?1049h
            // stored it (the slot is shared with the primary screen).
            let saved = self.primary.saved.clone().or_else(|| self.alt.saved.clone());
            if let Some(saved) = saved {
                self.cursor_x = saved.x.min(self.cols - 1);
                self.cursor_y = saved.y.min(self.rows - 1);
                self.pending_wrap = saved.pending_wrap;
                self.pen = saved.pen;
                self.modes.origin = saved.origin_mode;
                self.charsets = saved.charsets;
                self.active_charset = saved.active_charset;
            }
        }
        self.mark_all();
    }

    /// ?1049h: save cursor (in the primary slot), switch to a cleared alt
    /// screen and home the cursor.
    pub(crate) fn enter_alt_1049(&mut self) {
        if self.alt_active {
            return;
        }
        self.save_cursor();
        self.enter_alt_screen(true, false);
        self.cursor_home();
    }

    /// ?1049l: leave the alt screen, clear it, and restore the cursor saved
    /// by ?1049h.
    pub(crate) fn leave_alt_1049(&mut self) {
        if !self.alt_active {
            return;
        }
        self.leave_alt_screen(true, false);
        self.restore_cursor();
    }

    // -----------------------------------------------------------------
    // Event helpers shared with the OSC handler
    // -----------------------------------------------------------------

    pub(crate) fn set_title(&mut self, title: String) {
        if title != self.title {
            self.title = title.clone();
            self.events.push(TermEvent::Title(title));
        }
    }

    pub(crate) fn set_cwd(&mut self, dir: String) {
        if self.current_dir.as_deref() != Some(dir.as_str()) {
            self.current_dir = Some(dir.clone());
            self.events.push(TermEvent::WorkingDirectory(dir));
        }
    }

    /// Intern a hyperlink (deduplicating by URI and id) and return its index.
    pub(crate) fn intern_hyperlink(&mut self, uri: &str, id: Option<&str>) -> Option<u16> {
        if let Some(existing) = self
            .hyperlinks
            .iter()
            .position(|h| h.uri == uri && h.id.as_deref() == id)
        {
            return Some(existing as u16);
        }
        if self.hyperlinks.len() >= MAX_HYPERLINKS.min(u16::MAX as usize) {
            return None;
        }
        let idx = self.hyperlinks.len() as u16;
        self.hyperlinks.push(Hyperlink {
            uri: uri.to_string(),
            id: id.map(|s| s.to_string()),
        });
        Some(idx)
    }
}

/// Resize one line: truncate or blank-pad, then drop any wide character
/// split by the new right edge.
fn resize_line(line: &mut Line, cols: usize, blank: &Cell) {
    if line.cells.len() > cols {
        line.cells.truncate(cols);
        repair_wide(&mut line.cells, blank);
    } else if line.cells.len() < cols {
        line.cells.resize(cols, blank.clone());
    }
}

/// Default tab stops: every 8th column (8, 16, ...).
pub(crate) fn default_tab_stops(cols: usize) -> Vec<bool> {
    (0..cols).map(|i| i > 0 && i % TAB_WIDTH == 0).collect()
}

/// Repair wide-character invariants across a row: a lead cell (width 2)
/// must be followed by a spacer (width 0), and a spacer must be preceded by
/// a lead. Broken halves are replaced with `erase`.
pub(crate) fn repair_wide(cells: &mut [Cell], erase: &Cell) {
    let cols = cells.len();
    let mut i = 0;
    while i < cols {
        match cells[i].width {
            2 => {
                if i + 1 < cols && cells[i + 1].width == 0 {
                    i += 2;
                } else {
                    cells[i] = erase.clone();
                    i += 1;
                }
            }
            0 => {
                // A valid spacer would have been skipped together with its
                // lead above, so any spacer seen here is orphaned.
                cells[i] = erase.clone();
                i += 1;
            }
            _ => i += 1,
        }
    }
}

/// Map a character through the DEC Special Graphics set (used for box
/// drawing when G0/G1 is designated as `ESC ( 0`).
pub(crate) fn map_charset(cs: Charset, c: char) -> char {
    if cs != Charset::DecSpecial {
        return c;
    }
    match c {
        '`' => '◆',
        'a' => '▒',
        'b' => '␉',
        'c' => '␌',
        'd' => '␍',
        'e' => '␊',
        'f' => '°',
        'g' => '±',
        'h' => '␤',
        'i' => '␋',
        'j' => '┘',
        'k' => '┐',
        'l' => '┌',
        'm' => '└',
        'n' => '┼',
        'o' => '⎺',
        'p' => '⎻',
        'q' => '─',
        'r' => '⎼',
        's' => '⎽',
        't' => '├',
        'u' => '┤',
        'v' => '┴',
        'w' => '┬',
        'x' => '│',
        'y' => '≤',
        'z' => '≥',
        '{' => 'π',
        '|' => '≠',
        '}' => '£',
        '~' => '·',
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_string(t: &Terminal, y: usize) -> String {
        t.row(y)
            .iter()
            .filter(|c| !c.is_spacer())
            .map(|c| c.symbol.as_str())
            .collect()
    }

    #[test]
    fn new_terminal_is_blank_and_dirty() {
        let mut t = Terminal::new(10, 3);
        assert_eq!(t.cols(), 10);
        assert_eq!(t.rows(), 3);
        let d = t.take_dirty();
        assert!(d.full);
        assert_eq!(d.rows, vec![0, 1, 2]);
        assert!(t.take_dirty().is_empty());
        assert_eq!(row_string(&t, 0), "          ");
        assert_eq!(t.cursor(), Cursor { x: 0, y: 0, visible: true });
    }

    #[test]
    fn dimensions_are_clamped_to_one() {
        let t = Terminal::new(0, 0);
        assert_eq!((t.cols(), t.rows()), (1, 1));
    }

    #[test]
    fn resize_preserves_top_left_and_clamps_cursor() {
        let mut t = Terminal::new(10, 4);
        t.feed(b"hello\r\nworld");
        let _ = t.take_dirty();
        t.resize(4, 2);
        assert_eq!(t.cols(), 4);
        assert_eq!(t.rows(), 2);
        assert_eq!(row_string(&t, 0), "hell");
        assert_eq!(row_string(&t, 1), "worl");
        assert_eq!(t.cursor().y, 1);
        assert_eq!(t.cursor().x, 3);
        let d = t.take_dirty();
        assert!(d.full);
        t.resize(8, 3);
        assert_eq!(row_string(&t, 0), "hell    ");
        assert_eq!(row_string(&t, 2), "        ");
        // Enlarging marks full dirty as well.
        assert!(t.take_dirty().full);
        assert_eq!(t.rows(), 3);
    }

    #[test]
    fn resize_truncation_repairs_split_wide_char() {
        let mut t = Terminal::new(6, 1);
        t.feed("a中".as_bytes());
        let _ = t.take_dirty();
        t.resize(2, 1);
        assert_eq!(row_string(&t, 0), "a ");
        assert_eq!(t.row(0)[1].width, 1);
    }

    #[test]
    fn resize_history_lines() {
        let mut t = Terminal::with_scrollback(6, 2, 10);
        for i in 0..4 {
            t.feed(format!("line{}\n", i).as_bytes());
        }
        let before = t.scrollback_len();
        assert!(before >= 2);
        t.resize(8, 2);
        t.set_scroll_offset(t.max_scroll_offset());
        // Every visible row has the new width.
        for y in 0..2 {
            assert_eq!(t.row(y).len(), 8);
        }
    }

    #[test]
    fn scroll_offset_clamped_and_alt_has_none() {
        let mut t = Terminal::with_scrollback(5, 2, 10);
        for i in 0..5 {
            t.feed(format!("{}\n", i).as_bytes());
        }
        let max = t.max_scroll_offset();
        assert_eq!(max, t.scrollback_len());
        t.set_scroll_offset(999);
        assert_eq!(t.scroll_offset(), max);
        t.scroll_lines(-1);
        assert_eq!(t.scroll_offset(), max - 1);
        t.scroll_lines(100);
        assert_eq!(t.scroll_offset(), max);
        t.set_scroll_offset(0);
        assert_eq!(t.scroll_offset(), 0);
        let _ = t.take_dirty();
        t.set_scroll_offset(1);
        assert!(t.take_dirty().full);
    }

    #[test]
    fn row_accounts_for_scroll_offset() {
        let mut t = Terminal::with_scrollback(4, 2, 100);
        for i in 0..4 {
            t.feed(format!("L{}\r\n", i).as_bytes());
        }
        // Trailing newlines scroll every line except the last: screen row 0
        // holds "L3", row 1 is blank, and history holds L0, L1, L2.
        assert_eq!(t.scrollback_len(), 3);
        assert_eq!(row_string(&t, 0), "L3  ");
        t.set_scroll_offset(3);
        assert_eq!(row_string(&t, 0), "L0  ");
        assert_eq!(row_string(&t, 1), "L1  ");
        t.set_scroll_offset(1);
        assert_eq!(row_string(&t, 0), "L2  ");
        assert_eq!(row_string(&t, 1), "L3  ");
    }

    #[test]
    fn wide_char_cells() {
        let mut t = Terminal::new(10, 2);
        t.feed("a中b".as_bytes());
        let row = t.row(0);
        assert_eq!(row[0].symbol.as_str(), "a");
        assert_eq!(row[1].symbol.as_str(), "中");
        assert_eq!(row[1].width, 2);
        assert!(row[1].is_wide());
        assert_eq!(row[2].width, 0);
        assert!(row[2].is_spacer());
        assert_eq!(row[3].symbol.as_str(), "b");
        assert_eq!(t.cursor().x, 4);
    }

    #[test]
    fn combining_marks_attach_to_base_cell() {
        let mut t = Terminal::new(10, 2);
        t.feed("e\u{0301}x".as_bytes());
        let row = t.row(0);
        assert_eq!(row[0].symbol.as_str(), "e\u{0301}");
        assert_eq!(row[1].symbol.as_str(), "x");
        assert_eq!(t.cursor().x, 2);
    }

    #[test]
    fn combining_mark_on_wide_char_attaches_to_lead() {
        let mut t = Terminal::new(10, 2);
        t.feed("中\u{0301}".as_bytes());
        let row = t.row(0);
        assert_eq!(row[0].symbol.as_str(), "中\u{0301}");
        assert_eq!(row[0].width, 2);
        assert_eq!(row[1].width, 0);
        assert_eq!(t.cursor().x, 2);
    }

    #[test]
    fn wide_char_at_last_column_wraps_first() {
        let mut t = Terminal::new(5, 2);
        t.feed("abcd中".as_bytes());
        // "abcd" occupies columns 0..=3; the wide char does not fit in the
        // single remaining column 4, so it wraps onto row 1.
        let row0 = t.row(0);
        assert_eq!(row0[3].symbol.as_str(), "d");
        assert_eq!(row0[4].symbol.as_str(), " ");
        let row1 = t.row(1);
        assert_eq!(row1[0].symbol.as_str(), "中");
        assert_eq!(row1[0].width, 2);
        assert_eq!(row1[1].width, 0);
        assert_eq!(t.cursor().x, 2);
        assert_eq!(t.cursor().y, 1);
    }

    #[test]
    fn overwriting_half_of_wide_char_blanks_the_other_half() {
        let mut t = Terminal::new(6, 2);
        t.feed("中x".as_bytes()); // cells: 中(0,1) x(2)
        t.feed(b"\r");
        t.feed(b"A"); // overwrite lead -> spacer at 1 must be blanked
        let row = t.row(0);
        assert_eq!(row[0].symbol.as_str(), "A");
        assert_eq!(row[1].width, 1);
        assert_eq!(row[2].symbol.as_str(), "x");

        let mut t = Terminal::new(6, 2);
        t.feed("中x".as_bytes());
        t.feed(b"\r");
        t.feed(b"\x1b[2C"); // cursor to cell 2
        // Move left onto the spacer: backspace snaps to the lead cell.
        t.feed(b"\x1b[1D");
        // Overwrite the spacer (col 1) through CHA.
        t.feed(b"\x1b[2G");
        t.feed(b"Z");
        let row = t.row(0);
        assert_eq!(row[0].width, 1);
        assert_eq!(row[0].symbol.as_str(), " ");
        assert_eq!(row[1].symbol.as_str(), "Z");
    }

    #[test]
    fn autowrap_pending_semantics() {
        let mut t = Terminal::new(4, 2);
        t.feed(b"abcd");
        assert_eq!(t.cursor().x, 3);
        assert_eq!(t.cursor().y, 0);
        assert!(t.has_pending_wrap());
        // CR clears pending wrap without wrapping.
        t.feed(b"\r");
        assert!(!t.has_pending_wrap());
        t.feed(b"X");
        assert_eq!(row_string(&t, 0), "Xbcd");
        // Wrapping now writes char 4 at col 0 of row 1.
        t.feed(b"\x1b[1;4H");
        t.feed(b"Z");
        assert!(t.has_pending_wrap());
        t.feed(b"!");
        assert_eq!(row_string(&t, 1), "!   ");
        assert_eq!(t.cursor().y, 1);
        assert_eq!(t.cursor().x, 1);
    }

    #[test]
    fn autowrap_disabled_overwrites_last_column() {
        let mut t = Terminal::new(4, 2);
        t.feed(b"\x1b[?7l");
        t.feed(b"abcdef");
        assert_eq!(row_string(&t, 0), "abcf");
        assert_eq!(t.cursor().y, 0);
        assert_eq!(t.cursor().x, 3);
        assert!(!t.has_pending_wrap());
        assert_eq!(row_string(&t, 1), "    ");
    }

    #[test]
    fn linefeed_scrolls_at_bottom_and_pushes_history() {
        let mut t = Terminal::with_scrollback(5, 2, 10);
        let _ = t.take_dirty();
        t.feed(b"aa\r\nbb\r\ncc");
        // "aa" scrolled into history.
        assert_eq!(t.scrollback_len(), 1);
        assert_eq!(row_string(&t, 0), "bb   ");
        assert_eq!(row_string(&t, 1), "cc   ");
        let d = t.take_dirty();
        assert!(!d.full);
        assert!(d.contains(0) && d.contains(1));
    }

    #[test]
    fn scrollback_limit_enforced() {
        let mut t = Terminal::with_scrollback(4, 1, 3);
        for i in 0..10 {
            t.feed(format!("{}\r\n", i).as_bytes());
        }
        assert_eq!(t.scrollback_len(), 3);
        // History retains 7, 8, 9; the final newline leaves the screen blank.
        t.set_scroll_offset(3);
        assert_eq!(row_string(&t, 0), "7   ");
    }

    #[test]
    fn scrollback_zero_disables_history() {
        let mut t = Terminal::with_scrollback(4, 1, 0);
        t.feed(b"a\r\nb\r\nc");
        assert_eq!(t.scrollback_len(), 0);
        assert_eq!(row_string(&t, 0), "c   ");
    }

    #[test]
    fn scrolled_back_viewport_stays_anchored_on_output() {
        let mut t = Terminal::with_scrollback(4, 2, 100);
        for i in 0..4 {
            t.feed(format!("L{}\r\n", i).as_bytes());
        }
        t.set_scroll_offset(2);
        let top_before = row_string(&t, 0);
        assert_eq!(top_before, "L1  ");
        // New output arrives while scrolled back.
        t.feed(b"new\r\n");
        assert_eq!(t.scroll_offset(), 3);
        assert_eq!(row_string(&t, 0), top_before);
        let _ = t.take_dirty();
        assert!(t.take_dirty().is_empty());
    }

    #[test]
    fn scroll_region_linefeed_only_scrolls_region() {
        let mut t = Terminal::with_scrollback(5, 4, 100);
        t.feed(b"r0\r\nr1\r\nr2\r\nr3");
        assert_eq!(t.scrollback_len(), 0);
        // Region rows 2..3 (1-based) = index 1..2.
        t.feed(b"\x1b[2;3r\x1b[3;1H");
        t.feed(b"\n");
        // Row 0 and row 3 are untouched; region scrolled: row1="r2", row2=blank.
        assert_eq!(row_string(&t, 0), "r0   ");
        assert_eq!(row_string(&t, 1), "r2   ");
        assert_eq!(row_string(&t, 2), "     ");
        assert_eq!(row_string(&t, 3), "r3   ");
        // Scrolling inside a region never pushes scrollback.
        assert_eq!(t.scrollback_len(), 0);
    }

    #[test]
    fn full_screen_su_pushes_history() {
        let mut t = Terminal::with_scrollback(4, 2, 100);
        t.feed(b"a\r\nb");
        t.feed(b"\x1b[1S"); // scroll up 1 on full screen
        assert_eq!(t.scrollback_len(), 1);
        t.set_scroll_offset(1);
        assert_eq!(row_string(&t, 0), "a   ");
        t.set_scroll_offset(0);
        assert_eq!(row_string(&t, 0), "b   ");
        assert_eq!(row_string(&t, 1), "    ");
    }

    #[test]
    fn resize_clamps_scroll_region_and_cursor() {
        let mut t = Terminal::new(8, 5);
        t.feed(b"\x1b[2;4r\x1b[5;1Hhi");
        t.resize(3, 3);
        assert_eq!(t.cursor().y, 2);
        assert_eq!(t.cursor().x, 2);
        // Region was reset: LF at the last row scrolls the full screen.
        t.feed(b"\r\n");
        assert_eq!(t.cursor().y, 2);
    }
}

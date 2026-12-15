//! The GPUI terminal view: PTY plumbing, input handling and grid painting.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    canvas, div, fill, font, point, px, size, Bounds, ClickEvent, ClipboardItem, Context, FocusHandle,
    Font, Hsla, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Render, ScrollDelta, ScrollEvent, SharedString, TextAlign, TextRun, Window,
};
use wash_pty::{PtyConfig, PtyEvent, PtySession};
use wash_vt::{
    encode_key, encode_paste, Attrs, Cell, CursorShape, Key, KeyInput, Modifiers, TermEvent,
    Terminal,
};

use crate::theme::{cell_colors, default_font_family, Theme};

/// How the bundled shell (or another program) should be launched inside the PTY.
#[derive(Clone, Debug)]
pub struct LaunchOptions {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    pub title: String,
    pub cols: u16,
    pub rows: u16,
}

impl LaunchOptions {
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            title: "wash".to_string(),
            cols: 100,
            rows: 28,
        }
    }

    /// Launch the current executable with `--shell`, falling back to the
    /// platform shell when the current executable cannot be determined.
    pub fn default_shell() -> Self {
        match std::env::current_exe() {
            Ok(exe) => {
                let mut opts = Self::new(exe.into_os_string());
                opts.args.push(OsString::from("--shell"));
                opts
            }
            Err(_) => {
                #[cfg(windows)]
                let program = OsString::from("cmd.exe");
                #[cfg(not(windows))]
                let program = OsString::from("/bin/sh");
                Self::new(program)
            }
        }
    }
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self::default_shell()
    }
}


impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focus_requested {
            self.focus_requested = true;
            self.focus.focus(window, cx);
        }
        let entity = cx.entity();
        let mode_label = match self.selection_style {
            SelectionStyle::Line => "Select: Line",
            SelectionStyle::Block => "Select: Block",
        };
        let border = self.theme.selection;
        let text = self.theme.foreground;
        let hover_bg = self.theme.selection;
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(self.theme.background)
            .track_focus(&self.focus)
            .key_context("Terminal")
            .cursor(gpui::CursorStyle::IBeam)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_scroll(cx.listener(Self::on_scroll))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .items_center()
                    .w_full()
                    .h(px(26.0))
                    .px(px(8.0))
                    .child(
                        div()
                            .id("wash-selection-mode")
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded_md()
                            .border_1()
                            .border_color(border)
                            .text_xs()
                            .text_color(text)
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover_bg))
                            .on_click(cx.listener(Self::toggle_selection_mode))
                            .child(SharedString::from(mode_label)),
                    ),
            )
            .child(
                canvas(
                    move |_bounds, _window, _cx| {},
                    move |bounds, _state, window, cx| {
                        entity.update(cx, |view, cx| {
                            view.paint_canvas(bounds, window, cx);
                        });
                    },
                )
                .flex_1()
                .w_full(),
            )
    }
}

/// Effective colours and attributes of one cell after reverse/bold/selection
/// resolution.
struct Resolved {
    fg: Hsla,
    bg: Hsla,
    ul: Hsla,
    attrs: Attrs,
}

/// How mouse drags select text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum SelectionStyle {
    /// Reading-order text selection across wrapped/wrapped lines (default).
    #[default]
    Line,
    /// Rectangular (column) block selection.
    Block,
}

/// A selection in viewport cell coordinates. Coordinates are `(col, row)`.
///
/// * [`SelectionStyle::Line`]: `start` is inclusive and `end` is exclusive in
///   reading order (row first, then column); `end.0` may equal the terminal
///   width as the boundary just past the last column of `end.1`.
/// * [`SelectionStyle::Block`]: `start` and `end` are the inclusive top-left
///   and bottom-right corners of the rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    start: (usize, usize),
    end: (usize, usize),
    block: bool,
}

/// Reading-order key for a cell: rows are major, columns are minor.
fn reading_order((col, row): (usize, usize)) -> (usize, usize) {
    (row, col)
}

impl Selection {
    fn contains(&self, col: usize, row: usize) -> bool {
        if self.block {
            let (c0, r0) = self.start;
            let (c1, r1) = self.end;
            row >= r0 && row <= r1 && col >= c0 && col <= c1
        } else {
            let key = reading_order((col, row));
            key >= reading_order(self.start) && key < reading_order(self.end)
        }
    }

    fn is_empty(&self) -> bool {
        !self.block && reading_order(self.start) >= reading_order(self.end)
    }
}

/// Terminal view entity owned by GPUI.
pub struct TerminalView {
    options: LaunchOptions,
    theme: Theme,
    focus: FocusHandle,
    terminal: Terminal,
    session: Option<PtySession>,
    events: Option<crossbeam_channel::Receiver<PtyEvent>>,
    title: String,
    applied_title: String,
    exited: Option<Option<i32>>,
    spawn_error: Option<String>,
    font_family: SharedString,
    font_size: Pixels,
    cell_w: Pixels,
    cell_h: Pixels,
    metrics_ready: bool,
    grid_bounds: Option<Bounds<Pixels>>,
    selection: Option<Selection>,
    selection_anchor: Option<(usize, usize)>,
    selection_style: SelectionStyle,
    selecting: bool,
    needs_full_redraw: bool,
    scroll_accum: f32,
    focus_requested: bool,
}

impl TerminalView {
    pub fn new(options: LaunchOptions, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        let terminal = Terminal::new(options.cols as usize, options.rows as usize);
        let mut view = Self {
            theme: Theme::dark(),
            focus: focus.clone(),
            terminal,
            session: None,
            events: None,
            title: options.title.clone(),
            applied_title: String::new(),
            exited: None,
            spawn_error: None,
            font_family: SharedString::from(default_font_family()),
            font_size: px(14.0),
            cell_w: px(8.4),
            cell_h: px(18.0),
            metrics_ready: false,
            grid_bounds: None,
            selection: None,
            selection_anchor: None,
            selection_style: SelectionStyle::default(),
            selecting: false,
            needs_full_redraw: true,
            scroll_accum: 0.0,
            focus_requested: false,
            options,
        };
        view.start_session(cx);
        view
    }

    /// Spawn (or respawn) the child process and the wake-up task.
    fn start_session(&mut self, cx: &mut Context<Self>) {
        self.exited = None;
        self.spawn_error = None;
        self.clear_selection();
        self.needs_full_redraw = true;
        self.terminal = Terminal::new(self.terminal.cols(), self.terminal.rows());

        // The waker runs on the PTY reader thread. It only sends on an
        // unbounded channel; the async task below performs all UI work on the
        // foreground executor.
        let (wake_tx, wake_rx) = flume::unbounded::<()>();
        let mut config = PtyConfig::new(self.options.program.clone())
            .args(self.options.args.clone())
            .size(self.terminal.cols() as u16, self.terminal.rows() as u16)
            .on_event(Arc::new(move || {
                let _ = wake_tx.try_send(());
            }));
        if let Some(cwd) = &self.options.cwd {
            config = config.cwd(cwd.clone());
        }
        match PtySession::spawn(config) {
            Ok(mut session) => {
                self.events = Some(session.take_receiver());
                self.session = Some(session);
            }
            Err(err) => {
                self.events = None;
                self.session = None;
                self.spawn_error = Some(err.to_string());
            }
        }

        cx.spawn(async move |this, cx| {
            while wake_rx.recv_async().await.is_ok() {
                // Drain everything that is ready in one update: feeding bytes
                // to the VT engine is cheap and batching avoids one frame per
                // PTY read chunk.
                let updated = this.update(cx, |view, cx| {
                    view.drain_events(cx);
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Pull all pending PTY events into the terminal, answer terminal queries
    /// and forward OSC notifications. Runs on the foreground thread.
    fn drain_events(&mut self, cx: &mut Context<Self>) {
        let mut exited = false;
        if let Some(events) = &self.events {
            loop {
                match events.try_recv() {
                    Ok(PtyEvent::Data(bytes)) => self.terminal.feed(&bytes),
                    Ok(PtyEvent::Exited { code }) => {
                        self.exited = Some(code);
                        exited = true;
                    }
                    Err(_) => break,
                }
            }
        }
        let responses = self.terminal.take_responses();
        if !responses.is_empty() {
            self.write_pty(&responses);
        }
        for event in self.terminal.take_events() {
            match event {
                TermEvent::Title(title) => {
                    self.title = title;
                }
                TermEvent::ClipboardStore { data, .. } => {
                    cx.write_to_clipboard(ClipboardItem::new_string(data));
                }
                TermEvent::WorkingDirectory(_) => {}
                TermEvent::Bell => {}
                TermEvent::ClipboardQuery { .. } => {}
                TermEvent::Hyperlink { .. } => {}
            }
        }
        if exited {
            // Give the exit notice a fresh cursor and clear transient state.
            self.clear_selection();
            cx.notify();
        }
    }

    fn write_pty(&self, bytes: &[u8]) {
        if let Some(session) = &self.session {
            let _ = session.write(bytes);
        }
    }

    fn scroll_to_bottom(&mut self) {
        self.scroll_accum = 0.0;
        if self.terminal.scroll_offset() != 0 {
            self.terminal.set_scroll_offset(0);
        }
    }

    fn measure(&mut self, window: &mut Window) {
        let font = font(self.font_family.clone());
        let run = TextRun {
            len: 10,
            font,
            color: self.theme.foreground,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped = window.text_system().shape_line(
            SharedString::from("MMMMMMMMMM"),
            self.font_size,
            &[run],
            None,
        );
        let advance = shaped.width().as_f32() / 10.0;
        let cell_w = if advance.is_finite() && advance > 2.0 {
            advance
        } else {
            8.4
        };
        self.cell_w = px(cell_w);
        self.cell_h = px((self.font_size.as_f32() * 1.32).ceil());
        self.metrics_ready = true;
    }

    fn cell_at(&self, position: gpui::Point<Pixels>) -> Option<(usize, usize)> {
        let bounds = self.grid_bounds?;
        let rel_x = position.x.as_f32() - bounds.origin.x.as_f32();
        let rel_y = position.y.as_f32() - bounds.origin.y.as_f32();
        if rel_x < 0.0 || rel_y < 0.0 {
            return None;
        }
        let col = (rel_x / self.cell_w.as_f32()).floor() as usize;
        let row = (rel_y / self.cell_h.as_f32()).floor() as usize;
        if col >= self.terminal.cols() || row >= self.terminal.rows() {
            return None;
        }
        Some((col, row))
    }

    fn clear_selection(&mut self) {
        self.selection = None;
        self.selection_anchor = None;
        self.selecting = false;
    }

    /// Build the selected range from `anchor` to `target` using the current
    /// selection style.
    fn selection_from_anchor(&self, anchor: (usize, usize), target: (usize, usize)) -> Selection {
        let cols = self.terminal.cols().max(1);
        let rows = self.terminal.rows().max(1);
        let clamp = |(c, r): (usize, usize)| (c.min(cols - 1), r.min(rows - 1));
        let anchor = clamp(anchor);
        let target = clamp(target);
        match self.selection_style {
            SelectionStyle::Line => {
                if reading_order(target) >= reading_order(anchor) {
                    Selection {
                        start: anchor,
                        end: (target.0 + 1, target.1),
                        block: false,
                    }
                } else {
                    Selection {
                        start: target,
                        end: (anchor.0 + 1, anchor.1),
                        block: false,
                    }
                }
            }
            SelectionStyle::Block => Selection {
                start: (anchor.0.min(target.0), anchor.1.min(target.1)),
                end: (anchor.0.max(target.0), anchor.1.max(target.1)),
                block: true,
            },
        }
    }

    fn toggle_selection_mode(
        &mut self,
        _event: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection_style = match self.selection_style {
            SelectionStyle::Line => SelectionStyle::Block,
            SelectionStyle::Block => SelectionStyle::Line,
        };
        self.clear_selection();
        cx.notify();
    }

    fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        if sel.is_empty() {
            return None;
        }
        let cols = self.terminal.cols();
        let rows = self.terminal.rows();
        if cols == 0 || rows == 0 {
            return None;
        }
        let mut lines = Vec::new();
        if sel.block {
            let first_row = sel.start.1.min(rows - 1);
            let last_row = sel.end.1.min(rows - 1);
            let first_col = sel.start.0.min(cols);
            let last_col = (sel.end.0 + 1).min(cols);
            for row in first_row..=last_row {
                let mut line = String::new();
                for cell in self.terminal.row(row).iter().take(last_col).skip(first_col) {
                    if cell.is_spacer() {
                        continue;
                    }
                    line.push_str(&cell.symbol);
                }
                lines.push(line.trim_end().to_string());
            }
        } else {
            let first_row = sel.start.1.min(rows - 1);
            let last_row = sel.end.1.min(rows - 1);
            for row in first_row..=last_row {
                let first = if row == sel.start.1 { sel.start.0 } else { 0 }.min(cols);
                let last = if row == sel.end.1 { sel.end.0.min(cols) } else { cols };
                if last <= first {
                    // e.g. end boundary at column 0 of this row: nothing on it.
                    if row != sel.end.1 || sel.end.0 > 0 {
                        lines.push(String::new());
                    }
                    continue;
                }
                let mut line = String::new();
                for cell in self.terminal.row(row).iter().take(last).skip(first) {
                    if cell.is_spacer() {
                        continue;
                    }
                    line.push_str(&cell.symbol);
                }
                lines.push(line.trim_end().to_string());
            }
        }
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text() {
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
        }
    }

    fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard() {
            if let Some(text) = item.text() {
                if text.is_empty() {
                    return;
                }
                let bracketed = self.terminal.modes().bracketed_paste;
                let bytes = encode_paste(&text, bracketed);
                self.scroll_to_bottom();
                self.clear_selection();
                self.write_pty(&bytes);
                cx.notify();
            }
        }
    }

    // ----- input handlers -------------------------------------------------

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        if self.exited.is_some() || self.spawn_error.is_some() {
            if event.keystroke.key == "enter" {
                self.start_session(cx);
                cx.notify();
            }
            return;
        }
        let keystroke = &event.keystroke;
        let mods = keystroke.modifiers;
        let key_name = keystroke.key.as_str();

        // Clipboard shortcuts. On macOS Cmd+C / Cmd+V are never sent to the
        // PTY. On Windows/Linux Ctrl+Shift+C / Ctrl+Shift+V are the explicit
        // copy/paste chords, and Ctrl+V pastes as well; plain Ctrl+C copies
        // when there is a selection and otherwise falls through to the PTY as
        // the interrupt character.
        #[cfg(target_os = "macos")]
        if mods.platform && !mods.control {
            match key_name {
                "c" => {
                    self.copy_selection(cx);
                    return;
                }
                "v" => {
                    self.paste_clipboard(cx);
                    return;
                }
                _ => return,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            if mods.control && mods.shift {
                match key_name {
                    "c" => {
                        self.copy_selection(cx);
                        return;
                    }
                    "v" => {
                        self.paste_clipboard(cx);
                        return;
                    }
                    _ => return,
                }
            }
            if mods.control && !mods.alt {
                match key_name {
                    "c" if self
                        .selected_text()
                        .map(|text| !text.is_empty())
                        .unwrap_or(false) =>
                    {
                        self.copy_selection(cx);
                        return;
                    }
                    "v" => {
                        self.paste_clipboard(cx);
                        return;
                    }
                    _ => {}
                }
            }
        }

        let Some(key) = map_key(key_name, keystroke.key_char.as_deref()) else {
            return;
        };
        let mut vmods = Modifiers::empty();
        if mods.control {
            vmods |= Modifiers::CTRL;
        }
        if mods.alt {
            vmods |= Modifiers::ALT;
        }
        if mods.shift {
            vmods |= Modifiers::SHIFT;
        }
        let text = match &key {
            Key::Char(_) => keystroke
                .key_char
                .clone()
                .or_else(|| keystroke.key.chars().next().map(|c| c.to_string())),
            _ => None,
        };
        let input = KeyInput {
            key,
            modifiers: vmods,
            text,
        };
        let bytes = encode_key(&input, &self.terminal.modes());
        if bytes.is_empty() {
            return;
        }
        // Typing snaps the view back to the live screen.
        let was_scrolled = self.terminal.scroll_offset() != 0;
        let had_selection = self.selection.is_some();
        self.scroll_to_bottom();
        self.clear_selection();
        self.write_pty(&bytes);
        // Do not force a repaint for plain typing: the PTY echo wakes us
        // through the normal output path. We only repaint when local view
        // state (scroll position or selection) changed.
        if was_scrolled || had_selection {
            cx.notify();
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus.focus(window, cx);
        if event.button != MouseButton::Left {
            return;
        }
        if let Some(cell) = self.cell_at(event.position) {
            let sel = self.selection_from_anchor(cell, cell);
            self.selection_anchor = Some(cell);
            self.selection = Some(sel);
            self.selecting = true;
            cx.notify();
        } else {
            self.clear_selection();
            cx.notify();
        }
    }

    fn on_right_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = event;
        self.focus.focus(window, cx);
        // Right click pastes the clipboard (classic console-host behaviour).
        self.paste_clipboard(cx);
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting || event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let Some(cell) = self.clamped_cell_at(event.position) else {
            return;
        };
        let Some(anchor) = self.selection_anchor else {
            return;
        };
        let new_sel = self.selection_from_anchor(anchor, cell);
        if self.selection != Some(new_sel) {
            self.selection = Some(new_sel);
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, _event: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.selecting {
            self.selecting = false;
            self.selection_anchor = None;
            if let Some(sel) = self.selection {
                if sel.is_empty() {
                    self.selection = None;
                }
            }
            cx.notify();
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let delta_y = match event.delta {
            ScrollDelta::Lines(p) => p.y * 3.0,
            ScrollDelta::Pixels(p) => p.y.as_f32() / self.cell_h.as_f32(),
        };
        self.scroll_accum += delta_y;
        let lines = (self.scroll_accum / 3.0).trunc() as i32;
        if lines != 0 {
            self.scroll_accum -= lines as f32 * 3.0;
            self.clear_selection();
            // A positive wheel delta scrolls up into history.
            self.terminal.scroll_lines(lines);
            cx.notify();
        }
    }

    fn clamped_cell_at(&self, position: gpui::Point<Pixels>) -> Option<(usize, usize)> {
        let bounds = self.grid_bounds?;
        let cols = self.terminal.cols();
        let rows = self.terminal.rows();
        if cols == 0 || rows == 0 {
            return None;
        }
        let rel_x = (position.x.as_f32() - bounds.origin.x.as_f32()).max(0.0);
        let rel_y = (position.y.as_f32() - bounds.origin.y.as_f32()).max(0.0);
        let col = ((rel_x / self.cell_w.as_f32()).floor() as usize).min(cols - 1);
        let row = ((rel_y / self.cell_h.as_f32()).floor() as usize).min(rows - 1);
        Some((col, row))
    }

    // ----- painting -------------------------------------------------------

    fn paint_canvas(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.metrics_ready {
            self.measure(window);
        }
        window.paint_quad(fill(bounds, self.theme.background));

        let pad = 6.0;
        let origin = point(bounds.origin.x + px(pad), bounds.origin.y + px(pad));
        let usable_w = (bounds.size.width.as_f32() - 2.0 * pad).max(1.0);
        let usable_h = (bounds.size.height.as_f32() - 2.0 * pad).max(1.0);
        let cols = ((usable_w / self.cell_w.as_f32()).floor() as usize).max(1);
        let rows = ((usable_h / self.cell_h.as_f32()).floor() as usize).max(1);

        if cols != self.terminal.cols() || rows != self.terminal.rows() {
            self.terminal.resize(cols, rows);
            if let Some(session) = &self.session {
                let _ = session.resize(cols.min(u16::MAX as usize) as u16, rows.min(u16::MAX as usize) as u16);
            }
            self.clear_selection();
            self.needs_full_redraw = true;
        }
        self.grid_bounds = Some(Bounds {
            origin,
            size: size(px(self.cell_w.as_f32() * cols as f32), px(self.cell_h.as_f32() * rows as f32)),
        });

        if self.title != self.applied_title {
            window.set_window_title(&self.title);
            self.applied_title = self.title.clone();
        }

        // GPUI rebuilds the painted scene every frame and does not retain
        // canvas output from earlier frames, so every visible row must be
        // painted on every frame. Still clear the terminal's dirty tracking
        // so it does not grow without bound.
        let _ = self.terminal.take_dirty();
        self.needs_full_redraw = false;
        for row in 0..rows {
            self.paint_row(row, origin, window, cx);
        }

        if let Some(err) = self.spawn_error.clone() {
            self.paint_message(&format!("failed to start shell: {err}"), origin, window, cx);
        } else if let Some(code) = self.exited {
            let msg = match code {
                Some(0) => "[process exited]".to_string(),
                Some(code) => format!("[process exited with status {code}]"),
                None => "[process terminated]".to_string(),
            };
            self.paint_message(&msg, origin, window, cx);
        }
    }

    fn paint_message(
        &self,
        text: &str,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let font = font(self.font_family.clone());
        let run = TextRun {
            len: text.len(),
            font,
            color: self.theme.cursor,
            background_color: Some(self.theme.background),
            underline: None,
            strikethrough: None,
        };
        let line = window.text_system().shape_line(
            SharedString::from(text.to_string()),
            self.font_size,
            &[run],
            None,
        );
        let row = self.terminal.rows().saturating_sub(1);
        let pos = point(origin.x, origin.y + px(row as f32 * self.cell_h.as_f32()));
        let _ = line.paint(pos, self.cell_h, TextAlign::Left, None, window, cx);
    }

    fn paint_row(
        &mut self,
        row: usize,
        origin: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if row >= self.terminal.rows() {
            return;
        }
        let cols = self.terminal.cols();
        let cells: Vec<Cell> = self.terminal.row(row).to_vec();
        if cells.len() < cols {
            return;
        }
        let cw = self.cell_w.as_f32();
        let ch = self.cell_h.as_f32();
        let y = origin.y.as_f32() + row as f32 * ch;
        let focused = self.focus.is_focused(window);
        let cursor = self.terminal.cursor();
        let cursor_style = self.terminal.cursor_style();
        let show_cursor = focused
            && self.terminal.modes().cursor_visible
            && self.terminal.scroll_offset() == 0
            && self.exited.is_none();
        let selection = self.selection;

        // Clear the row with the default background first. Dirty-row painting
        // must not leave stale glyphs from the previous frame behind.
        window.paint_quad(fill(
            Bounds {
                origin: point(origin.x, px(y)),
                size: size(px(cols as f32 * cw), px(ch)),
            },
            self.theme.background,
        ));

        // Resolve colours per cell.
        let mut resolved: Vec<Resolved> = Vec::with_capacity(cols);
        for (col, cell) in cells.iter().enumerate() {
            let mut c = cell_colors(&self.theme, cell.fg, cell.bg, cell.attrs);
            let is_cursor = show_cursor
                && row == cursor.y
                && col == cursor.x
                && cursor_style.shape == CursorShape::Block;
            if let Some(sel) = selection {
                if sel.contains(col, row) && !is_cursor {
                    c.bg = self.theme.selection;
                }
            }
            if is_cursor {
                c.bg = self.theme.cursor;
                c.fg = self.theme.background;
            }
            let ul = match cell.ul_color {
                wash_vt::Color::Default => c.fg,
                other => self.theme.resolve(other, c.fg, true, false),
            };
            resolved.push(Resolved {
                fg: c.fg,
                bg: c.bg,
                ul,
                attrs: cell.attrs,
            });
        }

        // 1. Background quads: merge adjacent cells sharing a non-default bg.
        let mut col = 0;
        while col < cols {
            let bg = resolved[col].bg;
            let mut end = col + 1;
            while end < cols && resolved[end].bg == bg {
                end += 1;
            }
            if !colors_equal(bg, self.theme.background) {
                window.paint_quad(fill(
                    Bounds {
                        origin: point(px(origin.x.as_f32() + col as f32 * cw), px(y)),
                        size: size(px((end - col) as f32 * cw), px(ch)),
                    },
                    bg,
                ));
            }
            col = end;
        }

        // 2. Text runs: merge adjacent narrow cells with identical glyph
        //    style. Wide cells are shaped on their own so fallback fonts can
        //    never disturb the grid alignment.
        let base_font = font(self.font_family.clone());
        col = 0;
        while col < cols {
            let cell = &cells[col];
            if cell.is_spacer() || cell.attrs.contains(Attrs::HIDDEN) {
                col += 1;
                continue;
            }
            if cell.width == 2 {
                if !is_blank(&cell.symbol) {
                    self.paint_text(
                        origin,
                        y,
                        col,
                        &cell.symbol,
                        &resolved[col],
                        &base_font,
                        window,
                        cx,
                    );
                }
                col += 2;
                continue;
            }
            // Start a run on a non-space cell.
            if is_blank(&cell.symbol) {
                col += 1;
                continue;
            }
            let style = &resolved[col];
            let mut text = String::new();
            let mut end = col;
            while end < cols {
                let c = &cells[end];
                if c.is_spacer() || c.width != 1 || c.attrs.contains(Attrs::HIDDEN) {
                    break;
                }
                let r = &resolved[end];
                if r.fg != style.fg || r.attrs != style.attrs || r.bg != style.bg {
                    break;
                }
                text.push_str(&c.symbol);
                end += 1;
            }
            // Trim trailing blanks from the run; leading blanks were skipped.
            while text.ends_with(' ') {
                text.pop();
            }
            if !text.is_empty() {
                self.paint_text(origin, y, col, &text, style, &base_font, window, cx);
            }
            col = end.max(col + 1);
        }

        // 3. Text decorations (underline, strikethrough, overline) as
        //    cell-aligned quads.
        for (col, r) in resolved.iter().enumerate() {
            if r.attrs.contains(Attrs::UNDERLINE)
                || r.attrs.contains(Attrs::DOUBLE_UNDERLINE)
                || r.attrs.contains(Attrs::CURLY_UNDERLINE)
                || r.attrs.contains(Attrs::DOTTED_UNDERLINE)
                || r.attrs.contains(Attrs::DASHED_UNDERLINE)
            {
                let thickness = if r.attrs.contains(Attrs::DOUBLE_UNDERLINE) {
                    1.5
                } else {
                    1.0
                };
                let x = origin.x.as_f32() + col as f32 * cw;
                let uy = y + ch - thickness - 1.0;
                window.paint_quad(fill(
                    Bounds {
                        origin: point(px(x), px(uy)),
                        size: size(px(cw), px(thickness)),
                    },
                    r.ul,
                ));
                if r.attrs.contains(Attrs::DOUBLE_UNDERLINE) {
                    window.paint_quad(fill(
                        Bounds {
                            origin: point(px(x), px(uy - 2.0)),
                            size: size(px(cw), px(1.0)),
                        },
                        r.ul,
                    ));
                }
            }
            if r.attrs.contains(Attrs::STRIKETHROUGH) {
                window.paint_quad(fill(
                    Bounds {
                        origin: point(px(origin.x.as_f32() + col as f32 * cw), px(y + ch * 0.5)),
                        size: size(px(cw), px(1.0)),
                    },
                    r.fg,
                ));
            }
            if r.attrs.contains(Attrs::OVERLINE) {
                window.paint_quad(fill(
                    Bounds {
                        origin: point(px(origin.x.as_f32() + col as f32 * cw), px(y)),
                        size: size(px(cw), px(1.0)),
                    },
                    r.fg,
                ));
            }
        }

        // 4. Non-block cursor shapes.
        if show_cursor && row == cursor.y {
            let cx_pos = origin.x.as_f32() + cursor.x as f32 * cw;
            match cursor_style.shape {
                CursorShape::Block => {}
                CursorShape::Bar => {
                    window.paint_quad(fill(
                        Bounds {
                            origin: point(px(cx_pos), px(y)),
                            size: size(px(2.0), px(ch)),
                        },
                        self.theme.cursor,
                    ));
                }
                CursorShape::Underline => {
                    window.paint_quad(fill(
                        Bounds {
                            origin: point(px(cx_pos), px(y + ch - 2.0)),
                            size: size(px(cw), px(2.0)),
                        },
                        self.theme.cursor,
                    ));
                }
            }
        }
    }

    /// Shape and paint one text run (narrow run or single wide cell) at
    /// `(origin.x + col * cell_w, y)`.
    #[allow(clippy::too_many_arguments)]
    fn paint_text(
        &self,
        origin: gpui::Point<Pixels>,
        y: f32,
        col: usize,
        text: &str,
        style: &Resolved,
        base_font: &Font,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut f = base_font.clone();
        if style.attrs.contains(Attrs::BOLD) {
            f = f.bold();
        }
        if style.attrs.contains(Attrs::ITALIC) {
            f = f.italic();
        }
        let run = TextRun {
            len: text.len(),
            font: f,
            color: style.fg,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped = window.text_system().shape_line(
            SharedString::from(text.to_string()),
            self.font_size,
            &[run],
            None,
        );
        let pos = point(px(origin.x.as_f32() + col as f32 * self.cell_w.as_f32()), px(y));
        let _ = shaped.paint(pos, self.cell_h, TextAlign::Left, None, window, cx);
    }
}

fn is_blank(symbol: &str) -> bool {
    symbol.is_empty() || symbol == " " || symbol.chars().all(|c| c == ' ')
}

fn colors_equal(a: Hsla, b: Hsla) -> bool {
    (a.h - b.h).abs() < 1e-4 && (a.s - b.s).abs() < 1e-4 && (a.l - b.l).abs() < 1e-4 && (a.a - b.a).abs() < 1e-4
}

fn map_key(key: &str, key_char: Option<&str>) -> Option<Key> {
    let k = match key {
        "enter" => Key::Enter,
        "tab" => Key::Tab,
        "backspace" => Key::Backspace,
        "escape" => Key::Escape,
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "insert" => Key::Insert,
        "delete" => Key::Delete,
        "space" => Key::Char(' '),
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        other => {
            if let Some(c) = other.chars().next() {
                if other.chars().count() == 1 {
                    Key::Char(c)
                } else if let Some(t) = key_char.and_then(|t| t.chars().next()) {
                    Key::Char(t)
                } else {
                    return None;
                }
            } else if let Some(c) = key_char.and_then(|t| t.chars().next()) {
                Key::Char(c)
            } else {
                return None;
            }
        }
    };
    Some(k)
}

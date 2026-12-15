//! `wash-vt` — the terminal state machine behind the wash terminal.
//!
//! # Layering
//!
//! ```text
//! PTY bytes ──► vte::Parser ──► Performer (handler.rs) ──► Terminal (terminal.rs)
//!                                                           │
//!                       ┌───────────────────────────────────┼────────────────────┐
//!                       ▼                                   ▼                    ▼
//!               screen grid + cursor            events / responses      dirty rows
//!               scrollback + modes              (OSC, DA, DSR, ...)     (for repaint)
//! ```
//!
//! * **Byte layer** — the [`vte`] crate implements Paul Williams' VT500-state
//!   parser. It splits the byte stream into printable characters, C0/C1
//!   controls, CSI/ESC/OSC/DCS sequences and decodes UTF-8. The OSC buffer is
//!   raised to 64 KiB and every OSC/DCS payload is bounded, so hostile output
//!   cannot make the parser allocate without limit.
//! * **Semantic layer** — [`Terminal`] owns two screens (primary and
//!   alternate), a bounded scrollback ring for the primary screen, the
//!   cursor, SGR pen, tab stops, DEC private modes, a hyperlink arena and a
//!   dirty-row tracker. [`Terminal::feed`] is the only input; everything else
//!   is read-only state or queue draining.
//! * **Outputs** — responses the host must write back to the PTY
//!   ([`Terminal::take_responses`]), host notifications such as title, bell,
//!   OSC 52 clipboard and OSC 8 hyperlinks ([`Terminal::take_events`]), and
//!   the set of rows that changed since the last frame
//!   ([`Terminal::take_dirty`]).
//! * **Input encoding** — [`encode_key`], [`encode_paste`],
//!   [`encode_mouse`] and [`encode_focus`] translate UI input events into the
//!   byte sequences a program behind the PTY expects, honouring DECCKM,
//!   bracketed paste and mouse tracking modes.
//!
//! # Design notes
//!
//! * **Cells** carry a `CompactString` symbol so combining marks can be
//!   appended without a heap allocation in the common case. Wide characters
//!   occupy a lead cell (`width == 2`) followed by a spacer (`width == 0`).
//!   Every edit that can split a wide character repairs the row so an orphan
//!   half never remains on screen.
//! * **Dirty rows** are tracked precisely: printing a character marks only
//!   the affected row(s); a scroll marks the scrolled region; only structural
//!   changes (resize, reset, alternate-screen switch, scroll-offset change,
//!   reverse video) mark the viewport as fully dirty. Cursor movement marks
//!   the rows the cursor leaves and enters, because the cursor is drawn as
//!   part of the cell grid.
//! * **Scrollback** is pushed only when the primary screen's full-height
//!   region scrolls up. While the user is scrolled back, new output keeps the
//!   viewport anchored on the same historical text by advancing the offset.
//!   Resizing truncates/pads lines instead of reflowing them.
//! * **Alternate screen** (`?47`, `?1047`, `?1048`, `?1049`) has its own
//!   grid, never pushes scrollback and hides scrollback while active.
//! * **Reset**: `RIS` (`ESC c`) clears everything including scrollback;
//!   `DECSTR` (`CSI ! p`) soft-resets modes, pen, margins and charsets while
//!   keeping screen contents and history.

#![forbid(unsafe_code)]

mod cell;
mod handler;
mod input;
mod terminal;

pub use cell::{
    Attrs, Cell, ClipboardSelection, Color, Cursor, CursorShape, CursorStyle, Dirty, Modes,
    MouseMode, TermEvent,
};
pub use input::{
    encode_focus, encode_key, encode_mouse, encode_paste, Key, KeyInput, Modifiers, MouseAction,
    MouseButton, MouseInput,
};
pub use terminal::{Terminal, DEFAULT_SCROLLBACK};

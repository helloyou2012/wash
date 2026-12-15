//! Cell-level types: character attributes, colors, cells, modes, dirty
//! tracking and the events the terminal emits towards its host.

use bitflags::bitflags;
use compact_str::CompactString;

bitflags! {
    /// Text attributes (the "graphics rendition" set by SGR).
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
    pub struct Attrs: u32 {
        const BOLD = 1 << 0;
        const DIM = 1 << 1;
        const ITALIC = 1 << 2;
        const UNDERLINE = 1 << 3;
        const DOUBLE_UNDERLINE = 1 << 4;
        const CURLY_UNDERLINE = 1 << 5;
        const DOTTED_UNDERLINE = 1 << 6;
        const DASHED_UNDERLINE = 1 << 7;
        const BLINK = 1 << 8;
        const RAPID_BLINK = 1 << 9;
        const REVERSE = 1 << 10;
        const HIDDEN = 1 << 11;
        const STRIKETHROUGH = 1 << 12;
        const OVERLINE = 1 << 13;
    }
}

impl Attrs {
    /// Mask covering every underline variant.
    pub const ANY_UNDERLINE: Attrs = Attrs::from_bits_truncate(
        Attrs::UNDERLINE.bits()
            | Attrs::DOUBLE_UNDERLINE.bits()
            | Attrs::CURLY_UNDERLINE.bits()
            | Attrs::DOTTED_UNDERLINE.bits()
            | Attrs::DASHED_UNDERLINE.bits(),
    );

    /// True if any underline style is set.
    pub fn has_underline(self) -> bool {
        self.intersects(Self::ANY_UNDERLINE)
    }
}

/// A terminal color: the default foreground/background, one of the 256
/// palette indices, or a 24-bit RGB value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Color {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// One grid cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    /// The grapheme occupying the cell. Blank cells hold a single space;
    /// combining marks are appended to the base cell's symbol.
    pub symbol: CompactString,
    pub fg: Color,
    pub bg: Color,
    /// Underline color (SGR 58 / 59). `Color::Default` means "same as fg".
    pub ul_color: Color,
    pub attrs: Attrs,
    /// 1 = normal, 2 = leading cell of a double-width character,
    /// 0 = spacer (trailing half of a double-width character).
    pub width: u8,
    /// Index into the terminal's hyperlink table (OSC 8).
    pub hyperlink: Option<u16>,
}

impl Cell {
    /// A blank cell with default rendition.
    pub fn blank() -> Self {
        Self {
            symbol: CompactString::new(" "),
            fg: Color::Default,
            bg: Color::Default,
            ul_color: Color::Default,
            attrs: Attrs::empty(),
            width: 1,
            hyperlink: None,
        }
    }

    /// True if this cell is the leading half of a double-width character.
    pub fn is_wide(&self) -> bool {
        self.width == 2
    }

    /// True if this cell is the trailing spacer of a double-width character.
    pub fn is_spacer(&self) -> bool {
        self.width == 0
    }

    /// True if the cell renders as empty space.
    pub fn is_blank(&self) -> bool {
        self.width == 1 && &*self.symbol == " "
    }
}

impl Default for Cell {
    fn default() -> Self {
        Self::blank()
    }
}

/// Cursor position (zero-based, relative to the active screen) and visibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub x: usize,
    pub y: usize,
    pub visible: bool,
}

/// Which mouse-tracking protocol is active (DEC private modes 9/1000/1002/1003).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MouseMode {
    #[default]
    None,
    /// ?9 / ?1000: report button presses (and releases for ?1000).
    X10,
    /// ?1002: additionally report motion while a button is held.
    ButtonEvent,
    /// ?1003: report all motion.
    AnyEvent,
}

/// Terminal modes visible to the input encoder and the renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Modes {
    pub application_cursor: bool,
    pub application_keypad: bool,
    pub bracketed_paste: bool,
    pub cursor_visible: bool,
    pub alternate_screen: bool,
    pub origin: bool,
    pub insert: bool,
    pub autowrap: bool,
    pub newline_mode: bool,
    pub mouse_mode: MouseMode,
    pub mouse_sgr: bool,
    pub focus_events: bool,
    pub synchronized_output: bool,
    pub reverse_video: bool,
    pub cursor_blink: bool,
    pub alternate_scroll: bool,
}

impl Default for Modes {
    fn default() -> Self {
        Self {
            application_cursor: false,
            application_keypad: false,
            bracketed_paste: false,
            cursor_visible: true,
            alternate_screen: false,
            origin: false,
            insert: false,
            autowrap: true,
            newline_mode: false,
            mouse_mode: MouseMode::None,
            mouse_sgr: false,
            focus_events: false,
            synchronized_output: false,
            reverse_video: false,
            cursor_blink: true,
            alternate_scroll: false,
        }
    }
}

/// Cursor shape (DECSCUSR).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Bar,
}

/// Cursor style set through `CSI Ps SP q`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorStyle {
    pub shape: CursorShape,
    pub blink: bool,
}

impl Default for CursorStyle {
    fn default() -> Self {
        Self {
            shape: CursorShape::Block,
            blink: true,
        }
    }
}

/// Which screen rows changed since the last call to `take_dirty`.
///
/// When `full` is true the whole viewport must be repainted; `rows` then
/// contains every row index. Otherwise `rows` is a sorted, duplicate-free
/// list of zero-based affected rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dirty {
    pub full: bool,
    pub rows: Vec<usize>,
}

impl Dirty {
    pub fn is_empty(&self) -> bool {
        !self.full && self.rows.is_empty()
    }

    pub fn contains(&self, row: usize) -> bool {
        self.full || self.rows.binary_search(&row).is_ok()
    }
}

/// Clipboard selection targeted by OSC 52.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardSelection {
    Clipboard,
    Primary,
    Select,
}

/// Asynchronous notifications produced while parsing output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TermEvent {
    Title(String),
    Bell,
    ClipboardStore {
        selection: ClipboardSelection,
        data: String,
    },
    ClipboardQuery {
        selection: ClipboardSelection,
    },
    WorkingDirectory(String),
    Hyperlink {
        uri: Option<String>,
        id: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_cell_shape() {
        let c = Cell::blank();
        assert_eq!(&*c.symbol, " ");
        assert_eq!(c.width, 1);
        assert_eq!(c.fg, Color::Default);
        assert_eq!(c.bg, Color::Default);
        assert_eq!(c.ul_color, Color::Default);
        assert!(c.attrs.is_empty());
        assert!(c.hyperlink.is_none());
        assert!(!c.is_wide());
        assert!(!c.is_spacer());
        assert!(c.is_blank());
    }

    #[test]
    fn attrs_underline_variants() {
        assert!(Attrs::UNDERLINE.has_underline());
        assert!(Attrs::CURLY_UNDERLINE.has_underline());
        assert!(Attrs::DASHED_UNDERLINE.has_underline());
        assert!(!Attrs::BOLD.has_underline());
        assert!(Attrs::BOLD.union(Attrs::ANY_UNDERLINE).has_underline());
    }

    #[test]
    fn modes_defaults() {
        let m = Modes::default();
        assert!(m.cursor_visible);
        assert!(m.autowrap);
        assert_eq!(m.mouse_mode, MouseMode::None);
        assert!(!m.alternate_screen);
        assert!(!m.bracketed_paste);
        assert!(!m.reverse_video);
    }

    #[test]
    fn dirty_contains() {
        let d = Dirty {
            full: false,
            rows: vec![1, 4, 9],
        };
        assert!(d.contains(4));
        assert!(!d.contains(3));
        assert!(!d.is_empty());
        let full = Dirty {
            full: true,
            rows: vec![],
        };
        assert!(full.contains(99));
        assert!(!full.is_empty());
        assert!(Dirty::default().is_empty());
    }
}

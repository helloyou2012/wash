//! Colour theme and terminal palette resolution.

use gpui::{rgb, Hsla};
use wash_vt::{Attrs, Color};

/// Default font family per platform. Monospace is required for cell alignment;
/// wide glyphs fall back to the system fallback fonts automatically.
pub fn default_font_family() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "Menlo"
    }
    #[cfg(target_os = "windows")]
    {
        "Cascadia Mono"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "DejaVu Sans Mono"
    }
    #[cfg(not(any(unix, windows)))]
    {
        "monospace"
    }
}

fn rgba(hex: u32) -> Hsla {
    Hsla::from(rgb(hex))
}

/// Colours used by the terminal renderer.
#[derive(Clone, Debug)]
pub struct Theme {
    pub background: Hsla,
    pub foreground: Hsla,
    pub cursor: Hsla,
    pub selection: Hsla,
    pub underline: Hsla,
    pub palette: [Hsla; 16],
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark()
    }
}

impl Theme {
    /// A dark theme with a One-Dark-like 16-colour palette.
    pub fn dark() -> Self {
        Self {
            background: rgba(0x101216),
            foreground: rgba(0xd8dee9),
            cursor: rgba(0xe5c07b),
            selection: rgba(0x2c3e5a),
            underline: rgba(0xd8dee9),
            palette: [
                rgba(0x1e222a), // black
                rgba(0xe06c75), // red
                rgba(0x98c379), // green
                rgba(0xe5c07b), // yellow
                rgba(0x61afef), // blue
                rgba(0xc678dd), // magenta
                rgba(0x56b6c2), // cyan
                rgba(0xabb2bf), // white
                rgba(0x5c6370), // bright black
                rgba(0xef7a82), // bright red
                rgba(0xb5d68a), // bright green
                rgba(0xf0d08a), // bright yellow
                rgba(0x7cbcff), // bright blue
                rgba(0xd897e8), // bright magenta
                rgba(0x6fd0db), // bright cyan
                rgba(0xffffff), // bright white
            ],
        }
    }

    /// Resolve a terminal colour. `default` is used for [`Color::Default`];
    /// `bold` promotes indexed colours 0..8 to their bright variants for
    /// foregrounds (xterm behaviour).
    pub fn resolve(&self, color: Color, default: Hsla, is_foreground: bool, bold: bool) -> Hsla {
        match color {
            Color::Default => default,
            Color::Indexed(i) => {
                if i < 8 && bold && is_foreground {
                    self.palette[(i + 8) as usize]
                } else if (i as usize) < self.palette.len() {
                    self.palette[i as usize]
                } else if i < 232 {
                    let i = i - 16;
                    let r = i / 36;
                    let g = (i % 36) / 6;
                    let b = i % 6;
                    let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                    Hsla::from(rgb(((level(r) as u32) << 16) | ((level(g) as u32) << 8) | level(b) as u32))
                } else {
                    let v = 8 + (i - 232) * 10;
                    Hsla::from(rgb(((v as u32) << 16) | ((v as u32) << 8) | v as u32))
                }
            }
            Color::Rgb(r, g, b) => Hsla::from(rgb(((r as u32) << 16) | ((g as u32) << 8) | b as u32)),
        }
    }
}

/// Resolved foreground/background pair for one cell.
#[derive(Clone, Copy, Debug)]
pub struct CellColors {
    pub fg: Hsla,
    pub bg: Hsla,
}

/// Resolve the effective colours of a cell, applying SGR reverse video and
/// bold-as-bright.
pub fn cell_colors(theme: &Theme, fg: Color, bg: Color, attrs: Attrs) -> CellColors {
    let bold = attrs.contains(Attrs::BOLD);
    let mut fg = theme.resolve(fg, theme.foreground, true, bold);
    let mut bg = theme.resolve(bg, theme.background, false, false);
    if attrs.contains(Attrs::REVERSE) {
        std::mem::swap(&mut fg, &mut bg);
    }
    if attrs.contains(Attrs::DIM) {
        fg.a *= 0.6;
    }
    CellColors { fg, bg }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_basic_palette_and_truecolor() {
        let t = Theme::dark();
        assert_eq!(t.resolve(Color::Indexed(1), t.foreground, true, false), t.palette[1]);
        assert_eq!(t.resolve(Color::Indexed(1), t.foreground, true, true), t.palette[9]);
        assert_eq!(t.resolve(Color::Indexed(1), t.background, false, true), t.palette[1]);
        let c = t.resolve(Color::Rgb(0x12, 0x34, 0x56), t.foreground, true, false);
        let back: gpui::Rgba = c.into();
        assert!((back.r - 0x12 as f32 / 255.0).abs() < 0.01);
        assert!((back.b - 0x56 as f32 / 255.0).abs() < 0.01);
    }

    #[test]
    fn cube_and_grayscale_indices() {
        let t = Theme::dark();
        let c = t.resolve(Color::Indexed(196), t.foreground, true, false);
        let back: gpui::Rgba = c.into();
        assert!(back.r > 0.9 && back.g < 0.1 && back.b < 0.1);
        let g = t.resolve(Color::Indexed(255), t.foreground, true, false);
        let back: gpui::Rgba = g.into();
        assert!(back.r > 0.9 && back.g > 0.9 && back.b > 0.9);
    }

    #[test]
    fn reverse_swaps_and_dim_reduces_alpha() {
        let t = Theme::dark();
        let normal = cell_colors(&t, Color::Default, Color::Default, Attrs::empty());
        let reversed = cell_colors(&t, Color::Default, Color::Default, Attrs::REVERSE);
        assert_eq!(normal.fg, reversed.bg);
        assert_eq!(normal.bg, reversed.fg);
        let dim = cell_colors(&t, Color::Default, Color::Default, Attrs::DIM);
        assert!(dim.fg.a < normal.fg.a);
    }
}

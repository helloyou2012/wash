//! `wash-ui` — Layer 5, the GPUI terminal frontend.
//!
//! `wash-ui` renders a [`wash_vt::Terminal`] driven by a [`wash_pty::PtySession`]
//! and turns keyboard, mouse, scroll and clipboard events into terminal input.
//! It targets GPUI 0.3 (pre-1.0).
//!
//! ```no_run
//! let options = wash_ui::LaunchOptions::default();
//! wash_ui::run(options).expect("failed to start the UI");
//! ```

mod theme;
mod view;

pub use theme::{default_font_family, Theme};
pub use view::{LaunchOptions, TerminalView};

use gpui::prelude::*;
use gpui::{
    px, size, Bounds, Context, SharedString, TitlebarOptions, WindowBounds, WindowOptions,
};

/// Run the interactive terminal UI. Blocks until the window is closed.
pub fn run(options: LaunchOptions) -> Result<(), String> {
    let cols = options.cols.max(20) as f32;
    let rows = options.rows.max(5) as f32;
    let width = px(cols * 8.4 + 28.0);
    let height = px(rows * 18.0 + 24.0 + 28.0);
    let title = SharedString::from(options.title.clone());

    gpui_platform::application().run(move |cx| {
        let bounds = Bounds::centered(None, size(width, height), cx);
        let window_options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(title.clone()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let view_options = options.clone();
        cx.open_window(window_options, move |_window, cx| {
            cx.new(|cx| TerminalView::new(view_options.clone(), cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    Ok(())
}

/// Access to the internal `Context` type for downstream type annotations.
#[allow(dead_code)]
fn _ctx_type_hint(_: &mut Context<'_, TerminalView>) {}

//! The Help window: the user docs, opened from Help › Edge Cowork Help.
//! It is given no commands; the docs are built into its page. It is shown
//! once its page has loaded, and until the page paints, the window behind
//! the web view, which draws no background of its own, shows the page's
//! colour, so it never flashes white.

use edge_core::storage::settings::Appearance;
use tauri::webview::{Color, PageLoadEvent};
use tauri::{AppHandle, Manager as _, WebviewUrl, WebviewWindowBuilder};

use crate::state::AppState;

pub const LABEL: &str = "help";

pub fn open(app: &AppHandle) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window(LABEL) {
        window.unminimize()?;
        window.show()?;
        return window.set_focus();
    }
    let appearance = app
        .try_state::<AppState>()
        .and_then(|state| state.appearance().ok())
        .unwrap_or(Appearance::System);
    let surface = if crate::appearance::wants_dark(app, appearance) {
        Color(0x1a, 0x1a, 0x1a, 0xff)
    } else {
        Color(0xff, 0xff, 0xff, 0xff)
    };
    WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("help.html".into()))
        .title("Edge Cowork Help")
        .inner_size(940.0, 700.0)
        .min_inner_size(640.0, 440.0)
        .theme(crate::appearance::theme(appearance))
        .transparent(true)
        .background_color(surface)
        .visible(false)
        .on_page_load(|window, payload| {
            if payload.event() == PageLoadEvent::Finished {
                let _ = window.show();
                let _ = window.set_focus();
            }
        })
        .build()
        .map(|_| ())
}

//! Window theming and the runtime Dock-icon swap.
//!
//! The app ships two icons — a black glyph for light mode, a white one for
//! dark — and swaps the Dock image to match the chosen appearance so the
//! icon never fights the system it sits in.

use edge_core::storage::settings::Appearance;
use tauri::{AppHandle, Manager, Runtime, Theme};

pub fn apply<R: Runtime>(app: &AppHandle<R>, appearance: Appearance) {
    let theme = match appearance {
        Appearance::Light => Some(Theme::Light),
        Appearance::Dark => Some(Theme::Dark),
        // None hands control back to the system setting.
        Appearance::System => None,
    };
    for (_, window) in app.webview_windows() {
        let _ = window.set_theme(theme);
    }

    #[cfg(target_os = "macos")]
    set_dock_icon(app, appearance);
}

/// Resolve which icon to show, following the system when set to System.
#[cfg(target_os = "macos")]
fn wants_dark<R: Runtime>(app: &AppHandle<R>, appearance: Appearance) -> bool {
    match appearance {
        Appearance::Dark => true,
        Appearance::Light => false,
        Appearance::System => app
            .webview_windows()
            .values()
            .next()
            .and_then(|w| w.theme().ok())
            .map(|t| t == Theme::Dark)
            .unwrap_or(false),
    }
}

#[cfg(target_os = "macos")]
fn set_dock_icon<R: Runtime>(app: &AppHandle<R>, appearance: Appearance) {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSString;

    let file = if wants_dark(app, appearance) {
        "icons/icon-dark.icns"
    } else {
        "icons/icon.icns"
    };
    let Ok(path) = app
        .path()
        .resolve(file, tauri::path::BaseDirectory::Resource)
    else {
        return;
    };
    let Some(path_str) = path.to_str() else {
        return;
    };

    // AppKit is main-thread only; skip rather than risk a UI-thread violation.
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::debug!("dock icon swap skipped: not on the main thread");
        return;
    };
    unsafe {
        let ns_path = NSString::from_str(path_str);
        if let Some(image) = NSImage::initWithContentsOfFile(NSImage::alloc(), &ns_path) {
            NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image));
        }
    }
}

//! The menu bar: the standard menu plus Settings…, Edge Cowork Help and
//! Show Tips, which do nothing until the disclaimer is agreed to.

use tauri::menu::{HELP_SUBMENU_ID, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tauri::{AppHandle, Emitter as _, Manager as _};

use crate::state::AppState;

const SETTINGS: &str = "settings";
const HELP: &str = "help";
const SHOW_TIPS: &str = "show-tips";

pub fn build(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::default(app)?;
    if let Some(app_menu) = menu.items()?.first().and_then(|m| m.as_submenu().cloned()) {
        app_menu.insert_items(
            &[
                &MenuItem::with_id(app, SETTINGS, "Settings…", true, Some("CmdOrCtrl+,"))?,
                &PredefinedMenuItem::separator(app)?,
            ],
            2,
        )?;
    }
    if let Some(help) = menu
        .get(HELP_SUBMENU_ID)
        .and_then(|m| m.as_submenu().cloned())
    {
        help.append_items(&[
            &MenuItem::with_id(app, HELP, "Edge Cowork Help", true, None::<&str>)?,
            &MenuItem::with_id(app, SHOW_TIPS, "Show Tips", true, None::<&str>)?,
        ])?;
    }
    Ok(menu)
}

pub fn on_event(app: &AppHandle, event: MenuEvent) {
    let id = event.id().as_ref();
    if ![SETTINGS, HELP, SHOW_TIPS].contains(&id) {
        return;
    }
    let agreed = app
        .try_state::<AppState>()
        .and_then(|state| state.settings().ok())
        .is_some_and(|settings| settings.agreed());
    if !agreed {
        return;
    }
    match id {
        HELP => {
            if let Err(e) = crate::help::open(app) {
                tracing::warn!(error = %e, "help window not opened");
            }
        }
        SETTINGS => show_main(app, "menu://settings"),
        _ => show_main(app, "menu://show-tips"),
    }
}

/// Settings and the tips are drawn in the main window, which may be behind
/// the Help window or minimised.
fn show_main(app: &AppHandle, event: &str) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    let _ = app.emit_to("main", event, ());
}

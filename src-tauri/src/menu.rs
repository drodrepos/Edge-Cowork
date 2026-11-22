//! The menu bar: the standard menu plus Settings… and Show Tips.

use tauri::menu::{HELP_SUBMENU_ID, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tauri::{AppHandle, Emitter as _, Manager as _};

use crate::state::AppState;

const SETTINGS: &str = "settings";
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
        help.append(&MenuItem::with_id(
            app,
            SHOW_TIPS,
            "Show Tips",
            true,
            None::<&str>,
        )?)?;
    }
    Ok(menu)
}

pub fn on_event(app: &AppHandle, event: MenuEvent) {
    let name = match event.id().as_ref() {
        SETTINGS => "menu://settings",
        SHOW_TIPS => "menu://show-tips",
        _ => return,
    };
    let agreed = app
        .try_state::<AppState>()
        .and_then(|state| state.settings().ok())
        .is_some_and(|settings| settings.agreed());
    if agreed {
        let _ = app.emit_to("main", name, ());
    }
}

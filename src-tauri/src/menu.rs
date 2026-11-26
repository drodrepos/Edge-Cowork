//! The menu bar: the standard menu plus Check for Updates…, Settings…,
//! Edge Cowork Help and Show Tips, which do nothing until the disclaimer is
//! agreed to and the update question answered, nor while the app is below
//! its safe version floor.

use tauri::menu::{HELP_SUBMENU_ID, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tauri::{AppHandle, Emitter as _, Manager as _};

use edge_core::storage::settings::AppSettings;

use crate::state::AppState;

const SETTINGS: &str = "settings";
const HELP: &str = "help";
const SHOW_TIPS: &str = "show-tips";
const CHECK_UPDATES: &str = "check-updates";

pub fn build(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::default(app)?;
    if let Some(app_menu) = menu.items()?.first().and_then(|m| m.as_submenu().cloned()) {
        app_menu.insert(
            &MenuItem::with_id(app, CHECK_UPDATES, "Check for Updates…", true, None::<&str>)?,
            1,
        )?;
        app_menu.insert_items(
            &[
                &MenuItem::with_id(app, SETTINGS, "Settings…", true, Some("CmdOrCtrl+,"))?,
                &PredefinedMenuItem::separator(app)?,
            ],
            3,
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

fn items_open(settings: &AppSettings) -> bool {
    settings.agreed() && settings.update_checks.is_some() && !crate::updates::blocked(settings)
}

pub fn on_event(app: &AppHandle, event: MenuEvent) {
    let id = event.id().as_ref();
    if ![SETTINGS, HELP, SHOW_TIPS, CHECK_UPDATES].contains(&id) {
        return;
    }
    let open = app
        .try_state::<AppState>()
        .and_then(|state| state.settings().ok())
        .is_some_and(|settings| items_open(&settings));
    if !open {
        return;
    }
    match id {
        HELP => {
            if let Err(e) = crate::help::open(app) {
                tracing::warn!(error = %e, "help window not opened");
            }
        }
        SETTINGS => show_main(app, "menu://settings"),
        CHECK_UPDATES => show_main(app, "menu://check-updates"),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn agreed() -> AppSettings {
        let mut settings = AppSettings::default();
        settings
            .agree(edge_core::disclaimer::version(), 1)
            .expect("the current disclaimer");
        settings
    }

    #[test]
    fn the_items_wait_for_the_disclaimer_and_the_update_question() {
        assert!(!items_open(&AppSettings::default()));
        let mut settings = agreed();
        assert!(!items_open(&settings));
        settings.update_checks = Some(false);
        assert!(items_open(&settings));
        settings.update_checks = Some(true);
        assert!(items_open(&settings));
    }

    #[test]
    fn the_items_stay_shut_below_the_safe_version_floor() {
        let mut settings = agreed();
        settings.update_checks = Some(true);
        settings.update_floor = Some("999.0.0".into());
        assert!(!items_open(&settings));
    }
}

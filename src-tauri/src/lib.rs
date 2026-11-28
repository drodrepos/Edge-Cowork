//! Edge Cowork desktop shell. Thin by design: it owns windows, the OS
//! integrations, and the IPC surface, while every agent decision lives in
//! `edge-core`.

mod appearance;
mod commands;
mod docengine;
mod help;
mod menu;
mod navigation;
mod notify;
mod pdf;
mod pdf_print;
mod state;
mod thumbnail;
mod updates;

use state::AppState;
use tauri::Manager as _;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "edge_app_lib=info,edge_core=info".into()),
        )
        .init();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        )
        .plugin(navigation::guard())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .menu(menu::build)
        .on_menu_event(menu::on_event)
        .setup(|app| {
            let state = AppState::bootstrap(app.handle())?;
            let engine = std::sync::Arc::new(docengine::WindowEngine::new(app.handle().clone()));
            state.set_docengine(engine.clone());
            state.set_pdf(std::sync::Arc::new(pdf::PdfKit::new(app.handle().clone())));
            app.manage(engine);
            appearance::apply(app.handle(), state.appearance()?);
            let settings = state.settings()?;
            notify::install(app.handle(), settings.notifications && settings.agreed());
            updates::set_running(app.package_info().version.clone());
            app.manage(updates::Updates::new(&settings));
            app.manage(state);
            tauri::async_runtime::spawn(updates::schedule(app.handle().clone()));
            Ok(())
        })
        // Closing the main window quits the app. Tauri quits when its last
        // window closes, and the document engine's hidden window would
        // otherwise outlive it, or be opened again by a run in flight.
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::Destroyed if window.label() == "main" => {
                window.app_handle().exit(0);
            }
            tauri::WindowEvent::ThemeChanged(theme) if window.label() == "main" => {
                if let Some(Ok(appearance)) = window.try_state::<AppState>().map(|s| s.appearance())
                {
                    appearance::system_changed(window.app_handle(), appearance, *theme);
                }
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_bootstrap,
            commands::agree_to_disclaimer,
            commands::finish_tips,
            commands::quit_app,
            commands::set_appearance,
            commands::set_notifications,
            commands::notification_permission,
            commands::open_notification_settings,
            commands::list_sessions,
            commands::create_session,
            commands::rename_session,
            commands::delete_session,
            commands::branch_session,
            commands::get_transcript,
            commands::send_message,
            commands::run_turn,
            commands::resolve_approval,
            commands::answer_question,
            commands::stop_task,
            commands::save_project,
            commands::delete_project,
            commands::list_profiles,
            commands::save_profile,
            commands::delete_profile,
            commands::adopt_orphaned_tasks,
            commands::set_active_profile,
            commands::get_settings,
            commands::set_permission_mode,
            commands::backup_stats,
            commands::clear_backups,
            commands::reveal_backups,
            commands::export_transcript,
            commands::list_skills,
            commands::duplicate_skill,
            commands::reveal_skills_folder,
            commands::read_skill,
            commands::reveal_skill,
            commands::list_grants,
            commands::revoke_grant,
            commands::attach_folder,
            commands::detach_folder,
            commands::set_rail_open,
            commands::reveal_path,
            commands::file_picture,
            commands::open_file,
            commands::save_model_config,
            commands::delete_model_config,
            commands::choose_model,
            commands::check_tool_use,
            commands::add_search_provider,
            commands::set_search_api_key,
            commands::delete_search_provider,
            commands::set_search_provider,
            commands::detect_local_servers,
            updates::get_update_state,
            updates::set_update_checks,
            updates::check_for_updates,
            updates::download_update,
            updates::restart_to_update,
            updates::update_now,
            docengine::docengine_ready,
            docengine::docengine_reply,
            docengine::docengine_fail,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Edge Cowork");
}

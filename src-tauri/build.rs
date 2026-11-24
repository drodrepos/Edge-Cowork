/// Every command the app registers. Declaring them makes Tauri check each
/// call against the calling window's capability: without this list, any
/// window loaded from the app could call every command. The main window's
/// grant is `capabilities/default.json`; the document engine's window is
/// granted only its own three, in `capabilities/docengine.json`.
const COMMANDS: &[&str] = &[
    "get_bootstrap",
    "agree_to_disclaimer",
    "finish_tips",
    "quit_app",
    "set_appearance",
    "set_notifications",
    "notification_permission",
    "open_notification_settings",
    "list_sessions",
    "create_session",
    "rename_session",
    "delete_session",
    "branch_session",
    "get_transcript",
    "send_message",
    "run_turn",
    "resolve_approval",
    "answer_question",
    "stop_task",
    "save_project",
    "delete_project",
    "list_profiles",
    "save_profile",
    "delete_profile",
    "adopt_orphaned_tasks",
    "set_active_profile",
    "get_settings",
    "set_permission_mode",
    "backup_stats",
    "clear_backups",
    "reveal_backups",
    "export_transcript",
    "list_skills",
    "duplicate_skill",
    "reveal_skills_folder",
    "read_skill",
    "reveal_skill",
    "list_grants",
    "revoke_grant",
    "attach_folder",
    "detach_folder",
    "set_rail_open",
    "reveal_path",
    "file_picture",
    "open_file",
    "save_model_config",
    "delete_model_config",
    "choose_model",
    "check_tool_use",
    "add_search_provider",
    "set_search_api_key",
    "delete_search_provider",
    "set_search_provider",
    "detect_local_servers",
    "docengine_ready",
    "docengine_reply",
    "docengine_fail",
];

fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("failed to run the Tauri build script");
}

const APP_COMMANDS: &[&str] = &[
  "get_manager_state",
  "select_provider",
  "add_account",
  "rename_account",
  "set_account_note",
  "reorder_accounts",
  "add_glados_account",
  "update_glados_cookie",
  "export_accounts_data", "import_accounts_data", "retry_account_view",
  "refresh_all_quotas",
  "remove_account",
  "reset_account_session",
  "set_auto_approve",
  "get_group_data",
  "create_group",
  "save_group",
  "delete_group",
  "send_group_message",
  "add_custom_site",
  "remove_custom_site",
  "switch_account",
  "set_modal_active",
  "open_official_site",
  "resolve_uuid_conflict",
  "dismiss_notice",
  "set_proxy_url",
  "set_warm_view_limit",
  "set_proxy_follow_system",
  "trigger_quota_sync",
  "check_for_updates",
  "download_and_install_update",
  "open_external_url",
  "get_recent_chats", "search_global_chats", "open_global_chat", "get_notification_status",
  "send_test_notification",
  "send_test_notification_delayed",
  "open_notification_settings",
];

fn main() {
  let attributes = tauri_build::Attributes::new()
    .app_manifest(tauri_build::AppManifest::new().commands(APP_COMMANDS));
  tauri_build::try_build(attributes).expect("failed to run tauri-build");
}

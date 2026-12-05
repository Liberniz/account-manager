mod platform;
#[cfg(target_os = "ios")]
mod ios_chrome;
#[cfg(target_os = "ios")]
mod ios_notify;
mod providers;
mod session_manager;
mod storage;
mod updater;

use session_manager::{GlobalChatHit, GlobalSearchResult, ManagerSnapshot, SessionManager, APP_TITLE};
use std::sync::Arc;
use tauri::{AppHandle, Manager, State};
use updater::{InstallUpdateOutcome, InstallUpdateRequest, UpdateCheckResult};

#[tauri::command]
async fn get_manager_state(mgr: State<'_, Arc<SessionManager>>) -> Result<ManagerSnapshot, String> {
  Ok(mgr.get_snapshot().await)
}

#[tauri::command]
async fn select_provider(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  provider_id: String,
) -> Result<ManagerSnapshot, String> {
  mgr.select_provider(&app, &provider_id).await
}

#[tauri::command]
async fn add_account(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  provider_id: String,
  alias: String,
  import_cookie: Option<String>,
) -> Result<ManagerSnapshot, String> {
  mgr
    .add_account(&app, &provider_id, &alias, import_cookie.as_deref().unwrap_or(""))
    .await
}

#[tauri::command]
async fn rename_account(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  provider_id: String,
  uuid: String,
  alias: String,
) -> Result<ManagerSnapshot, String> {
  mgr.rename_account(&app, &provider_id, &uuid, &alias).await
}

#[tauri::command]
async fn set_account_note(
  mgr: State<'_, Arc<SessionManager>>,
  provider_id: String,
  uuid: String,
  note: String,
) -> Result<ManagerSnapshot, String> {
  mgr.set_account_note(&provider_id, &uuid, &note).await
}

#[tauri::command]
async fn export_accounts_data(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
) -> Result<crate::session_manager::AccountsExportResult, String> {
  mgr.export_accounts_data(&app).await
}

#[tauri::command]
async fn import_accounts_data(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  json: String,
) -> Result<ManagerSnapshot, String> {
  mgr.import_accounts_data(&app, &json).await
}

#[tauri::command]
async fn retry_account_view(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  provider_id: String,
  uuid: String,
) -> Result<ManagerSnapshot, String> {
  mgr.retry_account_view(&app, &provider_id, &uuid).await
}

#[tauri::command]
async fn refresh_all_quotas(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
) -> Result<ManagerSnapshot, String> {
  mgr.refresh_all_quotas(&app).await
}

#[tauri::command]
async fn reorder_accounts(
  mgr: State<'_, Arc<SessionManager>>,
  provider_id: String,
  ordered_uuids: Vec<String>,
) -> Result<ManagerSnapshot, String> {
  mgr.reorder_accounts(&provider_id, ordered_uuids).await
}


#[tauri::command]
async fn add_glados_account(
  app: AppHandle,
  manager: State<'_, Arc<SessionManager>>,
  domain: String,
  cookie: String,
) -> Result<ManagerSnapshot, String> {
  manager
    .add_glados_account(&app, &domain, &cookie)
    .await
}

#[tauri::command]
async fn update_glados_cookie(
  app: AppHandle,
  manager: State<'_, Arc<SessionManager>>,
  uuid: String,
  cookie: String,
) -> Result<ManagerSnapshot, String> {
  manager
    .update_glados_cookie(&app, &uuid, &cookie)
    .await
}


#[tauri::command]
async fn add_custom_site(
  mgr: State<'_, Arc<SessionManager>>,
  name: String,
  entry_url: String,
) -> Result<ManagerSnapshot, String> {
  mgr.add_custom_site(name, entry_url).await
}

#[tauri::command]
async fn remove_custom_site(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  def_id: String,
  delete_accounts: bool,
) -> Result<ManagerSnapshot, String> {
  mgr.remove_custom_site(&app, def_id, delete_accounts).await
}

#[tauri::command]
async fn get_group_data(
  mgr: State<'_, Arc<SessionManager>>,
) -> Result<crate::session_manager::GroupData, String> {
  Ok(mgr.get_group_data().await)
}

#[tauri::command]
async fn create_group(
  mgr: State<'_, Arc<SessionManager>>,
  name: String,
) -> Result<crate::session_manager::GroupData, String> {
  mgr.create_group(name).await
}

#[tauri::command]
async fn save_group(
  mgr: State<'_, Arc<SessionManager>>,
  input: crate::session_manager::GroupSaveInput,
) -> Result<crate::session_manager::GroupData, String> {
  mgr.save_group(input).await
}

#[tauri::command]
async fn delete_group(
  mgr: State<'_, Arc<SessionManager>>,
  group_id: String,
) -> Result<crate::session_manager::GroupData, String> {
  mgr.delete_group(group_id).await
}

#[tauri::command]
async fn send_group_message(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  group_id: String,
  text: String,
) -> Result<crate::session_manager::GroupData, String> {
  mgr.send_group_message(&app, group_id, text).await
}

#[tauri::command]
async fn set_auto_approve(
  mgr: State<'_, Arc<SessionManager>>,
  enabled: bool,
) -> Result<ManagerSnapshot, String> {
  mgr.set_auto_approve(enabled).await
}

#[tauri::command]
async fn reset_account_session(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  provider_id: String,
  uuid: String,
) -> Result<ManagerSnapshot, String> {
  mgr.reset_account_session(&app, &provider_id, &uuid).await
}

#[tauri::command]
async fn remove_account(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  provider_id: String,
  uuid: String,
) -> Result<ManagerSnapshot, String> {
  mgr.remove_account(&app, &provider_id, &uuid).await
}

#[tauri::command]
async fn switch_account(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  provider_id: String,
  uuid: String,
) -> Result<ManagerSnapshot, String> {
  mgr.switch_account(&app, &provider_id, &uuid).await
}

#[tauri::command]
async fn set_modal_active(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  active: bool,
) -> Result<ManagerSnapshot, String> {
  mgr.set_modal_active(&app, active).await
}

#[tauri::command]
async fn open_official_site(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  provider_id: String,
) -> Result<ManagerSnapshot, String> {
  mgr.open_official_site(&app, &provider_id).await
}

#[tauri::command]
async fn resolve_uuid_conflict(
  mgr: State<'_, Arc<SessionManager>>,
  keep_provider_id: String,
  uuid: String,
) -> Result<ManagerSnapshot, String> {
  mgr.resolve_uuid_conflict(&keep_provider_id, &uuid).await
}

#[tauri::command]
async fn dismiss_notice(mgr: State<'_, Arc<SessionManager>>) -> Result<ManagerSnapshot, String> {
  Ok(mgr.dismiss_notice().await)
}

#[tauri::command]
async fn set_proxy_url(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  proxy_url: String,
) -> Result<ManagerSnapshot, String> {
  mgr.set_proxy_url(&app, &proxy_url).await
}

#[tauri::command]
async fn set_proxy_follow_system(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  enabled: bool,
) -> Result<ManagerSnapshot, String> {
  mgr.set_proxy_follow_system(&app, enabled).await
}

#[tauri::command]
async fn set_warm_view_limit(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  limit: Option<u32>,
) -> Result<ManagerSnapshot, String> {
  mgr.set_warm_view_limit(&app, limit).await
}

#[tauri::command]
async fn trigger_quota_sync(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
) -> Result<ManagerSnapshot, String> {
  mgr.trigger_silent_sync(&app, true).await;
  Ok(mgr.get_snapshot().await)
}

#[tauri::command]
async fn check_for_updates(app: AppHandle) -> Result<UpdateCheckResult, String> {
  updater::check_for_updates(&app).await
}

#[tauri::command]
async fn download_and_install_update(
  app: AppHandle,
  request: InstallUpdateRequest,
) -> Result<InstallUpdateOutcome, String> {
  updater::download_and_install_update(&app, request).await
}

#[tauri::command]
async fn open_external_url(app: AppHandle, url: String) -> Result<(), String> {
  updater::open_external_url(&app, &url).await
}

#[tauri::command]
async fn get_recent_chats(
  mgr: State<'_, Arc<SessionManager>>,
  limit: usize,
) -> Result<Vec<GlobalChatHit>, String> {
  Ok(mgr.get_recent_chats(limit).await)
}

#[tauri::command]
async fn search_global_chats(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  query: String,
) -> Result<GlobalSearchResult, String> {
  mgr.search_global_chats(&app, &query).await
}

#[tauri::command]
async fn open_global_chat(
  app: AppHandle,
  mgr: State<'_, Arc<SessionManager>>,
  provider_id: String,
  uuid: String,
  session_id: String,
) -> Result<ManagerSnapshot, String> {
  mgr.open_global_chat(&app, &provider_id, &uuid, &session_id).await
}

#[tauri::command]
async fn get_notification_status(app: AppHandle) -> Result<String, String> {
  Ok(SessionManager::notification_auth_status(&app).await)
}

#[tauri::command]
async fn send_test_notification(app: AppHandle) -> Result<String, String> {
  SessionManager::send_test_notification(&app).await
}

#[tauri::command]
async fn send_test_notification_delayed(app: AppHandle) -> Result<String, String> {
  SessionManager::send_test_notification_delayed(&app).await
}

#[tauri::command]
async fn open_notification_settings() -> Result<(), String> {
  open::that("x-apple.systempreferences:com.apple.preference.notifications")
    .map_err(|e| format!("打开系统设置失败: {e}"))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
  tauri::Builder::default()
    .setup(|app| {
      let app_data_dir = app.path().app_data_dir()?;
      let session_mgr = Arc::new(SessionManager::new(app_data_dir));
      app.manage(Arc::clone(&session_mgr));

      // iOS：给通知中心挂 willPresent 委托，App 在前台时通知也弹横幅
      // 带声音（iOS 的正解，见 ios_notify.rs）。
      #[cfg(target_os = "ios")]
      crate::ios_notify::install_delegate();

      // 菜单栏常驻图标：菜单含账号列表（点击直接切换），内容随状态快照刷新。
      #[cfg(desktop)]
      {
        use tauri::menu::{Menu, MenuItem};
        use tauri::tray::TrayIconBuilder;
        let show_item = MenuItem::with_id(app, "tray-show", "显示叠号", true, None::<&str>)?;
        let quit_item = MenuItem::with_id(app, "tray-quit", "退出叠号", true, None::<&str>)?;
        let menu = Menu::with_items(app, &[&show_item, &quit_item])?;
        let mut tray_builder = TrayIconBuilder::with_id("main-tray")
          .menu(&menu)
          .show_menu_on_left_click(true)
          .tooltip("叠号")
          .on_menu_event(|app, event| {
            let id = event.id.as_ref();
            if id == "tray-show" {
              if let Some(win) = app.get_window("main") {
                let _ = win.show();
                let _ = win.set_focus();
              }
            } else if id == "tray-quit" {
              app.exit(0);
            } else if let Some(uuid) = id.strip_prefix("tray-acc:") {
              let app_handle = app.clone();
              let uuid = uuid.to_string();
              tauri::async_runtime::spawn(async move {
                if let Some(win) = app_handle.get_window("main") {
                  let _ = win.show();
                  let _ = win.set_focus();
                }
                let mgr = app_handle.state::<Arc<SessionManager>>();
                let _ = mgr.switch_account_by_uuid(&app_handle, &uuid).await;
              });
            }
          });
        if let Some(icon) = app.default_window_icon() {
          tray_builder = tray_builder.icon(icon.clone());
        }
        tray_builder.build(app)?;
      }

      #[cfg(desktop)]
      {
        let main_window = tauri::window::WindowBuilder::new(app, "main")
          .title(APP_TITLE)
          .inner_size(1240.0, 800.0)
          .min_inner_size(760.0, 520.0)
          .build()?;

        // 恢复上次保存的窗口大小/位置（首次启动或无记录时用默认 1240x800）。
        if let Some(geo) = session_mgr.initial_window_geometry() {
          let _ = main_window.set_size(tauri::PhysicalSize::new(
            geo.width.round() as u32,
            geo.height.round() as u32,
          ));
          let _ = main_window.set_position(tauri::PhysicalPosition::new(
            geo.x.round() as i32,
            geo.y.round() as i32,
          ));
        }

        let manager_builder =
          tauri::webview::WebviewBuilder::new("manager", tauri::WebviewUrl::App("index.html".into()))
            .on_navigation(|url| {
              url.scheme() == "tauri"
                || url.domain() == Some("tauri.localhost")
                || (cfg!(dev) && url.host_str() == Some("localhost"))
            });

        main_window.add_child(
          manager_builder,
          tauri::LogicalPosition::new(0.0, 0.0),
          tauri::LogicalSize::new(1240.0, 800.0),
        )?;

        let app_for_resize = app.handle().clone();
        let mgr_for_resize = Arc::clone(&session_mgr);
        let mgr_for_geometry = Arc::clone(&session_mgr);
        // 窗口几何保存（防抖 600ms：拖动/缩放停下后读取最终值落盘，值未变时管理器跳过写盘）。
        let spawn_geometry_save = {
          let mgr_geo = Arc::clone(&mgr_for_geometry);
          let app_geo = app.handle().clone();
          move || {
            let mgr_inner = Arc::clone(&mgr_geo);
            let app_inner = app_geo.clone();
            tauri::async_runtime::spawn(async move {
              tokio::time::sleep(std::time::Duration::from_millis(600)).await;
              if let Some(win) = app_inner.get_window("main") {
                if let (Ok(pos), Ok(size)) = (win.outer_position(), win.inner_size()) {
                  mgr_inner
                    .save_window_geometry(storage::WindowGeometry {
                      x: pos.x as f64,
                      y: pos.y as f64,
                      width: size.width as f64,
                      height: size.height as f64,
                    })
                    .await;
                }
              }
            });
          }
        };
        main_window.on_window_event(move |event| match event {
          tauri::WindowEvent::Moved(_) => {
            spawn_geometry_save();
          }
          tauri::WindowEvent::Resized(_) | tauri::WindowEvent::ScaleFactorChanged { .. } => {
            spawn_geometry_save();
            let app_inner = app_for_resize.clone();
            let mgr_inner = Arc::clone(&mgr_for_resize);
            tauri::async_runtime::spawn(async move {
              mgr_inner.recompute_desktop_bounds(&app_inner).await;
            });
          }
          tauri::WindowEvent::Focused(focused) if *focused => {
            let app_inner = app_for_resize.clone();
            let mgr_inner = Arc::clone(&mgr_for_resize);
            tauri::async_runtime::spawn(async move {
              mgr_inner.trigger_silent_sync(&app_inner, false).await;
            });
          }
          _ => {}
        });
      }

      // 移动端：主窗口自身即管理界面（无子视图 / 托盘概念）。
      #[cfg(mobile)]
      {
        let main_window = tauri::webview::WebviewWindowBuilder::new(
          app,
          "main",
          tauri::WebviewUrl::App("index.html".into()),
        )
        .title(APP_TITLE)
        .build()?;
        #[cfg(target_os = "ios")]
        platform::constrain_webview_to_safe_area(&main_window);
      }

      let app_for_boot = app.handle().clone();
      let mgr_for_boot = Arc::clone(&session_mgr);
      tauri::async_runtime::spawn(async move {
        mgr_for_boot.run_startup_tasks(&app_for_boot).await;
      });

      let app_for_tray = app.handle().clone();
      let mgr_for_tray = Arc::clone(&session_mgr);
      tauri::async_runtime::spawn(async move {
        let snap = mgr_for_tray.get_snapshot().await;
        SessionManager::refresh_tray_menu(&app_for_tray, &snap);
      });

      Ok(())
    })
    .invoke_handler(tauri::generate_handler![
      get_manager_state,
      select_provider,
      add_account,
      rename_account,
      set_account_note,
      reorder_accounts,
      add_glados_account,
      update_glados_cookie,
      export_accounts_data,
      import_accounts_data,
      retry_account_view,
      refresh_all_quotas,
      remove_account,
      reset_account_session,
      set_auto_approve,
      get_group_data,
      create_group,
      save_group,
      delete_group,
      send_group_message,
      add_custom_site,
      remove_custom_site,
      switch_account,
      set_modal_active,
      open_official_site,
      resolve_uuid_conflict,
      dismiss_notice,
      set_proxy_url,
      set_warm_view_limit,
      set_proxy_follow_system,
      trigger_quota_sync,
      check_for_updates,
      download_and_install_update,
      open_external_url,
      get_recent_chats,
      search_global_chats,
      open_global_chat,
      get_notification_status,
      send_test_notification,
      send_test_notification_delayed,
      open_notification_settings,
    ])
    .run(tauri::generate_context!())
    .expect("error while running tauri application");
}

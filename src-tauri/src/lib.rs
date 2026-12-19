//! UsageMeter - Claude Code 用量监控器
//!
//! 一款用于实时监控 Claude Code 使用情况的系统托盘应用。

mod app_config;
// 深度活动索引领域模块（M2）：pub 暴露供集成测试/后续子代理直接使用；
// 其中 commands 子模块（commands/activity.rs）挂到 invoke_handler。
pub mod activity;
mod commands;
mod copilot;
mod domain;
mod gateway;
mod local_usage;
mod models;
mod net;
mod proxy;
mod qoder_models;
mod session;
mod settings;
mod subscription;
mod sync;
#[cfg(test)]
mod test_support;
mod tool_catalog;
mod tray_status;
mod unified_usage;
mod utils;

use tauri::menu::Menu;
use tauri::menu::MenuItem;
use tauri::tray::TrayIconBuilder;
#[cfg(any(target_os = "macos", windows))]
use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
use tauri::{Emitter, Manager};
use tauri::{PhysicalPosition, PhysicalSize, Position, Rect, Size, WindowEvent};

#[cfg(target_os = "macos")]
use tauri::ActivationPolicy;

fn menu_labels(locale: &str) -> (&'static str, &'static str, &'static str) {
    if locale == "en-US" {
        ("Open Panel", "Open Main Window", "Quit")
    } else {
        ("打开面板", "打开主窗口", "退出")
    }
}

fn show_main_window(app: &tauri::AppHandle, tray_rect: Option<Rect>) {
    if let Some(window) = app.get_webview_window("main") {
        #[cfg(target_os = "macos")]
        {
            make_window_rounded(&window);
        }

        #[cfg(not(target_os = "linux"))]
        let _ = window.set_always_on_top(true);

        #[cfg(target_os = "linux")]
        let _ = window.set_always_on_top(linux_window_uses_x11_backend());

        if let Some(rect) = tray_rect.as_ref() {
            let rect_position = match rect.position {
                Position::Physical(position) => position,
                Position::Logical(position) => {
                    PhysicalPosition::new(position.x.round() as i32, position.y.round() as i32)
                }
            };
            let rect_size = match rect.size {
                Size::Physical(size) => size,
                Size::Logical(size) => {
                    PhysicalSize::new(size.width.round() as u32, size.height.round() as u32)
                }
            };
            let size = window.outer_size().ok();
            let popup_width = size.map(|s| s.width as f64).unwrap_or(420.0);
            #[cfg(not(target_os = "macos"))]
            let popup_height = size.map(|s| s.height as f64).unwrap_or(560.0);

            let anchor_x = rect_position.x as f64 + rect_size.width as f64 / 2.0;
            let desired_x = anchor_x - (popup_width / 2.0);

            let monitor = app.available_monitors().ok().and_then(|monitors| {
                let tray_x = anchor_x.round() as i32;
                let tray_y = rect_position.y + rect_size.height as i32 / 2;

                monitors.into_iter().find(|m| {
                    let monitor_pos = m.position();
                    let monitor_size = m.size();
                    tray_x >= monitor_pos.x
                        && tray_x < monitor_pos.x + monitor_size.width as i32
                        && tray_y >= monitor_pos.y
                        && tray_y < monitor_pos.y + monitor_size.height as i32
                })
            });

            let (x, y) = if let Some(monitor) = monitor {
                let work_area = monitor.work_area();
                let min_x = work_area.position.x as f64;
                let max_x =
                    (work_area.position.x + work_area.size.width as i32) as f64 - popup_width;
                let clamped_x = desired_x.clamp(min_x, max_x.max(min_x));

                #[cfg(target_os = "macos")]
                let clamped_y = ((rect_position.y + rect_size.height as i32) as f64 + 6.0)
                    .max(work_area.position.y as f64 + 4.0);

                #[cfg(not(target_os = "macos"))]
                let clamped_y = {
                    const WORKAREA_MARGIN: f64 = 2.0;
                    (work_area.position.y + work_area.size.height as i32) as f64
                        - popup_height
                        - WORKAREA_MARGIN
                };

                (clamped_x, clamped_y)
            } else {
                eprintln!(
                    "[UsageMeter] Warning: No monitor found for tray rect at ({}, {})",
                    rect_position.x, rect_position.y
                );

                #[cfg(target_os = "macos")]
                let fallback_y = (rect_position.y + rect_size.height as i32) as f64 + 6.0;

                #[cfg(not(target_os = "macos"))]
                let fallback_y = rect_position.y as f64 - popup_height;

                (desired_x, fallback_y)
            };

            let (x, y): (f64, f64) = (x, y);
            let _ = window.set_position(Position::Physical(PhysicalPosition::new(
                x.round() as i32,
                y.round() as i32,
            )));
        }

        #[cfg(target_os = "linux")]
        if tray_rect.is_none() {
            if let Some(position) = position_linux_tray_fallback(app, &window) {
                let _ = window.set_position(Position::Physical(position));
            }
        }

        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        let _ = window.emit("app-refresh", ());
    }
}

#[cfg(target_os = "macos")]
fn popup_tray_menu(tray: &tauri::tray::TrayIcon, menu: &Menu<tauri::Wry>) {
    use objc2::runtime::AnyObject;
    use objc2::MainThreadMarker;

    let _ = tray.set_menu(Some(menu.clone()));
    let _ = tray.set_show_menu_on_left_click(false);

    let _ = tray.with_inner_tray_icon(|inner| {
        if let Some(status_item) = inner.ns_status_item() {
            let mtm = MainThreadMarker::new().expect("tray menu must be shown on main thread");
            if let Some(button) = status_item.button(mtm) {
                unsafe {
                    button.performClick(None::<&AnyObject>);
                }
            }
        }
    });

    let _ = tray.set_menu(None::<Menu<tauri::Wry>>);
}

#[cfg(target_os = "macos")]
fn make_window_rounded(window: &tauri::WebviewWindow) {
    use objc2::msg_send;
    use objc2::runtime::AnyClass;
    use objc2_app_kit::{NSColor, NSWindow, NSWindowButton, NSWindowStyleMask};

    let ns_window = match window.ns_window() {
        Ok(handle) => handle as *mut AnyClass,
        Err(err) => {
            eprintln!(
                "[UsageMeter] Failed to access native window handle for rounded corners: {err}"
            );
            return;
        }
    };
    unsafe {
        let window: &NSWindow = &*ns_window.cast();

        // 设置无边框样式
        window.setStyleMask(NSWindowStyleMask::FullSizeContentView);

        // 隐藏标题栏
        window.setTitlebarAppearsTransparent(true);

        // 隐藏关闭、最小化、缩放按钮
        if let Some(close_button) = window.standardWindowButton(NSWindowButton::CloseButton) {
            close_button.setHidden(true);
        }
        if let Some(min_button) = window.standardWindowButton(NSWindowButton::MiniaturizeButton) {
            min_button.setHidden(true);
        }
        if let Some(zoom_button) = window.standardWindowButton(NSWindowButton::ZoomButton) {
            zoom_button.setHidden(true);
        }

        // 设置透明背景
        let clear_color = NSColor::clearColor();
        window.setBackgroundColor(Some(&clear_color));

        // 启用内容视图圆角
        if let Some(content_view) = window.contentView() {
            content_view.setWantsLayer(true);
            if let Some(layer) = content_view.layer() {
                let layer_ptr = objc2::rc::Retained::as_ptr(&layer);
                let _: () = msg_send![layer_ptr, setCornerRadius: 24.0f64];
                layer.setMasksToBounds(true);
            }
        }

        // 窗口设置
        window.setOpaque(false);
        window.setMovableByWindowBackground(false);

        // 设置动画行为
        let _: () = msg_send![window, setAnimationBehavior: 0];
    }
    let _ = window.set_shadow(true);
}

#[cfg(target_os = "linux")]
fn position_linux_tray_fallback(
    app: &tauri::AppHandle,
    window: &tauri::WebviewWindow,
) -> Option<PhysicalPosition<i32>> {
    let monitor = app.primary_monitor().ok()??;
    let work_area = monitor.work_area();
    let window_size = window
        .outer_size()
        .unwrap_or_else(|_| PhysicalSize::new(420, 560));

    let work_right = work_area.position.x + work_area.size.width as i32;

    // GTK/AppIndicator does not expose the tray icon rectangle on Linux. Ubuntu
    // places its system panel at the top, so anchor the quick panel there rather
    // than guessing from the bottom dock's work-area gap.
    const MARGIN: i32 = 4;
    let min_x = work_area.position.x + MARGIN;
    let max_x = (work_right - window_size.width as i32 - MARGIN).max(min_x);
    // The menu callback runs after the user clicks a menu item, so the pointer
    // is no longer on the tray icon. Using it as an anchor makes the panel jump
    // on every invocation. Keep a deterministic right-edge anchor instead.
    let x = max_x;
    let y = work_area.position.y + MARGIN;

    Some(PhysicalPosition::new(x, y))
}

#[cfg(target_os = "linux")]
fn linux_window_uses_x11_backend() -> bool {
    let backend = std::env::var("GDK_BACKEND").unwrap_or_default();
    backend
        .split(',')
        .any(|value| value.trim().eq_ignore_ascii_case("x11"))
        || std::env::var_os("WAYLAND_DISPLAY").is_none()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let copilot_auth = std::sync::Arc::new(tokio::sync::RwLock::new(
        copilot::CopilotAuthManager::new(crate::utils::usagemeter_dir().unwrap_or_default()),
    ));
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::default(),
            None,
        ));

    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());

    builder
        .manage(commands::ProxyState::default())
        .manage(commands::UpdaterState::default())
        .manage(commands::CopilotAuthState(copilot_auth.clone()))
        .manage(subscription::SubscriptionState::new_with_copilot(copilot_auth))
        .manage(commands::PendingDesktopNavigation::default())
        .on_window_event(|window, event| match event {
            WindowEvent::Focused(false) => {
                if window.label() == "main" {
                    let _ = window.hide();
                }
            }
            WindowEvent::CloseRequested { api, .. } => match window.label() {
                "main" => {
                    api.prevent_close();
                    let _ = window.hide();
                }
                // 关闭主窗口 = 隐藏（后台采集、网关、托盘继续运行）；
                // 位置/尺寸/最大化状态先落盘，下次打开时恢复。
                "desktop" => {
                    commands::persist_desktop_window_state(window);
                    api.prevent_close();
                    if let Err(error) = window.hide() {
                        eprintln!("[UsageMeter] Failed to hide desktop window: {error}");
                    } else if let Err(error) =
                        commands::set_desktop_dock_visibility(window.app_handle(), false)
                    {
                        eprintln!("[UsageMeter] Failed to restore menu-bar activation policy: {error}");
                    }
                }
                _ => {}
            },
            _ => {}
        })
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(ActivationPolicy::Accessory);

            // HTTP 客户端工厂必须最先初始化：所有后续后台任务（local_usage 同步、
            // WebDAV 同步、订阅查询等）都依赖 HttpClientFactory::global()。
            // 同时缓存 settings 供下方 locale 复用，避免重复 load。
            let initial_settings = crate::settings::initialize_settings().ok();
            net::HttpClientFactory::init(
                initial_settings
                    .as_ref()
                    .map(|s| s.network_proxy.clone())
                    .unwrap_or_default(),
            );
            local_usage::start_passive_attribution_watcher();

            // 升级后也要立即落实当前隐私档位：旧版本可能在用户已经切到
            // off/structured/ondemand 后仍留下摘要或 FTS 行。fulltext 不在
            // 启动时 reconcile，避免每次启动都失效指纹并触发全量重建。
            if let Some(settings) = initial_settings.as_ref() {
                let policy = activity::db::ActivityPersistencePolicy::from_level(
                    &settings.deep_index_level,
                );
                if policy != activity::db::ActivityPersistencePolicy::FullText {
                    let result = local_usage::get_local_usage_db().and_then(|db| {
                        db.with_conn(|conn| {
                            activity::db::reconcile_activity_policy_on_startup(conn, policy)
                        })
                        .map(|_| ())
                    });
                    if let Err(error) = result {
                        eprintln!("[UsageMeter] Failed to reconcile activity privacy policy: {error}");
                    }
                }
            }

            {
                tauri::async_runtime::spawn(async move {
                    if let Some(proxy_db) = crate::proxy::ProxyDatabase::get_global() {
                        if let Err(err) = proxy_db.backfill_unlocked_costs().await {
                            eprintln!("[UsageMeter] Failed to prewarm unlocked proxy costs: {err}");
                        }
                    }
                });
            }

            // P0 优化：预热会话面板查询缓存，避免用户首次打开面板时的冷启动等待
            {
                let prewarm_settings = initial_settings.clone();
                tauri::async_runtime::spawn(async move {
                    if let Some(settings) = prewarm_settings {
                        // 预热统一合并层热窗口；无开始时间的查询会由统一层限制在
                        // 请求级物化保留窗口内，不再重建已驱逐的全部历史日期。
                        let _ = crate::unified_usage::get_merged_request_facts_no_sync(
                            &settings,
                            None,
                            None,
                            settings.proxy.include_error_requests,
                        )
                        .await;

                        // 预热会话和项目派生聚合缓存
                        let _ = crate::unified_usage::get_merged_sessions_no_sync(&settings, 20, 0).await;
                        let _ = crate::unified_usage::get_merged_project_stats_no_sync(&settings).await;

                        eprintln!("[UsageMeter] Sessions panel cache prewarmed");
                    }
                });
            }

            crate::sync::spawn_background_sync_loop();

            {
                let proxy_state = commands::ProxyState {
                    server: app.state::<commands::ProxyState>().server.clone(),
                    passive_monitor_handle: app
                        .state::<commands::ProxyState>()
                        .passive_monitor_handle
                        .clone(),
                    passive_monitor_shutdown: app
                        .state::<commands::ProxyState>()
                        .passive_monitor_shutdown
                        .clone(),
                };
                tauri::async_runtime::spawn(async move {
                    commands::ensure_passive_proxy_monitor_started(&proxy_state).await;
                });
            }

            // 启动时检测并恢复孤立的代理状态
            // 如果上次应用异常崩溃，可能存在备份文件残留或配置未恢复的情况
            {
                use proxy::ClaudeConfigManager;
                let config_manager = ClaudeConfigManager::new();
                if let Some(message) = config_manager.check_and_recover_orphaned_state() {
                    eprintln!("[UsageMeter] Startup recovery: {}", message);
                }
            }

            // The local API gateway is an always-on loopback service. Starting
            // it here keeps manually configured gateway profiles reachable
            // without enabling takeover for Claude, Codex, or other tools.
            {
                let proxy_state = commands::ProxyState {
                    server: app.state::<commands::ProxyState>().server.clone(),
                    passive_monitor_handle: app
                        .state::<commands::ProxyState>()
                        .passive_monitor_handle
                        .clone(),
                    passive_monitor_shutdown: app
                        .state::<commands::ProxyState>()
                        .passive_monitor_shutdown
                        .clone(),
                };
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(error) =
                        commands::ensure_gateway_listener_started(&proxy_state, app_handle).await
                    {
                        eprintln!("[UsageMeter] Failed to start local API gateway: {error}");
                    }
                });
            }

            // 启动时尝试清洗 cc-switch 供应商库中残留的 UsageMeter 代理地址
            // （cc-switch 运行中会自动推迟到其退出后的监控 tick）
            commands::spawn_ccswitch_auto_clean(Some(app.handle().clone()), "startup");
            commands::spawn_ccswitch_log_importer();

            // 启动时执行 session_stats 表数据迁移（一次性）
            // 将现有 usage_records 中的数据聚合到 session_stats 表
            {
                let db_path = dirs::home_dir()
                    .map(|h| h.join(".usagemeter").join("proxy_data.db"));

                if let Some(path) = db_path {
                    if path.exists() {
                        match proxy::ProxyDatabase::new_with_path(&path) {
                            Ok(db) => {
                                let db_clone = std::sync::Arc::new(db);
                                tauri::async_runtime::spawn(async move {
                                    match db_clone.migrate_to_session_stats().await {
                                        Ok(count) => {
                                            if count > 0 {
                                                eprintln!("[UsageMeter] Migrated {} sessions to session_stats table", count);
                                            }
                                        }
                                        Err(e) => {
                                            eprintln!("[UsageMeter] Failed to migrate session stats: {}", e);
                                        }
                                    }
                                });
                            }
                            Err(e) => {
                                eprintln!("[UsageMeter] Failed to open proxy DB for migration: {}", e);
                            }
                        }
                    }
                }
            }

            #[cfg(target_os = "macos")]
            if let Some(window) = app.get_webview_window("main") {
                make_window_rounded(&window);
            }

            let locale = initial_settings
                .map(|s| s.locale)
                .unwrap_or_else(models::default_locale);
            let (show_label, open_desktop_label, quit_label) = menu_labels(&locale);

            let show_item = MenuItem::with_id(app, "show", show_label, true, None::<&str>)?;
            let open_desktop_item =
                MenuItem::with_id(app, "open_desktop", open_desktop_label, true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", quit_label, true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &open_desktop_item, &quit_item])?;
            #[cfg(target_os = "macos")]
            let tray_menu = menu.clone();
            let tray_builder = TrayIconBuilder::with_id("main-tray")
                .icon(
                    app.default_window_icon()
                        .ok_or("ERR_MISSING_DEFAULT_APP_ICON")?
                        .clone(),
                )
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        show_main_window(app, None);
                    }
                    "open_desktop" => {
                        let _ = commands::open_desktop_window(app.clone(), None);
                    }
                    "quit" => {
                        // 发送事件给前端，让前端处理清理后再退出
                        let _ = app.emit("app-quit-requested", ());
                    }
                    _ => {}
                });

            #[cfg(any(target_os = "macos", windows))]
            let tray_builder = tray_builder
                .show_menu_on_left_click(false)
                .on_tray_icon_event(move |tray, event| {
                    #[cfg(target_os = "macos")]
                    if let TrayIconEvent::Click {
                        button: MouseButton::Right,
                        button_state: MouseButtonState::Down,
                        ..
                    } = event
                    {
                        popup_tray_menu(tray, &tray_menu);
                        return;
                    }

                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        rect,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(window) = app.get_webview_window("main") {
                            let visible = window.is_visible().unwrap_or(false);
                            if visible {
                                let _ = window.hide();
                            } else {
                                show_main_window(app, Some(rect));
                            }
                        } else {
                            show_main_window(app, Some(rect));
                        }
                    }
                });

            #[cfg(not(target_os = "macos"))]
            let tray_builder = tray_builder.menu(&menu);

            let _tray = tray_builder
                .build(app)?;

            // 启动后延迟 10 秒静默检查更新，避免与其他初始化任务竞争资源
            #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
            {
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    let settings = match commands::load_settings_blocking() {
                        Ok(settings) => settings,
                        Err(e) => {
                            eprintln!("[UsageMeter] Failed to load settings for update check: {e}");
                            return;
                        }
                    };
                    if !settings.auto_check_update {
                        return;
                    }
                    let updater = match commands::build_updater(&app_handle) {
                        Ok(u) => u,
                        Err(e) => {
                            eprintln!("[UsageMeter] Updater build failed: {e}");
                            return;
                        }
                    };

                    match updater.check().await {
                        Ok(Some(update)) => {
                            if commands::should_suppress_update(
                                &update.version,
                                &settings.skipped_update_version,
                            ) {
                                return;
                            }
                            let dto = commands::build_dto(&update);
                            // 将 Update 对象存入 UpdaterState 供用户触发安装时使用
                            if let Some(state) = app_handle.try_state::<commands::UpdaterState>() {
                                *state
                                    .pending_update
                                    .lock()
                                    .unwrap_or_else(|err| err.into_inner()) = Some(update);
                            }
                            let _ = app_handle.emit("update-available", dto);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            eprintln!("[UsageMeter] Background update check failed: {e}");
                        }
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // 设置命令
            commands::load_settings,
            commands::save_settings,
            commands::list_wsl_distros,
            // 本地 API 网关（凭据保存在操作系统钥匙串）
            commands::list_gateway_profiles,
            commands::create_gateway_profile,
            commands::update_gateway_profile,
            commands::delete_gateway_profile,
            commands::create_gateway_upstream_key,
            commands::delete_gateway_upstream_key,
            commands::set_gateway_upstream_key_enabled,
            commands::update_gateway_upstream_key,
            commands::create_gateway_local_key,
            commands::revoke_gateway_local_key,
            commands::reveal_gateway_local_key,
            commands::get_gateway_status,
            commands::list_gateway_upstream_models,
            commands::save_gateway_upstream_models,
            commands::test_gateway_upstream_model,
            commands::preview_gateway_base_url,
            // 用量命令
            commands::refresh_usage_bundle,
            commands::get_overview_deferred_bundle,
            commands::get_overview_breakdown,
            commands::get_statistics_summary,
            commands::get_month_activity,
            commands::get_year_activity,
            // 会话命令
            commands::get_sessions,
            commands::get_session_detail,
            commands::get_project_stats,
            commands::get_recent_request_records,
            commands::get_request_records_page,
            commands::set_manual_request_attribution,
            commands::clear_manual_request_attribution,
            commands::set_manual_session_attribution,
            commands::clear_manual_session_attribution,
            commands::set_manual_time_range_attribution,
            commands::clear_manual_time_range_attribution,
            // 本地缓存维护命令
            commands::get_local_usage_maintenance_stats,
            commands::purge_orphan_local_facts,
            commands::rebuild_local_usage_cache,
            commands::get_opencode_schema_status,
            commands::get_deepseek_harness_scan_status,
            // 代理命令
            commands::start_proxy,
            commands::stop_proxy,
            commands::stop_proxy_runtime_only,
            commands::get_proxy_status,
            commands::is_proxy_running,
            commands::get_proxy_usage,
            commands::set_takeover_for_app,
            commands::get_takeover_statuses,
            commands::resolve_takeover_conflict,
            commands::get_ccswitch_compat_status,
            commands::run_ccswitch_db_clean,
            // 模型价格命令
            commands::sync_model_pricing_from_api,
            commands::search_model_pricing,
            commands::get_custom_model_pricings,
            commands::count_synced_model_pricings,
            commands::clear_synced_model_pricings,
            commands::add_custom_model_pricing,
            commands::update_custom_model_pricing,
            commands::delete_model_pricing,
            commands::get_all_model_pricings,
            commands::preview_pricing_apply,
            commands::apply_pricing_to_records,
            // 开机自启动命令
            commands::enable_autostart,
            commands::disable_autostart,
            commands::is_autostart_enabled,
            // 来源管理命令
            commands::rename_api_source,
            commands::delete_api_source,
            commands::merge_api_source,
            commands::add_key_prefix_to_source,
            commands::update_api_source_key_note,
            commands::set_active_source_filter,
            commands::set_active_tool_filter,
            commands::update_api_source_icon,
            commands::update_api_source_quota_query,
            commands::get_api_sources,
            // 货币命令
            commands::get_exchange_rates,
            // 网络代理命令
            commands::test_network_proxy,
            // WebDAV 同步命令
            commands::test_webdav_connection,
            commands::sync_now,
            commands::rotate_sync_password,
            commands::get_sync_status,
            commands::list_sync_devices,
            commands::remove_sync_device,
            commands::clear_imported_sync_data,
            commands::get_active_sync_device_id,
            // 退出命令
            commands::prepare_exit,
            commands::confirm_exit,
            // 订阅查询命令
            commands::get_subscription_quota,
            commands::refresh_subscription_quota,
            commands::has_chatgpt_oauth,
            commands::has_claude_oauth,
            commands::get_source_quota_profiles,
            commands::get_configured_source_quotas,
            commands::get_source_quota_binding_states,
            commands::probe_source_quota_query,
            commands::test_source_quota_query,
            commands::has_gemini_oauth,
            commands::clear_subscription_cache,
            commands::copilot_list_accounts,
            commands::copilot_get_auth_status,
            commands::copilot_is_authenticated,
            // 更新命令
            commands::check_for_update,
            commands::download_and_install_update,
            commands::skip_update_version,
            // 窗口命令
            commands::open_share_window,
            commands::open_desktop_window,
            commands::take_pending_desktop_navigation,
            // 深度活动索引命令（M2）
            activity::commands::get_activity_capabilities,
            activity::commands::get_session_activity_summary,
            activity::commands::get_session_events,
            activity::commands::get_session_agents,
            activity::commands::get_session_tool_summary,
            activity::commands::get_session_event_payload,
            activity::commands::rebuild_session_activity_index,
            activity::commands::purge_session_activity_content,
            activity::commands_search::search_session_activity,
            activity::commands_search::search_activity_global,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, _event| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = _event {
                if let Err(error) = commands::open_desktop_window(_app.clone(), None) {
                    eprintln!("[UsageMeter] Failed to reopen desktop window: {error}");
                }
            }
        });
}

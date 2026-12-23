#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use sysinfo::System;
use tauri::{Emitter, Manager};

mod diagnostics;
mod ffmpeg_install;
mod ffmpeg_jobs;
mod heartbeat;
mod media_server;
mod netease_music;
mod overlay_click_through;
mod paths;
mod rpc_server;
mod secure_store;
mod audio;
mod tool_manager;
mod tray;

use diagnostics::{
    get_diagnostics_info, is_autostart_arg_present, open_log_dir, read_diagnostic_logs,
};
use ffmpeg_install::{download_ffmpeg, get_ffmpeg_status, set_custom_ffmpeg_path};
use ffmpeg_jobs::{
    get_ffmpeg_job, list_ffmpeg_jobs, spawn_ffmpeg_job, stop_ffmpeg_job, FFMPEG_JOBS,
};
use heartbeat::{HeartbeatStatus, HEARTBEAT_MONITOR};
use overlay_click_through::{set_overlay_click_through, set_overlay_interactive_rects};
use paths::append_log_file;
use rpc_server::{RpcServerStatus, RPC_SERVER};
use tool_manager::{
    configure_obs_websocket, get_client_capabilities, get_managed_tools_status,
    launch_managed_tool, open_managed_tool_dir, probe_local_port, stop_managed_tool,
};
use tray::{reload_main_window_internal, setup_native_tray, show_main_window};

#[derive(Serialize, Clone)]
struct MemoryInfo {
    total: u64,
    free: u64,
}

fn setup_panic_hook() {
    std::panic::set_hook(Box::new(|panic_info| {
        let location = panic_info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "未知位置".to_string());

        let message = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "未知panic原因".to_string()
        };

        let error_msg = format!(
            "应用程序发生严重错误 (panic):\n位置: {}\n错误: {}\n堆栈: {:?}",
            location,
            message,
            std::backtrace::Backtrace::capture()
        );

        append_log_file(None, "crash.log", &error_msg);
    }));
}

#[tauri::command]
fn get_memory_info() -> MemoryInfo {
    let mut sys = System::new();
    sys.refresh_memory();
    MemoryInfo {
        total: sys.total_memory(),
        free: sys.free_memory(),
    }
}

static CLOSE_MAIN_WINDOW_TO_EXIT: AtomicBool = AtomicBool::new(false);
static IS_EXITING: AtomicBool = AtomicBool::new(false);

pub(crate) async fn quit_app_internal(app: tauri::AppHandle) {
    audio::stop_mixer_sync();
    if IS_EXITING.swap(true, Ordering::SeqCst) {
        return;
    }
    FFMPEG_JOBS.stop_all().await;
    app.exit(0);
}

#[tauri::command]
async fn quit_app(app: tauri::AppHandle) {
    quit_app_internal(app).await;
}

#[tauri::command]
fn set_close_window_action(action: String) {
    CLOSE_MAIN_WINDOW_TO_EXIT.store(action == "exit", Ordering::SeqCst);
}

#[tauri::command]
fn open_dev_tools(webview_window: tauri::WebviewWindow) {
    webview_window.open_devtools();
}

#[tauri::command]
fn reload_main_window(app: tauri::AppHandle) {
    reload_main_window_internal(&app);
}

#[tauri::command]
fn is_autostart_launch() -> bool {
    is_autostart_arg_present()
}

/// 返回主窗口配置的 additionalBrowserArgs，确保动态创建子 WebView2 时与主窗口环境参数完全一致（避免 Windows 0x8007139F）
#[tauri::command]
fn get_webview_browser_args(app: tauri::AppHandle) -> Option<String> {
    app.config()
        .app
        .windows
        .first()
        .and_then(|w| w.additional_browser_args.clone())
}

#[tauri::command]
fn heartbeat() {
    HEARTBEAT_MONITOR.update_heartbeat();
}

#[tauri::command]
fn get_heartbeat_status() -> HeartbeatStatus {
    HEARTBEAT_MONITOR.get_status()
}

#[tauri::command]
fn set_heartbeat_auto_reload(enabled: bool) {
    HEARTBEAT_MONITOR.set_auto_reload(enabled);
}

#[tauri::command]
fn rpc_send(conn_id: String, data: String) -> Result<(), String> {
    RPC_SERVER.send(&conn_id, data)
}

#[tauri::command]
fn rpc_close(conn_id: String) -> Result<(), String> {
    RPC_SERVER.close(&conn_id)
}

#[tauri::command]
fn get_rpc_server_status() -> RpcServerStatus {
    RPC_SERVER.get_status()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    setup_panic_hook();

    let result = std::panic::catch_unwind(run_app);
    if let Err(e) = result {
        let error_msg = if let Some(s) = e.downcast_ref::<&str>() {
            format!("应用程序异常退出: {}", s)
        } else if let Some(s) = e.downcast_ref::<String>() {
            format!("应用程序异常退出: {}", s)
        } else {
            "应用程序异常退出: 未知错误".to_string()
        };
        append_log_file(None, "crash.log", &error_msg);
        std::process::exit(1);
    }
}

fn run_app() {
    tauri::Builder::default()
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_denylist(&["danmaku-window", "gift-window"])
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::SIZE
                        | tauri_plugin_window_state::StateFlags::POSITION
                        | tauri_plugin_window_state::StateFlags::MAXIMIZED,
                )
                .build(),
        )
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_persisted_scope::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_log::Builder::new()
                .target(tauri_plugin_log::Target::new(
                    tauri_plugin_log::TargetKind::LogDir {
                        file_name: Some("logs".to_string()),
                    },
                ))
                .target(tauri_plugin_log::Target::new(
                    tauri_plugin_log::TargetKind::Webview,
                ))
                .max_file_size(5 * 1024 * 1024)
                .level(log::LevelFilter::Info)
                .level_for("hyper", log::LevelFilter::Warn)
                .level_for("hyper_util", log::LevelFilter::Warn)
                .level_for("tungstenite", log::LevelFilter::Warn)
                .level_for("tower_http", log::LevelFilter::Warn)
                .level_for("reqwest", log::LevelFilter::Warn)
                .build(),
        )
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(build_navigation_guard_plugin())
        .invoke_handler(tauri::generate_handler![
            audio::audio_list_devices,
            audio::audio_list_sessions,
            audio::audio_set_session_volume,
            audio::audio_set_session_mute,
            audio::audio_set_device_volume,
            audio::audio_set_device_mute,
            audio::audio_set_default_device,
            audio::audio_get_vbcable_diagnostics,
            audio::audio_get_app_routes,
            audio::audio_set_app_output,
            audio::audio_open_system_sound_settings,
            audio::audio_mix_start,
            audio::audio_mix_update,
            audio::audio_mix_stop,
            audio::audio_mix_status,
            get_memory_info,
            quit_app,
            set_close_window_action,
            open_dev_tools,
            reload_main_window,
            is_autostart_launch,
            get_webview_browser_args,
            heartbeat,
            get_heartbeat_status,
            set_heartbeat_auto_reload,
            get_ffmpeg_status,
            set_custom_ffmpeg_path,
            download_ffmpeg,
            rpc_send,
            rpc_close,
            get_rpc_server_status,
            spawn_ffmpeg_job,
            stop_ffmpeg_job,
            get_ffmpeg_job,
            list_ffmpeg_jobs,
            get_diagnostics_info,
            open_log_dir,
            read_diagnostic_logs,
            get_client_capabilities,
            probe_local_port,
            get_managed_tools_status,
            configure_obs_websocket,
            launch_managed_tool,
            stop_managed_tool,
            open_managed_tool_dir,
            set_overlay_click_through,
            set_overlay_interactive_rects,
            media_server::get_media_server_info,
            media_server::set_local_music_dirs,
            media_server::scan_local_music_dirs,
            media_server::resolve_local_audio_url,
            media_server::register_proxy_stream,
            media_server::host_http_request,
            media_server::host_register_proxy,
            media_server::host_get_authorized_dirs,
            media_server::host_set_authorized_dirs,
            media_server::host_scan_authorized_dirs,
            media_server::host_resolve_authorized_file_url,
            secure_store::vault_has_secret,
            secure_store::vault_delete_secret,
            netease_music::netease_get_status,
            netease_music::netease_qr_create,
            netease_music::netease_qr_check,
            netease_music::netease_import_cookie,
            netease_music::netease_logout,
            netease_music::netease_search,
            netease_music::netease_playlist,
            netease_music::netease_user_playlists,
            netease_music::netease_resolve_audio,
            netease_music::netease_lyric,
        ])
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::Destroyed) {
                overlay_click_through::cleanup_window(window.label());
            }
            if window.label() != "main" {
                return;
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                if CLOSE_MAIN_WINDOW_TO_EXIT.load(Ordering::SeqCst) {
                    let app = window.app_handle().clone();
                    let _ = app.emit("window://close-exit-requested", ());
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        quit_app_internal(app).await;
                    });
                } else {
                    let _ = window.hide();
                }
            }
        })
        .setup(|app| {
            if let Err(err) = setup_native_tray(app.handle()) {
                log::error!("[Tray] 创建系统托盘失败: {err}");
            }
            #[cfg(windows)]
            setup_webview_microphone_permission(app.handle());
            HEARTBEAT_MONITOR.start_monitoring(app.handle().clone());
            RPC_SERVER.start(app.handle().clone());
            Ok(())
        })
        .build(tauri::generate_context!())
        .map_err(|e| {
            let error_msg = format!("Tauri应用构建失败: {}", e);
            append_log_file(None, "crash.log", &error_msg);
            e
        })
        .expect("error while building tauri application")
        .run(|_app_handle, event| {
            if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
                if let Some(code_val) = code {
                    if code_val != 0 {
                        append_log_file(
                            None,
                            "crash.log",
                            &format!("应用异常退出请求: code={}", code_val),
                        );
                    }
                    return;
                }
                api.prevent_exit();
            }
        });
}

fn is_allowed_client_route(path: &str) -> bool {
    const ALLOWED_PREFIXES: &[&str] = &["/client", "/danmaku-window", "/gift-window"];
    ALLOWED_PREFIXES
        .iter()
        .any(|prefix| path == *prefix || path.starts_with(&format!("{prefix}/")))
}

fn is_allowed_webview_navigation_with_mode(url: &tauri::Url, is_debug: bool) -> bool {
    let scheme = url.scheme();
    let Some(host) = url.host_str() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    let port = url.port();
    let path = url.path();

    if scheme == "tauri" && host_lower == "localhost" {
        return true;
    }
    if (scheme == "http" || scheme == "https") && host_lower == "tauri.localhost" {
        return true;
    }
    if scheme == "https"
        && matches!(host_lower.as_str(), "vtsuru.suki.club" | "vtsuru.live")
        && (port.is_none() || port == Some(443))
    {
        return is_allowed_client_route(path);
    }
    if is_debug
        && scheme == "http"
        && matches!(host_lower.as_str(), "localhost" | "127.0.0.1")
        && port == Some(5100)
    {
        return is_allowed_client_route(path);
    }
    false
}

fn is_allowed_webview_navigation(url: &tauri::Url) -> bool {
    is_allowed_webview_navigation_with_mode(url, cfg!(debug_assertions))
}

fn sanitize_url_for_log(uri: &str) -> String {
    let Ok(parsed) = tauri::Url::parse(uri) else {
        return "<invalid-url>".to_string();
    };
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" {
        return format!("{}://{}", parsed.scheme(), parsed.path());
    }
    format!("{origin}{}", parsed.path())
}

fn build_navigation_guard_plugin<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri::plugin::Builder::new("navigation-guard")
        .on_navigation(|webview, url| {
            if is_allowed_webview_navigation(url) {
                return true;
            }
            let safe_target = sanitize_url_for_log(url.as_str());
            log::warn!("[Navigation] 已拦截非客户端路由导航: {safe_target}");
            if matches!(url.scheme(), "http" | "https") {
                use tauri_plugin_opener::OpenerExt;
                if let Err(err) = webview.app_handle().opener().open_url(url.as_str(), None::<&str>) {
                    log::warn!("[Navigation] 调用系统浏览器打开外链失败 ({safe_target}): {err}");
                }
            }
            false
        })
        .build()
}

fn is_trusted_microphone_origin(uri: &str) -> bool {
    let Ok(parsed) = tauri::Url::parse(uri) else {
        return false;
    };
    let scheme = parsed.scheme();
    let Some(host) = parsed.host_str() else {
        return false;
    };
    match host {
        "vtsuru.suki.club" | "vtsuru.live" => scheme == "https",
        "localhost" | "127.0.0.1" | "tauri.localhost" => scheme == "http" || scheme == "https",
        _ => false,
    }
}

#[cfg(windows)]
fn setup_webview_microphone_permission(app: &tauri::AppHandle) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2PermissionRequestedEventArgs2, COREWEBVIEW2_PERMISSION_KIND,
        COREWEBVIEW2_PERMISSION_KIND_MICROPHONE, COREWEBVIEW2_PERMISSION_STATE_ALLOW,
    };
    use webview2_com::{take_pwstr, PermissionRequestedEventHandler};
    use windows::core::{Interface, PWSTR};

    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if let Err(err) = window.with_webview(|webview| unsafe {
        let Ok(core) = webview.controller().CoreWebView2() else {
            log::warn!("[Permissions] 获取 CoreWebView2 失败，跳过麦克风权限自动放行");
            return;
        };
        let handler = PermissionRequestedEventHandler::create(Box::new(|_, args| {
            if let Some(args) = args {
                let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                if args.PermissionKind(&mut kind).is_ok()
                    && kind == COREWEBVIEW2_PERMISSION_KIND_MICROPHONE
                {
                    let mut uri_ptr = PWSTR::null();
                    if args.Uri(&mut uri_ptr).is_ok() {
                        let uri = take_pwstr(uri_ptr);
                        if is_trusted_microphone_origin(&uri) {
                            let _ = args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW);
                            if let Ok(args2) = args.cast::<ICoreWebView2PermissionRequestedEventArgs2>() {
                                let _ = args2.SetHandled(true);
                            }
                            log::info!(
                                "[Permissions] 已自动放行麦克风权限: {}",
                                sanitize_url_for_log(&uri)
                            );
                        }
                    }
                }
            }
            Ok(())
        }));
        let mut token = 0i64;
        if let Err(err) = core.add_PermissionRequested(&handler, &mut token) {
            log::warn!("[Permissions] 注册 WebView2 PermissionRequested 失败: {err}");
        }
    }) {
        log::warn!("[Permissions] 配置 WebView2 麦克风权限失败: {err}");
    }
}

#[cfg(test)]
mod permission_tests {
    use super::{
        is_allowed_webview_navigation_with_mode, is_trusted_microphone_origin, sanitize_url_for_log,
    };
    use tauri::Url;

    #[test]
    fn allows_only_trusted_origins_for_microphone_auto_grant() {
        assert!(is_trusted_microphone_origin("https://vtsuru.suki.club/client/transcription"));
        assert!(is_trusted_microphone_origin("https://vtsuru.live/client/transcription"));
        assert!(is_trusted_microphone_origin("http://localhost:5100/client/transcription"));
        assert!(is_trusted_microphone_origin("http://127.0.0.1:5100/client/transcription"));
        assert!(is_trusted_microphone_origin("http://tauri.localhost/"));
        assert!(!is_trusted_microphone_origin("http://vtsuru.suki.club/client"));
        assert!(!is_trusted_microphone_origin("https://evil.example.com/"));
        assert!(!is_trusted_microphone_origin("https://vtsuru.suki.club.evil.com/"));
        assert!(!is_trusted_microphone_origin("not-a-url"));
    }

    #[test]
    fn enforces_webview_navigation_whitelist() {
        let parse = |s: &str| Url::parse(s).unwrap();

        assert!(is_allowed_webview_navigation_with_mode(
            &parse("https://vtsuru.suki.club/client"),
            false
        ));
        assert!(is_allowed_webview_navigation_with_mode(
            &parse("https://vtsuru.suki.club/client/settings?tab=audio"),
            false
        ));
        assert!(is_allowed_webview_navigation_with_mode(
            &parse("https://vtsuru.live/client/"),
            false
        ));
        assert!(is_allowed_webview_navigation_with_mode(
            &parse("https://vtsuru.suki.club/danmaku-window"),
            false
        ));
        assert!(is_allowed_webview_navigation_with_mode(
            &parse("https://vtsuru.live/gift-window?compact=1"),
            false
        ));
        assert!(is_allowed_webview_navigation_with_mode(
            &parse("tauri://localhost/index.html"),
            false
        ));
        assert!(is_allowed_webview_navigation_with_mode(
            &parse("http://tauri.localhost/"),
            false
        ));
        assert!(is_allowed_webview_navigation_with_mode(
            &parse("https://tauri.localhost/"),
            false
        ));

        // 拒绝主站公开页、前缀伪造、明文主站与第三方网站
        assert!(!is_allowed_webview_navigation_with_mode(
            &parse("https://vtsuru.suki.club/@someone"),
            false
        ));
        assert!(!is_allowed_webview_navigation_with_mode(
            &parse("https://vtsuru.live/client-evil"),
            false
        ));
        assert!(!is_allowed_webview_navigation_with_mode(
            &parse("http://vtsuru.suki.club/client"),
            false
        ));
        assert!(!is_allowed_webview_navigation_with_mode(
            &parse("https://evil.example.com/client"),
            false
        ));
        assert!(!is_allowed_webview_navigation_with_mode(
            &parse("https://vtsuru.suki.club:8443/client"),
            false
        ));
        assert!(!is_allowed_webview_navigation_with_mode(
            &parse("http://localhost:5100/client"),
            false
        ));
        assert!(is_allowed_webview_navigation_with_mode(
            &parse("http://localhost:5100/client"),
            true
        ));
        assert!(is_allowed_webview_navigation_with_mode(
            &parse("http://127.0.0.1:5100/danmaku-window"),
            true
        ));
        assert!(!is_allowed_webview_navigation_with_mode(
            &parse("http://localhost:5100/@someone"),
            true
        ));
    }

    #[test]
    fn strips_query_and_fragment_for_logs() {
        assert_eq!(
            sanitize_url_for_log("https://vtsuru.suki.club/client?token=secret#frag"),
            "https://vtsuru.suki.club/client"
        );
        assert_eq!(
            sanitize_url_for_log("http://localhost:5100/client/audio?access_token=abc"),
            "http://localhost:5100/client/audio"
        );
    }
}

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[path = "engine/lib.rs"]
mod engine;
mod mcp_server;
mod updater;

use tauri::Manager;
use tokio::sync::broadcast;

#[cfg(target_os = "windows")]
fn apply_overlay_exstyle(window: &tauri::WebviewWindow) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, SetWindowLongPtrW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TRANSPARENT,
    };

    if let Ok(hwnd) = window.hwnd() {
        let hwnd = hwnd.0 as HWND;
        unsafe {
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let overlay_flags = (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT) as isize;
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style | overlay_flags);
        }
    }
}

#[cfg(target_os = "windows")]
fn enable_per_monitor_dpi_awareness() {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GetLastError};
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            let err = GetLastError();
            if err != ERROR_ACCESS_DENIED {
                eprintln!(
                    "GitDive warning: SetProcessDpiAwarenessContext(PerMonitorV2) failed with Win32 error {err}"
                );
            }
        }
    }
}

fn main() {
    #[cfg(target_os = "windows")]
    enable_per_monitor_dpi_awareness();
    let args: Vec<String> = std::env::args().collect();

    if args.get(1).map(|s| s.as_str()) == Some("mcp") {
        let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
        rt.block_on(async {
            if let Err(err) = mcp_server::serve_mcp().await {
                eprintln!("GitDive MCP error: {err}");
                std::process::exit(1);
            }
        });
        return;
    }

    let (tx, _rx) = broadcast::channel::<String>(32);
    let tx_ws = tx.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
        rt.block_on(mcp_server::start_ws_bridge(tx_ws));
    });

    let tx_setup = tx.clone();
    tauri::Builder::default()
        .manage(updater::UpdaterState::default())
        .invoke_handler(tauri::generate_handler![
            updater::check_for_update_now,
            updater::get_pending_update,
            updater::dismiss_update_window,
            updater::install_update,
        ])
        .setup(move |app| {
            if let Some(window) = app.get_webview_window("notch") {
                let _ = window.set_background_color(Some(tauri::window::Color(0, 0, 0, 0)));
                let _ = window.set_ignore_cursor_events(true);
                #[cfg(target_os = "windows")]
                apply_overlay_exstyle(&window);
                if let Ok(Some(monitor)) = window.primary_monitor() {
                    let pos = monitor.position();
                    let size = monitor.size();
                    let scale = monitor.scale_factor();
                    let win_width_phys = (520.0 * scale).round() as i32;
                    let x = pos.x + ((size.width as i32 - win_width_phys) / 2).max(0);
                    let y = pos.y;
                    let _ = window.set_position(tauri::PhysicalPosition::new(x, y));
                }
                let _ = window.set_always_on_top(true);
                let _ = window.show();
            }
            if let Some(cursor_win) = app.get_webview_window("cursor") {
                let _ = cursor_win.set_background_color(Some(tauri::window::Color(0, 0, 0, 0)));
                let _ = cursor_win.set_ignore_cursor_events(true);
                #[cfg(target_os = "windows")]
                apply_overlay_exstyle(&cursor_win);
                let win = cursor_win.clone();
                std::thread::spawn(move || {
                    if let Ok(sock) = std::net::UdpSocket::bind("127.0.0.1:8788") {
                        let mut buf = [0u8; 128];
                        while let Ok((len, _)) = sock.recv_from(&mut buf) {
                            if let Ok(msg) = std::str::from_utf8(&buf[..len]) {
                                let msg = msg.trim();
                                if msg == "hide" {
                                    let _ = win.hide();
                                } else if let Some(rest) = msg.strip_prefix("move:") {
                                    let mut parts = rest.split(':');
                                    if let (Some(xs), Some(ys)) = (parts.next(), parts.next()) {
                                        if let (Ok(x), Ok(y)) = (xs.parse::<i32>(), ys.parse::<i32>()) {
                                            let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
                                            let _ = win.show();
                                        }
                                    }
                                }
                            }
                        }
                    }
                });
            }
            if let Some(border_win) = app.get_webview_window("border") {
                let _ = border_win.set_background_color(Some(tauri::window::Color(0, 0, 0, 0)));
                let _ = border_win.set_ignore_cursor_events(true);
                #[cfg(target_os = "windows")]
                apply_overlay_exstyle(&border_win);
                if let Ok(Some(monitor)) = border_win.primary_monitor() {
                    let pos = monitor.position();
                    let size = monitor.size();
                    let _ = border_win.set_position(tauri::PhysicalPosition::new(pos.x, pos.y));
                    let _ = border_win.set_size(tauri::PhysicalSize::new(size.width, size.height));
                }
                let _ = border_win.set_always_on_top(true);
                let _ = border_win.hide();

                let mut rx = tx_setup.subscribe();
                let bwin = border_win.clone();
                let notch_watch = app.get_webview_window("notch");
                std::thread::spawn(move || {
                    while let Ok(msg) = rx.blocking_recv() {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&msg) {
                            let status = val.get("status").and_then(|s| s.as_str()).unwrap_or("");
                            let locked = val.get("mouseLocked").and_then(|b| b.as_bool()).unwrap_or(false);
                            if !status.is_empty() && status != "idle" {
                                let _ = bwin.show();
                                if let Some(ref nw) = notch_watch {
                                    let _ = nw.set_always_on_top(true);
                                }
                            } else if status == "idle" {
                                let _ = bwin.hide();
                            }
                        }
                    }
                });
            }
            updater::start_background_updater(app.handle().clone());
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running GitDive");
}

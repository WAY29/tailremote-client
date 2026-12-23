#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod download;
#[cfg(windows)]
mod win_key;

use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};
use tailremote_client::{
    connection_url,
    discovery::{self, Device},
};
use tauri::{
    ipc::Channel,
    webview::{NewWindowResponse, PageLoadEvent},
    AppHandle, Manager, WebviewUrl, WebviewWindowBuilder,
};

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Modifier {
    Meta,
    Alt,
    Control,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Keyboard {
    enabled: bool,
    mapping: [Modifier; 3],
    lock_fullscreen: bool,
}

type KeyboardScript = Mutex<String>;
type PendingSessions = Mutex<HashMap<String, (String, Channel<String>)>>;

#[tauri::command]
fn cancel_download(view: tauri::WebviewWindow, id: u64) -> Result<(), String> {
    view.state::<download::DownloadManager>()
        .cancel(view.label(), id)
}

#[tauri::command]
fn set_keyboard(app: AppHandle, settings: Keyboard) -> Result<(), String> {
    let [a, b, c] = settings.mapping;
    if a == b || a == c || b == c {
        return Err("三个修饰键不能重复".into());
    }
    let json = serde_json::to_string(&settings).map_err(|e| e.to_string())?;
    let script =
        format!("window.dispatchEvent(new CustomEvent('tr:keyboard', {{ detail: {json} }}))");
    *app.state::<KeyboardScript>().lock().unwrap() = script.clone();
    for (label, window) in app.webview_windows() {
        if label.starts_with("viewer-") {
            window.eval(&script).map_err(|_| "按键设置未能同步到会话")?;
        }
    }
    Ok(())
}

#[tauri::command]
async fn discover(
    saved: Vec<String>,
    include_vpn: bool,
    on_device: Channel<Device>,
) -> Result<Vec<String>, String> {
    discovery::discover(saved, include_vpn, |device| {
        let _ = on_device.send(device);
    })
    .await
}

#[tauri::command]
fn session_connected(view: tauri::WebviewWindow) -> Result<(), &'static str> {
    // The viewer can only signal its own session once. It never supplies the address.
    let pending = view
        .state::<PendingSessions>()
        .lock()
        .unwrap()
        .remove(view.label());
    if let Some((origin, channel)) = pending {
        channel.send(origin).map_err(|_| "无法通知主窗口")?;
    }
    Ok(())
}

#[tauri::command]
async fn open_session(
    app: AppHandle,
    address: String,
    on_connected: Channel<String>,
) -> Result<(), String> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let url = connection_url(&address)?;
    let title = format!("{} · TailRemote", url.host_str().unwrap_or_default());
    let origin = url.origin();
    let download_origin = origin.ascii_serialization();
    let saved_address = origin.ascii_serialization();
    let label = format!("viewer-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    #[cfg(windows)]
    let vpn = discovery::verified_vpn_endpoint(&url).await;
    let builder = WebviewWindowBuilder::new(&app, &label, WebviewUrl::External(url))
        .title(title)
        .inner_size(1200.0, 780.0)
        .min_inner_size(480.0, 320.0)
        .profile_identifier(*b"TailRemoteViewer")
        .browser_extensions_enabled(false)
        .browser_accelerator_keys(false)
        .zoom_hotkeys_enabled(false)
        .devtools(false)
        .disable_drag_drop_handler()
        .on_navigation(move |next| {
            #[cfg(windows)]
            if vpn.is_some() && discovery::vpn_http_endpoint(next) != vpn {
                return false;
            }
            matches!(next.scheme(), "http" | "https") && next.origin() == origin
        })
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .on_download({
            let app = app.clone();
            move |view, event| download::handle(&app, &view, &download_origin, event)
        })
        .initialization_script(include_str!("viewer.js"))
        .on_page_load(|view, payload| {
            if let PageLoadEvent::Finished = payload.event() {
                let script = view.state::<KeyboardScript>().lock().unwrap().clone();
                if !script.is_empty() && view.eval(&script).is_err() {
                    eprintln!("Unable to initialize keyboard mapping");
                }
            }
        });
    #[cfg(windows)]
    let builder = if let Some(endpoint) = vpn {
        // WebView2 shares browser arguments by data directory, not by profile.
        let dir = app
            .path()
            .app_local_data_dir()
            .map_err(|_| "无法确定会话数据目录")?
            .join("vpn")
            .join(endpoint.to_string().replace(':', "_"));
        builder.data_directory(dir).additional_browser_args(&format!(
            "--autoplay-policy=no-user-gesture-required --unsafely-treat-insecure-origin-as-secure={saved_address}"
        ))
    } else {
        builder
    };
    let pending = app.state::<PendingSessions>();
    pending
        .lock()
        .unwrap()
        .insert(label.clone(), (saved_address, on_connected));
    let _viewer = builder.build().map_err(|_| {
        pending.lock().unwrap().remove(&label);
        "无法打开会话窗口，请检查系统 WebView 和主机地址"
    })?;
    #[cfg(windows)]
    win_key::attach(&_viewer, vpn).map_err(|_| "会话已打开，但无法初始化按键和剪贴板")?;
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
fn activate_launcher(app: &AppHandle) {
    // WebView2 window creation must not block the native event callback.
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        // Concurrent launches must not both see a missing launcher and rebuild it.
        static ACTIVATING: Mutex<()> = Mutex::new(());
        let Ok(_guard) = ACTIVATING.try_lock() else {
            return;
        };
        if let Some(main) = app.get_webview_window("main") {
            if let Err(err) = main.unminimize().and_then(|_| main.set_focus()) {
                eprintln!("Unable to focus the launcher: {err}");
            }
        } else if !app.webview_windows().is_empty() {
            // The launcher was closed while a remote session stayed open.
            if let Some(config) = app.config().app.windows.iter().find(|w| w.label == "main") {
                if let Err(err) =
                    WebviewWindowBuilder::from_config(&app, config).and_then(|b| b.build())
                {
                    eprintln!("Unable to reopen the launcher: {err}");
                }
            }
        }
    });
}

fn main() {
    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--viewer-keys")) {
        if let Err(err) = win_key::worker() {
            eprintln!("Keyboard worker: {err}");
            std::process::exit(1);
        }
        return;
    }
    // The per-viewer keyboard worker above is not another desktop instance.
    let builder = tauri::Builder::default();
    #[cfg(windows)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| {
        activate_launcher(app);
    }));
    let builder = builder
        .manage(download::DownloadManager::default())
        .manage(KeyboardScript::default())
        .manage(PendingSessions::default())
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::Destroyed) {
                window
                    .state::<download::DownloadManager>()
                    .cancel_owner(window.label());
                window
                    .state::<PendingSessions>()
                    .lock()
                    .unwrap()
                    .remove(window.label());
            }
        });
    // AppKit dispatches menu shortcuts before WKWebView sees the event. Keep
    // the normal Edit menu for the launcher, not for the remote desktop.
    #[cfg(target_os = "macos")]
    let builder = builder.on_window_event(|window, event| {
        if matches!(event, tauri::WindowEvent::Focused(true)) {
            let app = window.app_handle();
            let result = if window.label() == "main" {
                tauri::menu::Menu::default(app).and_then(|menu| app.set_menu(menu))
            } else {
                app.remove_menu()
            };
            if result.is_err() {
                eprintln!("Unable to switch application shortcuts");
            }
        }
    });
    let app = builder
        .invoke_handler(tauri::generate_handler![
            open_session,
            session_connected,
            discover,
            set_keyboard,
            cancel_download
        ])
        .build(tauri::generate_context!())
        .expect("start TailRemote Client");
    // Finder reopens the running app. Lock before window creation for concurrent
    // direct launches, too. The OS releases the lock even after a crash.
    #[cfg(target_os = "macos")]
    let _instance = {
        let dir = app.path().app_local_data_dir().expect("locate app data");
        std::fs::create_dir_all(&dir).expect("create app data directory");
        let file = std::fs::File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join("instance.lock"))
            .expect("open instance lock");
        match file.try_lock() {
            Ok(()) => file,
            Err(std::fs::TryLockError::WouldBlock) => return,
            Err(err) => panic!("Unable to lock app instance: {err}"),
        }
    };
    app.run(|_app, _event| {
        #[cfg(target_os = "macos")]
        if matches!(_event, tauri::RunEvent::Reopen { .. }) {
            activate_launcher(_app);
        }
    });
}

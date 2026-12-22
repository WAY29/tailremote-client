//! Keep system shortcuts on a Win32 message loop independent of WebView2.
use std::{
    cell::Cell,
    io::{self, Read, Write},
    net::SocketAddr,
    os::windows::io::AsRawHandle,
    process::{Command, Stdio},
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
use tailremote_client::discovery::vpn_http_endpoint;
use webview2_com::{
    take_pwstr,
    Microsoft::Web::WebView2::Win32::{
        ICoreWebView2PermissionRequestedEventArgs3, COREWEBVIEW2_PERMISSION_KIND,
        COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ, COREWEBVIEW2_PERMISSION_STATE_ALLOW,
        COREWEBVIEW2_PERMISSION_STATE_DENY,
    },
    NavigationStartingEventHandler, PermissionRequestedEventHandler,
    WebMessageReceivedEventHandler,
};
use windows_core::{w, Interface, PWSTR};
use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    System::{
        LibraryLoader::GetModuleHandleW, Pipes::GetNamedPipeServerProcessId,
        Threading::GetCurrentThreadId,
    },
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LWIN, VK_RWIN, VK_TAB},
        WindowsAndMessaging::{
            CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId,
            PeekMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION,
            HHOOK, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_UP, MSG, PM_NOREMOVE, WH_KEYBOARD_LL,
            WM_APP, WM_QUIT,
        },
    },
};

const FOCUS: u32 = WM_APP + 1;
const KEY_EDGE: u32 = WM_APP + 2;
const CAPTURE_KEYS: [u16; 3] = [VK_LWIN, VK_RWIN, VK_TAB];
const CODES: [&str; 3] = ["MetaLeft", "MetaRight", "Tab"];

#[derive(Clone, Copy, PartialEq)]
enum Key {
    Idle,
    AlreadyDown,
    Forwarded,
}

// Windows invokes the callback on the installing thread. No locks, WebView
// calls or other keys in that path. Alt itself stays on the normal WebView path.
thread_local! {
    static OWNER: Cell<usize> = const { Cell::new(0) };
    static FOCUS_ID: Cell<usize> = const { Cell::new(0) };
    static KEYS: Cell<[Key; 3]> = const { Cell::new([Key::Idle; 3]) };
}

fn foreground(hwnd: usize) -> bool {
    hwnd != 0 && unsafe { GetForegroundWindow() } as usize == hwnd
}

fn transition(key: &mut Key, down: bool, capture: bool, enqueue: impl FnOnce() -> bool) -> bool {
    match (*key, down) {
        // A press that started locally must also finish locally, even after focus changes.
        (Key::AlreadyDown, _) | (Key::Idle, false) => {
            if !down {
                *key = Key::Idle;
            }
            false
        }
        (Key::Forwarded, true) => true,
        (Key::Idle, true) if !capture => {
            *key = Key::AlreadyDown;
            false
        }
        _ => {
            if !enqueue() {
                *key = Key::Idle;
                return false;
            }
            *key = if down { Key::Forwarded } else { Key::Idle };
            true
        }
    }
}

fn intercept(key: &KBDLLHOOKSTRUCT) -> bool {
    let Some(slot) = CAPTURE_KEYS.iter().position(|&vk| vk as u32 == key.vkCode) else {
        return false;
    };
    let down = key.flags & LLKHF_UP == 0;
    let mut keys = KEYS.get();
    // Decide on keydown only. Tab-up still belongs to the remote if Alt was released first.
    let capture = CAPTURE_KEYS[slot] != VK_TAB || key.flags & LLKHF_ALTDOWN != 0;
    let edge = ((slot as isize) << 1) | (down as isize);
    let handled = transition(&mut keys[slot], down, capture, || unsafe {
        PostThreadMessageW(GetCurrentThreadId(), KEY_EDGE, FOCUS_ID.get(), edge) != 0
    });
    KEYS.set(keys);
    handled
}

unsafe extern "system" fn filter(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && foreground(OWNER.get()) {
        // SAFETY: Windows supplies this pointer for the duration of HC_ACTION.
        if intercept(unsafe { &*(lp as *const KBDLLHOOKSTRUCT) }) {
            return 1;
        }
    }
    unsafe { CallNextHookEx(ptr::null_mut(), code, wp, lp) }
}

#[derive(serde::Serialize, serde::Deserialize)]
enum Reply {
    Status { id: usize, error: u32 },
    Key { id: usize, edge: usize },
}

pub fn worker() -> io::Result<()> {
    let mut input = io::stdin();
    let mut output = io::stdout().lock();
    // Only accept a window owned by the process that created both pipes.
    let (mut reader, mut writer, mut owner) = (0, 0, 0);
    unsafe {
        if GetNamedPipeServerProcessId(input.as_raw_handle(), &mut reader) == 0
            || GetNamedPipeServerProcessId(output.as_raw_handle(), &mut writer) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    let mut window = [0; size_of::<usize>()];
    input.read_exact(&mut window)?;
    let hwnd = usize::from_le_bytes(window);
    unsafe { GetWindowThreadProcessId(hwnd as _, &mut owner) };
    if owner == 0 || reader != owner || writer != owner {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut send = |reply| -> io::Result<()> {
        serde_json::to_writer(&mut output, &reply)?;
        output.flush()
    };
    let mut msg = MSG::default();
    let mut hook: HHOOK = ptr::null_mut();
    OWNER.set(hwnd);
    // Closing the session (or the parent process) closes stdin and ends the loop.
    unsafe {
        PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_NOREMOVE);
        let tid = GetCurrentThreadId();
        std::thread::Builder::new().spawn(move || {
            let mut bytes = [0; 4];
            while input.read_exact(&mut bytes).is_ok() {
                let id = u32::from_le_bytes(bytes);
                if PostThreadMessageW(tid, FOCUS, id as usize, 0) == 0 {
                    break;
                }
            }
            PostThreadMessageW(tid, WM_QUIT, 0, 0);
        })?;
        let module = GetModuleHandleW(ptr::null());
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            let requested = match msg.message {
                FOCUS => msg.wParam,
                KEY_EDGE if !hook.is_null() && msg.wParam == FOCUS_ID.get() && foreground(hwnd) => {
                    send(Reply::Key {
                        id: msg.wParam,
                        edge: msg.lParam as usize,
                    })?;
                    continue;
                }
                _ => continue,
            };
            if requested == 0 || !foreground(hwnd) {
                if !hook.is_null() {
                    UnhookWindowsHookEx(hook);
                    hook = ptr::null_mut();
                    FOCUS_ID.set(0);
                }
                continue;
            }
            if hook.is_null() || requested != FOCUS_ID.get() {
                FOCUS_ID.set(requested);
                KEYS.set(CAPTURE_KEYS.map(|key| {
                    if GetAsyncKeyState(key as i32) < 0 {
                        Key::AlreadyDown
                    } else {
                        Key::Idle
                    }
                }));
            }
            if hook.is_null() {
                hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(filter), module, 0);
            }
            let error = if hook.is_null() {
                windows_sys::Win32::Foundation::GetLastError().max(1)
            } else {
                0
            };
            send(Reply::Status {
                id: requested,
                error,
            })?;
        }
        if !hook.is_null() {
            UnhookWindowsHookEx(hook);
        }
    }
    Ok(())
}

fn clipboard_allowed(
    active: bool,
    focused: bool,
    endpoint: SocketAddr,
    requester: Option<SocketAddr>,
) -> bool {
    active && focused && requester == Some(endpoint)
}

pub fn attach(
    viewer: &tauri::WebviewWindow,
    vpn: Option<SocketAddr>,
) -> Result<(), Box<dyn std::error::Error>> {
    // WebView2 can leave an in-process WH_KEYBOARD_LL hook registered but silent.
    // Run the same executable without initializing Tauri in the worker.
    let hwnd = viewer.hwnd()?.0 as usize;
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--viewer-keys")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    input.write_all(&hwnd.to_le_bytes())?;
    let output = child.stdout.take().unwrap();
    let pipe = Arc::new(Mutex::new(Some(input)));
    let active = Arc::new(AtomicBool::new(false));
    let write = {
        let pipe = pipe.clone();
        let active = active.clone();
        move |id: u32| {
            if let Some(input) = pipe.lock().unwrap().as_mut() {
                let sent = input.write_all(&id.to_le_bytes()).is_ok();
                active.store(sent && id != 0, Ordering::Relaxed);
            }
        }
    };
    let window = viewer.clone();
    let receiver_pipe = pipe.clone();
    let receiver_active = active.clone();
    std::thread::Builder::new()
        .name("viewer-win-key".into())
        .spawn(move || {
            let replies = serde_json::Deserializer::from_reader(io::BufReader::new(output)).into_iter::<Reply>();
            for reply in replies {
                let script = match reply {
                    Ok(Reply::Key { id, edge }) => {
                        let Some(code) = CODES.get(edge >> 1) else { continue; };
                        let down = edge & 1 != 0;
                        format!("window.dispatchEvent(new CustomEvent('tr:win',{{detail:{{id:{id},code:'{code}',down:{down}}}}}))")
                    }
                    Ok(Reply::Status { id, error }) => format!("window.dispatchEvent(new CustomEvent('tr:win-status',{{detail:{{id:{id},error:{error}}}}}))"),
                    Err(_) => break,
                };
                if window.eval(script).is_err() { break; }
            }
            // On a broken response stream, close stdin before waiting for the worker.
            let unexpected = receiver_pipe.lock().unwrap().take().is_some();
            receiver_active.store(false, Ordering::Relaxed);
            if unexpected {
                let _ = window.eval("window.dispatchEvent(new Event('tr:win-stopped'))");
            }
            let _ = child.wait();
        })?;
    let stop = write.clone();
    let window = viewer.clone();
    viewer.on_window_event(move |event| match event {
        tauri::WindowEvent::Focused(false) => stop(0),
        tauri::WindowEvent::Focused(true) => {
            let _ = window.eval("window.dispatchEvent(new Event('tr:win-sync'))");
        }
        tauri::WindowEvent::Destroyed => {
            pipe.lock().unwrap().take();
        }
        _ => (),
    });
    viewer.with_webview(move |webview| unsafe {
        let focus = write.clone();
        let handler = WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
            if let Some(args) = args {
                // Wry's earlier WebMessageReceived handler expects a string.
                let mut message = PWSTR::null();
                args.TryGetWebMessageAsString(&mut message)?;
                let text = take_pwstr(message);
                if let Some(id) = text
                    .strip_prefix("tr:win:focus:")
                    .and_then(|s| s.parse::<u32>().ok())
                {
                    focus(id);
                }
            }
            Ok(())
        }));
        let navigating = NavigationStartingEventHandler::create(Box::new(move |_, _| {
            write(0);
            Ok(())
        }));
        let mut token = 0;
        let result = webview.controller().CoreWebView2().and_then(|view| {
            view.add_WebMessageReceived(&handler, &mut token)?;
            view.add_NavigationStarting(&navigating, &mut token)?;
            if let Some(endpoint) = vpn {
                let permission =
                    PermissionRequestedEventHandler::create(Box::new(move |_, args| {
                        let Some(args) = args else { return Ok(()) };
                        let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                        args.PermissionKind(&mut kind)?;
                        if kind != COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ {
                            return Ok(());
                        }
                        // A durable grant would bypass future focus and route checks.
                        let Ok(options) = args.cast::<ICoreWebView2PermissionRequestedEventArgs3>()
                        else {
                            return Ok(());
                        };
                        options.SetSavesInProfile(false)?;
                        let mut uri = PWSTR::null();
                        args.Uri(&mut uri)?;
                        let requester = url::Url::parse(&take_pwstr(uri)).ok();
                        let allowed = clipboard_allowed(
                            active.load(Ordering::Relaxed),
                            foreground(hwnd),
                            endpoint,
                            requester.as_ref().and_then(vpn_http_endpoint),
                        );
                        args.SetState(if allowed {
                            COREWEBVIEW2_PERMISSION_STATE_ALLOW
                        } else {
                            COREWEBVIEW2_PERMISSION_STATE_DENY
                        })
                    }));
                view.add_PermissionRequested(&permission, &mut token)?;
            }
            view.PostWebMessageAsString(w!("tr:win:ready"))
        });
        if let Err(err) = result {
            eprintln!("Win key integration unavailable: {err}");
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::PM_REMOVE;

    #[test]
    fn clipboard_grant_requires_the_active_foreground_tunnel_and_exact_port() {
        let target = "10.8.0.3:7444".parse().unwrap();
        assert!(clipboard_allowed(true, true, target, Some(target)));
        assert!(!clipboard_allowed(false, true, target, Some(target)));
        assert!(!clipboard_allowed(true, false, target, Some(target)));
        assert!(!clipboard_allowed(true, true, target, None));
        for addr in ["10.8.0.4:7444", "10.8.0.3:7445"] {
            assert!(!clipboard_allowed(
                true,
                true,
                target,
                Some(addr.parse().unwrap())
            ));
        }
        for uri in [
            "https://10.8.0.3:7444/",
            "http://example.com:7444/",
            "http://127.0.0.1/",
            "http://8.8.8.8/",
        ] {
            assert_eq!(vpn_http_endpoint(&url::Url::parse(uri).unwrap()), None);
        }
    }

    #[test]
    fn win_and_alt_tab_are_consumed_once_and_queued_with_their_focus_id() {
        // Only the test thread's private message queue; no hook or system input.
        let mut msg = MSG::default();
        unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_NOREMOVE) };
        FOCUS_ID.set(42);
        let edge = |vk: u16, flags| {
            intercept(&KBDLLHOOKSTRUCT {
                vkCode: vk.into(),
                flags,
                ..Default::default()
            })
        };
        assert!(!edge(VK_TAB, 0));
        assert!(!edge(VK_TAB, LLKHF_UP));
        for vk in [VK_LWIN, VK_RWIN, VK_TAB] {
            let flags = if vk == VK_TAB { LLKHF_ALTDOWN } else { 0 };
            assert!(edge(vk, flags));
            assert!(edge(vk, flags));
            assert!(edge(vk, LLKHF_UP));
        }
        let mut events = Vec::new();
        while unsafe { PeekMessageW(&mut msg, ptr::null_mut(), KEY_EDGE, KEY_EDGE, PM_REMOVE) } != 0
        {
            assert_eq!(msg.wParam, 42);
            events.push((CODES[(msg.lParam as usize) >> 1], msg.lParam & 1 != 0));
        }
        assert_eq!(
            events,
            [
                ("MetaLeft", true),
                ("MetaLeft", false),
                ("MetaRight", true),
                ("MetaRight", false),
                ("Tab", true),
                ("Tab", false),
            ]
        );
    }

    #[test]
    fn local_keys_finish_locally_and_repeats_are_not_resent() {
        let mut key = Key::AlreadyDown;
        assert!(!transition(&mut key, true, true, || panic!()));
        assert!(!transition(&mut key, false, true, || panic!()));
        assert!(!transition(&mut key, true, true, || false));
        assert!(transition(&mut key, true, true, || true));
        assert!(transition(&mut key, true, true, || panic!()));
        assert!(transition(&mut key, false, true, || true));
        assert!(!transition(&mut key, false, true, || panic!()));
    }

    #[test]
    fn tab_ownership_is_fixed_on_press_even_if_alt_changes() {
        let mut tab = Key::Idle;
        // Plain Tab, then Alt pressed while Tab is still held.
        assert!(!transition(&mut tab, true, false, || panic!()));
        assert!(!transition(&mut tab, true, true, || panic!()));
        assert!(!transition(&mut tab, false, true, || panic!()));
        // Alt+Tab, then release Alt before releasing Tab.
        assert!(transition(&mut tab, true, true, || true));
        assert!(transition(&mut tab, false, false, || true));
        assert!(!transition(&mut tab, true, false, || panic!()));
    }
}

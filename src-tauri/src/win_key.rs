//! Route physical keys for the focused remote desktop independently of WebView2.
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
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
use tao::keyboard::KeyCode;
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
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, MapVirtualKeyW, MAPVK_VK_TO_VSC_EX, VK_CONTROL, VK_MENU, VK_NUMLOCK,
            VK_PACKET, VK_PAUSE, VK_RSHIFT, VK_SHIFT, VK_SNAPSHOT,
        },
        WindowsAndMessaging::{
            CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId,
            PeekMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION,
            HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_UP, MSG, PM_NOREMOVE, WH_KEYBOARD_LL,
            WM_APP, WM_QUIT,
        },
    },
};

const FOCUS: u32 = WM_APP + 1;
const KEY_EDGE: u32 = WM_APP + 2;
const RELEASE: u32 = WM_APP + 3;

#[derive(Clone, Copy, PartialEq)]
enum Key {
    AlreadyDown,
    Forwarded,
    Released,
}

// The installing thread owns the pressed keys. No pipe, WebView or disk I/O in the hook.
thread_local! {
    static OWNER: Cell<usize> = const { Cell::new(0) };
    static FOCUS_ID: Cell<usize> = const { Cell::new(0) };
    static KEYS: RefCell<HashMap<KeyCode, Key>> = RefCell::new(HashMap::with_capacity(256));
}

fn foreground(hwnd: usize) -> bool {
    hwnd != 0 && unsafe { GetForegroundWindow() } as usize == hwnd
}

fn scan_code(key: &KBDLLHOOKSTRUCT) -> u32 {
    // NumLock/Pause and PrintScreen/Multiply share scan codes on some keyboards.
    match key.vkCode as u16 {
        VK_PACKET => 0, // Unicode input, not a physical key.
        VK_NUMLOCK => 0xe045,
        VK_PAUSE => 0x45,
        VK_SNAPSHOT => 0xe037,
        VK_RSHIFT => 0x36,
        _ if key.scanCode == 0 => unsafe { MapVirtualKeyW(key.vkCode, MAPVK_VK_TO_VSC_EX) },
        _ if key.flags & LLKHF_EXTENDED != 0 => 0xe000 | (key.scanCode & 0xff),
        _ => key.scanCode,
    }
}

fn begin_capture() {
    // A press that started in another window must also finish locally.
    let mut keys = HashMap::with_capacity(256);
    for vk in 8..=254u16 {
        if matches!(vk, VK_CONTROL | VK_SHIFT | VK_MENU)
            || unsafe { GetAsyncKeyState(vk.into()) } >= 0
        {
            continue;
        }
        let scan = scan_code(&KBDLLHOOKSTRUCT {
            vkCode: vk.into(),
            ..Default::default()
        });
        keys.insert(KeyCode::from_scancode(scan), Key::AlreadyDown);
    }
    KEYS.replace(keys);
}

fn intercept(key: &KBDLLHOOKSTRUCT) -> bool {
    use KeyCode::*;
    let scan = scan_code(key);
    let code = KeyCode::from_scancode(scan);
    if matches!(code, Unidentified(_)) {
        return false;
    }
    let down = key.flags & LLKHF_UP == 0;
    KEYS.with_borrow_mut(|keys| {
        let previous = if down {
            keys.get(&code).copied()
        } else {
            keys.remove(&code)
        };
        match previous {
            Some(Key::AlreadyDown) => return false,
            Some(Key::Released) => return true, // Drain repeats and keyup after emergency release.
            None if !down => return false,
            _ => (),
        }
        let repeat = down && previous.is_some();
        // Suppressed modifiers never reach Windows' keyboard state. Use our own edges.
        let held = |left, right| {
            [left, right]
                .iter()
                .any(|k| keys.get(k) == Some(&Key::Forwarded))
        };
        let release = code == KeyK
            && down
            && !repeat
            && held(ControlLeft, ControlRight)
            && held(AltLeft, AltRight)
            && held(ShiftLeft, ShiftRight)
            && !held(SuperLeft, SuperRight);
        let message = if release { RELEASE } else { KEY_EDGE };
        let edge = ((scan as isize) << 2) | ((repeat as isize) << 1) | down as isize;
        if unsafe { PostThreadMessageW(GetCurrentThreadId(), message, FOCUS_ID.get(), edge) } == 0 {
            return false;
        }
        if down {
            keys.insert(code, Key::Forwarded);
        }
        if release {
            for state in keys.values_mut() {
                if *state == Key::Forwarded {
                    *state = Key::Released;
                }
            }
        }
        true
    })
}

fn dom_code(scan: u32) -> Option<String> {
    match KeyCode::from_scancode(scan) {
        KeyCode::Unidentified(_) => None,
        KeyCode::SuperLeft => Some("MetaLeft".into()),
        KeyCode::SuperRight => Some("MetaRight".into()),
        code => Some(code.to_string()),
    }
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
    Release { id: usize },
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
                KEY_EDGE | RELEASE
                    if !hook.is_null() && msg.wParam == FOCUS_ID.get() && foreground(hwnd) =>
                {
                    let id = msg.wParam;
                    send(if msg.message == RELEASE {
                        Reply::Release { id }
                    } else {
                        Reply::Key {
                            id,
                            edge: msg.lParam as usize,
                        }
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
                    KEYS.with_borrow_mut(HashMap::clear);
                }
                continue;
            }
            if hook.is_null() || requested != FOCUS_ID.get() {
                FOCUS_ID.set(requested);
                begin_capture();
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
                        if !receiver_active.load(Ordering::Relaxed) || !foreground(hwnd) { continue; }
                        let Some(code) = dom_code((edge >> 2) as u32) else { continue; };
                        let down = edge & 1 != 0;
                        let repeat = edge & 2 != 0;
                        format!("window.dispatchEvent(new CustomEvent('tr:win',{{detail:{{id:{id},code:'{code}',down:{down},repeat:{repeat}}}}}))")
                    }
                    Ok(Reply::Release { id }) => format!("window.dispatchEvent(new CustomEvent('tr:win-release',{{detail:{id}}}))"),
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
        tauri::WindowEvent::Focused(false) => {
            stop(0);
            let _ = window.eval("window.dispatchEvent(new Event('tr:win-blur'))");
        }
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
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::{
            VK_A, VK_F4, VK_K, VK_LCONTROL, VK_LMENU, VK_LWIN, VK_RCONTROL, VK_RETURN, VK_RMENU,
            VK_RWIN, VK_SPACE, VK_TAB,
        },
        WindowsAndMessaging::PM_REMOVE,
    };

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

    fn start() {
        // Only the test thread's private message queue; no hook or system input.
        let mut msg = MSG::default();
        unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_NOREMOVE) };
        FOCUS_ID.set(42);
        KEYS.with_borrow_mut(HashMap::clear);
    }

    fn edge(vk: u16, scan: u32, flags: u32) -> bool {
        intercept(&KBDLLHOOKSTRUCT {
            vkCode: vk.into(),
            scanCode: scan,
            flags,
            ..Default::default()
        })
    }

    fn drain() -> Vec<String> {
        let mut msg = MSG::default();
        let mut events = Vec::new();
        while unsafe { PeekMessageW(&mut msg, ptr::null_mut(), KEY_EDGE, RELEASE, PM_REMOVE) } != 0
        {
            assert_eq!(msg.wParam, 42);
            if msg.message == RELEASE {
                events.push("release".into());
            } else {
                let code = dom_code((msg.lParam >> 2) as u32).unwrap();
                let action = match msg.lParam & 3 {
                    0 => "up",
                    1 => "down",
                    3 => "repeat",
                    _ => panic!(),
                };
                events.push(format!("{code}:{action}"));
            }
        }
        events
    }

    #[test]
    fn captures_plain_keys_and_chords_in_physical_order_without_os_modifier_flags() {
        start();
        for (vk, scan, flags, name) in [
            (VK_LCONTROL, 0x1d, 0, "ControlLeft"),
            (VK_LMENU, 0x38, 0, "AltLeft"),
            (VK_RCONTROL, 0x1d, LLKHF_EXTENDED, "ControlRight"),
            (VK_RMENU, 0x38, LLKHF_EXTENDED, "AltRight"),
            (VK_LWIN, 0x5b, LLKHF_EXTENDED, "MetaLeft"),
            (VK_RWIN, 0x5c, LLKHF_EXTENDED, "MetaRight"),
        ] {
            assert!(edge(vk, scan, flags));
            assert!(edge(VK_SPACE, 0x39, 0));
            assert!(edge(vk, scan, flags | LLKHF_UP));
            assert!(edge(VK_SPACE, 0x39, LLKHF_UP));
            assert_eq!(
                drain().join(" "),
                format!("{name}:down Space:down {name}:up Space:up")
            );
        }
        for (vk, scan, flags, name) in [
            (VK_TAB, 0x0f, 0, "Tab"),
            (VK_A, 0x1e, 0, "KeyA"),
            (VK_F4, 0x3e, 0, "F4"),
            (VK_RETURN, 0x1c, LLKHF_EXTENDED, "NumpadEnter"),
            (VK_RETURN, 0x1c, 0, "Enter"),
            (VK_NUMLOCK, 0x45, 0, "NumLock"),
            (VK_PAUSE, 0x45, 0, "Pause"),
            (VK_SPACE, 0, 0, "Space"),
        ] {
            assert!(edge(vk, scan, flags));
            assert!(edge(vk, scan, flags));
            assert!(edge(vk, scan, flags | LLKHF_UP));
            assert_eq!(
                drain().join(" "),
                format!("{name}:down {name}:repeat {name}:up")
            );
        }
    }

    #[test]
    fn local_keys_finish_locally_and_unmappable_input_falls_back_to_the_viewer() {
        start();
        KEYS.with_borrow_mut(|keys| keys.insert(KeyCode::AltLeft, Key::AlreadyDown));
        assert!(!edge(VK_LMENU, 0x38, 0));
        assert!(!edge(VK_LMENU, 0x38, LLKHF_UP));
        assert!(!edge(VK_A, 0x1e, LLKHF_UP));
        assert!(!edge(VK_PACKET, 0x1e, 0));
        assert!(drain().is_empty());
        assert!(edge(VK_LMENU, 0x38, 0));
        assert!(edge(VK_TAB, 0x0f, 0));
        assert!(edge(VK_LMENU, 0x38, LLKHF_UP));
        assert!(edge(VK_TAB, 0x0f, LLKHF_UP));
        assert_eq!(
            drain(),
            ["AltLeft:down", "Tab:down", "AltLeft:up", "Tab:up"]
        );
    }

    #[test]
    fn emergency_chord_releases_once_and_consumes_held_keys_until_up() {
        start();
        let keys = [
            (VK_RCONTROL, 0x1d, LLKHF_EXTENDED),
            (VK_LMENU, 0x38, 0),
            (VK_RSHIFT, 0x36, 0),
            (VK_K, 0x25, 0),
        ];
        for (vk, scan, flags) in keys {
            assert!(edge(vk, scan, flags));
        }
        assert!(edge(VK_K, 0x25, 0));
        for (vk, scan, flags) in keys {
            assert!(edge(vk, scan, flags | LLKHF_UP));
        }
        assert_eq!(
            drain(),
            [
                "ControlRight:down",
                "AltLeft:down",
                "ShiftRight:down",
                "release"
            ]
        );
        assert!(edge(VK_K, 0x25, 0));
        assert!(edge(VK_K, 0x25, LLKHF_UP));
        assert_eq!(drain(), ["KeyK:down", "KeyK:up"]);
    }
}

use std::{fs, ptr::null_mut, sync::mpsc, thread, time::Duration};

use serde_json::json;
use windows_app::service::Service;
use windows_sys::Win32::{
    Foundation::HWND,
    System::{
        DataExchange::{
            CloseClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
        },
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        Ole::CF_UNICODETEXT,
    },
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, VK_CONTROL, VK_MENU},
        WindowsAndMessaging::{
            CreateWindowExW, DispatchMessageW, GetMessageW, GetWindowTextW, MSG, SendMessageW,
            WM_WTSSESSION_CHANGE, WS_OVERLAPPEDWINDOW, WS_VISIBLE, WTS_SESSION_LOCK,
            WTS_SESSION_UNLOCK,
        },
    },
};

use super::{
    AppProcess, Fixture, class, dpapi, keyboard,
    service_fixture::{
        self, RECEIVER_TOKEN, accept, accept_delivery, acceptor, send_authenticated_delivery,
    },
    support::wait_for,
    visible, wait_for_window,
};

const MODE: &str = "PIN_GLIDE_TRAY_SHORTCUT_TEST_MODE";
const ORIGIN: &str = "PIN_GLIDE_TRAY_SHORTCUT_TEST_ORIGIN";
const TEST: &str = "tray_shortcut::tray_shortcut_copies_with_another_process_focused";
const KEY: u8 = b'V';
const MODIFIERS: u32 = MOD_CONTROL | MOD_ALT;

#[test]
#[ignore = "requires an unlocked Windows desktop and copies a synthetic OTP"]
fn tray_shortcut_copies_with_another_process_focused() {
    match std::env::var(MODE).as_deref() {
        Ok("receiver") => {
            windows_app::set_next_test_code("482913");
            return windows_app::launch_with_connection(false, connect).unwrap();
        }
        Ok("foreground") => return foreground_app(),
        _ => {}
    }
    verify_shortcut(true);
    verify_shortcut(false);
}

fn verify_shortcut(revoke_before_exit: bool) {
    // SAFETY: use physical coordinates for the test windows.
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let fixture = Fixture::new();
    let (listener, origin) = service_fixture::listen_origin();
    seed(fixture.path());
    let (deliver, ready) = mpsc::channel();
    let (revoke, revoke_requested) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut socket = accept_delivery(accept(&acceptor(), &listener));
        ready.recv_timeout(Duration::from_secs(10)).unwrap();
        for (sequence, message_id) in [(1, "with-result"), (2, "without-result")] {
            send_authenticated_delivery(
                &mut socket,
                "pairing-1",
                "sender-1",
                &[7; 32],
                (message_id, sequence),
                json!({"type":"verification_message","smsText":"Synthetic SMS"}),
            );
            service_fixture::assert_receipt(&mut socket, "sender-1", message_id);
        }
        if revoke_before_exit {
            revoke_requested
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
            service_fixture::send_event(
                &mut socket,
                json!({"type":"device_revoked","version":2,"receiverId":"receiver-1"}),
            );
            service_fixture::assert_peer_left(&mut socket);
        } else {
            // Keep the connection open until the Receiver exits with its code still cached.
            revoke_requested
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
        }
    });
    let mut receiver = child("receiver", Some((fixture.path(), &origin)));
    let tray = wait_for_window(receiver.0.id(), |window| {
        class(window) == "BuddyLabsCo.PinGlide.Tray"
    });
    let other = child("foreground", None);
    let foreground = wait_for_window(other.0.id(), visible);
    keyboard::activate(foreground);

    // SAFETY: querying the sequence number does not open or modify the clipboard.
    let sequence = unsafe { GetClipboardSequenceNumber() };
    keyboard::press(foreground, &[VK_CONTROL, VK_MENU, KEY.into()]);
    wait_for_dispatch(&fixture, "None");
    // SAFETY: the empty-inbox hotkey must leave the sequence number unchanged.
    assert_eq!(unsafe { GetClipboardSequenceNumber() }, sequence);
    deliver.send(()).unwrap();
    let popup = wait_for_window(receiver.0.id(), is_sms);
    wait_for_window(receiver.0.id(), |window| window != popup && is_sms(window));
    wait_for(
        || super::find_window(receiver.0.id(), is_sms).is_none(),
        "every SMS popup must close",
    );
    assert!(
        !has_visible_window(receiver.0.id()),
        "receiver must be tray-only",
    );

    keyboard::activate(foreground);
    signal_session(tray, WTS_SESSION_LOCK);
    keyboard::press(foreground, &[VK_CONTROL, VK_MENU, KEY.into()]);
    wait_for_dispatch(&fixture, "None");
    // SAFETY: a simulated session lock must leave the clipboard untouched.
    assert_eq!(unsafe { GetClipboardSequenceNumber() }, sequence);
    signal_session(tray, WTS_SESSION_UNLOCK);

    let locked = Clipboard::open();
    keyboard::press(foreground, &[VK_CONTROL, VK_MENU, KEY.into()]);
    wait_for_dispatch(&fixture, "Some(Busy)");
    drop(locked);
    // SAFETY: a failed clipboard write must leave the previous value in place.
    assert_eq!(unsafe { GetClipboardSequenceNumber() }, sequence);
    keyboard::press(foreground, &[VK_CONTROL, VK_MENU, KEY.into()]);
    wait_for(
        // SAFETY: observe the sequence without competing with the receiver for the clipboard.
        || unsafe { GetClipboardSequenceNumber() != sequence },
        "Windows did not deliver the global shortcut",
    );
    wait_for_dispatch(&fixture, "Some(Written)");
    assert_eq!(clipboard_text().as_deref(), Some("482913"));
    assert_eq!(keyboard::foreground(), foreground);
    assert!(!has_visible_window(receiver.0.id()));

    // SAFETY: Query the sequence without opening or modifying the clipboard.
    let copied_sequence = unsafe { GetClipboardSequenceNumber() };
    if revoke_before_exit {
        revoke.send(()).unwrap();
        server.join().unwrap();
        keyboard::press(foreground, &[VK_CONTROL, VK_MENU, KEY.into()]);
        wait_for_dispatch(&fixture, "None");
        assert_eq!(clipboard_text().as_deref(), Some("482913"));
        // SAFETY: Revocation must leave the existing clipboard entry alone.
        assert_eq!(unsafe { GetClipboardSequenceNumber() }, copied_sequence);
        super::settings_ai::exit_from_tray(&mut receiver);
    } else {
        super::settings_ai::exit_from_tray(&mut receiver);
        revoke.send(()).unwrap();
        server.join().unwrap();
    }
    assert_eq!(clipboard_text().as_deref(), Some("482913"));
    // SAFETY: Exit must leave the existing clipboard entry alone.
    assert_eq!(unsafe { GetClipboardSequenceNumber() }, copied_sequence);
}

fn signal_session(tray: HWND, event: u32) {
    // SAFETY: the tray belongs to the live fixture process and the message contains no pointers.
    unsafe { SendMessageW(tray, WM_WTSSESSION_CHANGE, event as usize, 0) };
}

fn wait_for_dispatch(fixture: &Fixture, expected: &str) {
    let path = fixture.path().join("shortcut-dispatch");
    wait_for(
        || fs::read_to_string(&path).is_ok_and(|outcome| outcome == expected),
        expected,
    );
    fs::remove_file(path).unwrap();
}

fn seed(path: &std::path::Path) {
    fs::write(
        path.join("settings.json"),
        json!({
            "version":3, "language":"english", "popup_duration_seconds":2,
            "shortcut":{"key":KEY, "modifiers":MODIFIERS}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(path.join("registration.json"), json!({
        "version":4, "receiver_id":"receiver-1",
        "protected_receiver_token":dpapi::protect(RECEIVER_TOKEN.as_bytes()),
        "active_pairings":{"pairing-1":{
            "sender_id":"sender-1", "protected_key":dpapi::protect(&[7;32]), "name":"Synthetic Sender"
        }}
    }).to_string()).unwrap();
}

fn child(mode: &str, service: Option<(&std::path::Path, &str)>) -> AppProcess {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args([TEST, "--ignored", "--exact"]).env(MODE, mode);
    if let Some((path, origin)) = service {
        command
            .env("PINGLIDE_TEST_DIRECTORY", path)
            .env(ORIGIN, origin);
    }
    AppProcess(command.spawn().unwrap())
}

fn connect() -> Option<Service> {
    Some(service_fixture::trusted_service(
        &std::env::var(ORIGIN).unwrap(),
    ))
}

fn foreground_app() {
    // SAFETY: STATIC is a built-in class, the strings are terminated, and the message buffer is writable.
    unsafe {
        let window = CreateWindowExW(
            0,
            windows_sys::w!("STATIC"),
            windows_sys::w!("Pin Glide keyboard fixture"),
            WS_VISIBLE | WS_OVERLAPPEDWINDOW,
            100,
            100,
            320,
            180,
            null_mut(),
            null_mut(),
            null_mut(),
            std::ptr::null(),
        );
        assert!(!window.is_null());
        let mut message = MSG::default();
        while GetMessageW(&raw mut message, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&message);
        }
    }
}

fn title(window: HWND) -> String {
    let mut text = [0; 96];
    // SAFETY: the output buffer is writable for its specified capacity.
    let count = unsafe { GetWindowTextW(window, text.as_mut_ptr(), text.len() as i32) };
    String::from_utf16_lossy(&text[..count as usize])
}

fn is_sms(window: HWND) -> bool {
    visible(window) && title(window) == "Pin Glide · New SMS"
}

fn has_visible_window(process: u32) -> bool {
    super::find_window(process, |window| {
        visible(window) && class(window) != "Winit Thread Event Target"
    })
    .is_some()
}

struct Clipboard;

impl Clipboard {
    fn open() -> Self {
        // SAFETY: the test thread closes the clipboard through Drop.
        wait_for(
            || unsafe { OpenClipboard(null_mut()) != 0 },
            "clipboard must open",
        );
        Self
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        // SAFETY: this guard owns an open clipboard on the test thread.
        unsafe { CloseClipboard() };
    }
}

fn clipboard_text() -> Option<String> {
    let _clipboard = Clipboard::open();
    // SAFETY: hold the clipboard open and keep its allocation locked during the bounded read.
    unsafe {
        let handle = GetClipboardData(u32::from(CF_UNICODETEXT));
        let text = GlobalLock(handle).cast::<u16>();
        if text.is_null() {
            return None;
        }
        let units = std::slice::from_raw_parts(text, GlobalSize(handle) / 2);
        let end = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        let value = String::from_utf16(&units[..end]).ok();
        GlobalUnlock(handle);
        value
    }
}

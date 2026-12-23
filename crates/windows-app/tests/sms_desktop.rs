#![cfg(windows)]

use std::{
    ptr,
    sync::{Mutex, mpsc},
    thread,
    time::Duration,
};

use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD};
use receiver_core::delivery::{Arrival, Envelope, Inbox, Sms};
use slint::{
    ComponentHandle, LogicalPosition, Window,
    platform::{Key, PointerEventButton, WindowEvent},
    winit_030::WinitWindowAccessor,
    winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow},
    System::{
        DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard},
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        Ole::CF_UNICODETEXT,
    },
    UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
    UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW,
    },
};

use windows_app::{SmsWindow, select_backend, set_animation_preference_override, ui::show_sms};

#[path = "support/sms.rs"]
mod sms;
use sms::{Sample, capture, check_body_only_scroll, check_popup, samples};

const SENDER_NAME: &str = "我的设备";
static CLIPBOARD: Mutex<()> = Mutex::new(());

#[test]
#[ignore = "requires an unlocked interactive Windows desktop"]
fn renders_stacks_and_dismisses_approved_sms_popups() {
    let _clipboard = CLIPBOARD.lock().unwrap();
    run_desktop(async {
        check_stack().await;
        for sample in samples() {
            check_sample(&sample).await;
        }
    });
}

#[test]
#[ignore = "requires an unlocked interactive Windows desktop and writes a synthetic OTP to the clipboard"]
fn copies_the_entire_code_from_its_own_popup() {
    // Winit permits one event loop per process.
    const CHILD: &str = "PIN_GLIDE_SMS_COPY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let _clipboard = CLIPBOARD.lock().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "copies_the_entire_code_from_its_own_popup",
                "--ignored",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    run_desktop(async {
        let long = samples()
            .into_iter()
            .find(|case| case.key == "sms-long-code")
            .unwrap();
        check_copy(&mut Inbox::default(), &long.sms, &long.otp).await;
    });
}

fn run_desktop(test: impl Future<Output = ()> + 'static) {
    // SAFETY: set DPI awareness before creating any window in this test process.
    let enabled =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    assert_ne!(enabled, 0);
    select_backend().unwrap();
    set_animation_preference_override(Some(false));
    slint::spawn_local(async move {
        test.await;
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

async fn check_stack() {
    let mut popups = Vec::new();
    for body in ["Oldest SMS", "Middle SMS\nSecond line", "Newest SMS"] {
        let popup = show_sms(
            Sms {
                body: body.into(),
                otp: String::new(),
            },
            SENDER_NAME.into(),
            true,
        )
        .await
        .unwrap()
        .unwrap();
        popups.push(popup);
    }
    let (oldest, work) = native_bounds(popups[0].window()).await;
    let (middle, _) = native_bounds(popups[1].window()).await;
    let (newest, _) = native_bounds(popups[2].window()).await;
    let scale = popups[0].window().scale_factor();
    let margin = (12.0 * scale).round() as i32;
    let gap = (8.0 * scale).round() as i32;
    assert_eq!(oldest.right, work.right - margin);
    assert_eq!(oldest.bottom, work.bottom - margin);
    assert_eq!(middle.bottom, oldest.top - gap);
    assert_eq!(newest.bottom, middle.top - gap);

    click(popups[1].window(), LogicalPosition::new(30.0, 65.0));
    assert!(!popups[1].window().is_visible());
    let (still_oldest, _) = native_bounds(popups[0].window()).await;
    let (moved_newest, _) = native_bounds(popups[2].window()).await;
    assert_eq!(still_oldest.top, oldest.top);
    assert_eq!(moved_newest.bottom, oldest.top - gap);
    for popup in [popups.first().unwrap(), popups.last().unwrap()] {
        click(popup.window(), LogicalPosition::new(30.0, 65.0));
        assert!(!popup.window().is_visible());
    }
}

async fn native_handle(window: &Window) -> HWND {
    let native = window.winit_window().await.unwrap();
    let RawWindowHandle::Win32(handle) = native.window_handle().unwrap().as_raw() else {
        panic!("expected a native Windows popup");
    };
    handle.hwnd.get() as HWND
}

async fn native_bounds(window: &Window) -> (RECT, RECT) {
    let hwnd = native_handle(window).await;
    let mut bounds = RECT::default();
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: the window keeps its handle live and both output buffers are writable.
    unsafe {
        assert_ne!(GetWindowRect(hwnd, &raw mut bounds), 0);
        let display = MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY);
        assert_ne!(GetMonitorInfoW(display, &raw mut monitor), 0);
    }
    (bounds, monitor.rcWork)
}

async fn check_sample(sample: &Sample) {
    let Sample { key, sms, otp } = sample;
    let height = match key.as_str() {
        "sms-no-otp" => 132,
        "sms-long" => 240,
        _ => 176,
    };
    let message = Sms {
        body: sms.clone(),
        otp: otp.clone(),
    };
    let popup = show_sms(message, SENDER_NAME.into(), true)
        .await
        .unwrap()
        .unwrap();
    let window = popup.window();
    check_shell_behavior(window).await;
    check_popup(window, key, height);
    match key.as_str() {
        "sms-otp" => {
            check_control_states(window);
            click(window, LogicalPosition::new(30.0, 95.0));
        }
        "sms-long" => {
            check_body_only_scroll(window, 94.0, "sms-long-body-scrolled");
            click(window, LogicalPosition::new(30.0, 95.0));
        }
        "sms-long-code" => dismiss_with_clipboard_busy(window),
        "sms-no-otp" => check_sender_hover(&popup),
        _ => click(window, LogicalPosition::new(30.0, 95.0)),
    }
    assert!(!window.is_visible());
    assert!(popup.get_sms().is_empty());
}

fn check_sender_hover(popup: &SmsWindow) {
    let window = popup.window();
    let position = LogicalPosition::new(310.0, 110.0);
    let hover = || {
        slint::platform::update_timers_and_animations();
        window.dispatch_event(WindowEvent::PointerMoved { position });
        thread::sleep(Duration::from_millis(750));
        slint::platform::update_timers_and_animations();
        window.take_snapshot().unwrap()
    };
    let prefix = "设备组".repeat(13);
    popup.set_sender_name(format!("{prefix}甲").into());
    let elided = window.take_snapshot().unwrap();
    let scale = window.scale_factor();
    let pixel = |value: f32| (value * scale).round() as usize;
    let tooltip_differs = |left: &[slint::Rgba8Pixel], right: &[slint::Rgba8Pixel]| {
        (pixel(50.0)..pixel(98.0)).any(|y| {
            let row = y * elided.width() as usize;
            let region = row + pixel(20.0)..row + pixel(360.0);
            left[region.clone()] != right[region]
        })
    };
    let first = hover();
    assert!(
        tooltip_differs(first.as_slice(), elided.as_slice()),
        "missing first Sender tooltip"
    );
    capture(window, "sms-sender-hover");
    window.dispatch_event(WindowEvent::PointerExited);
    popup.set_sender_name(format!("{prefix}乙").into());
    assert!(window.take_snapshot().unwrap().as_slice() == elided.as_slice());
    let second = hover();
    assert!(
        tooltip_differs(second.as_slice(), elided.as_slice()),
        "missing second Sender tooltip"
    );
    assert!(
        tooltip_differs(second.as_slice(), first.as_slice()),
        "the 40th character is hidden"
    );
    click(window, position);
}

fn deliver(inbox: &mut Inbox, body: &str, otp: &str) -> Sms {
    let key = [7; 32];
    let mut nonce = [0; 12];
    getrandom::fill(&mut nonce).unwrap();
    let plaintext = serde_json::json!({
        "type": "verification_message", "smsText": body,
        "receivedAt": if otp == "582913" { "2100-01-01T00:00:00Z" } else { "2000-01-01T00:00:00Z" },
    })
    .to_string();
    let ciphertext = Aes256Gcm::new((&key).into())
        .encrypt(&Nonce::from(nonce), plaintext.as_bytes())
        .unwrap();
    let original = inbox
        .receive(
            Arrival::capture(Some(0)),
            Envelope {
                pairing_id: "pairing",
                crypto_version: 1,
                nonce: &STANDARD.encode(nonce),
                ciphertext: &STANDARD.encode(ciphertext),
            },
            |_| Some(zeroize::Zeroizing::new(key)),
        )
        .unwrap();
    inbox.record_code(&original, otp);
    Sms {
        body: original.body,
        otp: otp.to_owned(),
    }
}

async fn check_shell_behavior(window: &slint::Window) {
    let native = window.winit_window().await.unwrap();
    let RawWindowHandle::Win32(handle) = native.window_handle().unwrap().as_raw() else {
        panic!("expected a native Windows popup");
    };
    let hwnd = handle.hwnd.get() as HWND;
    // SAFETY: the native window keeps the HWND valid throughout these queries.
    let (style, foreground) =
        unsafe { (GetWindowLongPtrW(hwnd, GWL_EXSTYLE), GetForegroundWindow()) };
    let required = (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW) as isize;
    assert_eq!(style & required, required);
    assert_ne!(hwnd, foreground);
}

fn dismiss_with_clipboard_busy(window: &slint::Window) {
    let (ready, locked) = mpsc::channel();
    let (release, finished) = mpsc::channel();
    let owner = thread::spawn(move || {
        // SAFETY: this thread opens and closes the clipboard without changing its contents.
        unsafe {
            let opened = OpenClipboard(ptr::null_mut()) != 0;
            ready.send(opened).unwrap();
            if opened {
                let _ = finished.recv();
                CloseClipboard();
            }
        }
    });
    assert!(locked.recv().unwrap());
    click(window, LogicalPosition::new(318.0, 60.0));
    release.send(()).unwrap();
    owner.join().unwrap();
}

async fn check_copy(inbox: &mut Inbox, sms: &str, long_code: &str) {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).unwrap();
    let expected = format!("{long_code}-{}", STANDARD.encode(nonce));
    let message = deliver(inbox, sms, &expected);
    let popup = show_sms(message, SENDER_NAME.into(), true)
        .await
        .unwrap()
        .unwrap();
    let window = popup.window();
    deliver(inbox, "New SMS", "582913");
    assert_eq!(inbox.latest(), Some("582913"));
    click(window, LogicalPosition::new(318.0, 60.0));
    assert_eq!(clipboard_text(), expected);
    assert_eq!(inbox.latest(), Some("582913"));
    assert!(!window.is_visible());
}

fn clipboard_text() -> String {
    // SAFETY: keep the clipboard open and the handle locked throughout the bounded read.
    unsafe {
        assert_ne!(OpenClipboard(ptr::null_mut()), 0);
        let handle = GetClipboardData(u32::from(CF_UNICODETEXT));
        let text = GlobalLock(handle).cast::<u16>();
        let result = if text.is_null() {
            None
        } else {
            let units = std::slice::from_raw_parts(text, GlobalSize(handle) / size_of::<u16>());
            let value = units
                .iter()
                .position(|&unit| unit == 0)
                .and_then(|end| String::from_utf16(&units[..end]).ok());
            GlobalUnlock(handle);
            value
        };
        CloseClipboard();
        result.expect("the clipboard contains Unicode text")
    }
}

fn check_control_states(window: &Window) {
    let label_pixels = || {
        let frame = window.take_snapshot().unwrap();
        let pixel = |value: f32| (value * window.scale_factor()).round() as usize;
        frame
            .as_slice()
            .chunks_exact(frame.width() as usize)
            .take(pixel(82.0))
            .skip(pixel(54.0))
            .flat_map(|row| &row[pixel(264.0)..pixel(360.0)])
            .filter(|color| color.g < 128)
            .count()
    };
    let hover = LogicalPosition::new(270.0, 60.0);
    assert_eq!(pixel_at(window, hover), [255, 255, 255]);
    let resting = label_pixels();
    assert!(resting > 0);
    window.dispatch_event(WindowEvent::PointerMoved { position: hover });
    assert_eq!(pixel_at(window, hover), [237, 245, 241]);
    assert!(
        label_pixels() >= resting * 9 / 10,
        "hover obscured the Copy code label"
    );
    capture(window, "sms-copy-hover");
    window.dispatch_event(WindowEvent::PointerExited);
    assert_eq!(pixel_at(window, hover), [255, 255, 255]);

    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let button_edge = LogicalPosition::new(318.0, 51.0);
    let body_edge = LogicalPosition::new(200.0, 95.0);
    let mut focused_button = false;
    let mut focused_body = false;
    for _ in 0..2 {
        press(window, Key::Tab);
        if pixel_at(window, button_edge) == [76, 128, 116] {
            focused_button = true;
            capture(window, "sms-copy-focus");
        } else {
            assert_eq!(pixel_at(window, body_edge), [76, 128, 116]);
            focused_body = true;
            capture(window, "sms-body-focus");
        }
    }
    assert!(focused_button && focused_body);
    window.dispatch_event(WindowEvent::WindowActiveChanged(false));
}

fn press(window: &Window, key: Key) {
    let text: slint::SharedString = key.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

fn pixel_at(window: &Window, position: LogicalPosition) -> [u8; 3] {
    let frame = window.take_snapshot().unwrap();
    let point = position.to_physical(window.scale_factor());
    let pixel = &frame.as_slice()[(point.y as u32 * frame.width() + point.x as u32) as usize];
    [pixel.r, pixel.g, pixel.b]
}

fn click(window: &slint::Window, position: LogicalPosition) {
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
}

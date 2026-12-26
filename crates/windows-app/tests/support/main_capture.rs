use std::{
    fs,
    path::Path,
    ptr,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde_json::json;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM},
    UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible},
};

#[path = "desktop_pixels.rs"]
mod desktop_pixels;

#[allow(
    unused_imports,
    reason = "Settings desktop tests use the raw pixel helpers"
)]
pub(super) use desktop_pixels::{capture_bgra, rgb};
pub(super) use desktop_pixels::{capture_rgb, write_ppm};

const WIDTH: i32 = 400;
const HEIGHT: i32 = 576;

pub(super) fn seed_sender_names(path: &Path, duplicate: bool, hidden: bool) {
    let names = if duplicate {
        json!({
            "previous": {"sender_id": "previous", "protected_key": [], "name": "我的设备"}
        })
    } else if hidden {
        json!({
            "previous": {"sender_id": "previous", "protected_key": [], "name": "未命名设备"},
            "spare": {"sender_id": "spare", "protected_key": [], "name": "未命名设备-2"}
        })
    } else {
        return;
    };
    fs::write(
        path,
        json!({
            "version": 4,
            "receiver_id": "receiver-1",
            "active_pairings": names
        })
        .to_string(),
    )
    .unwrap();
}

pub(super) fn main_window() -> Option<HWND> {
    fixture_window(WIDTH, HEIGHT)
}

pub(super) fn fixture_window(width: i32, height: i32) -> Option<HWND> {
    let mut search = (width, height, ptr::null_mut::<std::ffi::c_void>());
    // SAFETY: the search pointer is valid for the synchronous enumeration.
    unsafe {
        EnumWindows(Some(find_fixture_window), (&raw mut search) as LPARAM);
    }
    (!search.2.is_null()).then_some(search.2)
}

pub(super) fn move_pairing_window() -> Option<(HWND, (i32, i32))> {
    let window = fixture_window(440, 560)?;
    Some((window, move_window(window)))
}

pub(super) fn move_window(window: HWND) -> (i32, i32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
    };

    let (x, y) = window_origin(window);
    // SAFETY: reposition only the fixture's HWND on its Slint event-loop thread.
    let moved = unsafe {
        SetWindowPos(
            window,
            ptr::null_mut(),
            x + 37,
            y - 29,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
        )
    };
    assert_ne!(moved, 0);
    let moved = window_origin(window);
    assert_ne!(moved, (x, y));
    moved
}

pub(super) fn window_origin(window: HWND) -> (i32, i32) {
    use windows_sys::Win32::{Foundation::RECT, UI::WindowsAndMessaging::GetWindowRect};

    let mut bounds = RECT::default();
    // SAFETY: the fixture owns this live HWND and the output pointer is writable.
    assert_ne!(unsafe { GetWindowRect(window, &raw mut bounds) }, 0);
    (bounds.left, bounds.top)
}

pub(super) fn check_main(
    opened_at: Instant,
    label: &mut Option<mpsc::Receiver<bool>>,
    expected: &str,
    evidence: Option<&Path>,
    host: (HWND, (i32, i32)),
) {
    if let Some(label) = label {
        match label.try_recv() {
            Ok(found) => {
                assert!(found, "Main exposes the saved Sender label");
                slint::quit_event_loop().unwrap();
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(error) => panic!("{error}"),
        }
    } else if opened_at.elapsed() >= Duration::from_millis(250) {
        *label = Some(verify_main(expected, evidence, host));
    }
}

fn verify_main(
    expected: &str,
    evidence: Option<&Path>,
    host: (HWND, (i32, i32)),
) -> mpsc::Receiver<bool> {
    let main = main_window().expect("a visible 400 × 576 Main window");
    assert_eq!((main, window_origin(main)), host);
    if let Some(directory) = evidence {
        capture_main(main, &directory.join("main-ready.ppm"));
    }
    let expected = expected.to_owned();
    let handle = main as usize;
    let (send, result) = mpsc::channel();
    thread::spawn(move || {
        let found = accessible_name(handle, &expected).unwrap();
        send.send(found).unwrap();
    });
    result
}

pub(super) fn accessible_name(handle: usize, expected: &str) -> windows::core::Result<bool> {
    with_automation(|automation| Ok(named_element(automation, handle, expected, None)?.is_some()))
}

#[allow(dead_code)]
pub(super) fn accessible_description(handle: usize, label: &str) -> Option<String> {
    use windows::{Win32::UI::Accessibility::IUIAutomationElement6, core::Interface};

    with_automation(|automation| {
        let Some(element) = named_element(automation, handle, label, None)? else {
            return Ok(None);
        };
        let element: IUIAutomationElement6 = element.cast()?;
        // SAFETY: COM is initialized and the element belongs to the fixture.
        Ok(Some(
            unsafe { element.CurrentFullDescription()? }.to_string(),
        ))
    })
    .unwrap_or(None)
}

#[allow(dead_code)]
pub(super) fn live_region_is_polite(handle: usize, label: &str) -> bool {
    use windows::{
        Win32::UI::Accessibility::{IUIAutomationElement2, Polite},
        core::Interface,
    };

    with_automation(|automation| {
        let error = named_element(automation, handle, label, None)?.expect("visible error");
        let error: IUIAutomationElement2 = error.cast()?;
        // SAFETY: COM is initialized and the element belongs to the fixture.
        Ok(unsafe { error.CurrentLiveSetting()? == Polite })
    })
    .unwrap()
}

#[allow(dead_code)]
pub(super) fn keyboard_focusable(handle: usize, label: &str) -> bool {
    with_automation(|automation| {
        let element = named_element(automation, handle, label, None)?.expect("visible status");
        // SAFETY: COM is initialized and the element belongs to the fixture.
        Ok(unsafe { element.CurrentIsKeyboardFocusable()?.as_bool() })
    })
    .unwrap()
}

#[allow(dead_code)]
pub(super) fn toggle(window: usize, label: &str) {
    use windows::Win32::UI::Accessibility::{
        IUIAutomationTogglePattern, UIA_ButtonControlTypeId, UIA_TogglePatternId,
    };
    with_automation(|automation| {
        let element = named_element(automation, window, label, Some(UIA_ButtonControlTypeId))?
            .expect("visible startup switch");
        // SAFETY: the element is the fixture's live, accessible Switch.
        unsafe {
            element
                .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)?
                .Toggle()
        }
    })
    .unwrap();
}

#[allow(dead_code)]
pub(super) fn edit_value(window: usize, label: &str, value: Option<&str>) -> String {
    use windows::{
        Win32::UI::Accessibility::{
            IUIAutomationValuePattern, UIA_EditControlTypeId, UIA_ValuePatternId,
        },
        core::BSTR,
    };
    with_automation(|automation| {
        let element = named_element(automation, window, label, Some(UIA_EditControlTypeId))?
            .expect("visible input");
        // SAFETY: the live fixture element and its value pattern are used on the COM thread.
        unsafe {
            let input =
                element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)?;
            if let Some(value) = value {
                input.SetValue(&BSTR::from(value))?;
            }
            Ok(input.CurrentValue()?.to_string())
        }
    })
    .unwrap()
}

fn named_element(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    handle: usize,
    expected: &str,
    role: Option<windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID>,
) -> windows::core::Result<Option<windows::Win32::UI::Accessibility::IUIAutomationElement>> {
    use windows::Win32::{Foundation::HWND, UI::Accessibility::TreeScope_Descendants};
    // SAFETY: COM is initialized, and the handle identifies the fixture window.
    unsafe {
        let root = automation.ElementFromHandle(HWND(handle as *mut _))?;
        let children = root.FindAll(TreeScope_Descendants, &automation.CreateTrueCondition()?)?;
        for index in 0..children.Length()? {
            let element = children.GetElement(index)?;
            if (role.is_none() || Some(element.CurrentControlType()?) == role)
                && !element.CurrentIsOffscreen()?.as_bool()
                && element.CurrentName()? == expected
            {
                return Ok(Some(element));
            }
        }
        Ok(None)
    }
}

fn with_automation<T>(
    query: impl FnOnce(&windows::Win32::UI::Accessibility::IUIAutomation) -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    use windows::Win32::{
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::Accessibility::CUIAutomation,
    };
    // SAFETY: this fresh thread uses COM only between initialization and teardown.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let result = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
            .and_then(|automation| query(&automation));
        CoUninitialize();
        result
    }
}

unsafe extern "system" fn find_fixture_window(window: HWND, output: LPARAM) -> i32 {
    // SAFETY: this is the current enumeration entry and the caller supplies the search pointer.
    unsafe {
        let (width, height, matched) = &mut *(output as *mut (i32, i32, HWND));
        let mut process = 0;
        GetWindowThreadProcessId(window, &mut process);
        if process == std::process::id()
            && IsWindowVisible(window) != 0
            && super::window_size::client_size(window, *width, *height).is_some()
        {
            *matched = window;
            return 0;
        }
    }
    1
}

fn capture_main(window: HWND, path: &Path) {
    let size = super::window_size::client_size(window, WIDTH, HEIGHT).unwrap();
    capture_client(window, size, path);
}

pub(super) fn capture_client(window: HWND, (width, height): (i32, i32), path: &Path) {
    capture(window, (0, 0), (width, height), path);
}

pub(super) fn capture(
    window: HWND,
    (left, top): (i32, i32),
    (width, height): (i32, i32),
    path: &Path,
) {
    write_ppm(
        path,
        (width, height),
        &capture_rgb(window, (left, top), (width, height)),
    );
}

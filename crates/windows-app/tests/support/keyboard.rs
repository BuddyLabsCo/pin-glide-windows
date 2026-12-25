use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::ClientToScreen,
    System::Threading::{AttachThreadInput, GetCurrentThreadId},
    UI::{
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
            KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_LEFTDOWN,
            MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput, SetActiveWindow,
            VK_LBUTTON, VK_NEXT,
        },
        WindowsAndMessaging::{
            CallNextHookEx, GA_ROOT, GUITHREADINFO, GetAncestor, GetClientRect, GetCursorPos,
            GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, HC_ACTION, HHOOK,
            HTCAPTION, HWND_NOTOPMOST, HWND_TOPMOST, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE,
            PeekMessageW, SMTO_ABORTIFHUNG, SW_RESTORE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            SendMessageTimeoutW, SetCursorPos, SetForegroundWindow, SetWindowPos,
            SetWindowsHookExW, ShowWindow, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_NCHITTEST,
            WindowFromPoint,
        },
    },
};

const FIXTURE_INPUT: usize = 0x5047_5445;

pub(super) fn foreground() -> HWND {
    // SAFETY: Windows returns the active HWND without modifying it.
    unsafe { GetForegroundWindow() }
}

pub(super) fn activate(window: HWND) {
    // SAFETY: temporarily join the fixture's input queue to request activation of its own window.
    unsafe {
        let current = GetCurrentThreadId();
        let target = GetWindowThreadProcessId(window, std::ptr::null_mut());
        if foreground() != window
            && SetForegroundWindow(window) == 0
            && AttachThreadInput(current, target, 1) != 0
        {
            ShowWindow(window, SW_RESTORE);
            SetActiveWindow(window);
            SetForegroundWindow(window);
            AttachThreadInput(current, target, 0);
        }
    }
    if foreground() != window {
        click_window(window);
    }
    super::support::wait_for(
        || foreground() == window,
        "fixture did not get foreground focus",
    );
}

fn click_window(window: HWND) {
    const FLAGS: u32 = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
    // SAFETY: raise only the fixture window and inject a click only if it owns the hit point.
    let sent = unsafe {
        let mut previous = POINT::default();
        let mut bounds = RECT::default();
        assert_ne!(GetCursorPos(&raw mut previous), 0);
        assert_ne!(GetClientRect(window, &raw mut bounds), 0);
        let mut point = POINT {
            x: bounds.right / 2,
            y: 12 * GetDpiForWindow(window) as i32 / 96,
        };
        assert_ne!(ClientToScreen(window, &raw mut point), 0);
        assert_ne!(SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0, FLAGS), 0);
        let sent = if GetAncestor(WindowFromPoint(point), GA_ROOT) == window
            && SetCursorPos(point.x, point.y) != 0
        {
            let input = [MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP].map(|flags| mouse(flags, 0, 0));
            let sent = SendInput(
                input.len() as u32,
                input.as_ptr(),
                size_of::<INPUT>() as i32,
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
            SetCursorPos(previous.x, previous.y);
            sent
        } else {
            0
        };
        SetWindowPos(window, HWND_NOTOPMOST, 0, 0, 0, 0, FLAGS);
        sent
    };
    assert_eq!(sent, 2, "could not click the fixture window");
}

fn mouse(flags: u32, dx: i32, dy: i32) -> INPUT {
    let mut input = INPUT {
        r#type: INPUT_MOUSE,
        ..Default::default()
    };
    input.Anonymous.mi = MOUSEINPUT {
        dx,
        dy,
        dwFlags: flags,
        ..Default::default()
    };
    input
}

pub(super) fn drag_caption(window: HWND) -> (i32, i32) {
    use super::{main_capture::window_origin, support::wait_for};

    struct RestoreMouse {
        original: POINT,
        pressed: bool,
    }
    impl Drop for RestoreMouse {
        fn drop(&mut self) {
            // SAFETY: release only the press injected by this fixture, then restore the cursor.
            unsafe {
                if self.pressed {
                    SendInput(
                        1,
                        &mouse(MOUSEEVENTF_LEFTUP, 0, 0),
                        size_of::<INPUT>() as i32,
                    );
                }
                SetCursorPos(self.original.x, self.original.y);
            }
        }
    }

    activate(window);
    let origin = window_origin(window);
    let mut original = POINT::default();
    let mut bounds = RECT::default();
    // SAFETY: query the live foreground fixture and save the pointer before injecting input.
    let thread = unsafe {
        assert!(GetAsyncKeyState(i32::from(VK_LBUTTON)) >= 0);
        assert_ne!(GetCursorPos(&raw mut original), 0);
        assert_ne!(GetClientRect(window, &raw mut bounds), 0);
        GetWindowThreadProcessId(window, std::ptr::null_mut())
    };
    assert_ne!(thread, 0);
    let mut restore = RestoreMouse {
        original,
        pressed: false,
    };
    let mut point = POINT {
        x: bounds.right / 2,
        y: 0,
    };
    // SAFETY: the hit-test point and output refer to this fixture on the input desktop.
    unsafe {
        assert_ne!(ClientToScreen(window, &raw mut point), 0);
        point.y = i32::midpoint(origin.1, point.y);
        assert_eq!(WindowFromPoint(point), window);
        let packed = u32::from(point.x as u16) | (u32::from(point.y as u16) << 16);
        let mut hit = 0;
        assert_ne!(
            SendMessageTimeoutW(
                window,
                WM_NCHITTEST,
                0,
                packed as LPARAM,
                SMTO_ABORTIFHUNG,
                1_000,
                &raw mut hit
            ),
            0
        );
        assert_eq!(hit, HTCAPTION as usize);
        assert_ne!(SetCursorPos(point.x, point.y), 0);
        let mut positioned = POINT::default();
        assert_ne!(GetCursorPos(&raw mut positioned), 0);
        assert_eq!((positioned.x, positioned.y), (point.x, point.y));
        assert_eq!(foreground(), window);
    }
    let send = |flags, dx, dy| {
        // SAFETY: SendInput copies the initialized mouse record synchronously.
        let sent = unsafe { SendInput(1, &mouse(flags, dx, dy), size_of::<INPUT>() as i32) };
        assert_eq!(sent, 1, "could not inject fixture mouse input");
    };
    let gui = || {
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: query the fixture's GUI thread into a writable, sized record.
        let read = unsafe { GetGUIThreadInfo(thread, &raw mut info) };
        assert_ne!(read, 0);
        info
    };
    send(MOUSEEVENTF_LEFTDOWN, 0, 0);
    restore.pressed = true;
    wait_for(
        || gui().hwndCapture == window,
        "the caption must capture the mouse",
    );
    send(MOUSEEVENTF_MOVE, 20, 20);
    wait_for(
        || gui().hwndMoveSize == window,
        "the fixture must enter the native move loop",
    );
    send(MOUSEEVENTF_MOVE, 20, 20);
    send(MOUSEEVENTF_LEFTUP, 0, 0);
    restore.pressed = false;
    wait_for(
        || gui().hwndMoveSize != window,
        "releasing the mouse must end the move",
    );
    let moved = window_origin(window);
    assert_ne!(moved, origin, "dragging the caption must move the fixture");
    moved
}

pub(super) fn press(window: HWND, keys: &[u16]) {
    send(window, chord(keys));
}

pub(super) fn with_pointer_at(window: HWND, x: i32, y: i32, action: impl FnOnce()) {
    struct RestorePointer(POINT);
    impl Drop for RestorePointer {
        fn drop(&mut self) {
            // SAFETY: restore the captured screen position after the fixture interaction.
            unsafe { SetCursorPos(self.0.x, self.0.y) };
        }
    }

    assert_eq!(foreground(), window);
    let dpi = super::window_size::logical_dpi(window);
    let mut point = POINT {
        x: x * dpi / 96,
        y: y * dpi / 96,
    };
    let mut original = POINT::default();
    // SAFETY: both points are writable and the target is checked against the fixture window.
    unsafe {
        assert_ne!(GetCursorPos(&raw mut original), 0);
        assert_ne!(ClientToScreen(window, &raw mut point), 0);
        assert_eq!(GetAncestor(WindowFromPoint(point), GA_ROOT), window);
    }
    let _restore = RestorePointer(original);
    // SAFETY: the screen point belongs to the foreground fixture.
    unsafe { assert_ne!(SetCursorPos(point.x, point.y), 0) };
    action();
}

#[allow(dead_code)]
pub(super) fn type_text(window: HWND, text: &str) {
    send(
        window,
        text.encode_utf16().flat_map(|unit| {
            [
                (unit, KEYEVENTF_UNICODE),
                (unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
            ]
        }),
    );
}

fn chord(keys: &[u16]) -> impl Iterator<Item = (u16, u32)> + '_ {
    keys.iter()
        .map(|&key| (key, 0))
        .chain(keys.iter().rev().map(|&key| (key, KEYEVENTF_KEYUP)))
}

fn send(window: HWND, events: impl IntoIterator<Item = (u16, u32)>) {
    assert_eq!(
        foreground(),
        window,
        "send input only to the foreground fixture"
    );
    let input: Vec<_> = events
        .into_iter()
        .map(|(key, flags)| {
            let unicode = flags & KEYEVENTF_UNICODE != 0;
            let mut input = INPUT {
                r#type: INPUT_KEYBOARD,
                ..Default::default()
            };
            input.Anonymous.ki = KEYBDINPUT {
                wVk: if unicode { 0 } else { key },
                wScan: if unicode { key } else { 0 },
                dwExtraInfo: FIXTURE_INPUT,
                dwFlags: flags
                    | if !unicode && key == VK_NEXT {
                        KEYEVENTF_EXTENDEDKEY
                    } else {
                        0
                    },
                ..Default::default()
            };
            input
        })
        .collect();
    // SAFETY: the array is initialized and kept live throughout SendInput.
    let sent = unsafe {
        SendInput(
            input.len() as u32,
            input.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    };
    assert_eq!(
        sent as usize,
        input.len(),
        "could not insert Windows keyboard input"
    );
}

pub(super) fn press_captured(window: HWND, keys: &[u16]) {
    let events: Vec<_> = chord(keys).collect();
    send_captured(window, &events);
}

pub(super) fn send_captured(window: HWND, events: &[(u16, u32)]) {
    use std::cell::Cell;
    thread_local! { static COUNT: Cell<usize> = const { Cell::new(0) }; }

    struct InputObserver(HHOOK);

    impl Drop for InputObserver {
        fn drop(&mut self) {
            // SAFETY: this scope owns the observer hook on the current thread.
            unsafe { UnhookWindowsHookEx(self.0) };
        }
    }

    unsafe extern "system" fn key(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
        // SAFETY: forward the unchanged event to the application's capture hook.
        let result = unsafe { CallNextHookEx(std::ptr::null_mut(), code, message, data) };
        // SAFETY: HC_ACTION supplies a live keyboard event.
        if unsafe {
            code == HC_ACTION as i32
                && (*(data as *const KBDLLHOOKSTRUCT)).dwExtraInfo == FIXTURE_INPUT
        } {
            COUNT.set(COUNT.get() + 1);
        }
        result
    }

    COUNT.set(0);
    // SAFETY: the callback stays live until the scoped observer is unhooked.
    let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(key), std::ptr::null_mut(), 0) };
    assert!(!hook.is_null());
    let _observer = InputObserver(hook);
    send(window, events.iter().copied());
    super::support::wait_for(
        || {
            let mut message = MSG::default();
            // SAFETY: pump sent hook callbacks without dispatching unrelated posted messages.
            unsafe { PeekMessageW(&raw mut message, std::ptr::null_mut(), 0, 0, PM_NOREMOVE) };
            COUNT.get() >= events.len()
        },
        "the keyboard hook must receive the injected key presses and releases",
    );
}

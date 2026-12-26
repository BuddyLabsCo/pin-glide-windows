use std::{cell::RefCell, time::Duration};

use slint::ComponentHandle;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::GetWindowRgnBox,
    UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GWL_STYLE, GetForegroundWindow, GetWindowLongPtrW, HTCLIENT, MA_NOACTIVATE,
            PostMessageW, SendMessageW, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
            WM_MOUSEMOVE, WM_SIZE, WS_CAPTION,
        },
    },
};

use super::{SmsWindow, bounds, handle, platform, popup_count, until};

thread_local! {
    static RESIZES: RefCell<Vec<(i32, i32, u32)>> = const { RefCell::new(Vec::new()) };
}

fn frame(hwnd: HWND, rect: RECT) -> (i32, i32, u32) {
    let mut region = RECT::default();
    // SAFETY: the fixture owns the live HWND and the region bounds are writable.
    unsafe {
        GetWindowRgnBox(hwnd, &raw mut region);
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        (rect.bottom, rect.top + region.bottom, style & WS_CAPTION)
    }
}

pub(super) fn assert_frame(popup: &SmsWindow) {
    let rect = bounds(popup);
    assert_eq!(frame(handle(popup), rect), (rect.bottom, rect.bottom, 0));
}

unsafe extern "system" fn observe(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if message == WM_SIZE
        && let Ok(rect) = platform::window_bounds(hwnd)
    {
        RESIZES.with_borrow_mut(|frames| frames.push(frame(hwnd, rect)));
    }
    // SAFETY: forward the unmodified message on the owning thread.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

pub(super) async fn check_reveal(popup: &SmsWindow) {
    let full = bounds(popup);
    popup.set_row_progress(0.0);
    until(Duration::from_secs(2), || bounds(popup).top > full.top).await;
    let hwnd = handle(popup);
    // SAFETY: the fixture keeps this HWND and the observer alive throughout the resize.
    unsafe { assert_ne!(SetWindowSubclass(hwnd, Some(observe), 1, 0), 0) };
    for progress in [0.25, 0.5, 1.0] {
        popup.set_row_progress(progress);
        until(Duration::from_secs(2), || {
            RESIZES.with_borrow(|frames| !frames.is_empty())
        })
        .await;
        for observed in RESIZES.take() {
            assert_eq!(observed, (full.bottom, full.bottom, 0));
        }
    }
    // SAFETY: the observer is installed on this live HWND on the current thread.
    unsafe { assert_ne!(RemoveWindowSubclass(hwnd, Some(observe), 1), 0) };
}

pub(super) async fn click_to_dismiss(popup: &SmsWindow) {
    let hwnd = handle(popup);
    let count = popup_count();
    let scale = popup.window().scale_factor();
    let point = (30.0 * scale) as isize | ((65.0 * scale) as isize) << 16;
    // SAFETY: post a body click only to the fixture's live popup.
    let foreground = unsafe {
        let foreground = GetForegroundWindow();
        assert_ne!(PostMessageW(hwnd, WM_MOUSEMOVE, 0, point), 0);
        let hit = ((WM_LBUTTONDOWN as isize) << 16) | HTCLIENT as isize;
        assert_eq!(
            SendMessageW(hwnd, WM_MOUSEACTIVATE, hwnd as WPARAM, hit),
            MA_NOACTIVATE as LRESULT
        );
        assert_ne!(PostMessageW(hwnd, WM_LBUTTONDOWN, 1, point), 0);
        assert_ne!(PostMessageW(hwnd, WM_LBUTTONUP, 0, point), 0);
        foreground
    };
    until(Duration::from_secs(2), || popup_count() == count - 1).await;
    // SAFETY: the query has no preconditions.
    assert_eq!(unsafe { GetForegroundWindow() }, foreground);
    assert_frame(popup);
}

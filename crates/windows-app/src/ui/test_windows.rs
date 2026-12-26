use std::time::Duration;

#[cfg(debug_assertions)]
use slint::ComponentHandle;

#[cfg(debug_assertions)]
use super::{HOST, ReceiverPage, ReceiverWindow, page_visible};

#[cfg(debug_assertions)]
pub(crate) fn visible_main() -> Option<ReceiverWindow> {
    HOST.with_borrow(|host| {
        let window = host.as_ref()?;
        page_visible(window, ReceiverPage::Devices).then(|| window.clone_strong())
    })
}

pub(super) async fn pause(millis: u64) {
    let (send, receive) = tokio::sync::oneshot::channel();
    slint::Timer::single_shot(Duration::from_millis(millis), move || {
        let _ = send.send(());
    });
    receive.await.unwrap();
}

#[cfg(debug_assertions)]
pub(super) fn display_scale_override() -> Option<f32> {
    std::env::var("PINGLIDE_TEST_DISPLAY_SCALE")
        .ok()
        .map(|value| value.parse().unwrap())
}

pub(super) fn simulate_dpi(window: &slint::Window, scale: f32) {
    use crate::platform::window_geometry::{window_bounds, with_hwnd};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_DPICHANGED};

    let ratio = scale / window.scale_factor();
    with_hwnd(window, |hwnd| {
        let mut suggested = window_bounds(hwnd).unwrap();
        let width = suggested.right - suggested.left;
        let height = suggested.bottom - suggested.top;
        suggested.right = suggested.left + (width as f32 * ratio).round() as i32;
        suggested.bottom = suggested.top + (height as f32 * ratio).round() as i32;
        let dpi = (96.0 * scale) as usize;
        // SAFETY: the fixture owns the HWND and the suggested rectangle lives through dispatch.
        unsafe {
            SendMessageW(
                hwnd,
                WM_DPICHANGED,
                dpi | (dpi << 16),
                (&raw const suggested) as isize,
            )
        };
    })
    .unwrap();
}

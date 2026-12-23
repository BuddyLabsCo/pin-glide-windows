use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::GetClientRect},
};

pub fn client_size(window: HWND, width: i32, height: i32) -> Option<(i32, i32)> {
    let mut rect = RECT::default();
    // SAFETY: callers obtain a live HWND from Windows, and rect is writable.
    let dpi = unsafe {
        if GetClientRect(window, &raw mut rect) == 0 {
            return None;
        }
        logical_dpi(window)
    };
    let physical = ((width * dpi + 48) / 96, (height * dpi + 48) / 96);
    (dpi != 0 && (rect.right, rect.bottom) == physical).then_some(physical)
}

pub fn logical_dpi(window: HWND) -> i32 {
    // Slint's test-process scale override changes its logical pixels independently of the monitor.
    if let Some(scale) = std::env::var("SLINT_SCALE_FACTOR")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|value| value.is_finite() && *value > 0.)
    {
        return (scale * 96.0).round() as i32;
    }
    // SAFETY: callers use a live fixture HWND.
    unsafe { GetDpiForWindow(window) as i32 }
}

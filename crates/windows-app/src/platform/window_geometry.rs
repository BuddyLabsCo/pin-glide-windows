use std::{io, ptr};

use slint::{
    Window,
    winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    },
};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow},
    UI::WindowsAndMessaging::{
        GetClientRect, GetWindowRect, SWP_NOACTIVATE, SWP_NOSENDCHANGING, SWP_NOZORDER,
        SetWindowPos,
    },
};

pub(crate) fn with_hwnd<T>(window: &Window, action: impl FnOnce(HWND) -> T) -> Option<T> {
    window.with_winit_window(|native| {
        let RawWindowHandle::Win32(handle) = native.window_handle().ok()?.as_raw() else {
            return None;
        };
        (native.is_minimized() != Some(true)).then(|| action(handle.hwnd.get() as HWND))
    })?
}

pub(crate) fn work_area(hwnd: HWND, fallback: u32) -> io::Result<RECT> {
    // SAFETY: callers keep the window alive while Windows finds its monitor.
    let display = unsafe { MonitorFromWindow(hwnd, fallback) };
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: monitor is a writable MONITORINFO with cbSize initialized.
    unsafe { super::win32_result(GetMonitorInfoW(display, &raw mut monitor))? };
    Ok(monitor.rcWork)
}

pub(crate) fn resize_target(window: &Window, width: f32, height: f32) -> Option<(RECT, RECT)> {
    let scale = window.scale_factor();
    with_hwnd(window, |hwnd| {
        let bounds = window_bounds(hwnd).ok()?;
        let mut client = RECT::default();
        // SAFETY: the HWND is live and the output rectangle is writable.
        unsafe { super::win32_result(GetClientRect(hwnd, &raw mut client)).ok()? };
        let width = (width * scale).round() as i32 + bounds.right - bounds.left - client.right;
        let height = (height * scale).round() as i32 + bounds.bottom - bounds.top - client.bottom;
        let work = work_area(hwnd, MONITOR_DEFAULTTONEAREST).ok();
        Some((bounds, fit(bounds, width, height, work)))
    })?
}

pub(crate) fn window_bounds(hwnd: HWND) -> io::Result<RECT> {
    let mut bounds = RECT::default();
    // SAFETY: callers keep the HWND live and bounds is writable.
    unsafe { super::win32_result(GetWindowRect(hwnd, &raw mut bounds))? };
    Ok(bounds)
}

fn fit(bounds: RECT, width: i32, height: i32, work: Option<RECT>) -> RECT {
    let mut left = bounds.left;
    let mut top = bounds.top;
    if let Some(work) = work
        && width <= work.right - work.left
        && height <= work.bottom - work.top
    {
        left = left.clamp(work.left, work.right - width);
        top = top.clamp(work.top, work.bottom - height);
    }
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

pub(crate) fn place(window: &Window, bounds: RECT) -> bool {
    with_hwnd(window, |hwnd| {
        // SAFETY: the Slint window owns this live HWND. Bypass its fixed page constraints for intermediate frames.
        unsafe {
            SetWindowPos(
                hwnd,
                ptr::null_mut(),
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                SWP_NOACTIVATE | SWP_NOSENDCHANGING | SWP_NOZORDER,
            ) != 0
        }
    }) == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_within_a_secondary_work_area_with_a_left_taskbar() {
        // Simulated display left of the primary, with a 48 px taskbar on its left edge.
        let work = RECT {
            left: -1552,
            top: -100,
            right: 0,
            bottom: 800,
        };
        let near_taskbar = RECT {
            left: -1560,
            top: 410,
            right: -1140,
            bottom: 790,
        };
        let enlarged = fit(near_taskbar, 440, 560, Some(work));
        assert_eq!((enlarged.left, enlarged.top), (-1552, 240));
        assert_eq!((enlarged.right, enlarged.bottom), (-1112, 800));
        let smaller = fit(enlarged, 420, 392, Some(work));
        assert_eq!((smaller.left, smaller.top), (-1552, 240));
    }
}

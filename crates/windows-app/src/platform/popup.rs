use std::{cell::Cell, io, ptr};

use slint::{
    ComponentHandle, PhysicalPosition, PlatformError,
    winit_030::winit::{
        platform::windows::WindowAttributesExtWindows,
        raw_window_handle::{HasWindowHandle, RawWindowHandle},
        window::{Window, WindowAttributes, WindowLevel},
    },
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, SetLastError, WPARAM},
    Graphics::Gdi::{
        CreateRoundRectRgn, DeleteObject, GetWindowRgnBox, MONITOR_DEFAULTTOPRIMARY, SetWindowRgn,
    },
    System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK,
        WTS_SESSIONSTATE_UNLOCK, WTSActive, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW,
        WTSSessionInfoEx,
    },
    UI::{
        HiDpi::GetDpiForWindow,
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GWL_EXSTYLE, GWL_STYLE, GetWindowLongPtrW, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE,
            STYLESTRUCT, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
            SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, WINDOWPOS, WM_DPICHANGED,
            WM_MOUSEACTIVATE, WM_NCDESTROY, WM_SIZE, WM_STYLECHANGING, WM_WINDOWPOSCHANGED,
            WM_WINDOWPOSCHANGING, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_EX_TRANSPARENT, WS_OVERLAPPEDWINDOW, WS_POPUP,
        },
    },
};

#[cfg(test)]
type SessionQuery = fn() -> Option<bool>;

thread_local! {
    static CREATING_POPUP: Cell<bool> = const { Cell::new(false) };
    static RESIZE_QUEUED: Cell<bool> = const { Cell::new(false) };
    #[cfg(test)]
    pub(crate) static SESSION_QUERY_OVERRIDE: Cell<Option<SessionQuery>> = const { Cell::new(None) };
}

const POPUP_STYLES: u32 = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED;

pub(crate) fn new_popup() -> Result<crate::SmsWindow, PlatformError> {
    CREATING_POPUP.set(true);
    let popup = crate::SmsWindow::new().inspect(|popup| {
        popup.window();
    });
    CREATING_POPUP.set(false);
    popup
}

pub(crate) fn popup_attributes(attributes: WindowAttributes) -> WindowAttributes {
    if CREATING_POPUP.get() {
        attributes
            .with_active(false)
            .with_decorations(false)
            .with_skip_taskbar(true)
            .with_window_level(WindowLevel::AlwaysOnTop)
    } else {
        attributes
    }
}

pub(crate) fn prepare_popup(window: &Window) -> io::Result<HWND> {
    let handle = window.window_handle().map_err(io::Error::other)?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return Err(io::ErrorKind::Unsupported.into());
    };
    let hwnd = handle.hwnd.get() as HWND;
    // SAFETY: this thread owns the live HWND and the subclass holds no Rust data.
    unsafe {
        super::win32_result(SetWindowSubclass(hwnd, Some(popup_window_proc), 0, 0))?;
    }
    add_popup_style(hwnd, GWL_STYLE, WS_POPUP)?;
    add_popup_style(hwnd, GWL_EXSTYLE, POPUP_STYLES)?;
    // SAFETY: refresh the cached frame before the popup becomes visible.
    unsafe {
        super::win32_result(SetWindowPos(
            hwnd,
            ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
        ))?;
    }
    fade_popup(hwnd, 0)?;
    Ok(hwnd)
}

pub(crate) fn prepare_popup_exit(hwnd: HWND) -> io::Result<()> {
    add_popup_style(hwnd, GWL_EXSTYLE, WS_EX_TRANSPARENT)?;
    order_popup(hwnd, HWND_TOPMOST)
}

pub(crate) fn round_popup(hwnd: HWND, width: i32, height: i32, scale: f32) -> io::Result<()> {
    let diameter = (24.0 * scale).round() as i32;
    // SAFETY: the live popup takes ownership of the region only when SetWindowRgn succeeds.
    unsafe {
        // SetWindowRgn sends nested position messages and layout can revisit this same size.
        let mut bounds = RECT::default();
        if GetWindowRgnBox(hwnd, &raw mut bounds) != 0
            && bounds.right == width
            && bounds.bottom == height
        {
            return Ok(());
        }
        let region = CreateRoundRectRgn(0, 0, width + 1, height + 1, diameter, diameter);
        if region.is_null() {
            return Err(io::Error::last_os_error());
        }
        let result = super::win32_result(SetWindowRgn(hwnd, region, 1));
        if result.is_err() {
            DeleteObject(region);
        }
        result
    }
}

pub(crate) fn order_popup(hwnd: HWND, insert_after: HWND) -> io::Result<()> {
    // SAFETY: the caller owns the popup and supplies a live sibling or HWND_TOPMOST.
    unsafe {
        super::win32_result(SetWindowPos(
            hwnd,
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
        ))
    }
}

fn add_popup_style(hwnd: HWND, index: i32, style: u32) -> io::Result<()> {
    // SAFETY: callers own the live window on this thread.
    unsafe {
        let old_style = GetWindowLongPtrW(hwnd, index);
        SetLastError(0);
        if SetWindowLongPtrW(hwnd, index, old_style | style as isize) == 0
            && io::Error::last_os_error().raw_os_error() != Some(0)
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

unsafe extern "system" fn popup_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _data: usize,
) -> LRESULT {
    // Default mouse activation can paint a caption before the click reaches Slint.
    if message == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE as LRESULT;
    }
    // SAFETY: Windows supplies writable STYLESTRUCT and WINDOWPOS pointers for these messages.
    unsafe {
        if message == WM_STYLECHANGING {
            let style = &mut (*(lparam as *mut STYLESTRUCT)).styleNew;
            match wparam as i32 {
                // Winit keeps a caption even without decorations and can restore it on show.
                GWL_STYLE => *style = (*style & !WS_OVERLAPPEDWINDOW) | WS_POPUP,
                GWL_EXSTYLE => *style |= POPUP_STYLES,
                _ => {}
            }
        } else if message == WM_WINDOWPOSCHANGED {
            let pos = &*(lparam as *const WINDOWPOS);
            // Update the clip before WM_SIZE, including for popups about to leave the stack.
            if pos.flags & SWP_NOSIZE == 0 {
                let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
                let _ = round_popup(hwnd, pos.cx, pos.cy, scale);
            }
        } else if message == WM_NCDESTROY {
            RemoveWindowSubclass(hwnd, Some(popup_window_proc), id);
        }
        let result = DefSubclassProc(hwnd, message, wparam, lparam);
        if message == WM_WINDOWPOSCHANGING {
            let pos = &mut *(lparam as *mut WINDOWPOS);
            // Anchor height-only changes before Windows presents a frame at the old top.
            if pos.flags & (SWP_NOMOVE | SWP_NOSIZE) == SWP_NOMOVE
                && let Ok(bounds) = super::window_bounds(hwnd)
                && pos.cx == bounds.right - bounds.left
                && pos.cy != bounds.bottom - bounds.top
            {
                pos.flags &= !SWP_NOMOVE;
                pos.x = bounds.left;
                pos.y = bounds.bottom - pos.cy;
            }
        } else if matches!(message, WM_SIZE | WM_DPICHANGED) {
            queue_popup_resize();
        }
        result
    }
}

fn queue_popup_resize() {
    if !RESIZE_QUEUED.replace(true)
        && slint::invoke_from_event_loop(|| {
            RESIZE_QUEUED.set(false);
            crate::ui::resize_sms_popups();
        })
        .is_err()
    {
        RESIZE_QUEUED.set(false);
    }
}

pub(crate) fn popup_work_area(hwnd: HWND) -> io::Result<RECT> {
    let work = super::window_geometry::work_area(hwnd, MONITOR_DEFAULTTOPRIMARY)?;
    #[cfg(test)]
    super::NATIVE_WORK_AREA_READS.set(super::NATIVE_WORK_AREA_READS.get() + 1);
    Ok(work)
}

pub(crate) fn position_popup(hwnd: HWND, position: PhysicalPosition) -> io::Result<()> {
    // SAFETY: callers own the live window on this thread.
    unsafe {
        super::win32_result(SetWindowPos(
            hwnd,
            ptr::null_mut(),
            position.x,
            position.y,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
        ))
    }
}

pub(crate) fn fade_popup(hwnd: HWND, alpha: u8) -> io::Result<()> {
    // SAFETY: callers own the live layered window on this thread.
    unsafe { super::win32_result(SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA)) }
}

pub(super) fn session_unlocked() -> Option<bool> {
    #[cfg(test)]
    if let Some(query) = SESSION_QUERY_OVERRIDE.get() {
        return query();
    }
    let mut buffer = ptr::null_mut();
    let mut bytes = 0;
    // SAFETY: WTS supplies an aligned buffer and its byte length. Level 1 selects the union field.
    unsafe {
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &raw mut buffer,
            &raw mut bytes,
        ) == 0
        {
            return None;
        }
        let unlocked = if !buffer.is_null() && bytes as usize >= size_of::<WTSINFOEXW>() {
            let info = &*buffer.cast::<WTSINFOEXW>();
            if info.Level == 1 {
                let session = &info.Data.WTSInfoExLevel1;
                match session.SessionFlags as u32 {
                    WTS_SESSIONSTATE_LOCK => Some(false),
                    WTS_SESSIONSTATE_UNLOCK if session.SessionState == WTSActive => Some(true),
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        };
        WTSFreeMemory(buffer.cast());
        unlocked
    }
}

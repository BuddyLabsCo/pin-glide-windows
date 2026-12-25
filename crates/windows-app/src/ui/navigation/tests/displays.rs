use slint::winit_030::winit::platform::windows::MonitorHandleExtWindows;
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFOEXW};

use super::{
    ComponentHandle, HWND, PhysicalPosition, RECT, ReceiverPage, ReceiverWindow,
    WinitWindowAccessor, check_corner, check_return, client_size, move_to, pause, show_page,
    wait_until_settled, window_bounds,
};

pub(super) async fn check_secondary(window: &ReceiverWindow, hwnd: HWND) {
    let monitors = window
        .window()
        .with_winit_window(|native| {
            let primary = native.primary_monitor().unwrap();
            let primary_bounds = monitor_info(primary.hmonitor()).monitorInfo.rcMonitor;
            let secondary = native
                .available_monitors()
                .find(|monitor| *monitor != primary)?;
            Some((primary_bounds, monitor_info(secondary.hmonitor())))
        })
        .unwrap();
    let Some((primary, secondary)) = monitors else {
        eprintln!("Secondary-display navigation skipped: one active monitor");
        return;
    };

    let name = String::from_utf16_lossy(&secondary.szDevice);
    eprintln!("Checking secondary display {}", name.trim_end_matches('\0'));
    let secondary_display = secondary.monitorInfo.rcMonitor;
    let work = secondary.monitorInfo.rcWork;
    window
        .window()
        .set_position(PhysicalPosition::new(work.left + 32, work.top + 32));
    pause(30).await;
    let settings = window_bounds(hwnd).unwrap();
    assert!(overlap(settings, secondary_display) > overlap(settings, primary));
    let (width, height) = (
        settings.right - settings.left,
        settings.bottom - settings.top,
    );
    let scale = window.window().scale_factor();
    if width + (20. * scale).round() as i32 > work.right - work.left
        || height + (168. * scale).round() as i32 > work.bottom - work.top
    {
        eprintln!("Secondary-display navigation skipped: work area is smaller than Pairing");
        return;
    }

    if let Some(origin) = across_boundary(primary, secondary_display, width, height) {
        move_to(window, origin);
        let start = window_bounds(hwnd).unwrap();
        let primary_area = overlap(start, primary);
        assert!(primary_area > 0 && overlap(start, secondary_display) > primary_area);
        show_page(window, ReceiverPage::Pairing).unwrap();
        wait_until_settled(window, || {}).await;
        assert_eq!(client_size(window), (440, 560));
        let grown = window_bounds(hwnd).unwrap();
        let expected = (
            start
                .left
                .clamp(work.left, work.right - (grown.right - grown.left)),
            start
                .top
                .clamp(work.top, work.bottom - (grown.bottom - grown.top)),
        );
        assert_eq!((grown.left, grown.top), expected);
        check_return(window, hwnd, grown).await;
    } else {
        eprintln!("Primary and secondary displays have no shared boundary");
    }

    check_corner(window, hwnd, work).await;
}

fn monitor_info(handle: isize) -> MONITORINFOEXW {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of_val(&info) as u32;
    // SAFETY: the handle came from Winit and cbSize describes the full writable structure.
    let read = unsafe { GetMonitorInfoW(handle as _, (&raw mut info).cast()) };
    assert_ne!(read, 0);
    info
}

fn across_boundary(primary: RECT, secondary: RECT, width: i32, height: i32) -> Option<(i32, i32)> {
    const CROSSING: i32 = 16;
    let shared_y = primary.top.max(secondary.top)..primary.bottom.min(secondary.bottom);
    if !shared_y.is_empty() {
        let y = i32::midpoint(shared_y.start, shared_y.end) - height / 2;
        if primary.right == secondary.left {
            return Some((secondary.left - CROSSING, y));
        }
        if primary.left == secondary.right {
            return Some((secondary.right - width + CROSSING, y));
        }
    }
    let shared_x = primary.left.max(secondary.left)..primary.right.min(secondary.right);
    if !shared_x.is_empty() {
        let x = i32::midpoint(shared_x.start, shared_x.end) - width / 2;
        if primary.bottom == secondary.top {
            return Some((x, secondary.top - CROSSING));
        }
        if primary.top == secondary.bottom {
            return Some((x, secondary.bottom - height + CROSSING));
        }
    }
    None
}

fn overlap(window: RECT, display: RECT) -> i64 {
    let width = window.right.min(display.right) - window.left.max(display.left);
    let height = window.bottom.min(display.bottom) - window.top.max(display.top);
    i64::from(width.max(0)) * i64::from(height.max(0))
}

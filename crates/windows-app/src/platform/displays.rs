use std::{io, ptr};

use windows_sys::Win32::{
    Foundation::{LPARAM, RECT},
    Graphics::Gdi::{
        DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_MIRRORING_DRIVER, DISPLAY_DEVICEW,
        EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    },
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        WindowsAndMessaging::MONITORINFOF_PRIMARY,
    },
};

mod identify;
pub(crate) use identify::DisplayNumber;

pub(crate) type DisplayId = [u16; 32];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Display {
    pub(crate) id: DisplayId,
    pub(crate) bounds: [i32; 4],
    pub(crate) work: [i32; 4],
    pub(crate) scale: f32,
    pub(crate) primary: bool,
}

#[cfg(test)]
thread_local! {
    pub(crate) static SIMULATED: std::cell::RefCell<Option<Vec<Display>>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn active() -> io::Result<Vec<Display>> {
    #[cfg(test)]
    if let Some(displays) = SIMULATED.with_borrow(Clone::clone) {
        return Ok(number(displays));
    }
    let mut displays: Vec<Display> = Vec::new();
    // SAFETY: enumeration is synchronous and collect receives the live vector pointer.
    unsafe {
        super::win32_result(EnumDisplayMonitors(
            ptr::null_mut(),
            ptr::null(),
            Some(collect),
            (&raw mut displays) as LPARAM,
        ))?;
    }
    #[cfg(test)]
    super::NATIVE_WORK_AREA_READS.set(super::NATIVE_WORK_AREA_READS.get() + 1);
    Ok(number(displays))
}

pub(crate) fn resolve(displays: &[Display], number: i32) -> Option<&Display> {
    let index = number
        .checked_sub(1)
        .and_then(|index| usize::try_from(index).ok());
    index
        .and_then(|index| displays.get(index))
        .or_else(|| displays.first())
}

fn number(mut displays: Vec<Display>) -> Vec<Display> {
    displays.sort_by_key(|display| (!display.primary, display.bounds, display.id));
    let mut seen = std::collections::BTreeSet::new();
    displays.retain(|display| seen.insert(display.bounds));
    displays
}

fn edges(rect: RECT) -> [i32; 4] {
    [rect.left, rect.top, rect.right, rect.bottom]
}

unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> i32 {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: Win32 provides the monitor and the initialized structure accepts MONITORINFOEXW.
    if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) } == 0 {
        return 1;
    }
    let mut device = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    for index in 0.. {
        // SAFETY: the writable device record and size are valid for this enumeration.
        if unsafe { EnumDisplayDevicesW(ptr::null(), index, &raw mut device, 0) } == 0 {
            break;
        }
        if device.DeviceName == info.szDevice {
            let mask = DISPLAY_DEVICE_ATTACHED_TO_DESKTOP | DISPLAY_DEVICE_MIRRORING_DRIVER;
            if device.StateFlags & mask != DISPLAY_DEVICE_ATTACHED_TO_DESKTOP {
                return 1;
            }
            break;
        }
    }
    let (mut dpi_x, mut dpi_y) = (96, 96);
    // SAFETY: these outputs are writable and the monitor is valid during the callback.
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y) };
    // SAFETY: data is the exclusive vector passed to synchronous enumeration.
    unsafe { &mut *(data as *mut Vec<Display>) }.push(Display {
        id: info.szDevice,
        bounds: edges(info.monitorInfo.rcMonitor),
        work: edges(info.monitorInfo.rcWork),
        scale: dpi_x.max(96) as f32 / 96.0,
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
    });
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_the_primary_then_desktop_areas_sorted_left_to_right_and_top_to_bottom() {
        let display = |id, left, top, primary| {
            let bounds = [left, top, left + 1000, top + 800];
            Display {
                id: [id; 32],
                bounds,
                work: bounds,
                scale: 1.0,
                primary,
            }
        };
        let primary = display(54, 0, 0, true);
        let upper = display(78, -1000, -800, false);
        let lower = display(13, -1000, 0, false);
        let right = display(3, 1000, 0, false);
        let mirror = display(1, 0, 0, false);
        SIMULATED.replace(Some(vec![lower, right, mirror, upper, primary]));
        let layout = active().unwrap();
        assert_eq!(layout, [primary, upper, lower, right]);
        assert_eq!(resolve(&layout, 3), Some(&lower));
        for unavailable in [0, i32::MIN, 5] {
            assert_eq!(resolve(&layout, unavailable), Some(&primary));
        }
    }
}

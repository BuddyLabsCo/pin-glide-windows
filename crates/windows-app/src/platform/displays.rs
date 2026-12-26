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
#[cfg(all(test, debug_assertions))]
pub(crate) use identify::{FAILED_NUMBER, LAST_NUMBER};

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
    pub(crate) static FAILED_MONITOR: std::cell::Cell<Option<(DisplayId, u32)>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn active() -> io::Result<Vec<Display>> {
    snapshot().or_else(|_| snapshot())
}

#[derive(Default)]
struct Scan {
    displays: Vec<Display>,
    error: Option<io::Error>,
}

impl Scan {
    fn record(&mut self, display: io::Result<Option<Display>>) -> i32 {
        match display {
            Ok(Some(display)) => self.displays.push(display),
            Ok(None) => {}
            Err(error) => {
                self.error = Some(error);
                return 0;
            }
        }
        1
    }

    fn finish(self, enumerated: i32) -> io::Result<Vec<Display>> {
        if let Some(error) = self.error {
            return Err(error);
        }
        super::win32_result(enumerated)?;
        number(self.displays)
    }
}

fn snapshot() -> io::Result<Vec<Display>> {
    let mut scan = Scan::default();
    #[cfg(test)]
    if let Some(displays) = SIMULATED.with_borrow(Clone::clone) {
        for display in displays {
            let result = match FAILED_MONITOR.get() {
                Some((id, remaining)) if id == display.id && remaining > 0 => {
                    FAILED_MONITOR.set(Some((id, remaining - 1)));
                    Err(io::Error::other("injected monitor query failure"))
                }
                _ => Ok(Some(display)),
            };
            if scan.record(result) == 0 {
                break;
            }
        }
        return scan.finish(1);
    }
    // SAFETY: enumeration is synchronous and collect receives the live scan pointer.
    let enumerated = unsafe {
        EnumDisplayMonitors(
            ptr::null_mut(),
            ptr::null(),
            Some(collect),
            (&raw mut scan) as LPARAM,
        )
    };
    #[cfg(test)]
    super::NATIVE_WORK_AREA_READS.set(super::NATIVE_WORK_AREA_READS.get() + 1);
    scan.finish(enumerated)
}

pub(crate) fn resolve(displays: &[Display], number: i32) -> Option<&Display> {
    let index = number
        .checked_sub(1)
        .and_then(|index| usize::try_from(index).ok());
    index
        .and_then(|index| displays.get(index))
        .or_else(|| displays.first())
}

fn number(mut displays: Vec<Display>) -> io::Result<Vec<Display>> {
    displays.sort_by_key(|display| (!display.primary, display.bounds, display.id));
    let mut seen = std::collections::BTreeSet::new();
    displays.retain(|display| seen.insert(display.bounds));
    if displays.iter().filter(|display| display.primary).count() != 1 {
        return Err(io::Error::other("The layout has no unique primary display"));
    }
    Ok(displays)
}

fn edges(rect: RECT) -> [i32; 4] {
    [rect.left, rect.top, rect.right, rect.bottom]
}

unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> i32 {
    // SAFETY: data is the exclusive scan passed to synchronous enumeration.
    unsafe { &mut *(data as *mut Scan) }.record(read_monitor(monitor))
}

fn read_monitor(monitor: HMONITOR) -> io::Result<Option<Display>> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: Win32 provides the monitor and the initialized structure accepts MONITORINFOEXW.
    super::win32_result(unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) })?;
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
                return Ok(None);
            }
            break;
        }
    }
    let (mut dpi_x, mut dpi_y) = (0, 0);
    // SAFETY: these outputs are writable and the monitor is valid during the callback.
    let status =
        unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y) };
    if status < 0 || dpi_x == 0 {
        return Err(io::Error::other(format!(
            "Could not read the display DPI ({status:#x})"
        )));
    }
    Ok(Some(Display {
        id: info.szDevice,
        bounds: edges(info.monitorInfo.rcMonitor),
        work: edges(info.monitorInfo.rcWork),
        scale: dpi_x as f32 / 96.0,
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
    }))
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

    #[test]
    fn retries_incomplete_primary_and_intermediate_reads_without_renumbering() {
        let layout: Vec<_> = (0..3)
            .map(|index| {
                let bounds = [index * 1000, 0, (index + 1) * 1000, 800];
                Display {
                    id: [index as u16; 32],
                    bounds,
                    work: bounds,
                    scale: 1.0,
                    primary: index == 0,
                }
            })
            .collect();
        SIMULATED.replace(Some(layout.clone()));
        for display in &layout[..2] {
            FAILED_MONITOR.set(Some((display.id, 2)));
            assert!(active().is_err());
            FAILED_MONITOR.set(Some((display.id, 1)));
            let current = active().unwrap();
            assert_eq!(resolve(&current, 5), Some(&layout[0]));
            assert_eq!(resolve(&current, 2), Some(&layout[1]));
            assert_eq!(current, layout);
        }
        SIMULATED.replace(Some(layout[1..].to_vec()));
        assert!(active().is_err());
    }
}

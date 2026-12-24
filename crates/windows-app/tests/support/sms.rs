use std::{fs::File, io::Write, mem::size_of, ops::Range, path::Path, sync::mpsc, thread};

use serde::Deserialize;
use slint::{
    LogicalPosition, Rgba8Pixel, SharedPixelBuffer, Window,
    platform::{PointerEventButton, WindowEvent},
};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow},
    System::DataExchange::{CloseClipboard, GetClipboardSequenceNumber, OpenClipboard},
};

pub fn monitor_work_area(hwnd: HWND) -> RECT {
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: tests pass a live popup HWND and the monitor buffer is writable.
    unsafe {
        let display = MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY);
        assert_ne!(GetMonitorInfoW(display, &raw mut monitor), 0);
    }
    monitor.rcWork
}

#[derive(Deserialize)]
pub struct Sample {
    pub key: String,
    pub sms: String,
    pub otp: String,
}

pub fn samples() -> Vec<Sample> {
    let gallery = include_str!("../../../../docs/prototypes/ui-tool/data/messages.js");
    serde_json::from_str(
        gallery
            .trim()
            .strip_prefix("window.UI_CASES = ")
            .unwrap()
            .strip_suffix(';')
            .unwrap(),
    )
    .unwrap()
}

pub fn check_popup(window: &Window, name: &str, height: u32) {
    let scale = window.scale_factor();
    let size = window.size().to_logical(scale);
    assert!((size.width - 380.0).abs() <= 1.0, "{name}: {size:?}");
    assert!(
        (size.height - height as f32).abs() <= 1.0,
        "{name}: {size:?}"
    );
    capture(window, name);
}

pub fn click(window: &Window, position: LogicalPosition) {
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
}

pub fn dismiss_with_clipboard_busy(window: &Window) {
    let (ready, locked) = mpsc::channel();
    // SAFETY: this only queries the current clipboard sequence.
    let sequence = unsafe { GetClipboardSequenceNumber() };
    thread::scope(|scope| {
        let (release, finished) = mpsc::channel();
        scope.spawn(move || {
            // SAFETY: this thread opens and closes the clipboard without changing its contents.
            unsafe {
                let opened = OpenClipboard(std::ptr::null_mut()) != 0;
                ready.send(opened).unwrap();
                if opened {
                    let _ = finished.recv();
                    CloseClipboard();
                }
            }
        });
        assert!(locked.recv().unwrap());
        click(window, LogicalPosition::new(318.0, 60.0));
        // SAFETY: this only queries the sequence while the other thread holds the clipboard.
        assert_eq!(unsafe { GetClipboardSequenceNumber() }, sequence);
        release.send(()).unwrap();
    });
}

pub fn text_region_changed(
    before: &SharedPixelBuffer<Rgba8Pixel>,
    after: &SharedPixelBuffer<Rgba8Pixel>,
    scale: f32,
    mut rows: Range<usize>,
) -> bool {
    let width = before.width() as usize;
    let pixel = |position: f32| (position * scale).round() as usize;
    rows.any(|line| {
        let text = line * width + pixel(16.0)..line * width + pixel(356.0);
        before.as_slice()[text.clone()] != after.as_slice()[text]
    })
}

pub fn check_body_only_scroll(window: &Window, body_top: f32, name: &str) {
    let position = LogicalPosition::new(150.0, body_top + 10.0);
    // A newly expanded copy button may be under the physical pointer.
    window.dispatch_event(WindowEvent::PointerMoved { position });
    let before = window.take_snapshot().unwrap();
    window.dispatch_event(WindowEvent::PointerScrolled {
        position,
        delta_x: 0.0,
        delta_y: -3000.0,
    });
    let after = window.take_snapshot().unwrap();
    let scale = window.scale_factor();
    let pixel = |position: f32| (position * scale).round() as usize;
    let width = before.width() as usize;
    let row = |position| pixel(position) * width;
    // At fractional DPI the last body row may straddle the footer boundary.
    let footer = (before.height() as f32 - 38.0 * scale).ceil() as usize;
    let frames = (before.as_slice(), after.as_slice());
    let header_difference = frames.0[..row(body_top)]
        .iter()
        .zip(&frames.1[..row(body_top)])
        .position(|(left, right)| left != right);
    assert!(
        header_difference.is_none(),
        "{name}: the SMS header moved at {:?}",
        header_difference.map(|index| (index % width, index / width))
    );
    assert!(
        text_region_changed(&before, &after, scale, pixel(body_top)..footer),
        "the SMS text did not scroll"
    );
    assert!(
        frames.0[footer * width..] == frames.1[footer * width..],
        "the Sender footer moved"
    );
    capture(window, name);
}

pub fn capture(window: &Window, name: &str) {
    if let Some(directory) = std::env::var_os("PINGLIDE_SMS_EVIDENCE_DIR") {
        let path = Path::new(&directory).join(format!("{name}.ppm"));
        let pixels = window.take_snapshot().unwrap();
        let mut file = File::create(path).unwrap();
        writeln!(file, "P6\n{} {}\n255", pixels.width(), pixels.height()).unwrap();
        let rgb: Vec<_> = pixels
            .as_slice()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b])
            .collect();
        file.write_all(&rgb).unwrap();
    }
}

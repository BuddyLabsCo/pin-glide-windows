use std::{fs, path::PathBuf};

use slint::ComponentHandle;

use super::{STACK, Stack, alpha, bounds};

pub(super) fn capture(name: &str, elapsed: u64) {
    capture_stack(name, elapsed, |stack| {
        let area = *stack.areas.values().next().unwrap();
        let [_, top, right, bottom] = area.edges;
        [
            right - (404.0 * area.scale).round() as i32,
            top,
            right,
            bottom,
        ]
    });
}

#[cfg(debug_assertions)]
pub(super) fn capture_concurrent() {
    capture_stack("concurrent", 0, |stack| {
        stack
            .visible
            .values()
            .map(|popup| {
                let rect = bounds(&popup.window);
                [rect.left, rect.top, rect.right, rect.bottom]
            })
            .reduce(|a, b| {
                [
                    a[0].min(b[0]),
                    a[1].min(b[1]),
                    a[2].max(b[2]),
                    a[3].max(b[3]),
                ]
            })
            .unwrap()
    });
}

fn capture_stack(name: &str, elapsed: u64, frame: impl FnOnce(&Stack) -> [i32; 4]) {
    let Some(directory) = std::env::var_os("PINGLIDE_SMS_EVIDENCE_DIR").map(PathBuf::from) else {
        return;
    };
    STACK.with_borrow(|stack| {
        let [left, top, right, bottom] = frame(stack);
        let width = right - left;
        let height = bottom - top;
        let mut canvas = vec![[232_u8, 240, 237]; (width * height) as usize];
        for popup in stack.visible.values().rev().chain(&stack.leaving) {
            let rect = bounds(&popup.window);
            let image = popup.window.window().take_snapshot().unwrap();
            let opacity = u32::from(alpha(&popup.window));
            for (index, pixel) in image.as_slice().iter().enumerate() {
                let x = rect.left - left + index as i32 % image.width() as i32;
                let y = rect.top - top + index as i32 / image.width() as i32;
                if (0..width).contains(&x) && (0..height).contains(&y) {
                    let alpha = (opacity * u32::from(pixel.a) + 127) / 255;
                    let dest = &mut canvas[(y * width + x) as usize];
                    for (channel, source) in dest.iter_mut().zip([pixel.r, pixel.g, pixel.b]) {
                        *channel = ((u32::from(source) * alpha
                            + u32::from(*channel) * (255 - alpha)
                            + 127)
                            / 255) as u8;
                    }
                }
            }
        }
        let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
        ppm.extend(canvas.into_iter().flatten());
        fs::write(directory.join(format!("stack-{name}.ppm")), ppm).unwrap();
        let scale = stack.areas.values().next().unwrap().scale;
        fs::write(
            directory.join(format!("stack-{name}.txt")),
            format!("{width} {height} {scale} {elapsed}"),
        )
        .unwrap();
    });
}

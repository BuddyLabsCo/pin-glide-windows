use std::{path::PathBuf, ptr};

use slint::{ComponentHandle, PhysicalPosition, PhysicalSize};

use super::{Display, pause};

#[path = "../../../../../tests/support/desktop_pixels.rs"]
mod desktop_pixels;
use desktop_pixels::{capture_rgb, write_ppm};

slint::slint! {
    #[edition = "1.19"]
    export component Backdrop inherits Window {
        in property <length> frame-width;
        in property <length> frame-height;
        width: frame-width;
        height: frame-height;
        no-frame: true;
        background: #24383c;

        Rectangle {
            x: 0px;
            width: (parent.width - 8px) / 2;
            background: #203d50;
            Rectangle {
                y: parent.height - 48px;
                height: 48px;
                background: #cbd7dc;
            }
        }

        Rectangle {
            x: (parent.width + 8px) / 2;
            width: (parent.width - 8px) / 2;
            background: #d9e8e7;
            Rectangle {
                y: parent.height - 48px;
                height: 48px;
                background: #e9f0f2;
            }
        }
    }
}

pub(super) struct Desktop {
    directory: PathBuf,
    backdrop: Backdrop,
    pub(super) areas: [Display; 2],
}

impl Drop for Desktop {
    fn drop(&mut self) {
        let _ = self.backdrop.hide();
    }
}

impl Desktop {
    pub(super) async fn show(physical: Display) -> Option<Self> {
        let directory = std::env::var_os("PINGLIDE_DISPLAY_EVIDENCE").map(PathBuf::from)?;
        let [left, top, right, bottom] = physical.work;
        let bottom = bottom.min(top + 1125);
        let width = (right - left) / 2 * 2;
        assert_eq!(
            physical.scale, 1.5,
            "the desktop fixture requires native 150% scaling"
        );
        assert!(width >= 1620 && bottom - top >= 1000);
        let backdrop = Backdrop::new().unwrap();
        backdrop.set_frame_width(width as f32 / 1.5);
        backdrop.set_frame_height((bottom - top) as f32 / 1.5);
        backdrop
            .window()
            .set_position(PhysicalPosition::new(left, top));
        backdrop.show().unwrap();
        backdrop
            .window()
            .set_size(PhysicalSize::new(width as u32, (bottom - top) as u32));
        // Let the backdrop's native show finish before Settings takes focus.
        pause(140).await;
        let half = (width - 12) / 2;
        let display = |index: u16, left: i32| Display {
            id: [index; 32],
            bounds: [left, top, left + half, bottom],
            work: [left, top, left + half, bottom - 72],
            scale: 1.5,
            primary: index == 0,
        };
        let areas = [display(0, left), display(1, left + half + 12)];
        Some(Self {
            directory,
            backdrop,
            areas,
        })
    }

    pub(super) async fn capture(&self, name: &str, identified: bool) {
        pause(100).await;
        let [left, top, _, bottom] = self.areas[0].bounds;
        let size = (self.areas[1].bounds[2] - left, bottom - top);
        let pixels = capture_rgb(ptr::null_mut(), (left, top), size);
        for area in self.areas {
            let x = area.work[0] - left;
            let y = area.work[3] - top;
            let green = (y - 235..y - 65)
                .flat_map(|row| (x + 60..x + 200).map(move |col| (row * size.0 + col) as usize * 3))
                .filter(|&index| pixels[index..index + 3] == [0, 107, 96])
                .count();
            assert_eq!(
                green > 100,
                identified,
                "live desktop overlay state for {name}"
            );
        }
        write_ppm(
            &self.directory.join(format!("{name}-desktop.ppm")),
            size,
            &pixels,
        );
    }
}

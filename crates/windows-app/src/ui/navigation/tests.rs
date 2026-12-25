use std::time::{Duration, Instant};

use slint::{ComponentHandle, PhysicalPosition, winit_030::WinitWindowAccessor};
use windows_sys::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST;

use super::{ReceiverPage, ReceiverWindow, platform, rect_coordinates, show_page};
use crate::ui::{host_window, test_windows::pause};
use platform::window_geometry::{window_bounds, with_hwnd, work_area};

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn visible_navigation_resizes_through_intermediate_native_frames() {
    crate::startup_tests::select_test_backend().unwrap();
    platform::set_animation_preference_override(Some(true));
    let window = host_window().unwrap();
    show_page(&window, ReceiverPage::Devices).unwrap();
    slint::spawn_local(async move {
        pause(10).await;
        let hwnd = with_hwnd(window.window(), |hwnd| hwnd).unwrap();
        let work = work_area(hwnd, MONITOR_DEFAULTTONEAREST).unwrap();
        let origin = (work.left + 64, work.top + 64);
        move_to(&window, origin);
        assert_eq!(client_size(&window), (400, 576));

        show_page(&window, ReceiverPage::Settings).unwrap();
        assert_eq!(client_size(&window), (400, 576));
        let mut sampled_shrink = false;
        wait_until_settled(&window, || {
            let bounds = window_bounds(hwnd).unwrap();
            assert_eq!((bounds.left, bounds.top), origin);
            if !sampled_shrink && (393..576).contains(&client_size(&window).1) {
                let frame = window.window().take_snapshot().unwrap();
                assert!(
                    frame
                        .as_slice()
                        .iter()
                        .all(|pixel| pixel == &frame.as_slice()[0]),
                    "the outgoing content must be gone in the rendered shrinking frame"
                );
                sampled_shrink = true;
            }
        })
        .await;
        assert!(
            sampled_shrink,
            "the native window must resize across multiple frames"
        );
        assert_eq!(client_size(&window), (420, 392));

        let settings = window_bounds(hwnd).unwrap();
        let edge = (
            work.right - (settings.right - settings.left),
            work.bottom - (settings.bottom - settings.top),
        );
        move_to(&window, edge);
        show_page(&window, ReceiverPage::Pairing).unwrap();
        let mut moved_and_resized = false;
        wait_until_settled(&window, || {
            let bounds = window_bounds(hwnd).unwrap();
            assert!(bounds.right <= work.right && bounds.bottom <= work.bottom);
            moved_and_resized |= bounds.left < edge.0
                && bounds.top < edge.1
                && (393..560).contains(&client_size(&window).1);
        })
        .await;
        assert!(
            moved_and_resized,
            "the same frame must move and grow at the corner"
        );
        assert_eq!(client_size(&window), (440, 560));
        let grown = window_bounds(hwnd).unwrap();
        assert_eq!((grown.right, grown.bottom), (work.right, work.bottom));

        show_page(&window, ReceiverPage::Settings).unwrap();
        wait_until_settled(&window, || {}).await;
        let returned = window_bounds(hwnd).unwrap();
        assert_eq!((returned.left, returned.top), (grown.left, grown.top));
        assert_eq!(client_size(&window), (420, 392));

        move_to(&window, edge);
        platform::set_animation_preference_override(Some(false));
        show_page(&window, ReceiverPage::Pairing).unwrap();
        assert_eq!(client_size(&window), (440, 560));
        assert_eq!(
            rect_coordinates(window_bounds(hwnd).unwrap()),
            rect_coordinates(grown)
        );
        assert_eq!(window.get_content_opacity(), 1.);
        assert_eq!(with_hwnd(window.window(), |handle| handle), Some(hwnd));
        window.hide().unwrap();
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

async fn wait_until_settled(window: &ReceiverWindow, mut inspect: impl FnMut()) {
    let started = Instant::now();
    loop {
        pause(10).await;
        inspect();
        if window.get_content_opacity() == 1. && !window.get_hold_size() {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}

fn move_to(window: &ReceiverWindow, (x, y): (i32, i32)) {
    window.window().set_position(PhysicalPosition::new(x, y));
    assert_eq!(window.window().position(), PhysicalPosition::new(x, y));
}

fn client_size(window: &ReceiverWindow) -> (i32, i32) {
    window
        .window()
        .with_winit_window(|native| {
            let size = native.inner_size().to_logical::<i32>(native.scale_factor());
            (size.width, size.height)
        })
        .unwrap()
}

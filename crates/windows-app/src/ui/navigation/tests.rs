use std::{
    ops::Range,
    time::{Duration, Instant},
};

use slint::{ComponentHandle, LogicalSize, PhysicalPosition, winit_030::WinitWindowAccessor};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
};

use super::{
    FADE, ReceiverPage, ReceiverWindow, TIMER, TRANSITION, platform, rect_coordinates, show_page,
};
use crate::{
    registration_fixture::register,
    storage::settings::Language,
    ui::{
        self,
        test_windows::{display_scale_override, pause, simulate_dpi},
    },
};
use platform::window_geometry::{window_bounds, with_hwnd, work_area};

mod displays;
mod resize;

#[test]
#[ignore = "requires an interactive Windows desktop"]
fn visible_navigation_resizes_through_intermediate_native_frames() {
    crate::startup_tests::select_test_backend().unwrap();
    platform::set_animation_preference_override(Some(true));
    platform::set_language(Language::English);
    let directory = tempfile::tempdir().unwrap();
    let registration = register(directory.path(), "Fixture Sender");
    let window = ui::open_registered(false, registration, || None)
        .unwrap()
        .unwrap();
    slint::spawn_local(async move {
        pause(10).await;
        if let Some(scale) = display_scale_override() {
            simulate_dpi(window.window(), scale);
            window
                .window()
                .set_size(LogicalSize::new(400.0, 576.0).to_physical(scale));
            pause(60).await;
            assert_eq!(window.window().scale_factor(), scale);
        }
        let hwnd = with_hwnd(window.window(), |hwnd| hwnd).unwrap();
        let work = work_area(hwnd, MONITOR_DEFAULTTONEAREST).unwrap();
        let origin = (work.left + 64, work.top + 64);
        move_to(&window, origin);
        assert_eq!(client_size(&window), (400, 576));
        assert!(heading_ink(&window, 66, 150), "Devices must draw its title");
        assert!(
            heading_ink(&window, 350, 374),
            "Devices must draw its Settings button"
        );

        show_page(&window, ReceiverPage::Settings).unwrap();
        assert_eq!(client_size(&window), (400, 576));
        let mut sampled_shrink = false;
        wait_until_settled(&window, || {
            let bounds = window_bounds(hwnd).unwrap();
            assert_eq!((bounds.left, bounds.top), origin);
            if (461..576).contains(&client_size(&window).1) {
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
        assert_eq!(client_size(&window), (420, 460));
        assert!(
            heading_ink(&window, 65, 150),
            "Settings must draw its title"
        );
        assert!(
            !heading_ink(&window, 350, 374),
            "Settings must replace the Devices header"
        );

        let (edge, grown) = check_corner(&window, hwnd, work).await;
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

        platform::set_animation_preference_override(Some(true));
        check_ai_departure(&window).await;
        check_disable_motion(&window, hwnd, origin).await;
        displays::check_secondary(&window, hwnd).await;
        ui::close();
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

async fn check_corner(window: &ReceiverWindow, hwnd: HWND, work: RECT) -> ((i32, i32), RECT) {
    let settings = window_bounds(hwnd).unwrap();
    let edge = (
        work.right - (settings.right - settings.left),
        work.bottom - (settings.bottom - settings.top),
    );
    move_to(window, edge);
    show_page(window, ReceiverPage::Pairing).unwrap();
    let mut moving = Vec::new();
    wait_until_settled(window, || {
        let bounds = window_bounds(hwnd).unwrap();
        assert!((bounds.right - work.right).abs() <= 1);
        assert!((bounds.bottom - work.bottom).abs() <= 1);
        if (461..560).contains(&client_size(window).1) {
            moving.push((bounds.left, bounds.top));
        }
    })
    .await;
    assert_eq!(client_size(window), (440, 560));
    let grown = window_bounds(hwnd).unwrap();
    assert_eq!((grown.right, grown.bottom), (work.right, work.bottom));
    assert!(
        moving
            .into_iter()
            .any(|(x, y)| { grown.left < x && x < edge.0 && grown.top < y && y < edge.1 }),
        "an intermediate size must have both coordinates between the start and end"
    );
    check_return(window, hwnd, grown).await;
    (edge, grown)
}

async fn check_return(window: &ReceiverWindow, hwnd: HWND, grown: RECT) {
    show_page(window, ReceiverPage::Settings).unwrap();
    wait_until_settled(window, || {}).await;
    let returned = window_bounds(hwnd).unwrap();
    assert_eq!((returned.left, returned.top), (grown.left, grown.top));
    assert_eq!(client_size(window), (420, 460));
}

async fn check_ai_departure(window: &ReceiverWindow) {
    ui::open_settings();
    wait_until_settled(window, || {}).await;
    check_general_heading(window);
    assert!(
        !ai_disclosure_is_visible(window),
        "General Settings leaves the AI disclosure region empty"
    );
    window.invoke_open_ai();
    assert!(heading_ink(window, 170, 225));
    assert!(
        ai_disclosure_is_visible(window),
        "AI Settings draws its disclosure in the body"
    );
    window.set_ai_api_key("fixture draft".into());
    window.set_ai_key_revealed(true);

    ui::open();
    assert_eq!(window.get_page(), ReceiverPage::Devices);
    assert!(window.get_ai_api_key().is_empty());
    assert!(!window.get_ai_key_revealed());
    check_outgoing_ai(window);
    sample_half_fade(window);
    check_outgoing_ai(window);
    wait_until_settled(window, || {}).await;
    ui::open_settings();
    wait_until_settled(window, || {}).await;
    check_general_heading(window);
    assert!(!ai_disclosure_is_visible(window));
}

async fn check_disable_motion(window: &ReceiverWindow, hwnd: HWND, origin: (i32, i32)) {
    move_to(window, origin);
    window.invoke_open_ai();
    ui::open();
    show_page(window, ReceiverPage::Pairing).unwrap();
    sample_half_fade(window);
    check_outgoing_ai(window);
    assert_eq!(client_size(window), (420, 460));
    resize::disable_motion(window, hwnd);
    let resized = window_bounds(hwnd).unwrap();
    assert_eq!((resized.left, resized.top), origin);
    assert_eq!(client_size(window), (440, 560));
    assert_eq!(window.get_page(), ReceiverPage::Pairing);
    assert!(window.window().is_visible());
    assert_eq!(window.get_content_opacity(), 1.);
    assert!(
        heading_ink(window, 24, 140),
        "Pairing must be visible after the resize"
    );
    assert!(!window.get_hold_size() && !window.get_show_outgoing());
    assert!(TRANSITION.with_borrow(Option::is_none) && !TIMER.with(slint::Timer::running));
    pause(20).await;
    assert_eq!(
        rect_coordinates(window_bounds(hwnd).unwrap()),
        rect_coordinates(resized)
    );
    ui::open_settings();
    check_general_heading(window);
    platform::set_animation_preference_override(Some(true));
}

fn check_outgoing_ai(window: &ReceiverWindow) {
    assert!(
        heading_ink(window, 170, 225),
        "the outgoing header must still show AI code extraction"
    );
    assert!(
        ai_disclosure_is_visible(window),
        "the outgoing body must still show the AI disclosure"
    );
}

fn ai_disclosure_is_visible(window: &ReceiverWindow) -> bool {
    has_ink(window, 190..235, 94..115)
}

fn sample_half_fade(window: &ReceiverWindow) {
    TRANSITION.with_borrow_mut(|transition| {
        let transition = transition.as_mut().expect("navigation must animate");
        let now = Instant::now();
        transition.started = now - FADE / 2;
        assert!(transition.tick(window, now));
    });
    assert!(window.get_show_outgoing());
    assert_eq!(window.get_content_opacity(), 0.5);
}

fn check_general_heading(window: &ReceiverWindow) {
    assert_eq!(window.get_page(), ReceiverPage::Settings);
    assert!(!window.get_ai_page());
    assert!(heading_ink(window, 65, 150));
    assert!(!heading_ink(window, 170, 225));
}

fn heading_ink(window: &ReceiverWindow, left: i32, right: i32) -> bool {
    has_ink(window, left..right, 23..52)
}

fn has_ink(window: &ReceiverWindow, x: Range<i32>, y: Range<i32>) -> bool {
    let frame = window.window().take_snapshot().unwrap();
    let scale = window.window().scale_factor();
    let pixels = |coordinate| (coordinate as f32 * scale).round() as usize;
    frame
        .as_slice()
        .chunks_exact(frame.width() as usize)
        .take(pixels(y.end))
        .skip(pixels(y.start))
        .any(|row| {
            row[pixels(x.start)..pixels(x.end)]
                .iter()
                .any(|pixel| pixel.r < 210)
        })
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

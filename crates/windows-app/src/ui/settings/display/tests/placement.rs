use std::time::{Duration, Instant};

use slint::{PhysicalPosition, winit_030::WinitWindowAccessor};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    UI::WindowsAndMessaging::GetForegroundWindow,
};

use crate::{
    SmsWindow,
    platform::displays::FAILED_MONITOR,
    ui::sms::{alpha, bounds, sample_motion_at, simulate_dpi, until},
};

use super::{desktop::Desktop, *};

pub(super) async fn verify(
    settings: &ReceiverWindow,
    path: &Path,
    store: &SettingsStore,
    tray: HWND,
    physical: Display,
) {
    let desktop = Desktop::show(physical).await;
    let layout = desktop
        .as_ref()
        .map_or_else(|| displays_at(2), |desktop| desktop.areas.to_vec());
    SIMULATED.replace(Some(layout.clone()));
    let window = settings.window();
    let [left, top, _, _] = layout[0].bounds;
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.5 });
    window.set_size(LogicalSize::new(420.0, 460.0).to_physical(1.5));
    window.set_position(PhysicalPosition::new(left + 42, top + 105));
    focus(window).await;
    verify_global_limit(settings, store, &layout, desktop.as_ref()).await;
    verify_native_migration(settings, tray, &layout).await;
    verify_fallback(settings, path, store, tray, &layout, desktop.as_ref()).await;
}

async fn verify_global_limit(
    settings: &ReceiverWindow,
    store: &SettingsStore,
    layout: &[Display],
    desktop: Option<&Desktop>,
) {
    let window = settings.window();
    let before = foreground();
    click(window, 355.0, 290.0);
    assert_open(2).await;
    assert_eq!(foreground(), before);
    if let Some(desktop) = desktop {
        desktop.capture("G", true).await;
    }
    press(window, Key::Escape);
    assert_closed().await;

    let mut primary = Vec::new();
    for _ in 0..5 {
        let popup = sms(false).await;
        assert_target(&popup, layout[0]);
        primary.push(popup);
    }
    focus(window).await;
    click(window, 355.0, 290.0);
    assert_open(2).await;
    assert_eq!(WindowInner::from_pub(window).active_popups().len(), 1);
    press(window, Key::DownArrow);
    press(window, Key::Return);
    assert_closed().await;
    assert_eq!(
        saved(store),
        2,
        "confirm selection before checking native bounds"
    );
    animate_cross_display_eviction(&primary, layout).await;

    settings.invoke_focus_page();
    if let Some(desktop) = desktop {
        desktop.capture("five", false).await;
    }
    ui::close_sms();
    assert_target(&sms(true).await, layout[1]);
    if let Some(desktop) = desktop {
        desktop.capture("H", false).await;
    }
    ui::close_sms();
}

async fn animate_cross_display_eviction(primary: &[SmsWindow], layout: &[Display]) {
    platform::set_animation_preference_override(Some(true));
    let start = Instant::now();
    sample_motion_at(Some(start));
    let oldest = &primary[0];
    let first_survivor = &primary[1];
    let old_exit = bounds(oldest);
    let old_survivor = bounds(first_survivor);
    let arrival = sms(false).await;
    assert_eq!(ui::popup_count(), 5);
    assert_eq!(bounds(first_survivor).top, old_survivor.top);
    sample_motion_at(Some(start + Duration::from_millis(65)));
    let exiting = bounds(oldest);
    assert!(oldest.window().is_visible());
    assert_eq!(exiting.top, old_exit.top);
    assert!(exiting.left > old_exit.left && (1..255).contains(&alpha(oldest)));
    let survivor = bounds(first_survivor);
    assert!(survivor.top > old_survivor.top && survivor.bottom < layout[0].work[3] - 18);
    assert!(bounds(&arrival).left >= layout[1].work[0] && (1..255).contains(&alpha(&arrival)));
    sample_motion_at(Some(start + Duration::from_millis(221)));
    assert!(!oldest.window().is_visible());
    for card in &primary[1..] {
        assert_target(card, layout[0]);
    }
    assert_eq!(bounds(first_survivor).bottom, layout[0].work[3] - 18);
    assert_target(&arrival, layout[1]);
    sample_motion_at(None);
    platform::set_animation_preference_override(Some(false));
}

async fn verify_native_migration(settings: &ReceiverWindow, tray: HWND, layout: &[Display]) {
    let mut mixed = layout.to_vec();
    mixed[0].scale = 1.0;
    mixed[0].work[3] = mixed[0].work[1] + 600;
    mixed[1].scale = 2.0;
    mixed[1].work[3] = mixed[1].work[1] + 1150;
    SIMULATED.replace(Some(mixed.clone()));
    settings.invoke_apply_popup_duration("3".into());
    let started = Instant::now();
    let lower = sms(true).await;
    simulate_dpi(&lower, 2.0);
    pause(470).await;
    let upper = sms(true).await;
    simulate_dpi(&upper, 2.0);
    until(Duration::from_secs(1), || {
        lower.window().scale_factor() == 2.0
            && upper.window().scale_factor() == 2.0
            && anchored(&lower, &upper, mixed[1])
    })
    .await;
    let before = [bounds(&lower), bounds(&upper)];
    assert!(
        before
            .iter()
            .map(|rect| rect.bottom - rect.top)
            .sum::<i32>()
            > 600
    );

    FAILED_MONITOR.set(Some((mixed[1].id, 100)));
    display_change(tray);
    pause(170).await;
    for (popup, rect) in [&lower, &upper].into_iter().zip(before) {
        assert!(popup.window().is_visible());
        assert_eq!(coordinates(bounds(popup)), coordinates(rect));
    }
    // Let the retry observe the confirmed disconnect before delivering the native DPI updates.
    SIMULATED.replace(Some(vec![mixed[0]]));
    FAILED_MONITOR.set(None);
    until(Duration::from_secs(1), || {
        bounds(&lower).left < mixed[0].work[2]
    })
    .await;
    assert!(lower.window().is_visible() && upper.window().is_visible());
    simulate_dpi(&lower, 1.0);
    simulate_dpi(&upper, 1.0);
    until(Duration::from_secs(1), || {
        lower.window().scale_factor() == 1.0
            && upper.window().scale_factor() == 1.0
            && anchored(&lower, &upper, mixed[0])
    })
    .await;
    until(Duration::from_secs(3), || !lower.window().is_visible()).await;
    assert!(upper.window().is_visible());
    assert!(
        started.elapsed().as_millis() < 3_430,
        "migration restarted the lower deadline"
    );
    until(Duration::from_millis(650), || !upper.window().is_visible()).await;
    settings.invoke_apply_popup_duration("30".into());
}

async fn verify_fallback(
    settings: &ReceiverWindow,
    path: &Path,
    store: &SettingsStore,
    tray: HWND,
    layout: &[Display],
    desktop: Option<&Desktop>,
) {
    let mut three = layout.to_vec();
    three.push(displays_at(3)[2]);
    SIMULATED.replace(Some(three.clone()));
    let window = settings.window();
    focus(window).await;
    click(window, 355.0, 290.0);
    assert_open(3).await;
    press(window, Key::End);
    press(window, Key::Return);
    assert_closed().await;
    assert_eq!(saved(store), 3);
    SIMULATED.replace(Some(layout.to_vec()));
    display_change(tray);
    settings.invoke_focus_page();
    pause(60).await;
    assert_target(&sms(true).await, layout[0]);
    if let Some(desktop) = desktop {
        desktop.capture("I", false).await;
    }
    let restarted = crate::ui::settings::test_window(path);
    assert_eq!(restarted.get_popup_display(), 3);
    three[2].id = [77; 32];
    SIMULATED.replace(Some(three.clone()));
    assert_target(&sms(true).await, three[2]);
}

async fn focus(window: &Window) {
    let hwnd = platform::window_geometry::with_hwnd(window, |hwnd| hwnd).unwrap();
    window.with_winit_window(|native| native.focus_window());
    until(Duration::from_secs(2), || {
        foreground() == hwnd && window.with_winit_window(|native| native.has_focus()) == Some(true)
    })
    .await;
    // Allow the queued focus and resize notifications to reach Slint before opening a popup.
    pause(80).await;
    assert_eq!(foreground(), hwnd);
}

fn foreground() -> HWND {
    // SAFETY: reading the foreground window does not change activation.
    unsafe { GetForegroundWindow() }
}

async fn sms(with_code: bool) -> SmsWindow {
    let (body, otp) = if with_code {
        (
            "【鹊信】这是一条测试短信，验证码 482913。请勿用于真实登录。",
            "482913",
        )
    } else {
        ("这是一条测试短信。", "")
    };
    ui::show_sms(
        receiver_core::Sms {
            body: body.into(),
            otp: otp.into(),
        },
        "我的设备".into(),
        true,
    )
    .await
    .unwrap()
    .unwrap()
}

fn assert_target(popup: &SmsWindow, display: Display) {
    let RECT {
        top, right, bottom, ..
    } = bounds(popup);
    assert!(top >= display.work[1] && bottom <= display.work[3]);
    assert_eq!(right, display.work[2] - scaled(12.0, display));
}

fn anchored(lower: &SmsWindow, upper: &SmsWindow, display: Display) -> bool {
    let lower = bounds(lower);
    let upper = bounds(upper);
    let margin = scaled(12.0, display);
    lower.right == display.work[2] - margin
        && upper.right == lower.right
        && lower.bottom == display.work[3] - margin
        && upper.bottom == lower.top - scaled(8.0, display)
        && upper.top >= display.work[1] + margin
}

fn scaled(logical: f32, display: Display) -> i32 {
    (logical * display.scale).round() as i32
}

fn coordinates(rect: RECT) -> [i32; 4] {
    [rect.left, rect.top, rect.right, rect.bottom]
}

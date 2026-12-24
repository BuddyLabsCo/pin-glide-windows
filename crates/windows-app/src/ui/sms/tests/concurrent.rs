use std::sync::{Arc, Mutex};

use receiver_core::delivery::{ExtractionState, Inbox, PopupClose, PopupSource};
use slint::{ComponentHandle, LogicalPosition};
use windows_sys::Win32::{
    Foundation::HWND,
    System::DataExchange::GetClipboardSequenceNumber,
    UI::WindowsAndMessaging::{SPI_SETWORKAREA, SendMessageW, WM_SETTINGCHANGE},
};

use super::{
    Duration, Instant, SmsWindow, WORK_AREA, bounds, extent,
    extraction::update,
    fixture_area, gallery,
    original::{queue, window},
    pause, platform, popup_count, screenshots, until,
};
use crate::application;

pub(super) async fn check_growth_eviction(inbox: &Arc<Mutex<Inbox>>, tray: HWND) {
    let samples = gallery::samples();
    let (oldest_id, oldest) = queue(inbox, "我的设备", &samples[0].sms);
    update(&oldest, ExtractionState::Pending).unwrap();
    until(Duration::from_secs(2), || popup_count() == 1).await;
    let bottom = window(oldest_id);
    let scale = bottom.window().scale_factor();
    let area = fixture_area(480.0, scale);
    WORK_AREA.set(Some(area));
    let (middle_id, middle) = queue(inbox, "备用设备", "【鹊信】订单 12345678 已送达前台。");
    let (newest_id, newest) = queue(
        inbox,
        "备用设备",
        "G-038271 is your Google verification code.",
    );
    for source in [&middle, &newest] {
        update(source, ExtractionState::Pending).unwrap();
    }
    until(Duration::from_secs(2), || popup_count() == 3).await;
    let middle_window = window(middle_id);
    let top = window(newest_id);
    let gap = (8.0 * scale).round() as i32;
    let before = bounds(&top);
    update(&newest, ExtractionState::Finished(Some("038271".into()))).unwrap();
    application::dispatch();
    until(Duration::from_secs(2), || bounds(&top).top < before.top).await;

    // The pinned concurrent state has a ready card above two extracting cards.
    gallery::check_popup(bottom.window(), "sms-concurrent-oldest", 132);
    gallery::check_popup(middle_window.window(), "sms-concurrent-middle", 110);
    gallery::check_popup(top.window(), "sms-concurrent-newest", 154);
    super::assert_anchored(&bottom, &middle_window, area);
    assert_eq!(bounds(&top).bottom, bounds(&middle_window).top - gap);
    assert_eq!(bounds(&top).right, bounds(&bottom).right);
    assert!(bottom.get_extracting() && middle_window.get_extracting());
    assert_eq!(top.get_otp(), "038271");
    screenshots::capture_concurrent();

    let mut smaller = area;
    smaller.edges[2] -= 31;
    smaller.edges[3] -= (26.0 * scale).round() as i32;
    WORK_AREA.set(Some(smaller));
    // SAFETY: dispatch a synthetic work-area notification to the fixture's live tray HWND.
    unsafe { SendMessageW(tray, WM_SETTINGCHANGE, SPI_SETWORKAREA as usize, 0) };
    until(Duration::from_secs(2), || {
        super::is_anchored(&bottom, &middle_window, smaller)
    })
    .await;
    assert_eq!(bounds(&top).bottom, bounds(&middle_window).top - gap);
    let stack_height = bounds(&bottom).bottom - bounds(&top).top;
    let available = smaller.edges[3] - smaller.edges[1] - 2 * smaller.margin();
    assert!(stack_height <= available && stack_height + (44.0 * scale).round() as i32 > available);

    update(
        &middle,
        ExtractionState::Finished(Some("Order-12345678".into())),
    )
    .unwrap();
    application::dispatch();
    until(Duration::from_secs(2), || oldest.closed().is_some()).await;
    assert_eq!(oldest.closed(), Some(PopupClose::Evicted));
    assert!(!bottom.window().is_visible());
    assert!(bottom.get_sms().is_empty() && bottom.get_otp().is_empty());
    assert_eq!(popup_count(), 2);
    super::assert_anchored(&middle_window, &top, smaller);
    assert_eq!(middle_window.get_otp(), "Order-12345678");
    assert_eq!(top.get_otp(), "038271");
    assert!(update(&oldest, ExtractionState::Finished(Some("482913".into()))).is_err());
    middle_window.invoke_dismiss();
    top.invoke_dismiss();
    WORK_AREA.set(None);
}

pub(super) async fn check_live_copy(inbox: &Arc<Mutex<Inbox>>, newest_first: bool) {
    let long = gallery::samples()
        .into_iter()
        .find(|sample| sample.key == "sms-long-code")
        .unwrap();
    let (id, source) = queue(inbox, "我的设备", &long.sms);
    until(Duration::from_secs(2), || popup_count() == 1).await;
    let popup = window(id);
    let scale = popup.window().scale_factor();
    let area = fixture_area(600.0, scale);
    WORK_AREA.set(Some(area));
    let (busy_id, busy) = queue(inbox, "Clipboard fixture", "Clipboard busy SMS");
    let (other_id, other) = queue(inbox, "Phone", "Other SMS");
    until(Duration::from_secs(2), || popup_count() == 3).await;
    let failed = window(busy_id);
    let survivor = window(other_id);
    let other_code = "AB07-SECOND-FULL-CODE";
    for (source, code) in [
        (&other, other_code),
        (&busy, "5091"),
        (&source, long.otp.as_str()),
    ] {
        update(source, ExtractionState::Finished(Some(code.into()))).unwrap();
    }
    application::dispatch();
    until(Duration::from_secs(2), || {
        (extent(bounds(&popup))[1] as f32 / scale - 176.0).abs() <= 1.0
            && (extent(bounds(&failed))[1] as f32 / scale - 154.0).abs() <= 1.0
            && (extent(bounds(&survivor))[1] as f32 / scale - 154.0).abs() <= 1.0
    })
    .await;
    gallery::check_popup(popup.window(), "sms-long-code", 176);
    let before = bounds(&popup);
    gallery::dismiss_with_clipboard_busy(failed.window());
    assert_eq!(busy.closed(), Some(PopupClose::Dismissed));
    assert!(!failed.window().is_visible() && failed.get_otp().is_empty());
    assert_eq!(bounds(&popup).top, before.top);
    super::assert_anchored(&popup, &survivor, area);

    let mut copies = [
        (&popup, &source, long.otp.as_str()),
        (&survivor, &other, other_code),
    ];
    if newest_first {
        copies.reverse();
    }
    let [first, (remaining_popup, remaining_source, remaining_code)] = copies;
    copy_and_verify(first).await;
    assert!(remaining_popup.window().is_visible());
    assert_eq!(remaining_source.closed(), None);
    assert_eq!(remaining_popup.get_otp(), remaining_code);
    copy_and_verify((remaining_popup, remaining_source, remaining_code)).await;
    WORK_AREA.set(None);
}

async fn copy_and_verify((popup, source, code): (&SmsWindow, &PopupSource, &str)) {
    // SAFETY: the query only reads the clipboard sequence.
    let sequence = || unsafe { GetClipboardSequenceNumber() };
    let before = sequence();
    gallery::click(popup.window(), LogicalPosition::new(318.0, 60.0));
    assert_ne!(sequence(), before);
    let deadline = Instant::now() + Duration::from_millis(250);
    let copied = loop {
        match platform::read_unicode_clipboard() {
            Err(platform::ClipboardError::Unavailable) if Instant::now() < deadline => {
                pause(10).await;
            }
            result => break result.unwrap(),
        }
    };
    assert_eq!(copied.as_deref(), Some(code));
    assert_eq!(source.closed(), Some(PopupClose::Dismissed));
    assert!(!popup.window().is_visible() && popup.get_otp().is_empty());
}

use slint::{CloseRequestResponse, ComponentHandle};
use windows_sys::Win32::Foundation::HWND;

use crate::{SmsWindow, platform, service::ReceivedSms};

use super::{
    LayoutMotion, Popup, PopupClose, PopupSource, STACK, clear, dismiss, now, show_sms_for_session,
};

pub(crate) fn receive(message: ReceivedSms) {
    let _ = slint::invoke_from_event_loop(move || show_original(message));
}

pub(crate) fn show_original(message: ReceivedSms) {
    let arrival = message.original.arrival;
    let display = show_sms_for_session(
        message.original.into(),
        message.sender_name,
        platform::chinese(),
        arrival,
        Some(message.source),
    );
    #[cfg(test)]
    let display = async move {
        let shown = display.await.unwrap().is_some();
        super::tests::DISPLAYS.with_borrow_mut(|results| results.insert(arrival.order, shown));
    };
    let _ = slint::spawn_local(display);
}

pub(super) fn eligible(epoch: u64, source: Option<&PopupSource>) -> bool {
    platform::popup_epoch() == Some(epoch) && source.is_none_or(PopupSource::is_active)
}

pub(super) fn bind_actions(window: &SmsWindow, owner: HWND, id: u64) {
    window.on_dismiss(move || dismiss(id, PopupClose::Dismissed));
    window.window().on_close_requested(move || {
        let _ = slint::invoke_from_event_loop(move || dismiss(id, PopupClose::Dismissed));
        CloseRequestResponse::KeepWindowShown
    });
    if window.get_otp().is_empty() {
        return;
    }
    window.on_copy_code(move || {
        let otp = STACK.with_borrow(|stack| {
            let popup = stack.visible.get(&id)?;
            popup
                .source
                .as_ref()
                .is_none_or(PopupSource::is_active)
                .then(|| popup.window.get_otp())
        });
        if let Some(otp) = otp.filter(|otp| !otp.is_empty()) {
            platform::write_unicode_clipboard(owner, &otp);
        }
        dismiss(id, PopupClose::Dismissed);
    });
}

pub(in crate::ui) fn close_invalid() {
    STACK.with_borrow_mut(|stack| {
        let before = stack.visible.len();
        let retain = |popup: &Popup| {
            if popup.source.as_ref().is_none_or(PopupSource::is_paired) {
                return true;
            }
            popup.expiry.stop();
            clear(&popup.window);
            false
        };
        stack.visible.retain(|_, popup| retain(popup));
        stack.leaving.retain(retain);
        let animate = platform::animations_enabled();
        if before != stack.visible.len() {
            let _ = stack.layout(None, LayoutMotion::for_stack(animate), now());
        }
        stack.schedule_frame(animate);
    });
}

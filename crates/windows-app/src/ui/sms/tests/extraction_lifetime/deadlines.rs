use std::{path::Path, sync::mpsc};

use receiver_core::delivery::{PopupClose, PopupSource};
use slint::ComponentHandle;
use tokio::sync::mpsc::UnboundedReceiver;

use super::super::timeout::TimedPopup;
use super::{Call, Duration, Instant, STACK, pending, until};

pub(super) async fn check_extraction_deadlines(
    settings_path: &Path,
    send: &mpsc::Sender<&'static str>,
    calls: &mut UnboundedReceiver<Call>,
) {
    let settings = crate::ui::settings::test_window(settings_path);
    settings.invoke_apply_popup_duration("2".into());
    let first_opened = Instant::now();
    let (first, first_reply) = pending(send, calls, "First deadline AB07").await;
    let first_source = source_for("First deadline AB07");
    let first = TimedPopup::displayed(first, first_opened);
    super::super::pause(300).await;
    let second_opened = Instant::now();
    let (second, second_reply) = pending(send, calls, "Second deadline 0192").await;
    let second_source = source_for("Second deadline 0192");
    let second = TimedPopup::displayed(second, second_opened);
    super::super::pause(400).await;
    second_reply.send(Ok(Some("0192".into()))).unwrap();
    until(Duration::from_secs(1), || second.window.get_otp() == "0192").await;
    first_reply.send(Ok(Some("AB07".into()))).unwrap();
    until(Duration::from_secs(1), || first.window.get_otp() == "AB07").await;
    first.assert_expiry(2).await;
    assert_eq!(first_source.closed(), Some(PopupClose::Expired));
    assert!(second.window.window().is_visible());
    second.assert_expiry(2).await;
    assert_eq!(second_source.closed(), Some(PopupClose::Expired));
}

fn source_for(text: &str) -> PopupSource {
    STACK.with_borrow(|stack| {
        stack
            .visible
            .values()
            .find_map(|popup| {
                let source = popup.source.as_ref()?;
                (popup.window.get_sms() == text).then(|| source.clone())
            })
            .unwrap()
    })
}

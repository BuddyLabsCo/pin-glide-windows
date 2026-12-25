use std::time::Duration;

#[cfg(debug_assertions)]
use slint::ComponentHandle;

#[cfg(debug_assertions)]
use super::{HOST, ReceiverPage, ReceiverWindow, page_visible};

#[cfg(debug_assertions)]
pub(crate) fn visible_main() -> Option<ReceiverWindow> {
    HOST.with_borrow(|host| {
        let window = host.as_ref()?;
        page_visible(window, ReceiverPage::Devices).then(|| window.clone_strong())
    })
}

pub(super) async fn pause(millis: u64) {
    let (send, receive) = tokio::sync::oneshot::channel();
    slint::Timer::single_shot(Duration::from_millis(millis), move || {
        let _ = send.send(());
    });
    receive.await.unwrap();
}

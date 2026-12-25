use slint::ComponentHandle;

use super::PAIRING;
use crate::service::PairingProgress;

pub(super) fn retire_unavailable() {
    let view = PAIRING.with_borrow_mut(|pairing| {
        let view = pairing.as_ref()?;
        let progress = view.operation.current();
        let unavailable = view.operation.unavailable();
        let removed = !view.named
            && matches!(
                progress,
                PairingProgress::Completed { pairing_id }
                    if view.operation.sender_label(&pairing_id).is_ok_and(|name| name.is_none())
            );
        (unavailable || removed).then(|| pairing.take()).flatten()
    });
    if let Some(view) = view {
        let visible = super::super::page_visible(&view.window, crate::ReceiverPage::Pairing);
        let receiver = view.receiver();
        if !view.window.get_adding_device() {
            super::super::replace_registered(Some(view.operation));
        } else {
            view.operation.shutdown();
        }
        if visible
            && !receiver.is_some_and(|receiver| {
                super::super::show_registered(&receiver, view.window.get_chinese())
                    .is_ok_and(|window| window.is_some())
            })
        {
            let _ = view.window.hide();
        }
    }
}

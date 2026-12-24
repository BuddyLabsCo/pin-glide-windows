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
        let visible = view.window.window().is_visible();
        let receiver = view.receiver();
        let _ = view.window.hide();
        if !view.window.get_adding_device() {
            super::super::replace_registered(Some(view.operation));
        } else {
            view.operation.shutdown();
        }
        if visible && let Some(receiver) = receiver {
            let _ = super::super::show_registered(&receiver, view.window.get_chinese());
        }
    }
}

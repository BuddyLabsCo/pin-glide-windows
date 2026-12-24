use slint::ComponentHandle;

use super::PAIRING;
use crate::service::{DeliveryStatus, PairingProgress};

fn unavailable(status: DeliveryStatus, adding: bool, progress: &PairingProgress) -> bool {
    match status {
        DeliveryStatus::Revoked => adding,
        DeliveryStatus::Credential if adding => matches!(progress, PairingProgress::Finished(_)),
        DeliveryStatus::Credential => matches!(
            progress,
            PairingProgress::Completed { .. } | PairingProgress::RecoveryConnected
        ),
        _ => false,
    }
}

pub(super) fn retire_unavailable() {
    let view = PAIRING.with_borrow_mut(|pairing| {
        let view = pairing.as_ref()?;
        let progress = view.operation.current();
        let failure = view
            .operation
            .registration()
            .and_then(|store| store.receiver_authorization_failure());
        let unavailable = view.operation.delivery_status() == DeliveryStatus::Revoked
            || unavailable(
                failure.unwrap_or_else(|| view.operation.delivery_status()),
                view.window.get_adding_device(),
                &progress,
            );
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

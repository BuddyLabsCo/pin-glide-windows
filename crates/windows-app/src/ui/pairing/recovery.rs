use receiver_core::registration::RegistrationStatus;
use slint::ComponentHandle;

use super::{PAIRING, PairingProgress, PairingStart, View, create_view};
use crate::storage::RegistrationStore;

pub(in crate::ui) fn main_action(
    store: &RegistrationStore,
    unavailable: bool,
) -> Option<PairingStart> {
    if let Some(phase) = super::active_enrollment() {
        return Some(phase);
    }
    match super::super::registration_snapshot(store) {
        Ok(snapshot) if snapshot.status == RegistrationStatus::Registered => {
            if store.recovery_refresh_pending().unwrap_or(true) {
                None
            } else {
                Some(PairingStart::AddSender)
            }
        }
        Ok(snapshot)
            if snapshot.status == RegistrationStatus::MissingCredential
                && store.recovery_target().is_ok() =>
        {
            Some(PairingStart::RecoverReceiver)
        }
        Ok(_) => Some(PairingStart::ResumePending),
        Err(_) if unavailable => Some(PairingStart::ResumePending),
        Err(_) => None,
    }
}

pub(super) fn retire_previous() {
    if let Some(operation) = super::super::REGISTERED.take() {
        operation.retire_credential();
    }
    if let Some(view) = PAIRING.take() {
        let _ = view.window.hide();
        view.operation.retire_credential();
    }
    super::super::close_sms();
}

pub(super) fn return_to_main(view: &mut View) {
    if matches!(view.operation.current(), PairingProgress::RecoveryConnected)
        && !view.named
        && view
            .operation
            .registration()
            .is_some_and(|store| !store.recovery_refresh_pending().unwrap_or(true))
    {
        super::super::replace_registered(None);
        if !view.window.window().is_visible() || view.show_main().unwrap_or(false) {
            let _ = view.window.hide();
            view.named = true;
        }
    }
}

pub(super) fn register_new_receiver() {
    let restart = PAIRING.with_borrow(|pairing| {
        let view = pairing.as_ref()?;
        (view.window.get_recovering_receiver()
            && matches!(
                view.operation.current(),
                PairingProgress::Waiting { .. } | PairingProgress::Finished(_)
            ))
        .then(|| (view.window.get_chinese(), view.start.clone()))
    });
    if let Some((chinese, start)) = restart
        && let Err(error) = create_view(chinese, start, true, PairingStart::Fresh)
    {
        eprintln!("Could not open new Receiver registration: {error}");
    }
}

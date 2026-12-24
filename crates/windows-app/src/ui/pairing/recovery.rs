use receiver_core::ReceptionStartup;
use slint::ComponentHandle;

use super::{PAIRING, PairingOutcome, PairingProgress, PairingStart, View, create_view};
use crate::storage::RegistrationStore;

pub(in crate::ui) fn main_action(
    store: &RegistrationStore,
    unavailable: bool,
) -> Option<PairingStart> {
    if let Some(phase) = super::active_enrollment() {
        return Some(phase);
    }
    let status = super::super::registration_snapshot(store)
        .ok()
        .map(|snapshot| snapshot.status);
    PairingStart::available_action(store, status, unavailable)
}

pub(super) fn retry_startup() -> bool {
    let retry = PAIRING.with_borrow(|pairing| {
        let view = pairing.as_ref()?;
        (view.operation.is_startup()
            && matches!(
                view.operation.current(),
                PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable)
            ))
        .then(|| view.operation.registration().cloned())
    });
    let Some(store) = retry else { return false };
    let managed = crate::application::current_core().is_some_and(|core| {
        store
            .as_ref()
            .is_some_and(|store| core.registration().path() == store.path())
    });
    let startup = if managed {
        crate::application::start_reception()
    } else {
        PairingStart::stored_startup(store.as_ref())
    };
    match PairingStart::enrollment_startup(startup) {
        Some((start, recovering)) => {
            PAIRING.with_borrow_mut(|pairing| {
                let view = pairing.as_mut().unwrap();
                view.window.set_recovering_receiver(recovering);
                view.operation = (view.start)(super::super::notify_progress, start);
                view.render();
            });
        }
        None => {
            let view = PAIRING.take().unwrap();
            let chinese = view.window.get_chinese();
            let receiver = view.receiver().unwrap();
            let _ = view.window.hide();
            drop(view.operation);
            let result = if startup == ReceptionStartup::Registered {
                if !managed {
                    super::super::replace_registered(Some((receiver.start)(
                        super::super::notify_progress,
                        PairingStart::Registered,
                    )));
                }
                super::super::show_registered(&receiver, chinese).map(drop)
            } else {
                super::super::show_welcome()
            };
            if let Err(error) = result {
                eprintln!("Could not reopen Pin Glide: {error}");
            }
        }
    }
    true
}

pub(super) fn retire_previous() {
    if let Some(operation) = super::super::REGISTERED.take() {
        operation.shutdown();
    }
    if let Some(view) = PAIRING.take() {
        let _ = view.window.hide();
        view.operation.shutdown();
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
        let progress = view.operation.current();
        ((view.window.get_recovering_receiver()
            && matches!(
                progress,
                PairingProgress::Waiting { .. } | PairingProgress::Finished(_)
            ))
            || matches!(
                progress,
                PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable)
            ))
        .then(|| (view.window.get_chinese(), view.start.clone()))
    });
    if let Some((chinese, start)) = restart
        && let Err(error) = create_view(chinese, start, true, PairingStart::Fresh)
    {
        eprintln!("Could not open new Receiver registration: {error}");
    }
}

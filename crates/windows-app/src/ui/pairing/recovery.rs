use receiver_core::{
    ReceptionStartup,
    registration::{ReceiverStartup, RegistrationStatus},
};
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
        Ok(_) => Some(PairingStart::Fresh),
        Err(_) if unavailable => Some(PairingStart::Fresh),
        Err(_) => None,
    }
}

pub(super) fn retry_startup() -> bool {
    let retry = PAIRING.with_borrow(|pairing| {
        let view = pairing.as_ref()?;
        matches!(
            view.operation.current(),
            PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable)
        )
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
        match store
            .as_ref()
            .map_or(ReceiverStartup::Unavailable, RegistrationStore::startup)
        {
            ReceiverStartup::Registered(_) | ReceiverStartup::UnusableCredential(_) => {
                ReceptionStartup::Registered
            }
            ReceiverStartup::Unregistered => ReceptionStartup::Unregistered,
            ReceiverStartup::PendingEnrollment {
                recovering_receiver,
            } => ReceptionStartup::PendingEnrollment {
                recovering_receiver,
            },
            ReceiverStartup::Unavailable => ReceptionStartup::Unavailable,
        }
    };
    match startup {
        ReceptionStartup::PendingEnrollment { .. } | ReceptionStartup::Unavailable => {
            let (start, recovering) = match startup {
                ReceptionStartup::PendingEnrollment {
                    recovering_receiver,
                } => (PairingStart::ResumePending, recovering_receiver),
                _ => (PairingStart::StartupUnavailable, false),
            };
            PAIRING.with_borrow_mut(|pairing| {
                let view = pairing.as_mut().unwrap();
                view.window.set_recovering_receiver(recovering);
                let next = (view.start)(super::super::notify_progress, start);
                crate::application::retire(std::mem::replace(&mut view.operation, next));
                view.render();
            });
        }
        ReceptionStartup::Registered | ReceptionStartup::Unregistered => {
            let view = PAIRING.take().unwrap();
            let chinese = view.window.get_chinese();
            let receiver = view.receiver().unwrap();
            let _ = view.window.hide();
            crate::application::retire(view.operation);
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
    if let Some(core) = crate::application::current_core() {
        core.stop_reception();
    }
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

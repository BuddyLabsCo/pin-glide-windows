use receiver_core::ReceptionStartup;
use slint::ComponentHandle;

use super::{PAIRING, PairingOutcome, PairingProgress, PairingStart, View, create_view};
pub(super) fn retry_startup() -> bool {
    let retry = PAIRING.with_borrow(|pairing| {
        let view = pairing.as_ref()?;
        matches!(
            view.operation.current(),
            PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable)
        )
        .then(|| view.operation.is_standalone())
    });
    let Some(_standalone) = retry else {
        return false;
    };
    #[cfg(feature = "test-support")]
    let (startup, operation) = if _standalone {
        PAIRING.with_borrow(|pairing| {
            let view = pairing.as_ref().unwrap();
            let (startup, action) = view.operation.registration().map_or(
                (
                    ReceptionStartup::Unavailable,
                    Some(PairingStart::StartupUnavailable),
                ),
                receiver_core::ReceiverRegistration::stored_startup,
            );
            let operation = action.map(|start| (view.start)(super::super::notify_progress, start));
            (startup, operation)
        })
    } else {
        crate::application::start_receiver()
    };
    #[cfg(not(feature = "test-support"))]
    let (startup, operation) = crate::application::start_receiver();

    if let Some(operation) = operation {
        PAIRING.with_borrow_mut(|pairing| {
            let view = pairing.as_mut().unwrap();
            view.window
                .set_recovering_receiver(operation.recovering_receiver);
            view.operation = operation;
            view.render();
        });
    } else if startup != ReceptionStartup::Unavailable {
        let view = PAIRING.take().unwrap();
        let chinese = view.window.get_chinese();
        let receiver = view.receiver().unwrap();
        let _ = view.window.hide();
        drop(view.operation);
        let result = if startup == ReceptionStartup::Registered {
            #[cfg(feature = "test-support")]
            if _standalone {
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
            .is_some_and(receiver_core::ReceiverRegistration::reconciled)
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

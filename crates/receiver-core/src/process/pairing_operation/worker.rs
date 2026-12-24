use std::sync::Arc;

use super::{
    DeliveryHost, DeliveryStatus, PairingAttempt, PairingOutcome, PairingProgress, PairingStart,
    PairingStatus, PairingWork, ProgressUpdates, Service,
    enrollment::{EnrollmentStart, finish_enrollment},
};
use crate::{
    registration::ReceiverStartup,
    service::{ClaimedPairing, PairingHandoff, PairingTarget, delivery::Reception},
};

pub(super) async fn run(
    work: PairingWork,
    connect: impl FnOnce() -> Option<Service>,
    mut updates: ProgressUpdates,
    start: PairingStart,
    stopping: impl Future<Output = ()>,
) {
    let mut stopping = std::pin::pin!(stopping);
    let store = &work.reception.registration;
    if start == PairingStart::Registered {
        updates.delivery_observer = work.reception.commands.begin_delivery().map(Arc::new);
        let credential = match store.receiver_credential() {
            Ok(credential) => credential,
            Err(_) => {
                updates.delivery_status(
                    store
                        .receiver_authorization_failure()
                        .unwrap_or(DeliveryStatus::MissingCredential),
                );
                return;
            }
        };
        let Some(service) = connect() else {
            updates.delivery_status(DeliveryStatus::Unconfigured);
            return;
        };
        let mut receiver = Reception::new(
            &service,
            credential,
            updates.settings.connectivity.subscribe(),
            updates.settings.test_code,
        );
        if let Some(observer) = &updates.delivery_observer {
            observer.attach_inbox(&updates.inbox);
        }
        receiver
            .receive(
                store,
                None,
                &updates,
                updates.inbox.clone(),
                updates.original_target.clone(),
                stopping,
            )
            .await;
        return;
    }
    let observer = updates.pairing.clone().unwrap();
    let attempt = PairingAttempt { observer };
    if start == PairingStart::PairOrResume {
        match store.startup() {
            ReceiverStartup::Unregistered => {}
            ReceiverStartup::Registered(_) | ReceiverStartup::UnusableCredential(_) => {
                attempt.finish_registration(PairingOutcome::CreateFailed);
                return;
            }
            _ => {
                attempt.finish_registration(PairingOutcome::EnrollmentUnavailable);
                return;
            }
        }
    }
    if start == PairingStart::RecoverReceiver && store.recovery_target().is_err() {
        attempt.finish_registration(PairingOutcome::RecoveryUnavailable);
        return;
    }
    if start != PairingStart::AddSender {
        updates.delivery_observer = attempt.observer.reserve_delivery().map(Arc::new);
        if updates.delivery_observer.is_none() {
            return;
        }
    }
    if start == PairingStart::StartupUnavailable {
        updates.registration_failed(&attempt, PairingOutcome::EnrollmentUnavailable);
        return;
    }
    let Some(service) = connect() else {
        updates.enrollment_status(DeliveryStatus::Unconfigured);
        let outcome = if start == PairingStart::ResumePending {
            PairingOutcome::EnrollmentUnavailable
        } else {
            PairingOutcome::CreateFailed
        };
        attempt.finish_registration(outcome);
        return;
    };
    if !work.scoped_reception
        && matches!(start, PairingStart::Fresh | PairingStart::RecoverReceiver)
        && let Some(observer) = &updates.delivery_observer
    {
        work.reception.stop_previous(observer);
    }
    drive_pairing(&service, &work, &updates, start, attempt, stopping.as_mut()).await;
}

async fn drive_pairing(
    service: &Service,
    work: &PairingWork,
    updates: &ProgressUpdates,
    start: PairingStart,
    attempt: PairingAttempt,
    mut stopping: impl Future<Output = ()> + Unpin,
) {
    let store = &work.reception.registration;
    if start == PairingStart::ResumePending {
        match store.resumable_enrollment() {
            Ok(Some(pending)) => {
                finish_enrollment(
                    service,
                    work,
                    updates,
                    stopping,
                    attempt,
                    EnrollmentStart::Persisted(pending),
                )
                .await
            }
            _ => updates.registration_failed(&attempt, PairingOutcome::EnrollmentUnavailable),
        }
        return;
    }
    if matches!(start, PairingStart::Fresh | PairingStart::RecoverReceiver)
        && let Err(outcome) = attempt.save_at(PairingStatus::Preparing, || {
            if let Ok(Some(pending)) = store.enrollment() {
                store.finish_enrollment(&pending.operation_id, false)?;
            }
            Ok(())
        })
    {
        attempt.finish_registration(if outcome == PairingOutcome::Failed {
            PairingOutcome::CreateFailed
        } else {
            outcome
        });
        return;
    }
    let credential;
    let target = match start {
        PairingStart::Fresh | PairingStart::PairOrResume => PairingTarget::NewReceiver,
        PairingStart::RecoverReceiver => PairingTarget::RecoverReceiver,
        PairingStart::AddSender => match store.receiver_credential() {
            Ok(existing) => {
                credential = existing;
                PairingTarget::AddSender(&credential)
            }
            Err(_) => {
                attempt.finish_registration(PairingOutcome::CreateFailed);
                return;
            }
        },
        PairingStart::ResumePending
        | PairingStart::StartupUnavailable
        | PairingStart::Registered => {
            return;
        }
    };
    let publish = |observer: crate::PairingObserver| {
        if observer.status() == Some(PairingStatus::Confirming) {
            updates.publish(PairingProgress::Confirming);
        }
    };
    if let Ok(pairing) = attempt
        .claim(store, service, target, &mut stopping, publish)
        .await
    {
        finish_pairing(service, pairing, updates, work, stopping).await;
    }
}

async fn finish_pairing(
    service: &Service,
    pairing: ClaimedPairing,
    updates: &ProgressUpdates,
    work: &PairingWork,
    mut stopping: impl Future<Output = ()> + Unpin,
) {
    let Ok(PairingHandoff {
        session,
        attempt,
        pending_add,
    }) = pairing.confirm(&mut stopping).await
    else {
        return;
    };
    if !session.adding_sender() {
        finish_enrollment(
            service,
            work,
            updates,
            stopping,
            attempt,
            EnrollmentStart::Confirmed(&session),
        )
        .await;
        return;
    }
    let store = &work.reception.registration;
    let result = attempt.promote_with(
        || {
            store
                .finish_add_sender(&session.session_id, &session.receiver_id, true)?
                .ok_or(std::io::ErrorKind::InvalidData.into())
        },
        |pairing_id| updates.committed(Some(pairing_id)),
    );
    if result.is_ok() {
        drop(pending_add);
        return;
    }
    let _ = store.finish_add_sender(&session.session_id, &session.receiver_id, false);
    let outcome = attempt.fail_registration();
    drop(pending_add);
    if outcome == PairingOutcome::Failed {
        session.cancel().await;
    }
}

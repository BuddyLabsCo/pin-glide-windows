use std::{
    io,
    time::{Duration, SystemTime},
};

use receiver_core::{
    Core,
    pairing::{EnrollmentAction, EnrollmentEvent, EnrollmentMode},
    service::{
        PairingAttempt, PairingSession, SubscriptionError,
        delivery::{DeliveryConnection, Reception},
    },
};

use super::{
    DeliveryStatus, PairingOutcome, PairingProgress, Service, connectivity_source,
    pairing_operation::ProgressUpdates, test_code,
};
use crate::storage::{Enrollment, RegistrationStore};

pub(super) enum EnrollmentStart {
    Confirmed(PairingSession),
    Persisted(Enrollment),
}

pub(super) async fn finish_enrollment(
    service: &Service,
    core: &Core,
    updates: &ProgressUpdates,
    mut stopping: impl Future<Output = ()> + Unpin,
    attempt: PairingAttempt,
    source: EnrollmentStart,
) {
    let result = tokio::select! {
        biased;
        () = &mut stopping => return,
        result = register(service, core.registration(), updates, &attempt, source) => result,
    };
    match result {
        Ok((receiver, connection, progress)) => {
            let Some(observer) = &updates.delivery_observer else {
                return;
            };
            match core.adopt_reception(
                receiver,
                connection,
                observer.clone(),
                updates.clone(),
                (updates.inbox.clone(), updates.original_target.clone()),
            ) {
                Ok(finished) => {
                    updates.publish(progress);
                    tokio::select! {
                        () = finished => {}
                        () = stopping => core.stop_reception_for(observer),
                    }
                }
                Err(error) => {
                    eprintln!("Could not receive after enrollment: {error}");
                    updates.delivery_status(DeliveryStatus::Disconnected);
                    updates.publish(PairingProgress::Finished(
                        PairingOutcome::EnrollmentUnavailable,
                    ));
                }
            }
        }
        Err(outcome) => updates.registration_failed(&attempt, outcome),
    }
}

async fn register(
    service: &Service,
    store: &RegistrationStore,
    updates: &ProgressUpdates,
    attempt: &PairingAttempt,
    source: EnrollmentStart,
) -> Result<(Reception, DeliveryConnection, PairingProgress), PairingOutcome> {
    let (pending, mode) = match source {
        EnrollmentStart::Confirmed(session) => {
            (start(service, store, &session)?, EnrollmentMode::Confirmed)
        }
        EnrollmentStart::Persisted(pending) => (pending, EnrollmentMode::Resume),
    };
    if pending.origin != service.origin() {
        return Err(PairingOutcome::Failed);
    }
    let operation_id = pending.operation_id.clone();
    let session_id = pending.session_id.clone();
    let result = async {
        let pending = tokio::select! {
            biased;
            _ = attempt.cancelled() => return Err(PairingOutcome::Canceled),
            pending = issue_credential(service, store, updates, attempt, pending, mode) => pending?,
        };
        connect_and_promote(service, store, updates, pending, attempt, mode).await
    }
    .await;
    if matches!(result, Err(PairingOutcome::Canceled)) {
        attempt.discard_cancelled_registration(|| {
            let _ = store.finish_enrollment(&operation_id, false);
            let _ = store.discard_enrollment_key(&session_id);
        });
    }
    result
}

async fn issue_credential(
    service: &Service,
    store: &RegistrationStore,
    updates: &ProgressUpdates,
    registration: &PairingAttempt,
    mut pending: Enrollment,
    mode: EnrollmentMode,
) -> Result<Enrollment, PairingOutcome> {
    let mut event = match mode {
        EnrollmentMode::Confirmed => EnrollmentEvent::Start,
        EnrollmentMode::Resume => EnrollmentEvent::Resume,
    };
    let write = |pending: &Enrollment, phase: &_| match mode {
        EnrollmentMode::Confirmed => store.save_enrollment(pending, phase),
        EnrollmentMode::Resume => store.save_resumed_enrollment(pending, phase),
    };
    let save = |pending: &Enrollment, phase: &_| {
        registration
            .save_registration(|| write(pending, phase))
            .map_err(|outcome| enrollment_storage_error(outcome, mode))
    };
    loop {
        let newly_issued = matches!(event, EnrollmentEvent::Issued(_));
        let action = pending
            .phase
            .clone()
            .advance(event, SystemTime::now(), pending.expires_at);
        match action {
            EnrollmentAction::Redeem(attempt, phase) => {
                updates.publish(if attempt == 1 {
                    PairingProgress::Checking
                } else {
                    PairingProgress::CredentialReady
                });
                save(&pending, &phase)?;
                pending.phase = phase;
                event = pending.redeem(service, store).await?;
            }
            EnrollmentAction::Connect(phase) => {
                if newly_issued {
                    persist_issued(updates, registration, mode, || write(&pending, &phase)).await?;
                } else if mode == EnrollmentMode::Resume {
                    save(&pending, &phase)?;
                }
                pending.phase = phase;
                break;
            }
            EnrollmentAction::Fail => {
                return reject(store, registration, &pending.operation_id, mode);
            }
        }
    }
    Ok(pending)
}

async fn persist_issued(
    updates: &ProgressUpdates,
    attempt: &PairingAttempt,
    mode: EnrollmentMode,
    write: impl Fn() -> io::Result<()>,
) -> Result<(), PairingOutcome> {
    loop {
        let mut retry = false;
        let result = attempt.save_registration(|| {
            write().inspect_err(|error| {
                retry =
                    error.raw_os_error().is_some() || error.kind() == io::ErrorKind::Unsupported;
            })
        });
        if !retry {
            return result.map_err(|outcome| enrollment_storage_error(outcome, mode));
        }
        updates.publish(PairingProgress::Checking);
        updates.delivery_status(DeliveryStatus::RegistrationUnavailable);
        // Keep the protected reply in this attempt while storage is unavailable.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn connect_and_promote(
    service: &Service,
    store: &RegistrationStore,
    updates: &ProgressUpdates,
    pending: Enrollment,
    attempt: &PairingAttempt,
    mode: EnrollmentMode,
) -> Result<(Reception, DeliveryConnection, PairingProgress), PairingOutcome> {
    updates.publish(PairingProgress::Connecting);
    let credential = pending
        .issued_credential(store)
        .map_err(|_| PairingOutcome::Failed)?;
    let mut receiver = Reception::new(
        service,
        credential,
        connectivity_source().subscribe(),
        test_code,
    );
    let opened = tokio::select! {
        biased;
        _ = attempt.cancelled() => return Err(PairingOutcome::Canceled),
        opened = receiver.open_enrollment(|status| updates.delivery_status(status)) => opened,
    };
    let connection = match opened {
        Ok(connection) => connection,
        Err(SubscriptionError::Rejected { .. } | SubscriptionError::CredentialUnavailable) => {
            return reject(store, attempt, &pending.operation_id, mode);
        }
        Err(_) => return Err(PairingOutcome::Failed),
    };
    let pairing_id = attempt
        .promote(|| finish(store, &pending.operation_id, true, mode))
        .map_err(|outcome| enrollment_storage_error(outcome, mode))?;
    let progress = match pairing_id {
        Some(pairing_id) => PairingProgress::Completed { pairing_id },
        None => PairingProgress::RecoveryConnected,
    };
    Ok((receiver, connection, progress))
}

fn start(
    service: &Service,
    store: &RegistrationStore,
    session: &PairingSession,
) -> Result<Enrollment, PairingOutcome> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| PairingOutcome::Failed)?;
    let operation_id = format!("{:032x}", u128::from_be_bytes(bytes));
    let mut enrollment = Enrollment::new(
        service.origin().to_owned(),
        session.session_id.clone(),
        session.receiver_id.clone(),
        operation_id,
        session.expires_at(),
        session
            .protected_token(store.storage())
            .map_err(|_| PairingOutcome::Failed)?,
    );
    enrollment.recovering_receiver = session.recovering_receiver();
    Ok(enrollment)
}

fn reject<T>(
    store: &RegistrationStore,
    attempt: &PairingAttempt,
    operation_id: &str,
    mode: EnrollmentMode,
) -> Result<T, PairingOutcome> {
    attempt
        .save_registration(|| finish(store, operation_id, false, mode).map(drop))
        .map_err(|outcome| enrollment_storage_error(outcome, mode))?;
    Err(PairingOutcome::Failed)
}

fn finish(
    store: &RegistrationStore,
    operation_id: &str,
    completed: bool,
    mode: EnrollmentMode,
) -> io::Result<Option<String>> {
    match mode {
        EnrollmentMode::Confirmed => store.finish_enrollment(operation_id, completed),
        EnrollmentMode::Resume => store.finish_resumed_enrollment(operation_id, completed),
    }
}

fn enrollment_storage_error(outcome: PairingOutcome, mode: EnrollmentMode) -> PairingOutcome {
    if mode == EnrollmentMode::Resume && outcome == PairingOutcome::Failed {
        PairingOutcome::EnrollmentUnavailable
    } else {
        outcome
    }
}

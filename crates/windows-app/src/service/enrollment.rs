use std::time::SystemTime;

use receiver_core::{
    pairing::{EnrollmentAction, EnrollmentEvent},
    service::{PairingAttempt, PairingSession, SubscriptionError},
};

use super::{
    PairingOutcome, PairingProgress, Service, pairing_operation::ProgressUpdates,
    reconnect::Reconnect,
};
use crate::storage::{Enrollment, RegistrationStore};

pub(super) enum EnrollmentStart {
    Confirmed(PairingSession),
    Persisted(Enrollment),
}

pub(super) async fn finish_enrollment(
    service: &Service,
    store: &RegistrationStore,
    updates: &ProgressUpdates,
    stopping: impl Future + Unpin,
    attempt: PairingAttempt,
    source: EnrollmentStart,
) {
    let result = tokio::select! {
        biased;
        _ = stopping => return,
        result = register(service, store, updates, &attempt, source) => result,
    };
    if let Err(outcome) = result {
        updates.registration_failed(&attempt, outcome);
    }
}

async fn register(
    service: &Service,
    store: &RegistrationStore,
    updates: &ProgressUpdates,
    attempt: &PairingAttempt,
    source: EnrollmentStart,
) -> Result<(), PairingOutcome> {
    let (pending, event) = match source {
        EnrollmentStart::Confirmed(session) => {
            (start(service, store, &session)?, EnrollmentEvent::Start)
        }
        EnrollmentStart::Persisted(pending) => (pending, EnrollmentEvent::Resume),
    };
    if pending.origin != service.origin() {
        return Err(PairingOutcome::Failed);
    }
    let resuming = matches!(event, EnrollmentEvent::Resume);
    let operation_id = pending.operation_id.clone();
    let session_id = pending.session_id.clone();
    let result = async {
        let pending = tokio::select! {
            biased;
            _ = attempt.cancelled() => return Err(PairingOutcome::Canceled),
            pending = issue_credential(service, store, updates, attempt, pending, event) => pending?,
        };
        connect_and_promote(service, store, updates, pending, attempt, resuming).await
    }.await;
    if result == Err(PairingOutcome::Canceled) {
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
    mut event: EnrollmentEvent<Vec<u8>>,
) -> Result<Enrollment, PairingOutcome> {
    let resuming = matches!(event, EnrollmentEvent::Resume);
    let save = |pending: &Enrollment, phase: &_| {
        registration
            .save_registration(|| {
                if resuming {
                    store.save_resumed_enrollment(pending, phase)
                } else {
                    store.save_enrollment(pending, phase)
                }
            })
            .map_err(|outcome| enrollment_storage_error(outcome, resuming))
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
                if newly_issued || resuming {
                    save(&pending, &phase)?;
                }
                pending.phase = phase;
                break;
            }
            EnrollmentAction::Fail => {
                return reject(store, registration, &pending.operation_id, resuming);
            }
        }
    }
    Ok(pending)
}

async fn connect_and_promote(
    service: &Service,
    store: &RegistrationStore,
    updates: &ProgressUpdates,
    pending: Enrollment,
    attempt: &PairingAttempt,
    resuming: bool,
) -> Result<(), PairingOutcome> {
    updates.publish(PairingProgress::Connecting);
    let credential = pending
        .issued_credential(store)
        .map_err(|_| PairingOutcome::Failed)?;
    let mut receiver = Reconnect::new(service, credential, updates);
    let opened = tokio::select! {
        biased;
        _ = attempt.cancelled() => return Err(PairingOutcome::Canceled),
        opened = receiver.open(true) => opened,
    };
    let connection = match opened {
        Ok(connection) => connection,
        Err(SubscriptionError::Rejected { .. } | SubscriptionError::CredentialUnavailable) => {
            return reject(store, attempt, &pending.operation_id, resuming);
        }
        Err(_) => return Err(PairingOutcome::Failed),
    };
    let pairing_id = attempt
        .promote(|| finish(store, &pending.operation_id, true, resuming))
        .map_err(|outcome| enrollment_storage_error(outcome, resuming))?;
    updates.publish(match pairing_id {
        Some(pairing_id) => PairingProgress::Completed { pairing_id },
        None => PairingProgress::RecoveryConnected,
    });
    receiver.receive(store, connection).await;
    Ok(())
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
    resuming: bool,
) -> Result<T, PairingOutcome> {
    attempt
        .save_registration(|| finish(store, operation_id, false, resuming).map(drop))
        .map_err(|outcome| enrollment_storage_error(outcome, resuming))?;
    Err(PairingOutcome::Failed)
}

fn finish(
    store: &RegistrationStore,
    operation_id: &str,
    completed: bool,
    resuming: bool,
) -> std::io::Result<Option<String>> {
    if resuming {
        store.finish_resumed_enrollment(operation_id, completed)
    } else {
        store.finish_enrollment(operation_id, completed)
    }
}

fn enrollment_storage_error(outcome: PairingOutcome, resuming: bool) -> PairingOutcome {
    if resuming && outcome == PairingOutcome::Failed {
        PairingOutcome::EnrollmentUnavailable
    } else {
        outcome
    }
}

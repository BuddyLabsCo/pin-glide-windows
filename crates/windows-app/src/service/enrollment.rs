use std::time::SystemTime;

use receiver_core::{
    pairing::{EnrollmentAction, EnrollmentEvent},
    service::{PairingAttempt, PairingSession, Redemption, SubscriptionError},
};

use super::{
    PairingOutcome, PairingProgress, Service, pairing_operation::ProgressUpdates,
    reconnect::Reconnect,
};
use crate::storage::{Enrollment, RegistrationStore};

pub(super) async fn finish_enrollment(
    service: &Service,
    store: &RegistrationStore,
    updates: &ProgressUpdates,
    stopping: impl Future + Unpin,
    attempt: PairingAttempt,
    session: Option<PairingSession>,
) {
    let result = tokio::select! {
        biased;
        _ = stopping => return,
        result = register(service, store, updates, &attempt, session) => result,
    };
    if result.is_err() {
        updates.registration_failed(&attempt);
    }
}

async fn register(
    service: &Service,
    store: &RegistrationStore,
    updates: &ProgressUpdates,
    attempt: &PairingAttempt,
    session: Option<PairingSession>,
) -> Result<(), PairingOutcome> {
    let pending = match session.as_ref() {
        Some(session) => start(service, store, session)?,
        None => store
            .enrollment()
            .ok()
            .flatten()
            .ok_or(PairingOutcome::Failed)?,
    };
    if pending.origin != service.origin() {
        return Err(PairingOutcome::Failed);
    }
    let event = if session.is_some() {
        EnrollmentEvent::Start
    } else {
        EnrollmentEvent::Resume
    };
    drop(session);
    let operation_id = pending.operation_id.clone();
    let session_id = pending.session_id.clone();
    let result = async {
        let pending = tokio::select! {
            biased;
            _ = attempt.cancelled() => return Err(PairingOutcome::Canceled),
            pending = issue_credential(service, store, updates, attempt, pending, event) => pending?,
        };
        connect_and_promote(service, store, updates, pending, attempt).await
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
    loop {
        let newly_issued = matches!(event, EnrollmentEvent::Issued(_));
        let action = pending
            .phase
            .advance(event, SystemTime::now(), pending.expires_at);
        match action {
            EnrollmentAction::Redeem(attempt, phase) => {
                pending.phase = phase;
                updates.publish(if attempt == 1 {
                    PairingProgress::Checking
                } else {
                    PairingProgress::CredentialReady
                });
                registration.save_registration(|| store.save_enrollment(&pending))?;
                event = redeem(service, store, &pending, attempt).await?;
            }
            EnrollmentAction::Connect(phase) => {
                pending.phase = phase;
                if newly_issued {
                    registration.save_registration(|| store.save_enrollment(&pending))?;
                }
                break;
            }
            EnrollmentAction::Fail => return reject(store, registration, &pending.operation_id),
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
) -> Result<(), PairingOutcome> {
    updates.publish(PairingProgress::Connecting);
    let token = pending.token(store).map_err(|_| PairingOutcome::Failed)?;
    let mut receiver = Reconnect::new(service, &token, &pending.receiver_id, updates);
    let opened = tokio::select! {
        biased;
        _ = attempt.cancelled() => return Err(PairingOutcome::Canceled),
        opened = receiver.open(true) => opened,
    };
    let connection = match opened {
        Ok(connection) => connection,
        Err(SubscriptionError::Rejected { .. }) => {
            return reject(store, attempt, &pending.operation_id);
        }
        Err(_) => return Err(PairingOutcome::Failed),
    };
    let pairing_id = attempt.promote(|| store.finish_enrollment(&pending.operation_id, true))?;
    updates.publish(PairingProgress::Completed { pairing_id });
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
    Ok(Enrollment::new(
        service.origin().to_owned(),
        session.session_id.clone(),
        session.receiver_id.clone(),
        operation_id,
        session.expires_at(),
        session
            .protected_token(&store.storage)
            .map_err(|_| PairingOutcome::Failed)?,
    ))
}

async fn redeem(
    service: &Service,
    store: &RegistrationStore,
    pending: &Enrollment,
    attempt: i64,
) -> Result<EnrollmentEvent<Vec<u8>>, PairingOutcome> {
    if !pending
        .phase
        .can_redeem_at(SystemTime::now(), pending.expires_at)
    {
        return Ok(EnrollmentEvent::Rejected);
    }
    let Ok(token) = pending.token(store) else {
        return Ok(EnrollmentEvent::Rejected);
    };
    service
        .redeem(
            Redemption {
                session_id: &pending.session_id,
                receiver_id: &pending.receiver_id,
                token: &token,
                operation_id: &pending.operation_id,
                attempt,
            },
            &store.storage,
        )
        .await
}

fn reject<T>(
    store: &RegistrationStore,
    attempt: &PairingAttempt,
    operation_id: &str,
) -> Result<T, PairingOutcome> {
    attempt.save_registration(|| store.finish_enrollment(operation_id, false).map(drop))?;
    Err(PairingOutcome::Failed)
}

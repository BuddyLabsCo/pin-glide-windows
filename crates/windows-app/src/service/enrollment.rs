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
    mut stopping: impl Future + Unpin,
    attempt: PairingAttempt,
    session: Option<PairingSession>,
) {
    let outcome = tokio::select! {
        biased;
        _ = &mut stopping => return,
        outcome = issue_credential(service, store, updates, session.as_ref()) => outcome,
    };
    drop(session);
    match outcome {
        Ok(pending) => {
            tokio::select! {
                biased;
                _ = stopping => {}
                () = connect_and_promote(service, store, updates, pending, &attempt) => {}
            }
        }
        Err(_) => updates.publish(PairingProgress::Finished(
            attempt.finish_registration(false),
        )),
    }
}

async fn issue_credential(
    service: &Service,
    store: &RegistrationStore,
    updates: &ProgressUpdates,
    session: Option<&PairingSession>,
) -> Result<Enrollment, PairingOutcome> {
    let mut pending = match session {
        Some(session) => {
            updates.publish(PairingProgress::CredentialReady);
            let pending = start(service, store, session)?;
            store
                .save_enrollment(&pending)
                .map_err(|_| PairingOutcome::Failed)?;
            pending
        }
        None => store
            .enrollment()
            .ok()
            .flatten()
            .ok_or(PairingOutcome::Failed)?,
    };
    if pending.origin != service.origin() {
        return Err(PairingOutcome::Failed);
    }
    let mut event = if session.is_some() {
        EnrollmentEvent::Start
    } else {
        EnrollmentEvent::Resume
    };
    loop {
        let newly_issued = matches!(event, EnrollmentEvent::Issued(_));
        let action = pending
            .phase
            .advance(event, SystemTime::now(), pending.expires_at);
        match action {
            EnrollmentAction::Redeem(attempt, phase) => {
                pending.phase = phase;
                if attempt == 1 {
                    updates.publish(PairingProgress::Checking);
                    store
                        .save_enrollment(&pending)
                        .map_err(|_| PairingOutcome::Failed)?;
                }
                event = redeem(service, store, &pending, attempt).await?;
            }
            EnrollmentAction::Connect(phase) => {
                pending.phase = phase;
                if newly_issued {
                    store
                        .save_enrollment(&pending)
                        .map_err(|_| PairingOutcome::Failed)?;
                }
                break;
            }
            EnrollmentAction::Fail => return reject(store, &pending.operation_id),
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
) {
    updates.publish(PairingProgress::Connecting);
    let result = async {
        let token = pending.token(store).map_err(|_| PairingOutcome::Failed)?;
        let mut receiver = Reconnect::new(service, &token, &pending.receiver_id, updates);
        let connection = match receiver.open(true).await {
            Ok(connection) => connection,
            Err(SubscriptionError::Rejected { .. }) => return reject(store, &pending.operation_id),
            Err(_) => return Err(PairingOutcome::Failed),
        };
        let pairing_id = store
            .finish_enrollment(&pending.operation_id, true)
            .map_err(|_| PairingOutcome::Failed)?
            .ok_or(PairingOutcome::Failed)?;
        let outcome = attempt.finish_registration(true);
        if outcome == PairingOutcome::Canceled {
            return Ok(());
        }
        updates.publish(PairingProgress::Completed { pairing_id });
        receiver.receive(store, connection).await;
        Ok(())
    }
    .await;
    if result.is_err() {
        updates.publish(PairingProgress::Finished(
            attempt.finish_registration(false),
        ));
    }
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

fn reject<T>(store: &RegistrationStore, operation_id: &str) -> Result<T, PairingOutcome> {
    let _ = store.finish_enrollment(operation_id, false);
    Err(PairingOutcome::Failed)
}

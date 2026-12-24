use std::{
    io,
    time::{Duration, SystemTime},
};

use crate::{
    PairingStatus,
    pairing::{EnrollmentAction, EnrollmentEvent, EnrollmentMode},
    registration::{Enrollment, RegistrationStore},
    service::{
        PairingAttempt, PairingSession, SubscriptionError,
        delivery::{DeliveryHost, Reception},
    },
};

use super::{DeliveryStatus, PairingOutcome, PairingProgress, ProgressUpdates, Service};

pub(super) enum EnrollmentStart<'a> {
    Confirmed(&'a PairingSession),
    Persisted(Enrollment),
}

pub(super) async fn finish_enrollment(
    service: &Service,
    work: &super::PairingWork,
    updates: &ProgressUpdates,
    mut stopping: impl Future<Output = ()> + Unpin,
    attempt: PairingAttempt,
    source: EnrollmentStart<'_>,
) {
    let result = tokio::select! {
        biased;
        () = &mut stopping => return,
        result = register(service, work, updates, &attempt, source) => result,
    };
    match result {
        Ok(Some(finished)) if work.scoped_reception => {
            if let Some(observer) = &updates.delivery_observer {
                tokio::select! {
                    _ = finished => {}
                    () = stopping => work.reception.stop_for(observer),
                }
            }
        }
        Ok(_) => {}
        Err(outcome) => updates.registration_failed(&attempt, outcome),
    }
}

async fn register(
    service: &Service,
    work: &super::PairingWork,
    updates: &ProgressUpdates,
    attempt: &PairingAttempt,
    source: EnrollmentStart<'_>,
) -> Result<Option<tokio::sync::oneshot::Receiver<()>>, PairingOutcome> {
    let store = &work.reception.registration;
    let (pending, mode) = match source {
        EnrollmentStart::Confirmed(session) => {
            (start(service, store, session)?, EnrollmentMode::Confirmed)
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
        connect_and_promote(service, work, updates, pending, attempt, mode).await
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
        updates.enrollment_status(DeliveryStatus::RegistrationUnavailable);
        // Keep the protected reply in this attempt while storage is unavailable.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn connect_and_promote(
    service: &Service,
    work: &super::PairingWork,
    updates: &ProgressUpdates,
    pending: Enrollment,
    attempt: &PairingAttempt,
    mode: EnrollmentMode,
) -> Result<Option<tokio::sync::oneshot::Receiver<()>>, PairingOutcome> {
    let store = &work.reception.registration;
    updates.publish(PairingProgress::Connecting);
    let credential = pending
        .issued_credential(store)
        .map_err(|_| PairingOutcome::Failed)?;
    let mut receiver = Reception::new(
        service,
        credential,
        updates.settings.connectivity.subscribe(),
        updates.settings.test_code,
    );
    let opened = tokio::select! {
        biased;
        _ = attempt.cancelled() => return Err(PairingOutcome::Canceled),
        opened = receiver.open_enrollment(|status| updates.enrollment_status(status)) => opened,
    };
    let connection = match opened {
        Ok(connection) => connection,
        Err(SubscriptionError::Rejected { .. } | SubscriptionError::CredentialUnavailable) => {
            return reject(store, attempt, &pending.operation_id, mode);
        }
        Err(_) => return Err(PairingOutcome::Failed),
    };
    #[cfg(test)]
    if let Some(before_promotion) = &work.before_promotion {
        before_promotion();
    }
    let observer = updates
        .delivery_observer
        .as_ref()
        .ok_or(PairingOutcome::Canceled)?;
    let mut active = work.reception.active.lock().unwrap();
    if !observer.is_current(&work.reception.commands) {
        return Err(PairingOutcome::Canceled);
    }
    // Startup must not open a separate socket between promotion and adoption.
    let (_, wake) = attempt
        .promote_deferred(
            PairingStatus::Registering,
            || finish(store, &pending.operation_id, true, mode),
            |pairing_id| updates.committed(pairing_id.as_deref()),
        )
        .map_err(|outcome| enrollment_storage_error(outcome, mode))?;
    let finished = work.reception.adopt(
        &mut active,
        receiver,
        connection,
        observer.clone(),
        updates.clone(),
        (updates.inbox.clone(), updates.original_target.clone()),
    );
    drop(active);
    attempt.notify_commit(wake);
    match finished {
        Ok(finished) => Ok(Some(finished)),
        Err(_) => {
            updates.delivery_status(DeliveryStatus::Disconnected);
            updates.publish(PairingProgress::Finished(
                PairingOutcome::EnrollmentUnavailable,
            ));
            Ok(None)
        }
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

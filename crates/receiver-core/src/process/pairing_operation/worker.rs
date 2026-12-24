use std::{io, sync::Arc};

use super::{
    DeliveryHost, DeliveryStatus, PairingAttempt, PairingOperation, PairingOutcome,
    PairingProgress, PairingSettings, PairingStart, PairingStatus, PairingWork, ProgressUpdates,
    ReceptionStartup, Service,
    enrollment::{EnrollmentStart, finish_enrollment},
};
use crate::{
    process::reception::ReceptionAdmission,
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
        receive_registered(&work, connect, updates, stopping.as_mut()).await;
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
    let pending = if matches!(start, PairingStart::Fresh | PairingStart::RecoverReceiver) {
        let pending = match store.enrollment() {
            Ok(pending) => pending,
            Err(_) => {
                attempt.finish_registration(PairingOutcome::EnrollmentUnavailable);
                return;
            }
        };
        if start == PairingStart::RecoverReceiver && store.recovery_target().is_err() {
            attempt.finish_registration(PairingOutcome::RecoveryUnavailable);
            return;
        }
        pending
    } else {
        None
    };
    if start == PairingStart::StartupUnavailable {
        updates.registration_failed(&attempt, PairingOutcome::EnrollmentUnavailable);
        return;
    }
    let resumed = if start == PairingStart::ResumePending {
        match store.resumable_enrollment() {
            Ok(Some(pending)) => Some(pending),
            _ => {
                updates.registration_failed(&attempt, PairingOutcome::EnrollmentUnavailable);
                return;
            }
        }
    } else {
        None
    };
    if start != PairingStart::AddSender {
        updates.delivery_observer = work
            .reception
            .replace_for_enrollment(&attempt.observer)
            .map(Arc::new);
        if updates.delivery_observer.is_none() {
            return;
        }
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
    if let Some(pending) = pending
        && let Err(outcome) = attempt.save_at(PairingStatus::Preparing, || {
            store
                .finish_enrollment(&pending.operation_id, false)
                .map(drop)
        })
    {
        attempt.finish_registration(if outcome == PairingOutcome::Failed {
            PairingOutcome::EnrollmentUnavailable
        } else {
            outcome
        });
        return;
    }
    if let Some(pending) = resumed {
        finish_enrollment(
            &service,
            &work,
            &updates,
            stopping.as_mut(),
            attempt,
            EnrollmentStart::Persisted(pending),
        )
        .await;
        return;
    }
    drive_pairing(&service, &work, &updates, start, attempt, stopping.as_mut()).await;
}

async fn receive_registered(
    work: &PairingWork,
    connect: impl FnOnce() -> Option<Service>,
    mut updates: ProgressUpdates,
    stopping: impl Future<Output = ()>,
) {
    let owner = &work.reception;
    let task = {
        let mut active = owner.active.lock().unwrap();
        let Ok(ReceptionAdmission::Inspect(startup, observer)) = owner.admit_startup(&active)
        else {
            return;
        };
        let observer = Arc::new(observer);
        updates.delivery_observer = Some(observer.clone());
        let receiver = match startup {
            ReceiverStartup::Registered(credential) => connect()
                .map(|service| {
                    Reception::new(
                        &service,
                        *credential,
                        updates.settings.connectivity.subscribe(),
                        updates.settings.test_code,
                    )
                })
                .ok_or(DeliveryStatus::Unconfigured),
            ReceiverStartup::Unavailable => Err(DeliveryStatus::RegistrationUnavailable),
            ReceiverStartup::UnusableCredential(status) => Err(status),
            ReceiverStartup::Unregistered => Err(DeliveryStatus::MissingCredential),
            ReceiverStartup::PendingEnrollment { .. } => unreachable!(),
        };
        match receiver {
            Ok(receiver) => owner
                .launch(
                    &mut active,
                    receiver,
                    None,
                    observer.clone(),
                    updates.clone(),
                    (updates.inbox.clone(), updates.original_target.clone()),
                )
                .map(|finished| (observer, finished))
                .map_err(|_| DeliveryStatus::Disconnected),
            Err(status) => Err(status),
        }
    };
    match task {
        Ok((observer, finished)) if work.scoped_reception => {
            tokio::select! {
                _ = finished => {}
                () = stopping => owner.stop_for(&observer),
            }
        }
        Ok(_) => {}
        Err(status) => updates.delivery_status(status),
    }
}

impl crate::Core {
    /// Reattach startup to enrollment already in progress.
    pub fn enrollment_operation(&self) -> Option<super::PairingOperation> {
        self.pairing_operation().filter(|operation| {
            operation
                .observer
                .as_ref()
                .and_then(|observer| observer.current())
                .is_some_and(|state| state.enrollment.is_some())
        })
    }

    /// Restart a terminal attempt using current registration state.
    pub fn refresh_pairing(
        &self,
        previous: &PairingOperation,
        service: Option<Service>,
        settings: PairingSettings,
    ) -> io::Result<PairingOperation> {
        let PairingProgress::Finished(outcome) = previous.progress() else {
            return Err(io::ErrorKind::WouldBlock.into());
        };
        let intent = match (previous.intent, outcome) {
            (_, PairingOutcome::EnrollmentUnavailable) => {
                match PairingStart::stored_startup(Some(self.registration())) {
                    ReceptionStartup::Registered => PairingStart::Registered,
                    ReceptionStartup::PendingEnrollment { .. } => PairingStart::ResumePending,
                    ReceptionStartup::Unavailable => PairingStart::StartupUnavailable,
                    ReceptionStartup::Unregistered => PairingStart::PairOrResume,
                }
            }
            (PairingStart::StartupUnavailable, _) => PairingStart::PairOrResume,
            (PairingStart::ResumePending, _) if previous.recovering_receiver => {
                PairingStart::RecoverReceiver
            }
            (PairingStart::ResumePending, _) => PairingStart::Fresh,
            (intent, _) => intent,
        };
        let observer = previous
            .observer
            .as_ref()
            .ok_or(io::ErrorKind::InvalidInput)?;
        self.launch_pairing(|| service, intent, settings, None, false, Some(observer))
    }

    pub(super) fn spawn_pairing_worker(
        &self,
        run: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        #[cfg(feature = "test-support")]
        if self
            .fail_pairing_spawn
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        std::thread::Builder::new()
            .name("pairing".into())
            .spawn(run)
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn fail_next_pairing_spawn_for_test(&self) {
        self.fail_pairing_spawn
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn before_pairing_promotion_for_test(
        &mut self,
        hook: impl Fn() + Send + Sync + 'static,
    ) {
        self.before_promotion = Some(Arc::new(hook));
    }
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

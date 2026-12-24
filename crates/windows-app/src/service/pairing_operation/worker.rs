use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
};

use receiver_core::{
    Core,
    delivery::Inbox,
    pairing::PairingOutcome,
    registration::ReceiverCredential,
    service::{ClaimedPairing, PairingHandoff, PairingTarget},
};
use tokio::sync::{oneshot, watch};

use super::{
    OriginalTarget, PairingOperation, PairingProgress, PairingStart, Progress, ProgressUpdates,
    RegistrationStore, Service, SmsReceiver, Worker,
};
use crate::service::{
    DeliveryStatus,
    enrollment::{EnrollmentStart, finish_enrollment},
    reconnect::Reconnect,
};

pub(super) fn spawn(
    connect: impl FnOnce() -> Option<Service> + Send + 'static,
    notify: Arc<dyn Fn() + Send + Sync>,
    store: Option<RegistrationStore>,
    start: PairingStart,
    notify_sms: SmsReceiver,
    core: Option<Arc<Core>>,
    unlocked_epoch: fn() -> Option<u64>,
) -> PairingOperation {
    let (start, recovering_receiver) = start.resolve_open(store.as_ref());
    #[cfg(not(windows))]
    let _ = recovering_receiver;
    let (snapshot, progress) = watch::channel(Progress::Display(PairingProgress::Preparing));
    let (delivery_updates, delivery) = watch::channel(DeliveryStatus::Unregistered);
    let (stop, stopping) = oneshot::channel();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let mut updates = ProgressUpdates {
        authentication: Default::default(),
        snapshot: snapshot.clone(),
        delivery: delivery_updates,
        delivery_observer: core
            .as_ref()
            .filter(|_| !matches!(start, PairingStart::AddSender))
            .and_then(|core| core.commands.begin_delivery()),
        notify: notify.clone(),
        unlocked_epoch,
        inbox: Arc::clone(&inbox),
        original_target: core
            .as_ref()
            .map_or(OriginalTarget::Host(notify_sms), |core| {
                OriginalTarget::Events(core.commands.clone())
            }),
    };
    let window_store = store.clone();
    let start_failure = if matches!(
        start,
        PairingStart::ResumePending | PairingStart::StartupUnavailable
    ) {
        PairingOutcome::EnrollmentUnavailable
    } else {
        PairingOutcome::CreateFailed
    };
    let worker = thread::Builder::new()
        .name("pairing".into())
        .spawn(move || {
            let core = core.or_else(|| {
                let registration = store
                    .clone()
                    .unwrap_or_else(|| crate::storage::registration_at(PathBuf::new()));
                Core::start_with_registration(registration, true, || {})
                    .ok()
                    .map(Arc::new)
            });
            if matches!(start, PairingStart::StartupUnavailable) {
                updates.delivery_status(DeliveryStatus::RegistrationUnavailable);
                updates.publish(PairingProgress::Finished(PairingOutcome::EnrollmentUnavailable));
                return core;
            }
            let registered = match registered_start(&start, store.as_ref()) {
                Ok(registered) => registered,
                Err(status) => {
                    updates.delivery_status(status);
                    return core;
                }
            };
            match (connect(), core.as_deref()) {
                (Some(service), Some(core)) => {
                    let cancelled = updates.authentication.cancellation();
                    let cancel = core.stop_delivery_when(&cancelled, async {
                        let _ = stopping.await;
                    });
                    core.run(async {
                        let mut cancel = std::pin::pin!(cancel);
                        if let Some((store, credential)) = registered {
                            tokio::select! {
                                biased;
                                () = &mut cancel => updates.delivery_status(DeliveryStatus::Disconnected),
                                () = receive_registered(&service, store, &updates, credential) => {}
                            }
                        } else {
                            drive_pairing(
                                &service,
                                &updates,
                                cancel.as_mut(),
                                core,
                                store.as_ref(),
                                start,
                            )
                            .await;
                        }
                        updates.authentication.finish(cancel).await;
                    });
                }
                _ => {
                    updates.delivery_status(DeliveryStatus::Unconfigured);
                    updates.publish(PairingProgress::Finished(start_failure));
                }
            }
            // Keep standalone Core cleanup alive after disconnect until the host joins this operation.
            core
        });
    let worker = worker.ok().map(|worker| (stop, worker));
    if worker.is_none() {
        snapshot.send_replace(Progress::Display(PairingProgress::Finished(start_failure)));
        notify();
    }
    PairingOperation {
        progress,
        delivery,
        worker,
        inbox,
        store: window_store,
        #[cfg(windows)]
        recovering_receiver,
    }
}

fn registered_start<'a>(
    start: &PairingStart,
    store: Option<&'a RegistrationStore>,
) -> Result<Option<(&'a RegistrationStore, ReceiverCredential)>, DeliveryStatus> {
    if !matches!(
        start,
        PairingStart::Registered | PairingStart::SavedReceiver(_)
    ) {
        return Ok(None);
    }
    let store = store.ok_or(DeliveryStatus::MissingCredential)?;
    let credential = match start {
        PairingStart::SavedReceiver(saved) => saved.clone().map(|credential| *credential),
        _ => store.receiver_credential().map_err(|_| {
            store
                .receiver_authorization_failure()
                .unwrap_or(DeliveryStatus::MissingCredential)
        }),
    }?;
    Ok(Some((store, credential)))
}

pub(super) fn shutdown(worker: Option<Worker>, store: Option<&RegistrationStore>) {
    if let Some((stop, worker)) = worker {
        let _ = stop.send(());
        let _ = worker.join();
    }
    if let Some(store) = store {
        store.flush_cleanup_on_shutdown();
    }
}

async fn receive_registered(
    service: &Service,
    store: &RegistrationStore,
    updates: &ProgressUpdates,
    credential: ReceiverCredential,
) {
    Reconnect::new(service, credential, updates)
        .receive_registered(store)
        .await;
}

async fn drive_pairing(
    service: &Service,
    updates: &ProgressUpdates,
    mut stopping: impl Future + Unpin,
    core: &Core,
    store: Option<&RegistrationStore>,
    start: PairingStart,
) {
    if matches!(start, PairingStart::ResumePending) {
        match core.resume_pending_enrollment() {
            Ok((attempt, pending)) => {
                finish_enrollment(
                    service,
                    core.registration(),
                    updates,
                    stopping,
                    attempt,
                    EnrollmentStart::Persisted(pending),
                )
                .await;
            }
            Err(outcome) => {
                if outcome == PairingOutcome::EnrollmentUnavailable {
                    updates.delivery_status(DeliveryStatus::RegistrationUnavailable);
                }
                updates.publish(PairingProgress::Finished(outcome));
            }
        }
        return;
    }
    if matches!(start, PairingStart::Fresh | PairingStart::RecoverReceiver)
        && let Some(store) = store
        && let Ok(Some(pending)) = store.enrollment()
        && store
            .finish_enrollment(&pending.operation_id, false)
            .is_err()
    {
        updates.publish(PairingProgress::Finished(PairingOutcome::CreateFailed));
        return;
    }
    let credential;
    let target = match start {
        PairingStart::Fresh | PairingStart::PairOrResume => PairingTarget::NewReceiver,
        PairingStart::RecoverReceiver => PairingTarget::RecoverReceiver,
        PairingStart::AddSender => {
            let Some(existing) = store.and_then(|store| store.receiver_credential().ok()) else {
                updates.publish(PairingProgress::Finished(PairingOutcome::CreateFailed));
                return;
            };
            credential = existing;
            PairingTarget::AddSender(&credential)
        }
        PairingStart::ResumePending
        | PairingStart::StartupUnavailable
        | PairingStart::Registered
        | PairingStart::SavedReceiver(_) => return,
    };
    let publish = |observer| updates.pairing_changed(observer);
    let Ok(pairing) = core.pair(service, target, &mut stopping, publish).await else {
        return;
    };
    finish_pairing(service, pairing, updates, store, stopping).await;
}

async fn finish_pairing(
    service: &Service,
    pairing: ClaimedPairing,
    updates: &ProgressUpdates,
    store: Option<&RegistrationStore>,
    mut stopping: impl Future + Unpin,
) {
    let PairingHandoff {
        session,
        attempt,
        pending_add,
    } = match pairing.confirm(&mut stopping).await {
        Ok(handoff) => handoff,
        Err(outcome) => {
            updates.publish(PairingProgress::Finished(outcome));
            return;
        }
    };
    if !session.adding_sender() {
        if let Some(store) = store {
            finish_enrollment(
                service,
                store,
                updates,
                stopping,
                attempt,
                EnrollmentStart::Confirmed(session),
            )
            .await;
        } else {
            updates.registration_failed(&attempt, PairingOutcome::Failed);
        }
        return;
    }
    if let Some(store) = store {
        let result = attempt.promote(|| {
            store
                .finish_add_sender(&session.session_id, &session.receiver_id, true)?
                .ok_or(std::io::ErrorKind::InvalidData.into())
        });
        if let Ok(pairing_id) = result {
            drop(pending_add);
            updates.publish(PairingProgress::Completed { pairing_id });
            return;
        }
        let _ = store.finish_add_sender(&session.session_id, &session.receiver_id, false);
    }
    let outcome = attempt.fail_registration();
    drop(pending_add);
    updates.publish(PairingProgress::Finished(outcome));
    if outcome == PairingOutcome::Failed {
        session.cancel().await;
    }
}

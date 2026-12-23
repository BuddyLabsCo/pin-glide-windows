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
    PairingOperation, PairingProgress, PairingStart, Progress, ProgressUpdates, RegistrationStore,
    Service, SmsReceiver, Worker, verify_and_save,
};
use crate::service::{
    DeliveryStatus, SessionState, enrollment::finish_enrollment, reconnect::Reconnect,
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
    let (snapshot, progress) = watch::channel(Progress::Display(PairingProgress::Preparing));
    let (delivery_updates, delivery) = watch::channel(DeliveryStatus::Unregistered);
    let (stop, stopping) = oneshot::channel();
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let mut updates = ProgressUpdates {
        authentication: Default::default(),
        cancel_authentication: watch::channel(false).0,
        snapshot: snapshot.clone(),
        delivery: delivery_updates,
        notify: notify.clone(),
        unlocked_epoch,
        inbox: Arc::clone(&inbox),
        notify_sms,
    };
    let window_store = store.clone();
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
            let registered = if matches!(start, PairingStart::Registered) {
                let Some(store) = store.as_ref() else {
                    updates.delivery_status(DeliveryStatus::MissingCredential);
                    return core;
                };
                let Ok(credential) = store.receiver_credential() else {
                    updates.delivery_status(if store.receiver_revoked() {
                        DeliveryStatus::Revoked
                    } else {
                        DeliveryStatus::MissingCredential
                    });
                    return core;
                };
                Some((store, credential))
            } else {
                None
            };
            match (connect(), core.as_deref()) {
                (Some(service), Some(core)) => {
                    let cancelled = updates.cancel_authentication.clone();
                    let cancel = async {
                        tokio::select! {
                            _ = stopping => {}
                            _ = core.stopped() => {}
                        }
                        cancelled.send_replace(true);
                    };
                    core.run(async {
                        let mut cancel = std::pin::pin!(cancel);
                        if let Some((store, credential)) = registered {
                            tokio::select! {
                                biased;
                                () = &mut cancel => {}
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
                        if let Some(mut worker) = updates.authentication.take() {
                            // Keep shutdown responsive while draining accepted deliveries after a denied reconnect.
                            tokio::select! {
                                _ = &mut worker => {}
                                () = cancel, if !*cancelled.borrow() => {
                                    let _ = worker.await;
                                }
                            }
                        }
                    });
                }
                _ => {
                    updates.delivery_status(DeliveryStatus::Unconfigured);
                    updates.publish(PairingProgress::Finished(PairingOutcome::CreateFailed));
                }
            }
            // Keep standalone Core cleanup alive after disconnect until the host joins this operation.
            core
        });
    let worker = worker.ok().map(|worker| (stop, worker));
    if worker.is_none() {
        snapshot.send_replace(Progress::Display(PairingProgress::Finished(
            PairingOutcome::CreateFailed,
        )));
        notify();
    }
    PairingOperation {
        progress,
        delivery,
        worker,
        inbox,
        store: window_store,
    }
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
    let mut receiver = Reconnect::new(service, credential, updates);
    if let Ok(connection) = receiver.open(false).await {
        receiver.receive(store, connection).await;
    }
}

async fn drive_pairing(
    service: &Service,
    updates: &ProgressUpdates,
    mut stopping: impl Future + Unpin,
    core: &Core,
    store: Option<&RegistrationStore>,
    start: PairingStart,
) {
    if let Some(store) = store {
        match (store.enrollment(), start) {
            (Ok(Some(_)), PairingStart::ResumePending) => {
                if let Some(attempt) = core.resume_registration() {
                    finish_enrollment(service, store, updates, stopping, attempt, None).await;
                }
                return;
            }
            (Ok(Some(pending)), PairingStart::Fresh)
                if store
                    .finish_enrollment(&pending.operation_id, false)
                    .is_err() =>
            {
                updates.publish(PairingProgress::Finished(PairingOutcome::CreateFailed));
                return;
            }
            _ => {}
        }
    }
    let existing = if matches!(start, PairingStart::AddSender) {
        let Some(credential) = store.and_then(|store| store.receiver_credential().ok()) else {
            updates.publish(PairingProgress::Finished(PairingOutcome::CreateFailed));
            return;
        };
        Some(credential)
    } else {
        None
    };
    let target = match existing {
        Some(ref credential) => PairingTarget::AddSender(credential),
        None => PairingTarget::NewReceiver,
    };
    let publish = |observer| updates.pairing_changed(observer);
    let Ok(pairing) = core.pair(service, target, &mut stopping, publish).await else {
        return;
    };
    finish_pairing(service, pairing, updates, store, stopping).await;
}

async fn finish_pairing(
    service: &Service,
    mut pairing: ClaimedPairing,
    updates: &ProgressUpdates,
    store: Option<&RegistrationStore>,
    mut stopping: impl Future + Unpin,
) {
    let adding = pairing.session().adding_sender();
    let session_id = pairing.session().session_id.clone();
    let pending_add = store
        .filter(|_| adding)
        .map(|store| crate::storage::pending_add::AddSenderGuard::new(store, &session_id));
    let (outcome, exiting) = tokio::select! {
        biased;
        _ = &mut stopping => (PairingOutcome::Canceled, true),
        reason = pairing.interrupted() => (reason, reason == PairingOutcome::Canceled),
        verified = verify_and_save(&mut pairing, store) => match verified {
            Err(outcome) => (outcome, false),
            Ok(()) => tokio::select! {
                biased;
                _ = &mut stopping => (PairingOutcome::Canceled, true),
                _ = pairing.cancelled() => (PairingOutcome::Canceled, true),
                outcome = pairing.report_confirmation() => (outcome, false),
            },
        },
    };
    let (PairingHandoff { session, attempt }, mut outcome) = pairing.finish(outcome);
    if outcome == PairingOutcome::KeyConfirmed(SessionState::CredentialReady) {
        if let Some(store) = store {
            finish_enrollment(service, store, updates, stopping, attempt, Some(session)).await;
        } else {
            updates.registration_failed(&attempt);
        }
        return;
    }
    if adding && let Some(store) = store {
        if outcome == PairingOutcome::KeyConfirmed(SessionState::Completed) {
            let result = attempt.promote(|| {
                store.finish_add_sender(&session.session_id, &session.receiver_id, true)
            });
            if let Ok(pairing_id) = result {
                drop(pending_add);
                updates.publish(PairingProgress::Completed { pairing_id });
                return;
            }
            outcome = attempt.fail_registration();
        }
        let _ = store.finish_add_sender(&session.session_id, &session.receiver_id, false);
        drop(pending_add);
    } else if let Some(store) = store {
        let _ = store.discard_enrollment_key(&session.session_id);
    }
    updates.publish(PairingProgress::Finished(outcome));
    if exiting
        || matches!(
            outcome,
            PairingOutcome::CreateFailed | PairingOutcome::Failed
        )
    {
        session.cancel().await;
    }
}

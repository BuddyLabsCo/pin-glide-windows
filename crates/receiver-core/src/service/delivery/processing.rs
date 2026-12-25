use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use super::{
    Deliveries, DeliveryCancellation, DeliveryQueue, DeliveryWorker, QueuedDelivery, Readiness,
};
use crate::{
    Commands, DeliveryStatus,
    delivery::{Envelope, Inbox, ReceivedSms},
    registration::{
        Cleanup, DeliveryRejection, PairingSenders, ReceiverCredential, RegistrationStore,
        pending_add,
    },
    service::{Service, built_in::BuiltInAccess},
};
use pin_glide_wss::{Delivery, DeviceRevoked, PairingRemoved};
use serde::Deserialize;
use tokio::{sync::watch, task::JoinSet};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeliveryAddress {
    receiver_id: String,
    pairing_id: String,
}

pub(super) struct DeliveryRegistration {
    store: RegistrationStore,
    receiver_id: String,
    senders: OnceLock<Arc<PairingSenders>>,
    inbox: Arc<Mutex<Inbox>>,
}

impl DeliveryRegistration {
    fn connected_status(&self) -> DeliveryStatus {
        if self.senders.get().is_some() {
            return self.store.connected_delivery_status(&self.receiver_id);
        }
        match self
            .store
            .watch_registered_pairing_senders(&self.receiver_id, &self.inbox)
        {
            Ok(Some(index)) => {
                let _ = self.senders.set(index.senders.clone());
                index.delivery_status(&self.store)
            }
            Ok(None) => DeliveryStatus::Unregistered,
            Err(_) => DeliveryStatus::RegistrationUnavailable,
        }
    }
}

#[derive(Clone)]
pub enum OriginalTarget {
    Events(Arc<Commands>),
    Host(Arc<dyn Fn(ReceivedSms) + Send + Sync>),
}

impl DeliveryQueue {
    pub(super) fn pending_add(
        &self,
        text: &str,
        sender: Option<&str>,
    ) -> Option<Arc<pending_add::AddSenderAttempt>> {
        let registration = self.registration.as_ref()?;
        let pending = pending_add::current_pending_add(&registration.store)?;
        let address = serde_json::from_str::<DeliveryAddress>(text).ok()?;
        (address.receiver_id == registration.receiver_id
            && !pending.removed
            && pending.matches(&address.receiver_id, sender?, &address.pairing_id))
        .then_some(pending.attempt)
    }

    pub(super) fn apply_control(&self, kind: &str, text: &str) -> Result<bool, DeliveryStatus> {
        if kind == "error" {
            return Ok(false);
        }
        let registration = self
            .registration
            .as_deref()
            .ok_or(DeliveryStatus::Protocol)?;
        let DeliveryRegistration {
            store,
            receiver_id,
            senders,
            inbox,
        } = registration;
        match kind {
            "pairing_removed" => {
                let event: PairingRemoved =
                    serde_json::from_str(text).map_err(|_| DeliveryStatus::Protocol)?;
                if event.pairing_id.trim().is_empty() || event.sender_id.trim().is_empty() {
                    return Err(DeliveryStatus::Protocol);
                }
                let senders = senders.get().ok_or(DeliveryStatus::Disconnected)?;
                let known = match senders.matches_removal(&event.pairing_id, &event.sender_id) {
                    Ok(Some(true)) => true,
                    Ok(Some(false)) => return Err(DeliveryStatus::Protocol),
                    Ok(None) => pending_add::current_pending_add(store).is_some_and(|entry| {
                        entry.matches(receiver_id, &event.sender_id, &event.pairing_id)
                    }),
                    Err(_) => return Err(DeliveryStatus::Disconnected),
                };
                if known {
                    inbox
                        .lock()
                        .map_err(|_| DeliveryStatus::Disconnected)?
                        .remove_pairing(event.pairing_id.clone());
                }
                // A snapshot may be staging this exact association before it becomes visible.
                store.record_cleanup(Cleanup::PairingRemoved {
                    receiver_id: receiver_id.clone(),
                    pairing_id: event.pairing_id.clone(),
                    sender_id: event.sender_id.clone(),
                });
                if known {
                    pending_add::remove_pending_add(
                        store,
                        receiver_id,
                        &event.sender_id,
                        &event.pairing_id,
                    );
                }
                Ok(known)
            }
            "device_revoked" => {
                let event: DeviceRevoked =
                    serde_json::from_str(text).map_err(|_| DeliveryStatus::Protocol)?;
                Err(self.revoke_receiver(registration, event))
            }
            _ => Err(DeliveryStatus::Protocol),
        }
    }

    fn revoke_receiver(
        &self,
        registration: &DeliveryRegistration,
        event: DeviceRevoked,
    ) -> DeliveryStatus {
        let DeliveryRegistration {
            store,
            receiver_id,
            inbox,
            ..
        } = registration;
        if event.receiver_id != *receiver_id {
            return DeliveryStatus::Protocol;
        }
        let cancellation = self.cancellation.get().unwrap();
        let revoke = || {
            inbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .revoke();
            cancellation.cancel();
            store.record_cleanup(Cleanup::Revoked {
                receiver_id: event.receiver_id,
            });
        };
        if let Some(observer) = self.observer.get() {
            if !observer.accept_revocation(receiver_id, inbox, revoke) {
                cancellation.cancel();
                return DeliveryStatus::Disconnected;
            }
        } else {
            revoke();
        }
        DeliveryStatus::Revoked
    }
}

impl DeliveryWorker {
    pub fn start_authenticated(
        &self,
        store: &RegistrationStore,
        receiver_id: &str,
        inbox: Arc<Mutex<Inbox>>,
        target: OriginalTarget,
        model_service: Option<(&Service, &ReceiverCredential)>,
        test_code: fn() -> Option<&'static str>,
    ) -> &DeliveryQueue {
        let worker_store = store.clone();
        let worker_receiver = receiver_id.to_owned();
        let commands = match &target {
            OriginalTarget::Events(commands) => Some(commands.clone()),
            OriginalTarget::Host(_) => None,
        };
        let built_in = commands
            .as_ref()
            .and(model_service)
            .map(|(service, credential)| Arc::new(BuiltInAccess::new(service, credential)));
        let access = built_in.clone();
        self.start_ordered(
            store,
            receiver_id,
            inbox.clone(),
            (commands, built_in),
            move |mut queued, sender, envelope, cancelled, tasks| {
                if queued.incoming.pending_add.is_some()
                    && inbox
                        .lock()
                        .is_ok_and(|inbox| !inbox.accepts(envelope.pairing_id))
                {
                    return Ok(());
                }
                let arrival = queued.arrival();
                let (original, sender_name, authority) = worker_store.receive_authenticated(
                    &worker_receiver,
                    sender,
                    arrival,
                    envelope,
                    &inbox,
                )?;
                if cancelled.is_cancelled() {
                    return Ok(());
                }
                if let Some(code) = test_code() {
                    inbox
                        .lock()
                        .map_err(|_| DeliveryRejection::InboxUnavailable)?
                        .record_code(&original, code);
                }
                if !cancelled.is_cancelled() {
                    let message = original.from_sender(sender_name, &inbox);
                    match &target {
                        OriginalTarget::Events(commands) => commands.receive_authenticated(
                            message,
                            &inbox,
                            &worker_store,
                            (&worker_receiver, sender, authority),
                            (
                                queued.incoming.extraction.take(),
                                cancelled,
                                tasks,
                                access.as_ref(),
                            ),
                            queued.incoming.locked.take(),
                        ),
                        OriginalTarget::Host(notify) => {
                            if arrival.unlocked_epoch.is_some() && message.source.is_active() {
                                notify(message);
                            }
                        }
                    }
                }
                Ok(())
            },
        )
    }

    pub(crate) fn start_ordered(
        &self,
        store: &RegistrationStore,
        receiver_id: &str,
        inbox: Arc<Mutex<Inbox>>,
        (commands, built_in): (Option<Arc<Commands>>, Option<Arc<BuiltInAccess>>),
        process: impl Fn(
            QueuedDelivery,
            &str,
            Envelope<'_>,
            &DeliveryCancellation,
            &mut JoinSet<()>,
        ) -> Result<(), DeliveryRejection>
        + Send
        + 'static,
    ) -> &DeliveryQueue {
        let registration = Arc::new(DeliveryRegistration {
            store: store.clone(),
            receiver_id: receiver_id.to_owned(),
            senders: OnceLock::new(),
            inbox,
        });
        if let Ok(Some(index)) =
            store.watch_registered_pairing_senders(receiver_id, &registration.inbox)
        {
            let _ = registration.senders.set(index.senders);
        }
        let mut pending = pending_add::watch_pending_adds();
        let mut changes = store.watch_changes();
        let (requests, mut requested) = watch::channel(0u64);
        let (ready, status) = watch::channel((u64::MAX, u64::MAX, DeliveryStatus::Unregistered));
        let readiness = Readiness {
            changes: changes.clone(),
            requests: requests.clone(),
            status,
        };
        let watched = registration.clone();
        let run = move |mut receive: Deliveries, cancelled: DeliveryCancellation| async move {
            let store = &registration.store;
            let receiver_id = &registration.receiver_id;
            // Keep the request channel open while draining accepted work after disconnect.
            let _requests = requests;
            let refresh = |changes: &mut watch::Receiver<u64>,
                           requested: &mut watch::Receiver<u64>| {
                let revision = *changes.borrow_and_update();
                let request = *requested.borrow_and_update();
                ready.send_replace((revision, request, registration.connected_status()));
            };
            let mut held = VecDeque::new();
            let mut tasks = JoinSet::new();
            // A denied reconnect closes input, but a pending Sender can still be promoted.
            let mut drained = false;
            let mut retry_read = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(1),
                Duration::from_secs(1),
            );
            retry_read.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            while !drained || !held.is_empty() {
                let queued = tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => break,
                    _ = tasks.join_next(), if !tasks.is_empty() => continue,
                    _ = changes.changed() => {
                        if let Some(access) = &built_in {
                            access.registration_changed(store);
                        }
                        if drained {
                            changes.borrow_and_update();
                        } else {
                            refresh(&mut changes, &mut requested);
                        }
                        None
                    },
                    _ = requested.changed(), if !drained => {
                        refresh(&mut changes, &mut requested);
                        None
                    },
                    _ = retry_read.tick(), if !drained && (registration.senders.get().is_none()
                        || ready.borrow().2 == DeliveryStatus::RegistrationUnavailable) => {
                        refresh(&mut changes, &mut requested);
                        None
                    },
                    _ = pending.changed(), if !held.is_empty() => None,
                    queued = receive.recv(), if !drained => {
                        drained = queued.is_none();
                        queued
                    }
                };
                let mut process_one = |queued: QueuedDelivery| {
                    if cancelled.is_cancelled() {
                        return;
                    }
                    let result = match serde_json::from_str::<Delivery>(queued.text()) {
                        Ok(delivery) if delivery.receiver_id != *receiver_id => {
                            Err(DeliveryRejection::ReceiverMismatch)
                        }
                        Ok(delivery) => process(
                            queued,
                            &delivery.sender_id,
                            Envelope {
                                pairing_id: &delivery.pairing_id,
                                crypto_version: delivery.crypto_version,
                                nonce: &delivery.nonce,
                                ciphertext: &delivery.ciphertext,
                            },
                            &cancelled,
                            &mut tasks,
                        ),
                        Err(_) => Err(DeliveryRejection::InvalidEnvelope),
                    };
                    if cancelled.is_cancelled() {
                        return;
                    }
                    let needs_refresh = ready.borrow().2 != DeliveryStatus::Ready;
                    match result {
                        Err(category) => {
                            let _ = store.record_delivery_rejection(category);
                        }
                        Ok(()) if !drained && needs_refresh => {
                            refresh(&mut changes, &mut requested);
                        }
                        Ok(()) => {}
                    }
                };
                let active_attempt = pending
                    .borrow_and_update()
                    .get(store.path())
                    .filter(|entry| !entry.removed)
                    .map(|entry| entry.attempt.clone());
                held.extend(queued);
                for _ in 0..held.len() {
                    let queued: QueuedDelivery = held.pop_front().unwrap();
                    match (
                        queued.incoming.pending_add.as_ref(),
                        active_attempt.as_ref(),
                    ) {
                        (Some(attempt), Some(active)) if Arc::ptr_eq(active, attempt) => {
                            held.push_back(queued);
                        }
                        (Some(attempt), _) if !attempt.promoted() => {}
                        _ => process_one(queued),
                    }
                }
            }
            while tasks.join_next().await.is_some() {}
            if let Some(access) = &built_in {
                access.join_blocking().await;
            }
        };
        let queue = self.start(commands, Some(watched), run);
        assert!(queue.readiness.set(readiness).is_ok());
        queue
    }
}

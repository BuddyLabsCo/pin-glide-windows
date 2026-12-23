use std::{collections::VecDeque, sync::Mutex};

use pin_glide_wss::{Delivery, DeviceRevoked, PairingRemoved};
use serde::Deserialize;
use tokio::sync::watch;

use super::{DeliveryQueue, DeliveryWorker, QueuedDelivery};
use crate::{
    DeliveryStatus,
    delivery::{Arrival, Envelope, Inbox},
    registration::{Cleanup, DeliveryRejection, PairingSenders, RegistrationStore, pending_add},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeliveryAddress {
    receiver_id: String,
    pairing_id: String,
}

pub fn hold_pending_delivery(
    store: &RegistrationStore,
    receiver_id: &str,
    text: &str,
    sender_id: Option<&str>,
) -> bool {
    if let Some(pending) = pending_add::current_pending_add(store)
        && let Some(sender) = sender_id
        && let Ok(address) = serde_json::from_str::<DeliveryAddress>(text)
        && address.receiver_id == receiver_id
    {
        return pending.matches(receiver_id, sender, &address.pairing_id);
    }
    false
}

impl DeliveryWorker {
    pub fn apply_control(
        &self,
        store: &RegistrationStore,
        receiver_id: &str,
        senders: Option<&PairingSenders>,
        inbox: &Mutex<Inbox>,
        kind: &str,
        text: &str,
    ) -> Result<bool, DeliveryStatus> {
        match kind {
            "pairing_removed" => {
                let event: PairingRemoved =
                    serde_json::from_str(text).map_err(|_| DeliveryStatus::Protocol)?;
                if event.pairing_id.trim().is_empty() || event.sender_id.trim().is_empty() {
                    return Err(DeliveryStatus::Protocol);
                }
                let senders = senders.ok_or(DeliveryStatus::Disconnected)?;
                match senders.matches(&event.pairing_id, &event.sender_id) {
                    Ok(Some(true)) => {}
                    Ok(Some(false)) => return Err(DeliveryStatus::Protocol),
                    Ok(None) => return Ok(false),
                    Err(_) => return Err(DeliveryStatus::Disconnected),
                }
                inbox
                    .lock()
                    .map_err(|_| DeliveryStatus::Disconnected)?
                    .remove_pairing(event.pairing_id.clone());
                store.record_cleanup(Cleanup::PairingRemoved {
                    receiver_id: receiver_id.to_owned(),
                    pairing_id: event.pairing_id,
                    sender_id: event.sender_id,
                });
                Ok(true)
            }
            "device_revoked" => {
                let event: DeviceRevoked =
                    serde_json::from_str(text).map_err(|_| DeliveryStatus::Protocol)?;
                if event.receiver_id != receiver_id {
                    return Err(DeliveryStatus::Protocol);
                }
                self.cancel();
                inbox
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .revoke();
                store.record_cleanup(Cleanup::Revoked {
                    receiver_id: event.receiver_id,
                });
                Err(DeliveryStatus::Revoked)
            }
            _ => Ok(false),
        }
    }

    pub fn start_ordered(
        &self,
        store: &RegistrationStore,
        receiver_id: &str,
        process: impl Fn(
            Arrival,
            &str,
            Envelope<'_>,
            &watch::Receiver<bool>,
        ) -> Result<(), DeliveryRejection>
        + Send
        + 'static,
    ) -> &DeliveryQueue {
        let store = store.clone();
        let receiver_id = receiver_id.to_owned();
        let mut pending = pending_add::watch_pending_adds();
        self.start(move |mut receive, mut cancelled| async move {
            let mut held = VecDeque::new();
            // A denied reconnect closes input, but a pending Sender can still be promoted.
            let mut drained = false;
            while !drained || !held.is_empty() {
                let queued = tokio::select! {
                    biased;
                    _ = cancelled.wait_for(|stop| *stop) => break,
                    _ = pending.changed(), if !held.is_empty() => None,
                    queued = receive.recv(), if !drained => {
                        drained = queued.is_none();
                        queued
                    }
                };
                let process_one =
                    |queued: QueuedDelivery, delivery: Result<Delivery, DeliveryRejection>| {
                        if *cancelled.borrow() {
                            return;
                        }
                        let result = delivery.and_then(|delivery| {
                            process(
                                queued.arrival(),
                                &delivery.sender_id,
                                Envelope {
                                    pairing_id: &delivery.pairing_id,
                                    crypto_version: delivery.crypto_version,
                                    nonce: &delivery.nonce,
                                    ciphertext: &delivery.ciphertext,
                                },
                                &cancelled,
                            )
                        });
                        if !*cancelled.borrow()
                            && let Err(category) = result
                        {
                            let _ = store.record_delivery_rejection(category);
                        }
                    };
                let snapshot = pending.borrow_and_update().get(store.path()).cloned();
                let is_pending = |delivery: &Delivery| {
                    snapshot.as_ref().is_some_and(|entry| {
                        entry.matches(
                            &delivery.receiver_id,
                            &delivery.sender_id,
                            &delivery.pairing_id,
                        )
                    })
                };
                for _ in 0..held.len() {
                    let (queued, delivery) = held.pop_front().unwrap();
                    if is_pending(&delivery) {
                        held.push_back((queued, delivery));
                    } else {
                        process_one(queued, Ok(delivery));
                    }
                }
                let Some(queued) = queued else { continue };
                match serde_json::from_str::<Delivery>(queued.text()) {
                    Ok(delivery) if delivery.receiver_id != receiver_id => {
                        process_one(queued, Err(DeliveryRejection::ReceiverMismatch));
                    }
                    Ok(delivery) if queued.held() && is_pending(&delivery) => {
                        held.push_back((queued, delivery));
                    }
                    Ok(delivery) => process_one(queued, Ok(delivery)),
                    Err(_) => process_one(queued, Err(DeliveryRejection::InvalidEnvelope)),
                }
            }
        })
    }
}

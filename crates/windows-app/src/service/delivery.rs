use std::{collections::VecDeque, sync::Arc};

use pin_glide_wss::{Delivery, DeviceRevoked, PairingRemoved};
use receiver_core::{
    delivery::{Arrival, Envelope, Inbox, Original},
    service::delivery::{DeliveryHost, DeliveryQueue, Power, QueuedDelivery},
};
use serde::Deserialize;
use tokio::sync::watch;

use super::{DeliveryStatus, pairing_operation::ProgressUpdates, reconnect::Connectivity};
use crate::storage::{Cleanup, DeliveryRejection, PairingSenders, RegistrationStore, pending_add};

#[cfg(test)]
mod tests;

pub(super) struct Receiver<'a> {
    pub(super) queue: DeliveryQueue,
    updates: &'a ProgressUpdates,
    store: RegistrationStore,
    receiver_id: String,
    pairing_senders: Option<Arc<PairingSenders>>,
}

impl DeliveryHost for Receiver<'_> {
    fn unlocked_epoch(&self) -> Option<u64> {
        (self.updates.unlocked_epoch)()
    }

    fn delivery_status(&self, status: DeliveryStatus) {
        self.updates.delivery_status(status);
    }

    fn control(&self, kind: &str, text: &str) -> Result<(), DeliveryStatus> {
        let updates = self.updates;
        match kind {
            "pairing_removed" => {
                let event: PairingRemoved =
                    serde_json::from_str(text).map_err(|_| DeliveryStatus::Protocol)?;
                if event.pairing_id.trim().is_empty() || event.sender_id.trim().is_empty() {
                    return Err(DeliveryStatus::Protocol);
                }
                let senders = self
                    .pairing_senders
                    .as_ref()
                    .ok_or(DeliveryStatus::Disconnected)?;
                match senders.matches(&event.pairing_id, &event.sender_id) {
                    Ok(Some(true)) => {}
                    Ok(Some(false)) => return Err(DeliveryStatus::Protocol),
                    Ok(None) => return Ok(()),
                    Err(_) => return Err(DeliveryStatus::Disconnected),
                }
                updates
                    .inbox
                    .lock()
                    .map_err(|_| DeliveryStatus::Disconnected)?
                    .remove_pairing(event.pairing_id.clone());
                self.store.record_cleanup(Cleanup::PairingRemoved {
                    receiver_id: self.receiver_id.clone(),
                    pairing_id: event.pairing_id,
                    sender_id: event.sender_id,
                });
                updates.refresh_delivery();
                Ok(())
            }
            "device_revoked" => {
                let event: DeviceRevoked =
                    serde_json::from_str(text).map_err(|_| DeliveryStatus::Protocol)?;
                if event.receiver_id != self.receiver_id {
                    return Err(DeliveryStatus::Protocol);
                }
                updates.cancel_authentication.send_replace(true);
                updates
                    .inbox
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .revoke();
                self.store.record_cleanup(Cleanup::Revoked {
                    receiver_id: event.receiver_id,
                });
                Err(DeliveryStatus::Revoked)
            }
            _ => Ok(()),
        }
    }

    fn hold(&self, text: &str, sender_id: Option<&str>) -> bool {
        if let Some(pending) = pending_add::current_pending_add(&self.store)
            && let Some(sender) = sender_id
            && let Ok(address) = serde_json::from_str::<DeliveryAddress>(text)
            && address.receiver_id == self.receiver_id
        {
            return pending.matches(&self.receiver_id, sender, &address.pairing_id);
        }
        false
    }
}

pub(super) struct ReceiverPower<'a>(pub(super) &'a mut watch::Receiver<Connectivity>);

impl Power for ReceiverPower<'_> {
    fn current(&self) -> (bool, u64) {
        let state = self.0.borrow();
        (state.suspended, state.resumes)
    }

    async fn changed(&mut self, suspended: bool, resumes: u64) {
        let _ = self
            .0
            .wait_for(|state| {
                state.suspended != suspended || (!suspended && state.resumes != resumes)
            })
            .await;
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeliveryAddress {
    receiver_id: String,
    pairing_id: String,
}

#[cfg(windows)]
pub(super) fn sender_label(
    store: &RegistrationStore,
    pairing_id: &str,
) -> std::io::Result<Option<String>> {
    Ok(store.metadata()?.sender_name(pairing_id).map(str::to_owned))
}

#[cfg(all(test, windows))]
#[test]
fn sender_labels_and_registration_presence_need_no_key_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let mut storage = crate::storage::platform_storage(directory.path().into());
    storage.unprotect = |_| panic!("a metadata read recovered protected material");
    let store = RegistrationStore::from_storage(storage);
    assert!(!store.metadata().unwrap().has_registration);
    std::fs::write(
        &path,
        r#"{"version":4,"receiver_id":"receiver","protected_receiver_token":[1],"active_pairings":{
            "pair-1":{"sender_id":"sender-1","protected_key":[2],"name":"Old"},
            "pair-2":{"sender_id":"sender-2","protected_key":[3],"name":"Other"}
        }}"#,
    )
    .unwrap();
    assert!(store.metadata().unwrap().has_registration);
    assert_eq!(
        sender_label(&store, "pair-1").unwrap().as_deref(),
        Some("Old")
    );
    store
        .rename_sender("pair-1", &"Office".encode_utf16().collect::<Vec<_>>())
        .unwrap();
    assert_eq!(
        sender_label(&store, "pair-1").unwrap().as_deref(),
        Some("Office")
    );
    assert_eq!(sender_label(&store, "sender-1").unwrap(), None);
}

pub(super) fn start_processing<'a>(
    store: &RegistrationStore,
    updates: &'a ProgressUpdates,
    receiver_id: String,
) -> Receiver<'a> {
    let (queue, mut receive) = DeliveryQueue::channel();
    let receiver = Receiver {
        queue,
        updates,
        store: store.clone(),
        pairing_senders: store.watch_pairing_senders(&receiver_id).ok(),
        receiver_id: receiver_id.clone(),
    };
    let store = store.clone();
    let inbox = updates.inbox.clone();
    let notify = updates.notify_sms.clone();
    let mut cancelled = updates.cancel_authentication.subscribe();
    let mut pending = pending_add::watch_pending_adds();
    let runtime = tokio::runtime::Handle::current();
    let worker = tokio::task::spawn_blocking(move || {
        let mut held = VecDeque::new();
        runtime.block_on(async {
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
                let process =
                    |queued: QueuedDelivery, delivery: Result<Delivery, DeliveryRejection>| {
                        if *cancelled.borrow() {
                            return;
                        }
                        let result = delivery.and_then(|delivery| {
                            authenticate(&receiver_id, delivery, queued.arrival(), &store, &inbox)
                        });
                        if *cancelled.borrow() {
                            return;
                        }
                        match result {
                            Ok((original, sender_name)) => {
                                notify(original.from_sender(sender_name, &inbox))
                            }
                            Err(category) => {
                                let _ = store.record_delivery_rejection(category);
                            }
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
                        process(queued, Ok(delivery));
                    }
                }
                let Some(queued) = queued else { continue };
                match serde_json::from_str::<Delivery>(queued.text()) {
                    Ok(delivery) if delivery.receiver_id != receiver_id => {
                        process(queued, Err(DeliveryRejection::ReceiverMismatch));
                    }
                    Ok(delivery) if queued.held() && is_pending(&delivery) => {
                        held.push_back((queued, delivery));
                    }
                    Ok(delivery) => process(queued, Ok(delivery)),
                    Err(_) => process(queued, Err(DeliveryRejection::InvalidEnvelope)),
                }
            }
        });
    });
    updates
        .authentication
        .set(worker)
        .expect("one authentication worker per delivery operation");
    receiver
}

fn authenticate(
    receiver_id: &str,
    delivery: Delivery,
    arrival: Arrival,
    store: &RegistrationStore,
    inbox: &std::sync::Mutex<Inbox>,
) -> Result<(Original, String), DeliveryRejection> {
    let (original, sender_name) = store.receive(
        receiver_id,
        &delivery.sender_id,
        arrival,
        Envelope {
            pairing_id: &delivery.pairing_id,
            crypto_version: delivery.crypto_version,
            nonce: &delivery.nonce,
            ciphertext: &delivery.ciphertext,
        },
        inbox,
    )?;
    #[cfg(all(windows, debug_assertions))]
    if let Some(code) = crate::test_environment::take_test_code() {
        inbox
            .lock()
            .map_err(|_| DeliveryRejection::InboxUnavailable)?
            .record_code(&original, code);
    }
    Ok((original, sender_name))
}

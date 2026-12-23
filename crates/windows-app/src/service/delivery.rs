use std::sync::Arc;

use super::{DeliveryStatus, pairing_operation::ProgressUpdates};
use crate::storage::{PairingSenders, RegistrationStore};
#[cfg(all(windows, debug_assertions))]
use receiver_core::registration::DeliveryRejection;
use receiver_core::service::delivery::{DeliveryHost, DeliveryQueue, hold_pending_delivery};

#[cfg(test)]
mod tests;

pub(super) struct Receiver<'a> {
    pub(super) queue: &'a DeliveryQueue,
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
        if updates.authentication.apply_control(
            &self.store,
            &self.receiver_id,
            self.pairing_senders.as_deref(),
            &updates.inbox,
            kind,
            text,
        )? {
            updates.refresh_delivery();
        }
        Ok(())
    }

    fn hold(&self, text: &str, sender_id: Option<&str>) -> bool {
        hold_pending_delivery(&self.store, &self.receiver_id, text, sender_id)
    }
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
    let pairing_senders = store.watch_pairing_senders(&receiver_id).ok();
    let worker_store = store.clone();
    let worker_receiver_id = receiver_id.clone();
    let inbox = updates.inbox.clone();
    let notify = updates.notify_sms.clone();
    let queue = updates.authentication.start_ordered(
        store,
        &receiver_id,
        move |arrival, sender_id, envelope, cancelled| {
            let (original, sender_name) =
                worker_store.receive(&worker_receiver_id, sender_id, arrival, envelope, &inbox)?;
            #[cfg(all(windows, debug_assertions))]
            if let Some(code) = crate::test_environment::take_test_code() {
                inbox
                    .lock()
                    .map_err(|_| DeliveryRejection::InboxUnavailable)?
                    .record_code(&original, code);
            }
            if !*cancelled.borrow() {
                notify(original.from_sender(sender_name, &inbox));
            }
            Ok(())
        },
    );
    Receiver {
        queue,
        updates,
        store: store.clone(),
        pairing_senders,
        receiver_id,
    }
}

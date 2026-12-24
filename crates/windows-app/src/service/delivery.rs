use super::{DeliveryStatus, pairing_operation::ProgressUpdates};
use crate::storage::RegistrationStore;
use receiver_core::{
    registration::ReceiverCredential,
    service::{
        Service,
        delivery::{DeliveryHost, DeliveryQueue},
    },
};

#[cfg(test)]
mod tests;

impl DeliveryHost for ProgressUpdates {
    fn unlocked_epoch(&self) -> Option<u64> {
        (self.unlocked_epoch)()
    }

    fn delivery_status(&self, status: DeliveryStatus) {
        self.delivery_status(status);
    }

    fn registration_changed(&self) {
        self.refresh_delivery();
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
    service: &Service,
    credential: &ReceiverCredential,
) -> &'a DeliveryQueue {
    updates.attach_delivery_inbox();
    updates.authentication.start_authenticated(
        store,
        credential.receiver_id(),
        updates.inbox.clone(),
        updates.original_target.clone(),
        Some((service, credential)),
        || {
            #[cfg(all(windows, debug_assertions))]
            {
                crate::test_environment::take_test_code()
            }
            #[cfg(not(all(windows, debug_assertions)))]
            {
                None
            }
        },
    )
}

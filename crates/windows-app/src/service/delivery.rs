#[cfg(test)]
mod tests;

#[cfg(all(test, windows))]
#[test]
fn sender_labels_and_registration_presence_need_no_key_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registration.json");
    struct NoUnprotect(std::sync::Arc<dyn receiver_core::SecretProtector>);
    impl receiver_core::SecretProtector for NoUnprotect {
        fn protect(&self, plaintext: &[u8]) -> std::io::Result<Vec<u8>> {
            self.0.protect(plaintext)
        }
        fn unprotect(&self, _: &[u8]) -> std::io::Result<zeroize::Zeroizing<Vec<u8>>> {
            panic!("a metadata read recovered protected material");
        }
    }
    let storage = crate::storage::platform_storage(directory.path().into());
    let storage = receiver_core::Storage::new(
        storage.directory,
        std::sync::Arc::new(NoUnprotect(storage.protector)),
    );
    use crate::storage::RegistrationStore;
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
    let store = receiver_core::ReceiverRegistration::for_test(store);
    assert_eq!(
        store.sender_label("pair-1").unwrap().as_deref(),
        Some("Old")
    );
    store
        .rename_sender("pair-1", &"Office".encode_utf16().collect::<Vec<_>>())
        .unwrap();
    assert_eq!(
        store.sender_label("pair-1").unwrap().as_deref(),
        Some("Office")
    );
    assert_eq!(store.sender_label("sender-1").unwrap(), None);
}

pub(crate) fn test_code() -> Option<&'static str> {
    #[cfg(all(windows, debug_assertions))]
    {
        crate::test_environment::take_test_code()
    }
    #[cfg(not(all(windows, debug_assertions)))]
    {
        None
    }
}

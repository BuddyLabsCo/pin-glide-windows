use std::fs;

use serde_json::{Value, json};

use crate::{Storage, registration::RegistrationStore};

pub(crate) const TOKEN: &str = "R";

pub(crate) fn store_with(
    directory: &tempfile::TempDir,
    change: impl FnOnce(&mut Value),
) -> RegistrationStore {
    let store = RegistrationStore::from_storage(fixture_storage(directory));
    let mut saved = json!({
        "version": 4, "receiver_id": "receiver", "protected_receiver_token": TOKEN.as_bytes(),
        "active_pairings": {}
    });
    change(&mut saved);
    fs::write(store.path(), saved.to_string()).unwrap();
    store
}

pub(crate) fn fixture_storage(directory: &tempfile::TempDir) -> Storage {
    Storage {
        directory: directory.path().to_owned(),
        protect: |bytes| Ok(bytes.to_vec()),
        unprotect: |bytes| Ok(zeroize::Zeroizing::new(bytes.to_vec())),
    }
}

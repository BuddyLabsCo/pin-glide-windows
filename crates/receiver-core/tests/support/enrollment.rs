use std::time::SystemTime;

use receiver_core::registration::{Enrollment, PairingReference, RegistrationStore};

pub const PAIRING_KEY: [u8; 32] = [42; 32];

pub fn stage_enrollment(
    store: &RegistrationStore,
    pairing: &PairingReference<'_>,
    expires_at: SystemTime,
) -> Enrollment {
    store
        .commit_provisional(pairing, &PAIRING_KEY, false)
        .unwrap();
    Enrollment::new(
        "https://fixture.invalid".into(),
        pairing.session_id.into(),
        pairing.receiver_id.into(),
        "operation".into(),
        expires_at,
        (store.storage().protect)(b"restricted").unwrap(),
    )
}

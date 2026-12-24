use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub enum Cleanup {
    AddSenderRollback {
        session_id: String,
        receiver_id: String,
    },
    PairingRemoved {
        receiver_id: String,
        pairing_id: String,
        sender_id: String,
    },
    Revoked {
        receiver_id: String,
    },
    CredentialRejected {
        receiver_id: String,
        protected_token: Vec<u8>,
    },
}

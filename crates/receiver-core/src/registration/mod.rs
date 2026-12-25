use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufReader},
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    Storage,
    delivery::{
        Arrival, Envelope, Inbox, Original, ReceiveError, authenticate_original, usable_correlation,
    },
    storage::replace_json,
};

mod add_sender;
#[cfg(feature = "test-support")]
pub use add_sender::AddSenderCheckpoint;
mod diagnostics;
pub use diagnostics::DeliveryRejection;
pub(crate) use diagnostics::ExtractionFailure;
mod changes;
pub use changes::ReceiverStartup;
mod cleanup;
mod host;
pub use cleanup::Cleanup;
pub(crate) use cleanup::SnapshotUpdate;
pub use host::ReceiverRegistration;
mod credential;
pub use credential::ReceiverCredential;
pub(crate) use credential::{CredentialRejection, ModelAuthority};
mod enrollment;
pub use enrollment::Enrollment;
mod pairing_senders;
pub use pairing_senders::PairingSenders;
pub mod pending_add;
mod sender_names;
pub use sender_names::SenderNameError;

const CURRENT_VERSION: u32 = 6;
static WRITER: Mutex<()> = Mutex::new(());

#[derive(Clone)]
pub struct RegistrationStore {
    path: PathBuf,
    storage: Storage,
    changes: std::sync::Arc<changes::RegistrationChanges>,
    #[cfg(test)]
    pub(crate) before_parse: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) before_model_authority: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) before_reconcile: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    #[cfg(feature = "test-support")]
    before_add_sender: Option<add_sender::AddSenderHook>,
    #[cfg(test)]
    pub(crate) before_repair_persist: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) extraction_diagnostic: Option<tokio::sync::mpsc::UnboundedSender<bool>>,
}

type DeliveryTarget = (Zeroizing<[u8; 32]>, String, Option<ModelAuthority>);

pub struct PairingReference<'a> {
    pub session_id: &'a str,
    pub receiver_id: &'a str,
    pub pairing_id: &'a str,
    pub sender_id: &'a str,
}

#[derive(Debug, Eq, PartialEq)]
pub struct SenderDevice {
    pub pairing_id: String,
    pub name: String,
    pub needs_repair: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub struct RegistrationSnapshot {
    pub status: RegistrationStatus,
    pub pairings: Vec<SenderDevice>,
}

pub struct RegistrationMetadata {
    #[cfg(any(test, feature = "test-support"))]
    pub has_registration: bool,
    names: BTreeMap<String, String>,
}

impl RegistrationMetadata {
    pub fn sender_name(&self, pairing_id: &str) -> Option<&str> {
        self.names.get(pairing_id).map(String::as_str)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegistrationStatus {
    Unregistered,
    Registered,
    MissingCredential,
    Malformed,
    Unavailable,
    Revoked,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProtectedPairing {
    sender_id: String,
    protected_key: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

impl ProtectedPairing {
    fn key(&self, storage: &Storage) -> Option<Zeroizing<[u8; 32]>> {
        let bytes = (storage.unprotect)(&self.protected_key).ok()?;
        let mut key = Zeroizing::new([0; 32]);
        key.as_mut_slice()
            .copy_from_slice(<&[u8; 32]>::try_from(bytes.as_slice()).ok()?);
        Some(key)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProvisionalPairing {
    session_id: String,
    receiver_id: String,
    pairing_id: String,
    sender_id: String,
    protected_key: Vec<u8>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    version: u32,
    receiver_id: Option<String>,
    protected_receiver_token: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    receiver_revoked: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    receiver_credential_rejected: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    recovery_refresh_pending: bool,
    active_pairings: BTreeMap<String, ProtectedPairing>,
    provisional_pairing: Option<ProvisionalPairing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enrollment: Option<Enrollment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRegistration {
    version: u32,
    receiver_id: Option<String>,
    protected_receiver_token: Option<Vec<u8>>,
    active_pairings: BTreeMap<String, ProtectedPairing>,
}

impl RegistrationStore {
    pub fn new(path: PathBuf, storage: Storage) -> Self {
        Self {
            changes: changes::for_path(&path),
            #[cfg(test)]
            before_parse: None,
            #[cfg(test)]
            before_model_authority: None,
            #[cfg(any(test, feature = "test-support"))]
            before_reconcile: None,
            #[cfg(feature = "test-support")]
            before_add_sender: None,
            #[cfg(test)]
            before_repair_persist: None,
            #[cfg(test)]
            extraction_diagnostic: None,
            path,
            storage,
        }
    }

    pub fn from_storage(storage: Storage) -> Self {
        Self::new(storage.directory.join("registration.json"), storage)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    pub fn commit_provisional(
        &self,
        reference: &PairingReference<'_>,
        key: &[u8; 32],
        adding_sender: bool,
    ) -> io::Result<()> {
        let pairing = ProvisionalPairing {
            session_id: reference.session_id.into(),
            receiver_id: reference.receiver_id.into(),
            pairing_id: reference.pairing_id.into(),
            sender_id: reference.sender_id.into(),
            protected_key: (self.storage.protect)(key)?,
        };
        if !adding_sender {
            return self.stage_enrollment_key(pairing);
        }
        self.stage_add_sender(reference, pairing)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn receive(
        &self,
        receiver_id: &str,
        sender_id: &str,
        arrival: Arrival,
        envelope: Envelope<'_>,
        inbox: &Mutex<Inbox>,
    ) -> Result<(Original, String), DeliveryRejection> {
        self.receive_authenticated(receiver_id, sender_id, arrival, envelope, inbox)
            .map(|(original, name, _)| (original, name))
    }

    pub(crate) fn receive_authenticated(
        &self,
        receiver_id: &str,
        sender_id: &str,
        arrival: Arrival,
        envelope: Envelope<'_>,
        inbox: &Mutex<Inbox>,
    ) -> Result<(Original, String, Option<ModelAuthority>), DeliveryRejection> {
        let accepts = |pairing_id: &str| {
            inbox
                .lock()
                .map(|inbox| inbox.accepts(pairing_id))
                .map_err(|_| DeliveryRejection::InboxUnavailable)
        };
        let target = accepts(envelope.pairing_id)?
            .then(|| self.delivery_target(receiver_id, envelope.pairing_id, sender_id))
            .flatten();
        let (key, name, authority) = match target {
            Some((key, name, authority)) => (Some(key), name, authority),
            None => (None, String::new(), None),
        };
        // Decrypt and parse without holding the lock needed by verified removal.
        let original = authenticate_original(
            arrival,
            envelope,
            key,
            #[cfg(test)]
            self.before_parse.as_deref(),
        )
        .map_err(DeliveryRejection::Receive)?;
        if !accepts(&original.pairing_id)? {
            return Err(DeliveryRejection::Receive(
                ReceiveError::PairingKeyUnavailable,
            ));
        }
        Ok((original, name, authority))
    }

    fn delivery_target(
        &self,
        receiver_id: &str,
        pairing_id: &str,
        sender_id: &str,
    ) -> Option<DeliveryTarget> {
        let mut stored = self.read().ok()?;
        if stored.recovery_refresh_pending || stored.receiver_id.as_deref() != Some(receiver_id) {
            return None;
        }
        let pairing = stored.active_pairings.remove(pairing_id)?;
        if pairing.sender_id != sender_id || !usable_correlation(sender_id) {
            return None;
        }
        let key = pairing.key(&self.storage);
        if key.is_none() {
            self.changed();
        }
        let authority = stored
            .protected_receiver_token
            .filter(|token| !token.is_empty())
            .map(|token| ModelAuthority(token, pairing.protected_key));
        Some((key?, pairing.name?, authority))
    }

    pub fn receiver_credential(&self) -> io::Result<ReceiverCredential> {
        self.read()?.credential(self)
    }

    pub fn metadata(&self) -> io::Result<RegistrationMetadata> {
        let stored = self.read()?;
        Ok(RegistrationMetadata {
            #[cfg(any(test, feature = "test-support"))]
            has_registration: stored.has_registration(),
            names: stored
                .active_pairings
                .into_iter()
                .filter(|_| !stored.recovery_refresh_pending)
                .filter_map(|(id, pairing)| pairing.name.map(|name| (id, name)))
                .collect(),
        })
    }

    pub fn delete_unreadable_pairing(&self, pairing_id: &str) -> io::Result<()> {
        self.update(
            |next| -> io::Result<()> {
                let pairing = next
                    .active_pairings
                    .get(pairing_id)
                    .ok_or(io::ErrorKind::NotFound)?;
                if pairing.key(&self.storage).is_some() {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                next.active_pairings.remove(pairing_id);
                Ok(())
            },
            |committed, ()| {
                if let Some(receiver_id) = &committed.receiver_id {
                    self.refresh_pairing_watch(committed, receiver_id, Some(pairing_id));
                }
                self.changed();
            },
        )?;
        Ok(())
    }

    pub fn receiver_authorization_failure(&self) -> Option<crate::DeliveryStatus> {
        self.read().ok()?.authorization_failure()
    }

    fn update<Value, Error>(
        &self,
        change: impl FnOnce(&mut Registration) -> Result<Value, Error>,
        after_commit: impl FnOnce(&Registration, &Value),
    ) -> Result<Value, Error>
    where
        Error: From<io::Error>,
    {
        let _writer = registration_writer()?;
        let mut next = self.read()?;
        self.normalize_for_write(&mut next)?;
        let value = change(&mut next)?;
        replace_json(&self.path, &next)?;
        after_commit(&next, &value);
        Ok(value)
    }

    fn normalize_for_write(&self, next: &mut Registration) -> io::Result<()> {
        if next.enrollment.is_some() && next.checked_enrollment(&self.path)?.is_none() {
            next.enrollment = None;
            next.provisional_pairing = None;
        }
        next.version = CURRENT_VERSION;
        Ok(())
    }

    fn read(&self) -> io::Result<Registration> {
        self.read_committed(Self::read_file)
    }

    fn read_committed(
        &self,
        read: impl Fn(&Path) -> io::Result<Registration>,
    ) -> io::Result<Registration> {
        self.read_with_cleanup(
            || read(&self.path),
            |registration, cleanup| {
                for event in cleanup {
                    event.apply(registration);
                }
            },
        )
    }

    fn read_with_cleanup(
        &self,
        read: impl Fn() -> io::Result<Registration>,
        apply: impl FnOnce(&mut Registration, Vec<Cleanup>),
    ) -> io::Result<Registration> {
        // Retry if accepting or retiring a journal entry overlapped the file reads.
        loop {
            let before = self.cleanup_revision();
            let cleanup = self.known_cleanup()?;
            let mut registration = read()?;
            if before == self.cleanup_revision() {
                apply(&mut registration, cleanup);
                return Ok(registration);
            }
        }
    }

    fn read_file(path: &Path) -> io::Result<Registration> {
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Registration::default());
            }
            Err(error) => return Err(error),
        };
        #[derive(Deserialize)]
        struct Version {
            version: u32,
        }
        let Version { version } = serde_json::from_reader(BufReader::new(&file))?;
        use io::Seek;
        file.rewind()?;
        let mut stored = match version {
            1 => {
                let legacy: LegacyRegistration = serde_json::from_reader(BufReader::new(file))?;
                if legacy.version != 1 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Registration {
                    version: CURRENT_VERSION,
                    receiver_id: legacy.receiver_id,
                    protected_receiver_token: legacy.protected_receiver_token,
                    active_pairings: legacy.active_pairings,
                    ..Registration::default()
                }
            }
            2..=CURRENT_VERSION => {
                let stored: Registration = serde_json::from_reader(BufReader::new(file))?;
                if stored.version != version || (version == 2 && stored.enrollment.is_some()) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                stored
            }
            _ => return Err(io::ErrorKind::Unsupported.into()),
        };
        stored.backfill_sender_names();
        Ok(stored)
    }
}

fn registration_writer() -> io::Result<std::sync::MutexGuard<'static, ()>> {
    WRITER
        .lock()
        .map_err(|_| io::Error::other("registration writer is unavailable"))
}

fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl Registration {
    fn authorization_failure(&self) -> Option<crate::DeliveryStatus> {
        if self.receiver_revoked {
            Some(crate::DeliveryStatus::Revoked)
        } else if self.receiver_credential_rejected {
            Some(crate::DeliveryStatus::Credential)
        } else {
            None
        }
    }

    fn has_registration(&self) -> bool {
        self.receiver_revoked
            || self.receiver_id.is_some()
            || self.protected_receiver_token.is_some()
            || !self.active_pairings.is_empty()
    }

    fn credential(&self, store: &RegistrationStore) -> io::Result<ReceiverCredential> {
        if self.receiver_revoked || self.receiver_credential_rejected {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (Some(id), Some(protected)) = (&self.receiver_id, &self.protected_receiver_token)
        else {
            return Err(io::ErrorKind::NotFound.into());
        };
        ReceiverCredential::recover(store, id, protected, false, self.recovery_refresh_pending)
    }
}

impl Default for Registration {
    fn default() -> Self {
        Self {
            version: CURRENT_VERSION,
            receiver_id: None,
            protected_receiver_token: None,
            receiver_revoked: false,
            receiver_credential_rejected: false,
            recovery_refresh_pending: false,
            active_pairings: BTreeMap::new(),
            provisional_pairing: None,
            enrollment: None,
        }
    }
}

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

mod diagnostics;
pub use diagnostics::DeliveryRejection;
mod changes;
mod cleanup;
pub use cleanup::Cleanup;
mod enrollment;
pub use enrollment::Enrollment;
mod pairing_senders;
pub use pairing_senders::PairingSenders;
pub mod pending_add;
mod sender_names;
pub use sender_names::SenderNameError;

const CURRENT_VERSION: u32 = 4;
static WRITER: Mutex<()> = Mutex::new(());

#[derive(Clone)]
pub struct RegistrationStore {
    path: PathBuf,
    storage: Storage,
    changes: changes::RegistrationChanges,
    #[cfg(test)]
    pub(crate) before_parse: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

pub struct PairingReference<'a> {
    pub session_id: &'a str,
    pub receiver_id: &'a str,
    pub pairing_id: &'a str,
    pub sender_id: &'a str,
}

pub struct ReceiverCredential {
    receiver_id: String,
    pub(crate) token: Zeroizing<String>,
}

impl ReceiverCredential {
    fn recover(storage: &Storage, receiver_id: &str, protected: &[u8]) -> io::Result<Self> {
        let bytes = (storage.unprotect)(protected)?;
        let token = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
        Self::new(receiver_id, token)
    }

    pub fn new(receiver_id: &str, token: &str) -> io::Result<Self> {
        if receiver_id.is_empty() || token.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            receiver_id: receiver_id.into(),
            token: Zeroizing::new(token.into()),
        })
    }

    pub fn receiver_id(&self) -> &str {
        &self.receiver_id
    }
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
        self.update(|next| {
            if next.enrollment.is_some() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            next.validate_new_sender(&pairing)?;
            next.provisional_pairing = Some(pairing);
            Ok::<(), io::Error>(())
        })?;
        self.remember_pairing_sender(reference);
        Ok(())
    }

    pub fn finish_add_sender(
        &self,
        session_id: &str,
        receiver_id: &str,
        completed: bool,
    ) -> io::Result<Option<String>> {
        let result = self.update(|next| -> io::Result<Option<String>> {
            if next.enrollment.is_some() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let pairing = next
                .provisional_pairing
                .take()
                .filter(|pairing| {
                    pairing.session_id == session_id && pairing.receiver_id == receiver_id
                })
                .ok_or(io::ErrorKind::NotFound)?;
            if !completed {
                return Ok(None);
            }
            next.validate_new_sender(&pairing)?;
            let pairing_id = pairing.pairing_id;
            next.active_pairings.insert(
                pairing_id.clone(),
                ProtectedPairing {
                    sender_id: pairing.sender_id,
                    protected_key: pairing.protected_key,
                    name: Some(next.first_available_name()),
                },
            );
            Ok(Some(pairing_id))
        })?;
        if result.is_some() {
            self.changed();
        }
        Ok(result)
    }

    pub fn receive(
        &self,
        receiver_id: &str,
        sender_id: &str,
        arrival: Arrival,
        envelope: Envelope<'_>,
        inbox: &Mutex<Inbox>,
    ) -> Result<(Original, String), DeliveryRejection> {
        let accepts = |pairing_id: &str| {
            inbox
                .lock()
                .map(|inbox| inbox.accepts(pairing_id))
                .map_err(|_| DeliveryRejection::InboxUnavailable)
        };
        let target = accepts(envelope.pairing_id)?
            .then(|| self.delivery_target(receiver_id, envelope.pairing_id, sender_id))
            .flatten();
        let (key, name) = target.unzip();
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
        Ok((original, name.unwrap_or_default()))
    }

    fn delivery_target(
        &self,
        receiver_id: &str,
        pairing_id: &str,
        sender_id: &str,
    ) -> Option<(Zeroizing<[u8; 32]>, String)> {
        let mut stored = self.read().ok()?;
        if stored.receiver_id.as_deref() != Some(receiver_id) {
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
        Some((key?, pairing.name?))
    }

    pub fn receiver_credential(&self) -> io::Result<ReceiverCredential> {
        self.read()?.credential(&self.storage)
    }

    pub fn metadata(&self) -> io::Result<RegistrationMetadata> {
        let stored = self.read()?;
        Ok(RegistrationMetadata {
            has_registration: stored.has_registration(),
            names: stored
                .active_pairings
                .into_iter()
                .filter_map(|(id, pairing)| pairing.name.map(|name| (id, name)))
                .collect(),
        })
    }

    pub fn snapshot(&self) -> io::Result<RegistrationSnapshot> {
        let stored = self.read()?;
        let status = if stored.receiver_revoked {
            RegistrationStatus::Revoked
        } else if !stored.has_registration() {
            RegistrationStatus::Unregistered
        } else if stored.credential(&self.storage).is_ok() {
            RegistrationStatus::Registered
        } else {
            RegistrationStatus::MissingCredential
        };
        let pairings = stored
            .active_pairings
            .into_iter()
            .map(|(pairing_id, pairing)| SenderDevice {
                pairing_id,
                needs_repair: pairing.key(&self.storage).is_none(),
                name: pairing.name.unwrap_or_default(),
            })
            .collect();
        Ok(RegistrationSnapshot { status, pairings })
    }

    pub fn delete_unreadable_pairing(&self, pairing_id: &str) -> io::Result<()> {
        self.update(|next| -> io::Result<()> {
            let pairing = next
                .active_pairings
                .get(pairing_id)
                .ok_or(io::ErrorKind::NotFound)?;
            if pairing.key(&self.storage).is_some() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            next.active_pairings.remove(pairing_id);
            Ok(())
        })?;
        self.changed();
        Ok(())
    }

    pub fn receiver_revoked(&self) -> bool {
        self.read().is_ok_and(|stored| stored.receiver_revoked)
    }

    fn update<Value, Error>(
        &self,
        change: impl FnOnce(&mut Registration) -> Result<Value, Error>,
    ) -> Result<Value, Error>
    where
        Error: From<io::Error>,
    {
        let _writer = registration_writer()?;
        let mut next = self.read()?;
        if next.enrollment.is_some() && next.checked_enrollment(&self.path)?.is_none() {
            next.enrollment = None;
            next.provisional_pairing = None;
        }
        let value = change(&mut next)?;
        next.version = CURRENT_VERSION;
        replace_json(&self.path, &next)?;
        Ok(value)
    }

    fn read(&self) -> io::Result<Registration> {
        let cleanup = self.known_cleanup()?;
        let mut registration = Self::read_file(&self.path)?;
        for event in cleanup {
            event.apply(&mut registration);
        }
        Ok(registration)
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
    fn has_registration(&self) -> bool {
        self.receiver_revoked
            || self.receiver_id.is_some()
            || self.protected_receiver_token.is_some()
            || !self.active_pairings.is_empty()
    }

    fn credential(&self, storage: &Storage) -> io::Result<ReceiverCredential> {
        if self.receiver_revoked {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (Some(id), Some(protected)) = (&self.receiver_id, &self.protected_receiver_token)
        else {
            return Err(io::ErrorKind::NotFound.into());
        };
        ReceiverCredential::recover(storage, id, protected)
    }

    fn validate_new_sender(&self, pairing: &ProvisionalPairing) -> io::Result<()> {
        if self.receiver_id.as_ref() != Some(&pairing.receiver_id)
            || self.protected_receiver_token.is_none()
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        if self.active_pairings.contains_key(&pairing.pairing_id)
            || self
                .active_pairings
                .values()
                .any(|active| active.sender_id == pairing.sender_id)
        {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(())
    }
}

impl Default for Registration {
    fn default() -> Self {
        Self {
            version: CURRENT_VERSION,
            receiver_id: None,
            protected_receiver_token: None,
            receiver_revoked: false,
            active_pairings: BTreeMap::new(),
            provisional_pairing: None,
            enrollment: None,
        }
    }
}

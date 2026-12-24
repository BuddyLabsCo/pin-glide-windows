use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};

use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::watch;
use zeroize::Zeroizing;

#[derive(Clone, Copy)]
pub struct Arrival {
    pub time: SystemTime,
    pub order: u64,
    pub unlocked_epoch: Option<u64>,
}

impl Arrival {
    pub fn capture(unlocked_epoch: Option<u64>) -> Self {
        static ORDER: AtomicU64 = AtomicU64::new(0);
        Self {
            time: SystemTime::now(),
            order: ORDER.fetch_add(1, Ordering::Relaxed),
            unlocked_epoch,
        }
    }
}

#[derive(Clone)]
pub struct Original {
    pub arrival: Arrival,
    pub source_time: OffsetDateTime,
    pub pairing_id: String,
    pub body: String,
}

#[derive(Clone)]
pub struct ReceivedSms {
    pub original: Original,
    pub sender_name: String,
    pub source: PopupSource,
    pub display_epoch: Option<u64>,
    pub otp: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PopupClose {
    Dismissed,
    Expired,
    Evicted,
    Locked,
}

impl PopupClose {
    pub(crate) fn cancels_extraction(self) -> bool {
        self != Self::Locked
    }
}

#[derive(PartialEq, Eq)]
pub enum ExtractionState {
    Pending,
    /// Every completion without a usable result clears progress silently.
    Finished(Option<String>),
}

pub struct PopupUpdate {
    pub source: PopupSource,
    pub state: ExtractionState,
    extraction_revision: Option<(watch::Receiver<u64>, u64)>,
}

impl PopupUpdate {
    pub fn new(source: PopupSource, state: ExtractionState) -> Self {
        Self {
            source,
            state,
            extraction_revision: None,
        }
    }

    pub(crate) fn pending(
        source: PopupSource,
        canceled: watch::Receiver<u64>,
        revision: u64,
    ) -> Self {
        Self {
            source,
            state: ExtractionState::Pending,
            extraction_revision: Some((canceled, revision)),
        }
    }

    pub fn is_current(&self) -> bool {
        self.extraction_revision
            .as_ref()
            .is_none_or(|(canceled, revision)| *canceled.borrow() == *revision)
            && self.source.is_active()
    }
}

#[derive(Clone)]
pub struct PopupSource {
    order: u64,
    pairing_id: String,
    inbox: Weak<Mutex<Inbox>>,
    pub(crate) closed: Arc<watch::Sender<Option<PopupClose>>>,
}

impl PopupSource {
    pub fn order(&self) -> u64 {
        self.order
    }

    pub fn closed(&self) -> Option<PopupClose> {
        *self.closed.borrow()
    }

    pub fn is_active(&self) -> bool {
        self.closed().is_none() && self.is_paired()
    }

    pub fn is_paired(&self) -> bool {
        self.inbox.upgrade().is_some_and(|inbox| {
            inbox
                .lock()
                .is_ok_and(|inbox| inbox.accepts(&self.pairing_id))
        })
    }
}

impl Original {
    pub fn from_sender(self, sender_name: String, inbox: &Arc<Mutex<Inbox>>) -> ReceivedSms {
        let source = PopupSource {
            order: self.arrival.order,
            pairing_id: self.pairing_id.clone(),
            inbox: Arc::downgrade(inbox),
            closed: Arc::new(watch::Sender::new(None)),
        };
        ReceivedSms {
            display_epoch: self.arrival.unlocked_epoch,
            original: self,
            sender_name,
            source,
            otp: String::new(),
        }
    }
}

pub struct Envelope<'a> {
    pub pairing_id: &'a str,
    pub crypto_version: i64,
    pub nonce: &'a str,
    pub ciphertext: &'a str,
}

pub struct Sms {
    pub body: String,
    pub otp: String,
}

impl From<Original> for Sms {
    fn from(original: Original) -> Self {
        Self {
            body: original.body,
            otp: String::new(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReceiveError {
    UnsupportedCrypto,
    PairingKeyUnavailable,
    InvalidEncoding,
    AuthenticationFailed,
    InvalidPlaintext,
}

#[derive(Default)]
pub struct Inbox {
    latest: Option<(String, Zeroizing<String>)>,
    latest_order: Option<(OffsetDateTime, u64)>,
    removed: HashSet<String>,
    revoked: bool,
    authority_changes: Option<watch::Sender<()>>,
    pub(crate) unlock_popup: Option<ReceivedSms>,
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Plaintext {
    VerificationMessage {
        sms_text: String,
        received_at: Option<serde_json::Value>,
    },
}

impl Inbox {
    pub fn receive(
        &mut self,
        arrival: Arrival,
        envelope: Envelope<'_>,
        key_for_pairing: impl FnOnce(&str) -> Option<Zeroizing<[u8; 32]>>,
    ) -> Result<Original, ReceiveError> {
        let key = (envelope.crypto_version == 1 && self.accepts(envelope.pairing_id))
            .then(|| key_for_pairing(envelope.pairing_id))
            .flatten();
        authenticate_original(
            arrival,
            envelope,
            key,
            #[cfg(test)]
            None,
        )
    }

    pub fn record_code(&mut self, original: &Original, code: &str) -> bool {
        let order = (original.source_time, original.arrival.order);
        if !code.is_empty()
            && self.accepts(&original.pairing_id)
            && self.latest_order.is_none_or(|latest| order > latest)
        {
            self.latest_order = Some(order);
            self.latest = Some((original.pairing_id.clone(), Zeroizing::new(code.to_owned())));
            return true;
        }
        false
    }

    pub fn latest(&self) -> Option<&str> {
        self.latest.as_ref().map(|(_, otp)| otp.as_str())
    }

    pub(crate) fn latest_with_order(&self) -> Option<(&str, u64)> {
        Some((self.latest()?, self.latest_order?.1))
    }

    pub fn accepts(&self, pairing_id: &str) -> bool {
        !self.revoked && !self.removed.contains(pairing_id)
    }

    pub(crate) fn watch_authority(&mut self) -> watch::Receiver<()> {
        self.authority_changes
            .get_or_insert_with(|| watch::Sender::new(()))
            .subscribe()
    }

    pub fn remove_pairing(&mut self, pairing_id: String) {
        if self
            .unlock_popup
            .as_ref()
            .is_some_and(|sms| sms.original.pairing_id == pairing_id)
        {
            self.unlock_popup = None;
        }
        if self
            .latest
            .as_ref()
            .is_some_and(|(id, _)| id == &pairing_id)
        {
            self.latest = None;
        }
        self.removed.insert(pairing_id);
        if let Some(changes) = &self.authority_changes {
            changes.send_replace(());
        }
    }

    pub fn revoke(&mut self) {
        self.unlock_popup = None;
        self.latest = None;
        self.latest_order = None;
        self.removed.clear();
        self.revoked = true;
        if let Some(changes) = &self.authority_changes {
            changes.send_replace(());
        }
    }
}

pub(crate) fn authenticate_original(
    arrival: Arrival,
    envelope: Envelope<'_>,
    key: Option<Zeroizing<[u8; 32]>>,
    #[cfg(test)] before_parse: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<Original, ReceiveError> {
    if envelope.crypto_version != 1 {
        return Err(ReceiveError::UnsupportedCrypto);
    }
    let key = key.ok_or(ReceiveError::PairingKeyUnavailable)?;
    let nonce =
        <[u8; 12]>::try_from(decode(envelope.nonce)?).map_err(|_| ReceiveError::InvalidEncoding)?;
    let ciphertext = decode(envelope.ciphertext)?;
    let plaintext = Zeroizing::new(
        Aes256Gcm::new((&*key).into())
            .decrypt(&Nonce::from(nonce), ciphertext.as_slice())
            .map_err(|_| ReceiveError::AuthenticationFailed)?,
    );
    #[cfg(test)]
    if let Some(pause) = before_parse {
        pause();
    }
    let Plaintext::VerificationMessage {
        sms_text,
        received_at,
    } = serde_json::from_slice(&plaintext).map_err(|_| ReceiveError::InvalidPlaintext)?;
    let source_time = received_at
        .as_ref()
        .and_then(serde_json::Value::as_str)
        .and_then(|stamp| OffsetDateTime::parse(stamp, &Rfc3339).ok())
        .filter(|stamp| stamp.offset().is_utc())
        .unwrap_or_else(|| arrival.time.into());
    Ok(Original {
        arrival,
        source_time,
        pairing_id: envelope.pairing_id.into(),
        body: sms_text,
    })
}

pub(crate) fn usable_correlation(id: &str) -> bool {
    !id.trim().is_empty()
}

fn decode(encoded: &str) -> Result<Vec<u8>, ReceiveError> {
    STANDARD
        .decode(encoded)
        .map_err(|_| ReceiveError::InvalidEncoding)
}

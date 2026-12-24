use super::{SessionState, session::outcome};
use crate::pairing::PairingOutcome;

pub(super) struct Snapshot {
    pub session_id: String,
    pub receiver_id: String,
    pub pairing_id: Option<String>,
    pub sender_id: Option<String>,
    pub state: SessionState,
    pub receiver_confirmed: bool,
    pub sender_confirmed: bool,
}

pub struct Claim {
    pub pairing_id: Option<String>,
    pub sender_id: String,
}

impl From<pin_glide_http::models::PairingSessionView> for Snapshot {
    fn from(snapshot: pin_glide_http::models::PairingSessionView) -> Self {
        Self {
            session_id: snapshot.session_id,
            receiver_id: snapshot.receiver_id,
            pairing_id: snapshot.pairing_id,
            sender_id: snapshot.sender_id,
            state: super::session_state(snapshot.state),
            receiver_confirmed: snapshot.receiver_confirmed,
            sender_confirmed: snapshot.sender_confirmed,
        }
    }
}

impl Snapshot {
    pub fn awaiting_authorization(&self) -> bool {
        self.state == SessionState::AwaitingAuthorization
            && self.pairing_id.is_none()
            && self.sender_id.is_none()
            && !self.sender_confirmed
            && !self.receiver_confirmed
    }

    pub fn validated(self, session_id: &str, receiver_id: &str, recovering: bool) -> Option<Self> {
        if self.session_id != session_id
            || self.receiver_id != receiver_id
            || (recovering && self.pairing_id.is_some())
            || self.pairing_id.as_deref() == Some("")
            || self.sender_id.as_deref() == Some("")
        {
            return None;
        }
        let has_claim = (recovering || self.pairing_id.is_some()) && self.sender_id.is_some();
        let valid = match self.state {
            SessionState::AwaitingAuthorization => self.awaiting_authorization(),
            SessionState::AwaitingConfirmation => has_claim,
            SessionState::CredentialReady
            | SessionState::CredentialIssued
            | SessionState::Completed => {
                has_claim && self.receiver_confirmed && self.sender_confirmed
            }
            SessionState::Canceled | SessionState::Expired | SessionState::Superseded => {
                self.pairing_id.is_none() || has_claim
            }
        };
        valid.then_some(self)
    }

    pub fn before_receiver_report(&self) -> Result<(), PairingOutcome> {
        if self.state != SessionState::AwaitingConfirmation {
            return Err(outcome(self.state, None));
        }
        if self.receiver_confirmed {
            return Err(PairingOutcome::Failed);
        }
        Ok(())
    }

    pub fn into_claim(self) -> Option<Claim> {
        Some(Claim {
            pairing_id: self.pairing_id,
            sender_id: self.sender_id?,
        })
    }

    pub fn matches_claim(&self, claim: &Claim) -> bool {
        self.pairing_id
            .as_ref()
            .is_none_or(|id| Some(id) == claim.pairing_id.as_ref())
            && self
                .sender_id
                .as_ref()
                .is_none_or(|id| id == &claim.sender_id)
    }
}

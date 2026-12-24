use futures_util::{SinkExt, StreamExt};
use pin_glide_wss::{
    AnonymousSchema26, AnonymousSchema33, CredentialReady, PairingRelayIn, PairingRelayOut,
    PairingState, WssError,
};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_tungstenite::tungstenite::{
    Message,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

use super::{
    PairingSession, Service, SessionState, SubscriptionError, pairing_session_view,
    pairing_snapshot::Snapshot, websocket::Socket,
};

pub(super) struct PairingEvents {
    socket: Socket,
    session_id: String,
    receiver_id: String,
    mode: pairing_session_view::Mode,
    expires_at: OffsetDateTime,
}

pub(super) enum PairingEvent {
    State(Snapshot),
    Relay(String),
    CredentialReady,
    Error,
}

impl Service {
    pub(super) async fn pairing_events(
        &self,
        session: &PairingSession,
    ) -> Result<PairingEvents, SubscriptionError> {
        let session_id = pin_glide_http::apis::urlencode(&session.session_id);
        let socket = self
            .websocket(
                &format!("/v2/pairing-sessions/{session_id}/events"),
                &session.pairing_token,
                |_| false,
            )
            .await?;
        Ok(PairingEvents {
            socket,
            session_id: session.session_id.clone(),
            receiver_id: session.receiver_id.clone(),
            mode: session.mode,
            expires_at: session.expires_at,
        })
    }
}
impl PairingEvents {
    pub async fn next_event(&mut self) -> Result<PairingEvent, SubscriptionError> {
        while let Some(frame) = self.socket.next().await {
            match frame.map_err(|_| SubscriptionError::Transport)? {
                Message::Text(text) => match self.parse(&text) {
                    Ok(event) => return Ok(event),
                    Err(error) => {
                        self.protocol_close().await;
                        return Err(error);
                    }
                },
                Message::Ping(_) | Message::Pong(_) => {
                    self.socket
                        .flush()
                        .await
                        .map_err(|_| SubscriptionError::Transport)?;
                }
                Message::Close(_) => {
                    let _ = self.socket.flush().await;
                    break;
                }
                _ => {
                    self.protocol_close().await;
                    return Err(SubscriptionError::Protocol);
                }
            }
        }
        Err(SubscriptionError::Transport)
    }

    pub async fn send_relay(&mut self, payload: String) -> Result<(), SubscriptionError> {
        let frame = PairingRelayIn {
            version: 2,
            reserved_type: "pairing_relay".into(),
            session_id: self.session_id.clone(),
            payload,
        };
        let text = serde_json::to_string(&frame).map_err(|_| SubscriptionError::Protocol)?;
        self.socket
            .send(Message::text(text))
            .await
            .map_err(|_| SubscriptionError::Transport)
    }

    async fn protocol_close(&mut self) {
        let _ = self
            .socket
            .close(Some(CloseFrame {
                code: CloseCode::Protocol,
                reason: "invalid_pairing_event".into(),
            }))
            .await;
    }

    fn parse(&self, text: &str) -> Result<PairingEvent, SubscriptionError> {
        let event: Value = serde_json::from_str(text).map_err(|_| SubscriptionError::Protocol)?;
        if event["version"].as_i64() != Some(2) {
            return Err(SubscriptionError::Protocol);
        }
        match event["type"].as_str() {
            Some("pairing_state") => self.parse_state(event),
            Some("pairing_relay") => {
                let relay: PairingRelayOut =
                    serde_json::from_value(event).map_err(|_| SubscriptionError::Protocol)?;
                if relay.session_id != self.session_id || relay.side != "sender" {
                    return Err(SubscriptionError::Protocol);
                }
                Ok(PairingEvent::Relay(relay.payload))
            }
            Some("credential_ready") => {
                let ready: CredentialReady =
                    serde_json::from_value(event).map_err(|_| SubscriptionError::Protocol)?;
                if self.mode == pairing_session_view::Mode::AddSender
                    || ready.session_id != self.session_id
                    || ready.receiver_id != self.receiver_id
                    || OffsetDateTime::parse(&ready.expires_at, &Rfc3339).ok()
                        != Some(self.expires_at)
                {
                    return Err(SubscriptionError::Protocol);
                }
                Ok(PairingEvent::CredentialReady)
            }
            Some("error") => {
                let error: WssError =
                    serde_json::from_value(event).map_err(|_| SubscriptionError::Protocol)?;
                if error.session_id.is_some_and(|id| id != self.session_id) {
                    return Err(SubscriptionError::Protocol);
                }
                Ok(PairingEvent::Error)
            }
            _ => Err(SubscriptionError::Protocol),
        }
    }

    fn parse_state(&self, event: Value) -> Result<PairingEvent, SubscriptionError> {
        let state: PairingState =
            serde_json::from_value(event).map_err(|_| SubscriptionError::Protocol)?;
        let session = state.session;
        if OffsetDateTime::parse(&session.expires_at, &Rfc3339).ok() != Some(self.expires_at)
            || !matches!(
                (self.mode, *session.mode),
                (
                    pairing_session_view::Mode::NewReceiver,
                    AnonymousSchema26::NewReceiver
                ) | (
                    pairing_session_view::Mode::AddSender,
                    AnonymousSchema26::AddSender
                ) | (
                    pairing_session_view::Mode::RecoverReceiver,
                    AnonymousSchema26::RecoverReceiver
                )
            )
        {
            return Err(SubscriptionError::Protocol);
        }
        let phase = match *session.state {
            AnonymousSchema33::AwaitingAuthorization => SessionState::AwaitingAuthorization,
            AnonymousSchema33::AwaitingConfirmation => SessionState::AwaitingConfirmation,
            AnonymousSchema33::CredentialReady => SessionState::CredentialReady,
            AnonymousSchema33::CredentialIssued => SessionState::CredentialIssued,
            AnonymousSchema33::Completed => SessionState::Completed,
            AnonymousSchema33::Canceled => SessionState::Canceled,
            AnonymousSchema33::Expired => SessionState::Expired,
            AnonymousSchema33::Superseded => SessionState::Superseded,
        };
        Snapshot {
            session_id: session.session_id,
            receiver_id: session.receiver_id,
            pairing_id: session.pairing_id,
            sender_id: session.sender_id,
            state: phase,
            receiver_confirmed: session.receiver_confirmed,
            sender_confirmed: session.sender_confirmed,
        }
        .validated(
            &self.session_id,
            &self.receiver_id,
            self.mode == pairing_session_view::Mode::RecoverReceiver,
        )
        .map(PairingEvent::State)
        .ok_or(SubscriptionError::Protocol)
    }
}

use std::time::Duration;

use pin_glide_http::{
    apis::{configuration::Configuration, pairing_api::delete_pairing_session, urlencode},
    models::{
        CompleteRequest, CreateRequest, CreatedSession, PairingSessionView, Problem,
        complete_request, create_request, pairing_session_view,
    },
};
use reqwest::{Certificate, Client, ClientBuilder, StatusCode, Url};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{pairing::SessionState, registration::ReceiverCredential};

pub(crate) mod built_in;
mod confirmation;
pub mod delivery;
pub(crate) mod model;
mod origin;
mod pairing_events;
mod pairing_snapshot;
mod redemption;
mod session;
mod websocket;

pub use crate::process::PairingAttempt;
pub(crate) use confirmation::Confirmation;
pub use redemption::Redemption;
pub use session::{ClaimedPairing, PairingTarget};
pub use websocket::SubscriptionError;

#[cfg(feature = "test-support")]
#[path = "../../tests/support/proxy.rs"]
pub mod test_support;

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub struct Service {
    config: Configuration,
    #[cfg(test)]
    pub(crate) model_clock: fn() -> OffsetDateTime,
    #[cfg(test)]
    pub(crate) model_acquisition_joined: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

pub struct PairingSession {
    cancel_on_drop: Option<tokio::runtime::Handle>,
    service: Service,
    mode: pairing_session_view::Mode,
    pub session_id: String,
    pub receiver_id: String,
    expires_at: OffsetDateTime,
    pairing_token: zeroize::Zeroizing<String>,
    pairing_token_expires_at: OffsetDateTime,
}

#[derive(Debug, thiserror::Error)]
pub enum CreateError {
    #[error("expected a valid Service origin (HTTPS, or HTTP in a development build)")]
    InvalidOrigin,
    #[error("Service transport failed")]
    Transport { connect: bool },
    #[error("invalid response to pairing session creation")]
    InvalidResponse,
    #[error("Service returned HTTP {status}")]
    Http { status: u16 },
    #[error("Service returned HTTP {status} ({code}, request {request_id})")]
    Business {
        status: u16,
        code: String,
        request_id: String,
        detail: String,
        errors: Option<Option<Vec<ValidationError>>>,
    },
}

#[derive(Debug, Eq, PartialEq)]
pub struct ValidationError {
    pub location: Option<String>,
    pub message: String,
}

fn transport_error(error: reqwest::Error) -> CreateError {
    CreateError::Transport {
        connect: error.is_connect(),
    }
}

impl PairingSession {
    pub fn adding_sender(&self) -> bool {
        self.mode == pairing_session_view::Mode::AddSender
    }

    pub fn recovering_receiver(&self) -> bool {
        self.mode == pairing_session_view::Mode::RecoverReceiver
    }

    pub fn expires_at(&self) -> std::time::SystemTime {
        self.expires_at.min(self.pairing_token_expires_at).into()
    }

    pub fn protected_token(&self, storage: &crate::Storage) -> std::io::Result<Vec<u8>> {
        (storage.protect)(self.pairing_token.as_bytes())
    }
}

impl Service {
    pub fn origin(&self) -> &str {
        &self.config.base_path
    }

    pub fn new(origin: &str) -> Result<Self, CreateError> {
        Self::with_builder(origin, client_builder())
    }

    pub fn with_trusted_root(origin: &str, root: &[u8]) -> Result<Self, CreateError> {
        Self::with_builder(
            origin,
            client_builder()
                .tls_certs_only([Certificate::from_pem(root).map_err(transport_error)?]),
        )
    }

    fn with_builder(origin: &str, builder: ClientBuilder) -> Result<Self, CreateError> {
        let origin = origin::parse(origin).ok_or(CreateError::InvalidOrigin)?;

        Ok(Self {
            #[cfg(test)]
            model_clock: OffsetDateTime::now_utc,
            #[cfg(test)]
            model_acquisition_joined: None,
            config: Configuration {
                base_path: origin.origin().ascii_serialization(),
                client: builder
                    .https_only(origin.scheme() == "https")
                    .build()
                    .map_err(transport_error)?,
                user_agent: None,
                basic_auth: None,
                oauth_access_token: None,
                bearer_access_token: None,
                api_key: None,
            },
        })
    }

    async fn new_receiver(&self) -> Result<PairingSession, CreateError> {
        self.create_session(
            CreateRequest::new(create_request::Mode::NewReceiver),
            pairing_session_view::Mode::NewReceiver,
            None,
        )
        .await
    }

    async fn recover_receiver(&self, receiver_id: String) -> Result<PairingSession, CreateError> {
        let mut request = CreateRequest::new(create_request::Mode::RecoverReceiver);
        request.receiver_id = Some(receiver_id);
        self.create_session(request, pairing_session_view::Mode::RecoverReceiver, None)
            .await
    }

    async fn add_sender(
        &self,
        credential: &ReceiverCredential,
    ) -> Result<PairingSession, CreateError> {
        let mut request = CreateRequest::new(create_request::Mode::AddSender);
        request.receiver_id = Some(credential.receiver_id().into());
        self.create_session(
            request,
            pairing_session_view::Mode::AddSender,
            Some(credential),
        )
        .await
    }

    async fn create_session(
        &self,
        request: CreateRequest,
        mode: pairing_session_view::Mode,
        credential: Option<&ReceiverCredential>,
    ) -> Result<PairingSession, CreateError> {
        let receiver_id = request.receiver_id.clone();
        let config = &self.config;
        let mut post = config
            .client
            .post(format!("{}/v2/pairing-sessions", config.base_path));
        if let Some(credential) = credential {
            post = post.bearer_auth(credential.token.as_str());
        }
        let response = post.json(&request).send().await.map_err(transport_error)?;
        let status = response.status();
        // The denial is authoritative even if the peer never finishes its error body.
        if let Some(credential) = credential
            && rejects_receiver_credential(status)
        {
            credential.reject();
            return Err(CreateError::Http {
                status: status.as_u16(),
            });
        }
        if status != StatusCode::CREATED {
            let problem = if status.is_client_error() || status.is_server_error() {
                response.json::<Problem>().await.ok()
            } else {
                None
            };
            return Err(create_error(status.as_u16(), problem));
        }
        let body = response.bytes().await.map_err(transport_error)?;
        let created: CreatedSession =
            serde_json::from_slice(&body).map_err(|_| CreateError::InvalidResponse)?;
        let session = *created.session;
        if session.mode != mode {
            return Err(CreateError::InvalidResponse);
        }
        let expires_at = OffsetDateTime::parse(&session.expires_at, &Rfc3339)
            .map_err(|_| CreateError::InvalidResponse)?;
        let session = pairing_snapshot::Snapshot::from(session);
        if !crate::pairing::valid_id(&session.session_id)
            || !crate::pairing::valid_id(&session.receiver_id)
            || !session.awaiting_authorization()
            || receiver_id.is_some_and(|id| id != session.receiver_id)
            || created.pairing_token.trim().is_empty()
        {
            return Err(CreateError::InvalidResponse);
        }

        Ok(PairingSession {
            cancel_on_drop: None,
            service: self.clone(),
            mode,
            session_id: session.session_id,
            receiver_id: session.receiver_id,
            expires_at,
            pairing_token: zeroize::Zeroizing::new(created.pairing_token),
            pairing_token_expires_at: OffsetDateTime::parse(
                &created.pairing_token_expires_at,
                &Rfc3339,
            )
            .map_err(|_| CreateError::InvalidResponse)?,
        })
    }

    fn cancel_session(&self, session: &PairingSession) -> impl Future<Output = bool> + use<> {
        let mut config = self.config.clone();
        config.bearer_access_token = Some(session.pairing_token.to_string());
        let id = session.session_id.clone();
        async move {
            let request = delete_pairing_session(&config, &id);
            matches!(
                tokio::time::timeout(Duration::from_secs(2), request).await,
                Ok(Ok(response)) if response.status == StatusCode::NO_CONTENT
            )
        }
    }

    async fn confirm_receiver(
        &self,
        session: &PairingSession,
        retained: Option<Vec<String>>,
    ) -> Result<pairing_snapshot::Snapshot, CompletionError> {
        use complete_request::KeyConfirmation;
        let mut report = CompleteRequest::new(if retained.as_ref().is_some_and(Vec::is_empty) {
            KeyConfirmation::NotAvailable
        } else {
            KeyConfirmation::Confirmed
        });
        report.retained_pairing_ids = retained.map(Some);
        let config = &self.config;
        let session_id = urlencode(&session.session_id);
        // Retain the response status even if reading the body fails.
        let response = config
            .client
            .post(format!(
                "{}/v2/pairing-sessions/{session_id}/complete",
                config.base_path
            ))
            .bearer_auth(session.pairing_token.as_str())
            .json(&report)
            .send()
            .await
            .map_err(|error| {
                if error.is_builder() {
                    CompletionError::InvalidResponse
                } else {
                    CompletionError::Transport
                }
            })?;
        let status = response.status();
        if status.is_client_error() || status.is_server_error() {
            let code = response
                .json::<Problem>()
                .await
                .ok()
                .filter(|problem| problem.status == i64::from(status.as_u16()))
                .map(|problem| problem.code);
            return Err(CompletionError::Rejected { status, code });
        }
        if status != StatusCode::OK {
            return Err(CompletionError::InvalidResponse);
        }
        let snapshot = response
            .json::<PairingSessionView>()
            .await
            .map_err(|_| CompletionError::InvalidResponse)?;
        if snapshot.mode != session.mode
            || OffsetDateTime::parse(&snapshot.expires_at, &Rfc3339).ok()
                != Some(session.expires_at)
        {
            return Err(CompletionError::InvalidResponse);
        }
        pairing_snapshot::Snapshot::from(snapshot)
            .validated(
                &session.session_id,
                &session.receiver_id,
                session.recovering_receiver(),
            )
            .ok_or(CompletionError::InvalidResponse)
    }
}

enum CompletionError {
    Transport,
    InvalidResponse,
    Rejected {
        status: StatusCode,
        code: Option<String>,
    },
}

fn session_state(state: pairing_session_view::State) -> SessionState {
    use pairing_session_view::State;

    match state {
        State::AwaitingAuthorization => SessionState::AwaitingAuthorization,
        State::AwaitingConfirmation => SessionState::AwaitingConfirmation,
        State::CredentialReady => SessionState::CredentialReady,
        State::CredentialIssued => SessionState::CredentialIssued,
        State::Completed => SessionState::Completed,
        State::Canceled => SessionState::Canceled,
        State::Expired => SessionState::Expired,
        State::Superseded => SessionState::Superseded,
    }
}

fn rejects_receiver_credential(status: StatusCode) -> bool {
    matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}

fn create_error(status: u16, problem: Option<Problem>) -> CreateError {
    let Some(problem) = problem else {
        return CreateError::Http { status };
    };
    CreateError::Business {
        status,
        code: problem.code,
        request_id: problem.request_id,
        detail: problem.detail,
        errors: problem.errors.map(|errors| {
            errors.map(|items| {
                items
                    .into_iter()
                    .map(|item| ValidationError {
                        location: item.location,
                        message: item.message,
                    })
                    .collect()
            })
        }),
    }
}

fn client_builder() -> ClientBuilder {
    Client::builder()
        .tls_backend_native()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(15))
}

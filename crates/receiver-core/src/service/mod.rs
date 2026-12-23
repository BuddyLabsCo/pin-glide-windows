use std::time::Duration;

use pin_glide_http::{
    apis::{
        Error,
        configuration::Configuration,
        pairing_api::{
            PostPairingSessionCompleteSuccess, PostPairingSessionsError,
            PostPairingSessionsSuccess, delete_pairing_session, post_pairing_session_complete,
            post_pairing_sessions,
        },
    },
    models::{
        CompleteRequest, CreateRequest, complete_request, create_request, pairing_session_view,
    },
};
use reqwest::{Certificate, Client, ClientBuilder, StatusCode, Url};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::pairing::SessionState;

mod confirmation;
pub mod delivery;
mod origin;
mod pairing_events;
mod pairing_snapshot;
mod redemption;
mod session;
mod websocket;

pub use session::{ClaimedPairing, PairingTarget};
pub use websocket::SubscriptionError;

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub struct Service {
    config: Configuration,
}

pub struct PairingSession {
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
            &self.config,
            CreateRequest::new(create_request::Mode::NewReceiver),
            pairing_session_view::Mode::NewReceiver,
        )
        .await
    }

    async fn add_sender(
        &self,
        receiver_id: String,
        token: &str,
    ) -> Result<PairingSession, CreateError> {
        let mut config = self.config.clone();
        config.bearer_access_token = Some(token.to_owned());
        let mut request = CreateRequest::new(create_request::Mode::AddSender);
        request.receiver_id = Some(receiver_id);
        self.create_session(&config, request, pairing_session_view::Mode::AddSender)
            .await
    }

    async fn create_session(
        &self,
        config: &Configuration,
        request: CreateRequest,
        mode: pairing_session_view::Mode,
    ) -> Result<PairingSession, CreateError> {
        let receiver_id = request.receiver_id.clone();
        let response = post_pairing_sessions(config, request)
            .await
            .map_err(create_error)?;
        if response.status != StatusCode::CREATED {
            return Err(CreateError::Http {
                status: response.status.as_u16(),
            });
        }
        let Some(PostPairingSessionsSuccess::Status201(created)) = response.entity else {
            return Err(CreateError::InvalidResponse);
        };
        let session = created.session;
        if session.mode != mode
            || !crate::pairing::valid_id(&session.session_id)
            || !crate::pairing::valid_id(&session.receiver_id)
            || session.state != pairing_session_view::State::AwaitingAuthorization
            || session.sender_id.is_some()
            || session.pairing_id.is_some()
            || session.receiver_confirmed
            || session.sender_confirmed
            || receiver_id.is_some_and(|id| id != session.receiver_id)
            || created.pairing_token.trim().is_empty()
        {
            return Err(CreateError::InvalidResponse);
        }

        Ok(PairingSession {
            service: self.clone(),
            mode,
            session_id: session.session_id,
            receiver_id: session.receiver_id,
            expires_at: OffsetDateTime::parse(&session.expires_at, &Rfc3339)
                .map_err(|_| CreateError::InvalidResponse)?,
            pairing_token: zeroize::Zeroizing::new(created.pairing_token),
            pairing_token_expires_at: OffsetDateTime::parse(
                &created.pairing_token_expires_at,
                &Rfc3339,
            )
            .map_err(|_| CreateError::InvalidResponse)?,
        })
    }

    async fn cancel_session(&self, session: &PairingSession) -> bool {
        let mut config = self.config.clone();
        config.bearer_access_token = Some(session.pairing_token.to_string());
        matches!(
            delete_pairing_session(&config, &session.session_id).await,
            Ok(response) if response.status == StatusCode::NO_CONTENT
        )
    }

    async fn confirm_receiver(
        &self,
        session: &PairingSession,
    ) -> Result<pairing_snapshot::Snapshot, CompletionError> {
        let mut config = self.config.clone();
        config.bearer_access_token = Some(session.pairing_token.to_string());
        let report = CompleteRequest::new(complete_request::KeyConfirmation::Confirmed);
        let result = post_pairing_session_complete(&config, &session.session_id, report)
            .await
            .map_err(completion_error)?;
        let Some(PostPairingSessionCompleteSuccess::Status200(snapshot)) = result.entity else {
            return Err(CompletionError::InvalidResponse);
        };
        if result.status != StatusCode::OK
            || snapshot.mode != session.mode
            || OffsetDateTime::parse(&snapshot.expires_at, &Rfc3339).ok()
                != Some(session.expires_at)
        {
            return Err(CompletionError::InvalidResponse);
        }
        pairing_snapshot::Snapshot {
            session_id: snapshot.session_id,
            receiver_id: snapshot.receiver_id,
            pairing_id: snapshot.pairing_id,
            sender_id: snapshot.sender_id,
            state: session_state(snapshot.state),
            receiver_confirmed: snapshot.receiver_confirmed,
            sender_confirmed: snapshot.sender_confirmed,
        }
        .validated(&session.session_id, &session.receiver_id)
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

fn completion_error(
    error: Error<pin_glide_http::apis::pairing_api::PostPairingSessionCompleteError>,
) -> CompletionError {
    use pin_glide_http::apis::pairing_api::PostPairingSessionCompleteError::*;

    match error {
        Error::Reqwest(_) => CompletionError::Transport,
        Error::ResponseError(response) => {
            let code = match response.entity {
                Some(
                    Status401(problem) | Status404(problem) | Status409(problem)
                    | Status410(problem) | Status422(problem) | Status500(problem)
                    | Status503(problem),
                ) if problem.status == i64::from(response.status.as_u16()) => Some(problem.code),
                _ => None,
            };
            CompletionError::Rejected {
                status: response.status,
                code,
            }
        }
        _ => CompletionError::InvalidResponse,
    }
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

fn create_error(error: Error<PostPairingSessionsError>) -> CreateError {
    use PostPairingSessionsError::{Status401, Status404, Status422, Status500, Status503};

    let response = match error {
        Error::Reqwest(error) => return transport_error(error),
        Error::ResponseError(response) => response,
        _ => return CreateError::InvalidResponse,
    };
    let Some(
        Status401(problem) | Status404(problem) | Status422(problem) | Status500(problem)
        | Status503(problem),
    ) = response.entity
    else {
        return CreateError::Http {
            status: response.status.as_u16(),
        };
    };
    CreateError::Business {
        status: response.status.as_u16(),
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

#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn monitored_service(
    root: &[u8],
    origin: &str,
    upgraded: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Service {
    let proxy = std::env::var("HTTPS_PROXY").unwrap();
    let service = reqwest::Url::parse(origin).unwrap().origin();
    let client = client_builder()
        .tls_certs_only([reqwest::Certificate::from_pem(root).unwrap()])
        .proxy(reqwest::Proxy::custom(move |url| {
            (url.origin() != service || upgraded.load(std::sync::atomic::Ordering::Acquire))
                .then(|| proxy.clone())
        }));
    Service::with_builder(origin, client).unwrap()
}

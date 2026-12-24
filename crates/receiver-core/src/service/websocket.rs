use reqwest::{Response, Version, header};
use serde_json::Value;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        handshake::{client::generate_key, derive_accept_key},
        protocol::{Role, WebSocketConfig},
    },
};

use super::{Service, StatusCode, rejects_receiver_credential};

const PROTOCOL: &str = "pin-glide.v2";
pub(super) type Socket = WebSocketStream<reqwest::Upgraded>;

#[derive(Debug, thiserror::Error)]
pub enum SubscriptionError {
    #[error("Receiver credential is unavailable")]
    CredentialUnavailable,
    #[error("Service event transport failed")]
    Transport,
    #[error("invalid Service event protocol")]
    Protocol,
    #[error("Service rejected subscription with HTTP {status}")]
    Rejected { status: u16, code: Option<String> },
}

impl Service {
    pub(super) async fn delivery_events(&self, token: &str) -> Result<Socket, SubscriptionError> {
        self.websocket("/v2/receiver/events", token, rejects_receiver_credential)
            .await
    }

    pub(super) async fn websocket(
        &self,
        route: &str,
        token: &str,
        reject_without_body: impl FnOnce(StatusCode) -> bool,
    ) -> Result<Socket, SubscriptionError> {
        let key = generate_key();
        let response = self
            .config
            .client
            .get(format!("{}{route}", self.config.base_path))
            .version(Version::HTTP_11)
            .bearer_auth(token)
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_KEY, &key)
            .header(header::SEC_WEBSOCKET_PROTOCOL, PROTOCOL)
            .send()
            .await
            .map_err(|_| SubscriptionError::Transport)?;
        let status = response.status();
        if reject_without_body(status) {
            return Err(SubscriptionError::Rejected {
                status: status.as_u16(),
                code: None,
            });
        }
        if status != StatusCode::SWITCHING_PROTOCOLS {
            return Err(subscription_error(response).await);
        }
        verify_upgrade(&response, &key)?;
        let stream = response
            .upgrade()
            .await
            .map_err(|_| SubscriptionError::Transport)?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(64 * 1024))
            .max_frame_size(Some(64 * 1024));
        Ok(WebSocketStream::from_raw_socket(stream, Role::Client, Some(config)).await)
    }
}

fn verify_upgrade(response: &Response, key: &str) -> Result<(), SubscriptionError> {
    let headers = response.headers();
    let has_token = |name, token: &str| {
        headers
            .get_all(name)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| {
                value
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case(token))
            })
    };
    let accept = derive_accept_key(key.as_bytes());
    if !has_token(header::CONNECTION, "upgrade")
        || !has_token(header::UPGRADE, "websocket")
        || !headers
            .get_all(header::SEC_WEBSOCKET_ACCEPT)
            .iter()
            .map(|value| value.as_bytes())
            .eq([accept.as_bytes()])
        || !headers
            .get_all(header::SEC_WEBSOCKET_PROTOCOL)
            .iter()
            .map(|value| value.as_bytes())
            .eq([PROTOCOL.as_bytes()])
        || headers.contains_key(header::SEC_WEBSOCKET_EXTENSIONS)
    {
        return Err(SubscriptionError::Protocol);
    }
    Ok(())
}

async fn subscription_error(mut response: Response) -> SubscriptionError {
    let status = response.status().as_u16();
    let mut body = Vec::new();
    let code = loop {
        match response.chunk().await {
            Ok(Some(chunk)) if body.len() + chunk.len() <= 16 * 1024 => {
                body.extend_from_slice(&chunk)
            }
            Ok(None) => {
                break serde_json::from_slice::<Value>(&body)
                    .ok()
                    .and_then(|problem| problem["code"].as_str().map(str::to_owned));
            }
            _ => break None,
        }
    };
    SubscriptionError::Rejected { status, code }
}

use pin_glide_http::{
    apis::urlencode,
    models::{IssuedReceiverToken, RedeemRequest},
};
use reqwest::StatusCode;
use zeroize::Zeroizing;

use super::Service;
use crate::{
    Storage,
    pairing::{EnrollmentEvent, PairingOutcome},
};

impl Service {
    pub async fn redeem(
        &self,
        session_id: &str,
        receiver_id: &str,
        token: &str,
        operation_id: &str,
        attempt: i64,
        storage: &Storage,
    ) -> Result<EnrollmentEvent<Vec<u8>>, PairingOutcome> {
        let request = RedeemRequest::new(attempt, operation_id.to_owned());
        let config = &self.config;
        let session_id = urlencode(session_id);
        let response = config
            .client
            .post(format!(
                "{}/v2/pairing-sessions/{session_id}/receiver-token",
                config.base_path
            ))
            .bearer_auth(token)
            .json(&request)
            .send()
            .await;
        let response = match response {
            Ok(response) if response.status() == StatusCode::OK => response,
            Err(error) if !error.is_builder() && !error.is_connect() => {
                return Ok(EnrollmentEvent::Uncertain);
            }
            _ => return Ok(EnrollmentEvent::Rejected),
        };
        match response.json::<IssuedReceiverToken>().await {
            Ok(issued)
                if issued.receiver_id == receiver_id && !issued.receiver_token.is_empty() =>
            {
                let token = Zeroizing::new(issued.receiver_token);
                (storage.protect)(token.as_bytes())
                    .map(EnrollmentEvent::Issued)
                    .map_err(|_| PairingOutcome::Failed)
            }
            Ok(_) => Ok(EnrollmentEvent::Rejected),
            Err(_) => Ok(EnrollmentEvent::Uncertain),
        }
    }
}

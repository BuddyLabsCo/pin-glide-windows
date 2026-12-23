use std::time::Duration;

use reqwest::StatusCode;
use tokio::time::{Instant, sleep_until, timeout_at};

use super::{
    ClaimedPairing, CompletionError, SessionState,
    pairing_events::{PairingEvent, PairingEvents},
    pairing_snapshot::{Claim, Snapshot},
    session::outcome,
};
use crate::pairing::{PairingOutcome, PendingConfirmation};

impl ClaimedPairing {
    pub async fn next_relay(&mut self) -> Result<String, PairingOutcome> {
        next_relay(&mut self.events, &self.claim).await
    }

    pub fn begin_confirmation(
        &self,
        init: &str,
    ) -> Result<(PendingConfirmation, String), PairingOutcome> {
        self.material
            .begin_confirmation(&self.session.session_id, init)
            .map_err(|_| PairingOutcome::Failed)
    }

    pub async fn send_relay(&mut self, reply: String) -> Result<(), PairingOutcome> {
        self.events
            .send_relay(reply)
            .await
            .map_err(|_| PairingOutcome::Failed)
    }

    pub async fn report_confirmation(&mut self) -> PairingOutcome {
        let milestone = self.session.milestone();
        let outcome = wait_for_confirmation(
            self.session.service.confirm_receiver(&self.session),
            confirmation_milestone(&mut self.events, &self.claim, milestone),
            &self.claim,
            milestone,
            self.deadline,
        )
        .await;
        if outcome != PairingOutcome::Failed {
            self.session.cancel_on_drop = None;
        }
        outcome
    }
}

async fn next_relay(events: &mut PairingEvents, claim: &Claim) -> Result<String, PairingOutcome> {
    loop {
        match events
            .next_event()
            .await
            .map_err(|_| PairingOutcome::Failed)?
        {
            PairingEvent::State(snapshot) if snapshot.matches_claim(claim) => {
                if snapshot.state != SessionState::AwaitingConfirmation {
                    return Err(outcome(snapshot.state, None));
                }
            }
            PairingEvent::Relay(payload) => return Ok(payload),
            _ => return Err(PairingOutcome::Failed),
        }
    }
}

async fn wait_for_confirmation(
    report: impl Future<Output = Result<Snapshot, CompletionError>>,
    milestone: impl Future<Output = Option<PairingOutcome>>,
    claim: &Claim,
    expected: SessionState,
    deadline: Instant,
) -> PairingOutcome {
    let mut milestone = std::pin::pin!(milestone);
    let response = tokio::select! {
        biased;
        state = &mut milestone => return state.unwrap_or(PairingOutcome::Failed),
        _ = sleep_until(deadline) => return PairingOutcome::Expired,
        response = report => response,
    };
    let fallback = match response {
        Ok(snapshot) if snapshot.matches_claim(claim) && snapshot.receiver_confirmed => {
            if snapshot.state != SessionState::AwaitingConfirmation {
                return outcome(snapshot.state, Some(expected));
            }
            None
        }
        Err(CompletionError::Rejected {
            status: StatusCode::GONE,
            code,
        }) if code.as_deref() == Some("pairing_session_closed") => None,
        Err(CompletionError::Rejected {
            status: StatusCode::GONE,
            code,
        }) if code.as_deref() == Some("pairing_session_expired") => Some(PairingOutcome::Expired),
        Err(CompletionError::Rejected {
            status: StatusCode::CONFLICT,
            code,
        }) if code.as_deref() == Some("operation_superseded") => Some(PairingOutcome::Superseded),
        _ => Some(PairingOutcome::Failed),
    };
    let until = if fallback.is_some() {
        deadline.min(Instant::now() + Duration::from_secs(2))
    } else {
        deadline
    };
    match timeout_at(until, milestone).await {
        Ok(Some(terminal)) => terminal,
        Ok(None) => fallback.unwrap_or(PairingOutcome::Failed),
        Err(_) if until == deadline && fallback != Some(PairingOutcome::Superseded) => {
            PairingOutcome::Expired
        }
        Err(_) => fallback.unwrap_or(PairingOutcome::Expired),
    }
}

async fn confirmation_milestone(
    events: &mut PairingEvents,
    claim: &Claim,
    expected: SessionState,
) -> Option<PairingOutcome> {
    while let Ok(event) = events.next_event().await {
        match event {
            PairingEvent::State(snapshot) if snapshot.matches_claim(claim) => {
                if snapshot.state != SessionState::AwaitingConfirmation {
                    return Some(outcome(snapshot.state, Some(expected)));
                }
            }
            PairingEvent::CredentialReady => {}
            _ => break,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;
    #[tokio::test(start_paused = true)]
    async fn waits_for_cancellation_after_handling_a_closed_session_response() {
        let claim = Claim {
            pairing_id: "pairing-1".into(),
            sender_id: "sender-1".into(),
        };
        let (send_milestone, milestone) = oneshot::channel();
        let report = async {
            Err(CompletionError::Rejected {
                status: StatusCode::GONE,
                code: Some("pairing_session_closed".into()),
            })
        };
        let result = wait_for_confirmation(
            report,
            async { milestone.await.unwrap() },
            &claim,
            super::SessionState::CredentialReady,
            Instant::now() + Duration::from_secs(30),
        );
        let mut result = std::pin::pin!(result);

        assert!(
            result
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        tokio::time::advance(Duration::from_secs(3)).await;
        assert!(
            result
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        send_milestone.send(Some(PairingOutcome::Canceled)).unwrap();
        assert_eq!(result.await, PairingOutcome::Canceled);
    }

    #[tokio::test(start_paused = true)]
    async fn processed_supersession_waits_for_a_terminal_state() {
        let claim = Claim {
            pairing_id: "pairing-1".into(),
            sender_id: "sender-1".into(),
        };
        let (send, receive) = oneshot::channel();
        let received = std::cell::Cell::new(false);
        let report = async {
            received.set(true);
            Err(CompletionError::Rejected {
                status: StatusCode::CONFLICT,
                code: Some("operation_superseded".into()),
            })
        };
        let mut decision = std::pin::pin!(wait_for_confirmation(
            report,
            async { receive.await.unwrap() },
            &claim,
            SessionState::Completed,
            Instant::now() + Duration::from_secs(1),
        ));
        assert!(
            decision
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        assert!(received.get());
        tokio::time::advance(Duration::from_millis(250)).await;
        send.send(Some(PairingOutcome::Canceled)).unwrap();
        assert_eq!(decision.await, PairingOutcome::Canceled);
    }
}

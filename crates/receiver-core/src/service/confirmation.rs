use std::time::Duration;

use reqwest::StatusCode;
use tokio::time::{Instant, sleep_until, timeout_at};

use super::{
    ClaimedPairing, CompletionError, PairingAttempt, PairingSession, SessionState,
    pairing_events::{PairingEvent, PairingEvents},
    pairing_snapshot::{Claim, Snapshot},
    session::outcome,
};
use crate::{
    PairingStatus,
    pairing::PairingOutcome,
    registration::{PairingReference, pending_add::AddSenderGuard},
};

impl ClaimedPairing {
    /// Confirm the live claim. Complete Add Sender here and return a session only for enrollment.
    pub async fn confirm(
        mut self,
        mut stopping: impl Future + Unpin,
        added: impl FnOnce(&str),
    ) -> Result<Option<(PairingSession, PairingAttempt)>, PairingOutcome> {
        let pending_add = self
            .session
            .adding_sender()
            .then(|| AddSenderGuard::new(&self.store, &self.session.session_id));
        let (outcome, cancel) = self
            .await_reports(&mut stopping, pending_add.as_ref())
            .await;
        self.finish_confirmation(outcome, cancel, pending_add, added)
            .await
    }

    async fn await_reports(
        &mut self,
        mut stopping: impl Future + Unpin,
        pending_add: Option<&AddSenderGuard>,
    ) -> (PairingOutcome, bool) {
        tokio::select! {
            biased;
            _ = &mut stopping => (PairingOutcome::Canceled, true),
            reason = self.interrupted() => (reason, reason == PairingOutcome::Canceled),
            verified = self.prepare_report() => match verified {
                Err(outcome) => (outcome, false),
                Ok(retained) => tokio::select! {
                    biased;
                    _ = &mut stopping => (PairingOutcome::Canceled, true),
                    _ = self.cancelled() => (PairingOutcome::Canceled, true),
                    () = async {
                        match pending_add {
                            Some(add) => add.retired().await,
                            None => std::future::pending().await,
                        }
                    } => (PairingOutcome::Canceled, true),
                    outcome = self.report_confirmation(retained) => (outcome, false),
                },
            },
        }
    }

    async fn finish_confirmation(
        mut self,
        outcome: PairingOutcome,
        cancel: bool,
        pending_add: Option<AddSenderGuard>,
        added: impl FnOnce(&str),
    ) -> Result<Option<(PairingSession, PairingAttempt)>, PairingOutcome> {
        self.session.cancel_on_drop = None;
        let session = &self.session;
        let store = &self.store;
        let result = match outcome {
            PairingOutcome::KeyConfirmed(_) if Instant::now() >= self.deadline => {
                PairingOutcome::Expired
            }
            PairingOutcome::KeyConfirmed(state) if state != session.milestone() => {
                PairingOutcome::Failed
            }
            PairingOutcome::KeyConfirmed(_) if pending_add.is_some() => {
                match self.attempt.promote_with(
                    PairingStatus::Confirming,
                    || {
                        store
                            .finish_add_sender(&session.session_id, &session.receiver_id, true)?
                            .ok_or(std::io::ErrorKind::InvalidData.into())
                    },
                    |id| added(id),
                ) {
                    Ok(_) => return Ok(None),
                    Err(result) => result,
                }
            }
            PairingOutcome::KeyConfirmed(_) => {
                if self
                    .attempt
                    .observer
                    .publish(PairingStatus::Registering, None)
                    == Some(PairingStatus::Registering)
                {
                    return Ok(Some((self.session, self.attempt)));
                }
                PairingOutcome::Canceled
            }
            result => result,
        };
        if pending_add.is_some() {
            let _ = store.finish_add_sender(&session.session_id, &session.receiver_id, false);
        } else if !session.recovering_receiver() {
            let _ = store.discard_enrollment_key(&session.session_id);
        }
        drop(pending_add);
        let result = self.attempt.finish_registration(result);
        if cancel
            || (result == PairingOutcome::Canceled && result != outcome)
            || matches!(
                result,
                PairingOutcome::CreateFailed | PairingOutcome::Failed
            )
        {
            session.cancel().await;
        }
        Err(result)
    }

    async fn prepare_report(&mut self) -> Result<Option<Vec<String>>, PairingOutcome> {
        if self.session.recovering_receiver() {
            self.store
                .retained_pairing_ids(&self.session.receiver_id)
                .map(Some)
                .map_err(|_| PairingOutcome::Failed)
        } else {
            self.verify_and_save().await?;
            Ok(None)
        }
    }

    async fn verify_and_save(&mut self) -> Result<(), PairingOutcome> {
        let init = next_relay(&mut self.events, &self.claim).await?;
        let (pending, reply) = self
            .material
            .begin_confirmation(&self.session.session_id, &init)
            .map_err(|_| PairingOutcome::Failed)?;
        self.events
            .send_relay(reply)
            .await
            .map_err(|_| PairingOutcome::Failed)?;
        let reply = next_relay(&mut self.events, &self.claim).await?;
        let key = pending.verify(&reply).map_err(|_| PairingOutcome::Failed)?;
        if Instant::now() >= self.deadline {
            return Err(PairingOutcome::Expired);
        }
        let reference = PairingReference {
            session_id: &self.session.session_id,
            receiver_id: &self.session.receiver_id,
            pairing_id: self
                .claim
                .pairing_id
                .as_deref()
                .ok_or(PairingOutcome::Failed)?,
            sender_id: &self.claim.sender_id,
        };
        let adding = self.session.adding_sender();
        self.attempt.save_at(PairingStatus::Confirming, || {
            self.store
                .commit_provisional(&reference, key.as_bytes(), adding)
        })
    }

    async fn report_confirmation(&mut self, retained: Option<Vec<String>>) -> PairingOutcome {
        let milestone = self.session.milestone();
        wait_for_confirmation(
            self.session
                .service
                .confirm_receiver(&self.session, retained),
            confirmation_milestone(&mut self.events, &self.claim, milestone),
            &self.claim,
            milestone,
            self.deadline,
        )
        .await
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
                snapshot.before_receiver_report()?;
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
    let mut report = std::pin::pin!(report);
    let (response, early_confirmation) = tokio::select! {
        biased;
        _ = sleep_until(deadline) => return PairingOutcome::Expired,
        state = &mut milestone => match state {
            Some(confirmed @ PairingOutcome::KeyConfirmed(_)) => {
                // A ready snapshot must not bypass the authenticated Receiver report.
                match timeout_at(deadline, &mut report).await {
                    Ok(response) => (response, Some(confirmed)),
                    Err(_) => return PairingOutcome::Expired,
                }
            }
            other => return other.unwrap_or(PairingOutcome::Failed),
        },
        response = &mut report => (response, None),
    };
    let rejected = matches!(&response, Err(CompletionError::Rejected { .. }));
    let fallback = match response {
        Ok(snapshot) if snapshot.matches_claim(claim) && snapshot.receiver_confirmed => {
            if snapshot.state != SessionState::AwaitingConfirmation {
                return outcome(snapshot.state, Some(expected));
            }
            None
        }
        Ok(_) | Err(CompletionError::InvalidResponse) => return PairingOutcome::Failed,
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
    let terminal = if let Some(confirmed) = early_confirmation {
        confirmed
    } else {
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
    };
    if rejected && matches!(terminal, PairingOutcome::KeyConfirmed(_)) {
        fallback.unwrap_or(PairingOutcome::Failed)
    } else {
        terminal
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
    async fn rejected_receiver_reports_cannot_confirm_in_either_order() {
        let claim = Claim {
            pairing_id: Some("pairing-1".into()),
            sender_id: "sender-1".into(),
        };
        let confirmed = PairingOutcome::KeyConfirmed(SessionState::CredentialReady);
        for (status, code, expected) in [
            (
                StatusCode::UNAUTHORIZED,
                "credential_invalid",
                PairingOutcome::Failed,
            ),
            (
                StatusCode::CONFLICT,
                "operation_superseded",
                PairingOutcome::Superseded,
            ),
            (
                StatusCode::GONE,
                "pairing_session_expired",
                PairingOutcome::Expired,
            ),
            (
                StatusCode::GONE,
                "pairing_session_closed",
                PairingOutcome::Failed,
            ),
        ] {
            for report_first in [false, true] {
                let (send_report, receive_report) = oneshot::channel();
                let (send_state, receive_state) = oneshot::channel();
                let result = wait_for_confirmation(
                    async { receive_report.await.unwrap() },
                    async { receive_state.await.unwrap() },
                    &claim,
                    SessionState::CredentialReady,
                    Instant::now() + Duration::from_secs(30),
                );
                let mut result = std::pin::pin!(result);
                let rejection = Err(CompletionError::Rejected {
                    status,
                    code: Some(code.into()),
                });
                let (remaining_report, remaining_state) = if report_first {
                    send_report.send(rejection).ok().unwrap();
                    (None, Some(send_state))
                } else {
                    send_state.send(Some(confirmed)).unwrap();
                    (Some((send_report, rejection)), None)
                };
                assert!(
                    result
                        .as_mut()
                        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                        .is_pending()
                );
                if let Some((send, rejection)) = remaining_report {
                    send.send(rejection).ok().unwrap();
                }
                if let Some(send) = remaining_state {
                    send.send(Some(confirmed)).unwrap();
                }
                assert_eq!(
                    result.await,
                    expected,
                    "{status}, report first: {report_first}"
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_cancellation_after_handling_a_closed_session_response() {
        let claim = Claim {
            pairing_id: Some("pairing-1".into()),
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
            pairing_id: Some("pairing-1".into()),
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

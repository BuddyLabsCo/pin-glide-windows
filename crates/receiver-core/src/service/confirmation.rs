use std::time::Duration;

use reqwest::StatusCode;
use tokio::{
    sync::watch,
    time::{Instant, sleep, sleep_until, timeout_at},
};

use super::{
    ClaimedPairing, CompletionError, PairingAttempt, PairingSession, SessionState,
    pairing_events::{PairingEvent, PairingEvents},
    pairing_snapshot::{Claim, Snapshot},
    session::outcome,
};
#[cfg(feature = "test-support")]
use crate::registration::AddSenderCheckpoint;
use crate::{
    PairingProgress, PairingStatus,
    pairing::PairingOutcome,
    registration::{PairingReference, RegistrationStore, pending_add::AddSenderGuard},
};

pub(crate) enum Confirmation {
    Added(#[cfg(any(test, feature = "test-support"))] String),
    Enrollment(Box<PairingSession>, PairingAttempt),
}

impl ClaimedPairing {
    /// Confirm the live claim. Complete Add Sender here and return a session only for enrollment.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn confirm(
        self,
        stopping: impl Future + Unpin,
        added: impl FnOnce(&str),
    ) -> Result<Option<(PairingSession, PairingAttempt)>, PairingOutcome> {
        match self.confirm_for_operation(stopping, None).await? {
            Confirmation::Added(id) => {
                added(&id);
                Ok(None)
            }
            Confirmation::Enrollment(session, attempt) => Ok(Some((*session, attempt))),
        }
    }

    pub(crate) async fn confirm_for_operation(
        mut self,
        mut stopping: impl Future + Unpin,
        progress: Option<&watch::Sender<PairingProgress>>,
    ) -> Result<Confirmation, PairingOutcome> {
        let (outcome, cancel, pending_add) = self.await_reports(&mut stopping).await;
        self.finish_confirmation(outcome, cancel, pending_add, progress)
            .await
    }

    async fn await_reports(
        &mut self,
        mut stopping: impl Future + Unpin,
    ) -> (PairingOutcome, bool, Option<AddSenderGuard>) {
        let mut pending_add = None;
        let (outcome, cancel) = tokio::select! {
            biased;
            _ = &mut stopping => (PairingOutcome::Canceled, true),
            reason = self.interrupted() => (reason, reason == PairingOutcome::Canceled),
            verified = self.prepare_report() => match verified {
                Err(outcome) => (outcome, false),
                Ok(retained) => {
                    pending_add = self.session.adding_sender().then(|| AddSenderGuard::staged(
                        &self.store, &self.session.session_id, &self.session.receiver_id,
                    ));
                    tokio::select! {
                        biased;
                        _ = &mut stopping => (PairingOutcome::Canceled, true),
                        _ = self.cancelled() => (PairingOutcome::Canceled, true),
                        () = async {
                            match &pending_add {
                                Some(add) => add.retired().await,
                                None => std::future::pending().await,
                            }
                        } => (PairingOutcome::Canceled, true),
                        outcome = self.report_confirmation(retained) => (outcome, false),
                    }
                }
            },
        };
        (outcome, cancel, pending_add)
    }

    async fn finish_confirmation(
        mut self,
        outcome: PairingOutcome,
        cancel: bool,
        mut pending_add: Option<AddSenderGuard>,
        progress: Option<&watch::Sender<PairingProgress>>,
    ) -> Result<Confirmation, PairingOutcome> {
        self.session.cancel_on_drop = None;
        let session = &self.session;
        let result = match outcome {
            PairingOutcome::KeyConfirmed(_) if Instant::now() >= self.deadline => {
                PairingOutcome::Expired
            }
            PairingOutcome::KeyConfirmed(state) if state != session.milestone() => {
                PairingOutcome::Failed
            }
            PairingOutcome::KeyConfirmed(_) => {
                if let Some(guard) = &mut pending_add {
                    match self.promote_add_sender(progress) {
                        Ok(_id) => {
                            guard.disarm();
                            return Ok(Confirmation::Added(
                                #[cfg(any(test, feature = "test-support"))]
                                _id,
                            ));
                        }
                        Err(result) => result,
                    }
                } else if self
                    .attempt
                    .observer
                    .publish(PairingStatus::Registering, None)
                    == Some(PairingStatus::Registering)
                {
                    return Ok(Confirmation::Enrollment(
                        Box::new(self.session),
                        self.attempt,
                    ));
                } else {
                    PairingOutcome::Canceled
                }
            }
            result => result,
        };
        let cancel = cancel
            || self.attempt.cancellation_requested()
            || (result == PairingOutcome::Canceled && result != outcome)
            || matches!(
                result,
                PairingOutcome::CreateFailed | PairingOutcome::Failed
            );
        let (result, ()) = tokio::join!(biased;
            Self::retire_confirmation(&self.attempt, session, &self.store, result, pending_add, progress),
            async {
                if cancel {
                    session.cancel().await;
                }
            }
        );
        Err(result)
    }

    async fn retire_confirmation(
        attempt: &PairingAttempt,
        session: &PairingSession,
        store: &RegistrationStore,
        mut result: PairingOutcome,
        pending_add: Option<AddSenderGuard>,
        progress: Option<&watch::Sender<PairingProgress>>,
    ) -> PairingOutcome {
        if let Some(pending_add) = pending_add {
            #[cfg(feature = "test-support")]
            store.add_sender_checkpoint(AddSenderCheckpoint::Retire, &session.session_id);
            if !pending_add.rollback() {
                let wait_for_rollback = async {
                    while store
                        .has_staged_add(&session.session_id, &session.receiver_id)
                        .unwrap_or(true)
                    {
                        sleep(Duration::from_secs(1)).await;
                    }
                };
                tokio::select! {
                    () = attempt.process_stopping() => result = PairingOutcome::Canceled,
                    () = wait_for_rollback => {}
                }
            }
        } else if !session.adding_sender() && !session.recovering_receiver() {
            let _ = store.discard_enrollment_key(&session.session_id);
        }
        let result = attempt.finish_registration(result);
        if session.adding_sender()
            && let Some(progress) = progress
        {
            progress.send_replace(PairingProgress::Finished(result));
            attempt.notify_commit(attempt.observer.status().is_none());
        }
        result
    }

    fn promote_add_sender(
        &self,
        progress: Option<&watch::Sender<PairingProgress>>,
    ) -> Result<String, PairingOutcome> {
        let session = &self.session;
        #[cfg(feature = "test-support")]
        self.store
            .add_sender_checkpoint(AddSenderCheckpoint::Promote, &session.session_id);
        self.attempt.promote_with(
            PairingStatus::Confirming,
            || {
                self.store
                    .finish_add_sender(&session.session_id, &session.receiver_id, true)?
                    .ok_or(std::io::ErrorKind::InvalidData.into())
            },
            |id| {
                if let Some(progress) = progress {
                    progress.send_replace(PairingProgress::Completed {
                        pairing_id: id.clone(),
                    });
                }
            },
        )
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
        #[cfg(feature = "test-support")]
        if adding {
            self.store
                .add_sender_checkpoint(AddSenderCheckpoint::Stage, &self.session.session_id);
        }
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
mod tests;

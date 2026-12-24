use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use qrcode::QrCode;
use tokio::time::{Instant, sleep_until, timeout};
use zeroize::Zeroizing;

use super::{
    CreateError, PairingAttempt, PairingSession, Service, SessionState, SubscriptionError,
    pairing_events::{PairingEvent, PairingEvents},
    pairing_snapshot::Claim,
};
use crate::{
    Core, PairingObserver, PairingStatus,
    pairing::{PairingMaterial, PairingOutcome, pairing_lifetime},
    registration::{
        Enrollment, ReceiverCredential, RegistrationStore, pending_add::AddSenderGuard,
    },
};

pub enum PairingTarget<'a> {
    NewReceiver,
    RecoverReceiver,
    AddSender(&'a ReceiverCredential),
}

pub struct PairingHandoff {
    pub session: PairingSession,
    pub attempt: PairingAttempt,
    pub pending_add: Option<AddSenderGuard>,
}

pub struct ClaimedPairing {
    pub(super) session: PairingSession,
    pub(super) claim: Claim,
    pub(super) events: PairingEvents,
    pub(super) material: PairingMaterial,
    pub(super) attempt: PairingAttempt,
    pub(super) store: RegistrationStore,
    pub(super) deadline: Instant,
}

impl Core {
    pub fn resume_registration(&self) -> Option<PairingAttempt> {
        let observer = self.commands.begin_pairing(PairingStatus::Registering)?;
        Some(PairingAttempt { observer })
    }

    /// Load a saved enrollment for resume. Missing or unreadable storage cannot start a session.
    pub fn resume_pending_enrollment(
        &self,
    ) -> Result<(PairingAttempt, Enrollment), PairingOutcome> {
        let attempt = self.resume_registration().ok_or(PairingOutcome::Canceled)?;
        match self.registration().resumable_enrollment() {
            Ok(Some(pending)) => Ok((attempt, pending)),
            _ => Err(attempt.finish_registration(PairingOutcome::EnrollmentUnavailable)),
        }
    }

    /// Start a fresh session. A returning view reads the snapshot and requests its QR separately.
    pub async fn pair(
        &self,
        service: &Service,
        target: PairingTarget<'_>,
        stopping: impl Future + Unpin,
        notify: impl Fn(PairingObserver),
    ) -> Result<ClaimedPairing, PairingOutcome> {
        let attempt = PairingAttempt {
            observer: self
                .commands
                .begin_pairing(PairingStatus::Preparing)
                .ok_or(PairingOutcome::Canceled)?,
        };
        attempt
            .claim(self.registration(), service, target, stopping, notify)
            .await
    }
}

impl PairingAttempt {
    pub(crate) async fn claim(
        self,
        store: &RegistrationStore,
        service: &Service,
        target: PairingTarget<'_>,
        mut stopping: impl Future + Unpin,
        notify: impl Fn(PairingObserver),
    ) -> Result<ClaimedPairing, PairingOutcome> {
        let attempt = self;
        let cancelled = attempt.cancelled();
        let publish = |status, code| {
            let Some(current) = attempt.observer.publish(status, code) else {
                return false;
            };
            notify(attempt.observer.clone());
            current == status
        };
        let mut stop = std::pin::pin!(async {
            tokio::select! {
                _ = &mut stopping => {}
                _ = cancelled => {}
            }
        });
        let create = async {
            let material = PairingMaterial::generate().map_err(|_| PairingOutcome::CreateFailed)?;
            let result = match target {
                PairingTarget::NewReceiver => service.new_receiver().await,
                PairingTarget::RecoverReceiver => {
                    let id = store
                        .recovery_target()
                        .map_err(|_| PairingOutcome::CreateFailed)?;
                    service.recover_receiver(id).await
                }
                PairingTarget::AddSender(credential) => {
                    if store.recovery_refresh_pending().unwrap_or(true)
                        || credential.is_unavailable().unwrap_or(true)
                    {
                        return Err(PairingOutcome::CreateFailed);
                    }
                    service.add_sender(credential).await
                }
            };
            result
                .map(|session| (material, session))
                .map_err(|error| match (target, error) {
                    (
                        PairingTarget::RecoverReceiver,
                        CreateError::Business {
                            status: 404, code, ..
                        },
                    ) if code == "resource_not_found" => PairingOutcome::RecoveryUnavailable,
                    _ => PairingOutcome::CreateFailed,
                })
        };
        let created = tokio::select! {
            biased;
            _ = &mut stop => Err(PairingOutcome::Canceled),
            result = create => result,
        };
        let (material, mut session) = created.inspect_err(|&outcome| {
            publish(PairingStatus::Finished(outcome), None);
        })?;
        session.cancel_on_drop = Some(tokio::runtime::Handle::current());
        let deadline = Instant::now()
            + pairing_lifetime(
                SystemTime::now(),
                session.expires_at.into(),
                session.pairing_token_expires_at.into(),
            );
        let result = tokio::select! {
            biased;
            _ = &mut stop => None,
            _ = sleep_until(deadline) => Some(Err(PairingOutcome::Expired)),
            result = watch_session(&session, &material, deadline, &publish) => Some(result),
        };
        let (outcome, cancel_session) = match result {
            Some(Ok((events, claim))) if publish(PairingStatus::Confirming, None) => {
                return Ok(ClaimedPairing {
                    session,
                    claim,
                    events,
                    material,
                    attempt,
                    store: store.clone(),
                    deadline,
                });
            }
            Some(Err(outcome)) => (
                outcome,
                matches!(
                    outcome,
                    PairingOutcome::Failed | PairingOutcome::CreateFailed
                ),
            ),
            _ => (PairingOutcome::Canceled, true),
        };
        session.cancel_on_drop = None;
        publish(PairingStatus::Finished(outcome), None);
        if cancel_session {
            session.cancel().await;
        }
        Err(outcome)
    }
}

impl PairingAttempt {
    pub fn save_registration(
        &self,
        save: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<(), PairingOutcome> {
        self.save_at(PairingStatus::Registering, save)
    }
}

impl ClaimedPairing {
    pub(super) fn cancelled(&self) -> impl Future<Output = ()> + use<> {
        self.attempt.cancelled()
    }

    pub(super) fn interrupted(&self) -> impl Future<Output = PairingOutcome> + use<> {
        let cancelled = self.cancelled();
        let deadline = self.deadline;
        async move {
            tokio::select! {
                _ = cancelled => PairingOutcome::Canceled,
                _ = sleep_until(deadline) => PairingOutcome::Expired,
            }
        }
    }

    pub(super) fn finish(
        mut self,
        outcome: PairingOutcome,
        pending_add: Option<AddSenderGuard>,
    ) -> (PairingHandoff, PairingOutcome) {
        self.session.cancel_on_drop = None;
        let status = match outcome {
            PairingOutcome::KeyConfirmed(_) if Instant::now() >= self.deadline => {
                PairingStatus::Finished(PairingOutcome::Expired)
            }
            PairingOutcome::KeyConfirmed(state) if state == self.session.milestone() => {
                PairingStatus::Registering
            }
            PairingOutcome::KeyConfirmed(_) => PairingStatus::Finished(PairingOutcome::Failed),
            other => PairingStatus::Finished(other),
        };
        let outcome = match self.attempt.observer.publish(status, None) {
            Some(PairingStatus::Registering) => outcome,
            Some(PairingStatus::Finished(result)) => result,
            _ => PairingOutcome::Canceled,
        };
        (
            PairingHandoff {
                session: self.session,
                attempt: self.attempt,
                pending_add,
            },
            outcome,
        )
    }
}

impl PairingSession {
    pub(super) fn milestone(&self) -> SessionState {
        if self.adding_sender() {
            SessionState::Completed
        } else {
            SessionState::CredentialReady
        }
    }

    pub async fn cancel(&self) {
        self.service.cancel_session(self).await;
    }
}

impl Drop for PairingSession {
    fn drop(&mut self) {
        if let Some(runtime) = self.cancel_on_drop.take() {
            runtime.spawn(self.service.cancel_session(self));
        }
    }
}

async fn watch_session(
    session: &PairingSession,
    material: &PairingMaterial,
    deadline: Instant,
    publish: impl Fn(PairingStatus, Option<(Arc<QrCode>, Instant)>) -> bool,
) -> Result<(PairingEvents, Claim), PairingOutcome> {
    let (mut events, first) = match timeout(Duration::from_secs(15), async {
        let mut events = session.service.pairing_events(session).await?;
        let first = events.next_event().await?;
        Ok((events, first))
    })
    .await
    {
        Ok(Ok(initial)) => initial,
        Ok(Err(SubscriptionError::Rejected { status, code }))
            if matches!(
                (status, code.as_deref()),
                (410, Some("pairing_session_expired")) | (401, Some("credential_expired"))
            ) =>
        {
            return Err(PairingOutcome::Expired);
        }
        _ => return Err(PairingOutcome::CreateFailed),
    };
    let mut event = first;
    if matches!(&event, PairingEvent::State(snapshot) if snapshot.state == SessionState::AwaitingAuthorization)
    {
        let payload = material
            .qr_payload(&session.session_id, &session.receiver_id)
            .ok_or(PairingOutcome::CreateFailed)?;
        let code = Arc::new(
            QrCode::new(Zeroizing::new(payload).as_bytes())
                .map_err(|_| PairingOutcome::CreateFailed)?,
        );
        let mut shown = 0;
        loop {
            let status = PairingStatus::countdown(deadline);
            let PairingStatus::Waiting { seconds } = status else {
                return Err(PairingOutcome::Expired);
            };
            if shown != seconds {
                publish(status, Some((code.clone(), deadline)));
                shown = seconds;
            }
            event = tokio::select! {
                event = events.next_event() => event.map_err(|_| PairingOutcome::Failed)?,
                _ = sleep_until(deadline - Duration::from_secs(seconds - 1)) => continue,
            };
            if !matches!(&event, PairingEvent::State(snapshot) if snapshot.state == SessionState::AwaitingAuthorization)
            {
                break;
            }
        }
    }
    let PairingEvent::State(snapshot) = event else {
        return Err(PairingOutcome::Failed);
    };
    snapshot.before_receiver_report()?;
    let claim = snapshot.into_claim().ok_or(PairingOutcome::Failed)?;
    Ok((events, claim))
}

pub(super) fn outcome(state: SessionState, expected: Option<SessionState>) -> PairingOutcome {
    match state {
        SessionState::Canceled => PairingOutcome::Canceled,
        SessionState::Superseded => PairingOutcome::Superseded,
        SessionState::Expired => PairingOutcome::Expired,
        state if Some(state) == expected => PairingOutcome::KeyConfirmed(state),
        _ => PairingOutcome::Failed,
    }
}

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use qrcode::QrCode;
use tokio::{
    sync::watch,
    time::{Instant, sleep_until, timeout},
};
use zeroize::Zeroizing;

use super::{
    PairingSession, Service, SessionState, SubscriptionError,
    pairing_events::{PairingEvent, PairingEvents},
    pairing_snapshot::Claim,
};
use crate::{
    Commands, Core, PairingStatus,
    pairing::{PairingMaterial, PairingOutcome, pairing_lifetime},
};

pub enum PairingTarget<'a> {
    NewReceiver,
    AddSender { receiver_id: String, token: &'a str },
}

pub struct ClaimedPairing {
    pub(super) session: PairingSession,
    pub(super) claim: Claim,
    pub(super) events: PairingEvents,
    pub(super) material: PairingMaterial,
    attempt: Arc<watch::Sender<bool>>,
    commands: Arc<Commands>,
    deadline: Instant,
}

impl Core {
    /// Start a fresh session. A returning view reads the snapshot and requests its QR separately.
    pub async fn pair(
        &self,
        service: &Service,
        target: PairingTarget<'_>,
        mut stopping: impl Future + Unpin,
        notify: impl Fn(PairingStatus),
    ) -> Result<ClaimedPairing, PairingOutcome> {
        let attempt = self
            .commands
            .begin_pairing()
            .ok_or(PairingOutcome::Canceled)?;
        let mut cancel = attempt.subscribe();
        let publish = |status, code| {
            let Some(current) = self.commands.publish_pairing(&attempt, status, code) else {
                return false;
            };
            notify(current);
            current == status
        };
        let mut stop = std::pin::pin!(async {
            tokio::select! {
                _ = &mut stopping => {}
                _ = cancel.wait_for(|stop| *stop) => {}
            }
        });
        let create = async {
            let material = PairingMaterial::generate().map_err(|_| PairingOutcome::CreateFailed)?;
            let result = match target {
                PairingTarget::NewReceiver => service.new_receiver().await,
                PairingTarget::AddSender { receiver_id, token } => {
                    service.add_sender(receiver_id, token).await
                }
            };
            result
                .map(|session| (material, session))
                .map_err(|_| PairingOutcome::CreateFailed)
        };
        let created = tokio::select! {
            biased;
            _ = &mut stop => Err(PairingOutcome::Canceled),
            result = create => result,
        };
        let (material, session) = created.inspect_err(|&outcome| {
            publish(PairingStatus::Finished(outcome), None);
        })?;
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
                    commands: self.commands.clone(),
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
        publish(PairingStatus::Finished(outcome), None);
        if cancel_session {
            session.cancel().await;
        }
        Err(outcome)
    }
}

impl ClaimedPairing {
    pub fn session(&self) -> &PairingSession {
        &self.session
    }

    pub fn claim(&self) -> &Claim {
        &self.claim
    }

    pub fn interrupted(&self) -> impl Future<Output = PairingOutcome> + use<> {
        let mut cancel = self.attempt.subscribe();
        let deadline = self.deadline;
        async move {
            tokio::select! {
                _ = cancel.wait_for(|stop| *stop) => PairingOutcome::Canceled,
                _ = sleep_until(deadline) => PairingOutcome::Expired,
            }
        }
    }

    pub fn finish(self, outcome: PairingOutcome) -> (PairingSession, PairingOutcome) {
        let current =
            self.commands
                .publish_pairing(&self.attempt, PairingStatus::Finished(outcome), None);
        let outcome = match current {
            Some(PairingStatus::Finished(result)) => result,
            _ => PairingOutcome::Canceled,
        };
        (self.session, outcome)
    }
}

impl PairingSession {
    pub async fn cancel(&self) {
        let _ = timeout(Duration::from_secs(2), self.service.cancel_session(self)).await;
    }
}

async fn watch_session(
    session: &PairingSession,
    material: &PairingMaterial,
    deadline: Instant,
    publish: impl Fn(PairingStatus, Option<Arc<QrCode>>) -> bool,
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
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(PairingOutcome::Expired);
            }
            let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
            if shown != seconds {
                publish(PairingStatus::Waiting { seconds }, Some(code.clone()));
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
    if snapshot.state != SessionState::AwaitingConfirmation {
        return Err(outcome(snapshot.state, None));
    }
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

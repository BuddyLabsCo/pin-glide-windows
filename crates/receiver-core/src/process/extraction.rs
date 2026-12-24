use std::{
    io,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use futures_util::future::BoxFuture;
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{Instant, timeout, timeout_at},
};

use super::{Commands, Event, State};
use crate::{
    CustomModel,
    delivery::{
        ExtractionState, Inbox, Original, PopupClose, PopupSource, PopupUpdate, ReceivedSms,
    },
    registration::{ExtractionFailure as Failure, ModelAuthority, RegistrationStore},
    service::{delivery::DeliveryCancellation, model::ModelClient},
    settings::{ExtractionModel, ExtractionSettings},
};

const STAGE_LIMIT: Duration = Duration::from_secs(3);

pub type Inference<'a> = BoxFuture<'a, Result<Option<String>, ()>>;
pub type BuiltInInference<'a> = Box<dyn FnOnce(&'a str) -> Inference<'a> + Send + 'a>;
pub type Acquisition<'a> = BoxFuture<'a, Result<BuiltInInference<'a>, ()>>;

pub trait ExtractionProvider: Send + Sync {
    fn acquire(&self) -> Acquisition<'_>;
    fn infer_custom<'a>(
        &'a self,
        model: &'a CustomModel,
        api_key: &'a str,
        original: &'a str,
    ) -> Inference<'a>;
}

#[cfg(any(test, feature = "test-support"))]
impl crate::Core {
    #[doc(hidden)]
    pub fn set_test_extraction_provider(&self, provider: Arc<dyn ExtractionProvider>) {
        *self.commands.provider.lock().unwrap() = Some(provider);
    }
}

struct Work {
    original: Original,
    source: PopupSource,
    inbox: Arc<Mutex<Inbox>>,
    store: RegistrationStore,
    receiver_id: String,
    sender_id: String,
    authority: ModelAuthority,
    settings: ExtractionSettings,
    delivery_cancelled: DeliveryCancellation,
}

fn eligible(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|run| (4..=8).contains(&run.len()) && run.bytes().any(|byte| byte.is_ascii_digit()))
}

impl Commands {
    pub(super) fn enqueue_original(
        &self,
        mut state: MutexGuard<'_, State>,
        message: ReceivedSms,
        extraction: Option<&ExtractionSettings>,
    ) -> io::Result<bool> {
        if *self.stopping.borrow() || !message.source.is_active() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let revision = extraction.map(|settings| settings.canceled.borrow());
        let pending = extraction.filter(|settings| revision.as_deref() == Some(&settings.revision));
        if message.original.arrival.unlocked_epoch.is_none() {
            return Ok(pending.is_some());
        }
        let order = message.original.arrival.order;
        if message.source.order() != order {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if state.popups.contains_key(&order) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let source = message.source.clone();
        state.popups.insert(order, Arc::downgrade(&source.closed));
        if let Some(settings) = pending {
            let wake = state.pending.is_empty();
            state.pending.push_back(Event::Original(message));
            state
                .pending
                .push_back(Event::PopupUpdate(PopupUpdate::pending(
                    source,
                    settings.canceled.clone(),
                    settings.revision,
                )));
            drop(revision);
            drop(state);
            if wake {
                (self.wake)();
            }
        } else {
            drop(revision);
            self.enqueue(state, Event::Original(message));
        }
        Ok(pending.is_some())
    }

    pub(crate) fn receive_authenticated(
        self: &Arc<Self>,
        message: ReceivedSms,
        inbox: &Arc<Mutex<Inbox>>,
        store: &RegistrationStore,
        (receiver_id, sender_id, authority): (&str, &str, Option<ModelAuthority>),
        (settings, delivery_cancelled, tasks): (
            Option<ExtractionSettings>,
            &DeliveryCancellation,
            &mut JoinSet<()>,
        ),
    ) {
        let Some(settings) = settings
            .filter(|settings| *settings.canceled.borrow() == settings.revision)
            .filter(|_| eligible(&message.original.body))
        else {
            let _ = self.enqueue_original(self.state.lock().unwrap(), message, None);
            return;
        };
        let registration_changes = store.watch_changes();
        let inbox_changes = inbox.lock().unwrap().watch_authority();
        let Some(authority) = authority.filter(|authority| {
            store
                .model_authority(receiver_id, &message.original.pairing_id, sender_id)
                .as_ref()
                == Some(authority)
        }) else {
            let _ = self.enqueue_original(self.state.lock().unwrap(), message, None);
            return;
        };
        let work = Work {
            original: message.original.clone(),
            source: message.source.clone(),
            inbox: inbox.clone(),
            store: store.clone(),
            receiver_id: receiver_id.into(),
            sender_id: sender_id.into(),
            authority,
            settings,
            delivery_cancelled: delivery_cancelled.clone(),
        };
        if !matches!(
            self.enqueue_original(self.state.lock().unwrap(), message, Some(&work.settings)),
            Ok(true)
        ) {
            return;
        }
        let commands = self.clone();
        let provider = self.provider.lock().unwrap().clone();
        tasks.spawn(async move {
            let mut canceled = work.settings.canceled.clone();
            let mut closed = work.source.closed.subscribe();
            let result = tokio::select! {
                biased;
                _ = canceled.changed() => Ok(None),
                () = work.delivery_cancelled.cancelled() => Ok(None),
                _ = closed.wait_for(|reason| reason.is_some_and(PopupClose::cancels_extraction)) => return,
                () = work.authority_lost(registration_changes, inbox_changes) => Ok(None),
                result = work.extract(provider.as_deref(), &commands.model_client) => result,
            };
            commands.finish_extraction(work, result);
        });
    }

    fn finish_extraction(&self, work: Work, result: Result<Option<String>, Failure>) {
        let authorized = matches!(result, Ok(None)) || work.has_registration();
        let mut state = self.state.lock().unwrap();
        let closed = work.source.closed();
        if *self.stopping.borrow() || closed.is_some_and(PopupClose::cancels_extraction) {
            return;
        }
        let mut inbox = work.inbox.lock().unwrap();
        if !inbox.accepts(&work.original.pairing_id) {
            return;
        }
        let current = work.settings.canceled.borrow();
        let result = if authorized
            && *current == work.settings.revision
            && !work.delivery_cancelled.is_cancelled()
        {
            result
        } else {
            Ok(None)
        };
        let (code, failure) = match result {
            Ok(code) => (code.filter(|code| !code.is_empty()), None),
            Err(failure) => (None, Some(failure)),
        };
        if let Some(code) = &code {
            inbox.record_code(&work.original, code);
        }
        let wake = state.pending.is_empty();
        let visible = state.popups.contains_key(&work.source.order());
        if visible {
            state.pending.push_back(Event::PopupUpdate(PopupUpdate::new(
                work.source,
                ExtractionState::Finished(code),
            )));
        }
        drop(inbox);
        drop(current);
        drop(state);
        if wake && visible {
            (self.wake)();
        }
        if let Some(failure) = failure {
            let _ = work.store.record_extraction_failure(failure);
        }
    }
}

impl Work {
    fn has_registration(&self) -> bool {
        self.store
            .model_authority(
                &self.receiver_id,
                &self.original.pairing_id,
                &self.sender_id,
            )
            .as_ref()
            == Some(&self.authority)
    }

    fn authorized(&self) -> bool {
        self.source.is_paired() && self.has_registration()
    }

    fn can_continue(&self) -> bool {
        self.authorized()
            && !self
                .source
                .closed()
                .is_some_and(PopupClose::cancels_extraction)
            && *self.settings.canceled.borrow() == self.settings.revision
            && !self.delivery_cancelled.is_cancelled()
    }

    async fn authority_lost(
        &self,
        mut registration: watch::Receiver<u64>,
        mut inbox: watch::Receiver<()>,
    ) {
        while self.authorized() {
            tokio::select! {
                _ = registration.changed() => {},
                _ = inbox.changed() => {},
            }
        }
    }

    async fn extract(
        &self,
        provider: Option<&dyn ExtractionProvider>,
        model_client: &ModelClient,
    ) -> Result<Option<String>, Failure> {
        if !self.can_continue() {
            return Ok(None);
        }
        let body = &self.original.body;
        match self.settings.model.as_ref() {
            ExtractionModel::BuiltIn => {
                let Some(provider) = provider else {
                    return Ok(None);
                };
                let infer = timeout(STAGE_LIMIT, provider.acquire())
                    .await
                    .map_err(|_| Failure::AcquisitionTimedOut)?
                    .map_err(|()| Failure::AcquisitionFailed)?;
                if !self.can_continue() {
                    return Ok(None);
                }
                infer_before_deadline(infer(body)).await
            }
            ExtractionModel::Custom(model, protected_key) => {
                let key = (self.store.storage().unprotect)(protected_key)
                    .map_err(|_| Failure::InferenceFailed)?;
                let key = std::str::from_utf8(&key)
                    .ok()
                    .filter(|key| !key.trim().is_empty())
                    .ok_or(Failure::InferenceFailed)?;
                if !self.can_continue() {
                    return Ok(None);
                }
                if let Some(provider) = provider {
                    return infer_before_deadline(provider.infer_custom(model, key, body)).await;
                }
                infer_before_deadline(model_client.infer_custom(model, key, body)).await
            }
        }
    }
}

async fn infer_before_deadline(
    infer: impl Future<Output = Result<Option<String>, ()>>,
) -> Result<Option<String>, Failure> {
    let deadline = Instant::now() + STAGE_LIMIT;
    match timeout_at(deadline, infer).await {
        Ok(result) if Instant::now() < deadline => result.map_err(|()| Failure::InferenceFailed),
        _ => Err(Failure::InferenceTimedOut),
    }
}

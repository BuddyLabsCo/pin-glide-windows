use std::{
    io,
    sync::{Arc, Mutex, MutexGuard},
};

use futures_util::future::BoxFuture;
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{Instant, timeout, timeout_at},
};

use super::{Commands, Event, LockedDelivery, State};
use crate::{
    CustomModel,
    delivery::{ExtractionState, Inbox, PopupClose, PopupUpdate, ReceivedSms},
    registration::{ExtractionFailure as Failure, ModelAuthority, RegistrationStore},
    service::{
        built_in::{Access, BuiltInAccess, Credential, STAGE_LIMIT},
        delivery::DeliveryCancellation,
        model::{BuiltInFailure, ModelClient},
    },
    settings::{ExtractionModel, ExtractionSettings},
};

pub type Inference<'a> = BoxFuture<'a, Result<Option<String>, ()>>;
pub type BuiltInInference<'a> = Box<dyn FnOnce(&'a str) -> Inference<'a> + Send + 'a>;
pub type Acquisition<'a> = BoxFuture<'a, Result<BuiltInInference<'a>, ()>>;

pub trait ExtractionProvider: Send + Sync {
    fn acquire(&self) -> Acquisition<'_>;
    fn infer_built_in<'a>(
        &'a self,
        base_url: &'a str,
        model: &'a str,
        api_key: &'a str,
        original: &'a str,
    ) -> Inference<'a>;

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

#[cfg(test)]
impl crate::Core {
    pub(crate) fn set_test_model_client(
        &self,
        configure: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) {
        self.commands.model_client.set_test_client(configure);
    }
}

struct Work {
    message: ReceivedSms,
    locked: Option<LockedDelivery>,
    inbox: Arc<Mutex<Inbox>>,
    store: RegistrationStore,
    receiver_id: String,
    sender_id: String,
    authority: ModelAuthority,
    settings: ExtractionSettings,
    delivery_cancelled: DeliveryCancellation,
    built_in: Option<Arc<BuiltInAccess>>,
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
        if !message
            .display_epoch
            .is_some_and(|epoch| state.session.can_display(epoch))
        {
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
        (settings, delivery_cancelled, tasks, built_in): (
            Option<ExtractionSettings>,
            &DeliveryCancellation,
            &mut JoinSet<()>,
            Option<&Arc<BuiltInAccess>>,
        ),
        locked: Option<LockedDelivery>,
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
            built_in.is_none_or(|access| access.authorizes(authority))
                && store
                    .model_authority(receiver_id, &message.original.pairing_id, sender_id)
                    .as_ref()
                    == Some(authority)
        }) else {
            let _ = self.enqueue_original(self.state.lock().unwrap(), message, None);
            return;
        };
        let work = Work {
            message: message.clone(),
            locked,
            inbox: inbox.clone(),
            store: store.clone(),
            receiver_id: receiver_id.into(),
            sender_id: sender_id.into(),
            authority,
            settings,
            delivery_cancelled: delivery_cancelled.clone(),
            built_in: built_in.cloned(),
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
            let mut closed = work.message.source.closed.subscribe();
            let mut credential_revision = None;
            let (result, authorized) = tokio::select! {
                biased;
                _ = canceled.changed() => (Ok(None), false),
                () = work.delivery_cancelled.cancelled() => (Ok(None), false),
                _ = closed.wait_for(|reason| reason.is_some_and(PopupClose::cancels_extraction)) => return,
                () = work.authority_lost(registration_changes, inbox_changes) => (Ok(None), false),
                resolved = async {
                    let result = work
                        .extract(provider.as_deref(), &commands.model_client, &mut credential_revision)
                        .await;
                    let authorized = !matches!(result, Ok(Some(_))) || work.has_registration().await;
                    (result, authorized)
                } => resolved,
            };
            commands.finish_extraction(work, result, credential_revision, authorized);
        });
    }

    fn finish_extraction(
        &self,
        mut work: Work,
        result: Result<Option<String>, Failure>,
        credential_revision: Option<u64>,
        authorized: bool,
    ) {
        let mut state = self.state.lock().unwrap();
        let closed = work.message.source.closed();
        if *self.stopping.borrow() || closed.is_some_and(PopupClose::cancels_extraction) {
            return;
        }
        let mut inbox = work.inbox.lock().unwrap();
        if !inbox.accepts(&work.message.original.pairing_id) {
            return;
        }
        let current = work.settings.canceled.borrow();
        let result = if authorized
            && *current == work.settings.revision
            && !work.delivery_cancelled.is_cancelled()
            && work
                .built_in
                .as_ref()
                .zip(credential_revision)
                .is_none_or(|(access, revision)| access.is_current_revision(revision))
        {
            result
        } else {
            Ok(None)
        };
        let (code, failure) = match result {
            Ok(code) => (code.filter(|code| !code.is_empty()), None),
            Err(failure) => (None, Some(failure)),
        };
        let wake = state.pending.is_empty();
        let visible = state.popups.contains_key(&work.message.source.order());
        if let Some(code) = &code
            && inbox.record_code(&work.message.original, code)
            && work
                .locked
                .as_ref()
                .is_some_and(|delivery| state.session.tracks(delivery))
        {
            work.message.otp.clone_from(code);
            inbox.unlock_popup = Some(work.message);
        } else if visible {
            state.pending.push_back(Event::PopupUpdate(PopupUpdate::new(
                work.message.source,
                ExtractionState::Finished(code),
            )));
        }
        drop(inbox);
        drop(current);
        drop(state);
        drop(work.locked);
        if wake && visible {
            (self.wake)();
        }
        if let Some(failure) = failure {
            let _ = work.store.record_extraction_failure(failure);
        }
    }
}

impl Work {
    async fn has_registration(&self) -> bool {
        let Some(access) = &self.built_in else {
            return self
                .store
                .model_authority(
                    &self.receiver_id,
                    &self.message.original.pairing_id,
                    &self.sender_id,
                )
                .as_ref()
                == Some(&self.authority);
        };
        let mut changes = self.store.watch_changes();
        loop {
            changes.borrow_and_update();
            let store = self.store.clone();
            let receiver = self.receiver_id.clone();
            let pairing = self.message.original.pairing_id.clone();
            let sender = self.sender_id.clone();
            let Ok(authority) = access
                .run_blocking(move || store.model_authority(&receiver, &pairing, &sender))
                .await
            else {
                return false;
            };
            if !changes.has_changed().unwrap_or(false) {
                return authority.as_ref() == Some(&self.authority);
            }
        }
    }

    async fn can_continue(&self) -> bool {
        self.has_registration().await
            && self.message.source.is_paired()
            && !self
                .message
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
        loop {
            tokio::select! {
                _ = registration.changed() => {},
                _ = inbox.changed() => {},
            }
            if !self.message.source.is_paired() || !self.has_registration().await {
                return;
            }
        }
    }

    async fn extract(
        &self,
        provider: Option<&dyn ExtractionProvider>,
        model_client: &ModelClient,
        credential_revision: &mut Option<u64>,
    ) -> Result<Option<String>, Failure> {
        let body = &self.message.original.body;
        match (self.settings.model.as_ref(), &self.built_in, provider) {
            (ExtractionModel::BuiltIn, Some(access), provider) => {
                self.extract_built_in(access, provider, model_client, credential_revision)
                    .await
            }
            (ExtractionModel::BuiltIn, None, Some(provider)) if self.can_continue().await => {
                let infer = timeout(STAGE_LIMIT, provider.acquire())
                    .await
                    .map_err(|_| Failure::AcquisitionTimedOut)?
                    .map_err(|()| Failure::AcquisitionFailed)?;
                if !self.can_continue().await {
                    return Ok(None);
                }
                infer_before_deadline(infer(body)).await
            }
            (ExtractionModel::Custom(model, protected_key), _, provider)
                if self.can_continue().await =>
            {
                let key = (self.store.storage().unprotect)(protected_key)
                    .map_err(|_| Failure::InferenceFailed)?;
                let key = std::str::from_utf8(&key)
                    .ok()
                    .filter(|key| !key.trim().is_empty())
                    .ok_or(Failure::InferenceFailed)?;
                if !self.can_continue().await {
                    return Ok(None);
                }
                if let Some(provider) = provider {
                    return infer_before_deadline(provider.infer_custom(model, key, body)).await;
                }
                infer_before_deadline(model_client.infer_custom(model, key, body)).await
            }
            _ => Ok(None),
        }
    }

    async fn extract_built_in(
        &self,
        access: &Arc<BuiltInAccess>,
        provider: Option<&dyn ExtractionProvider>,
        model_client: &ModelClient,
        credential_revision: &mut Option<u64>,
    ) -> Result<Option<String>, Failure> {
        let Some((revision, entry)) = self.built_in_credential(access).await? else {
            return Ok(None);
        };
        let key = (self.store.storage().unprotect)(&entry.protected_key);
        let key = key
            .as_deref()
            .ok()
            .and_then(|key| std::str::from_utf8(key).ok())
            .filter(|key| !key.trim().is_empty());
        if !self.can_continue().await || !access.usable_for_request(revision) {
            return Ok(None);
        }
        let Some(key) = key else {
            access.invalidate(revision);
            return Err(Failure::InferenceFailed);
        };
        *credential_revision = Some(revision);
        let original = &self.message.original.body;
        if let Some(provider) = provider {
            return infer_before_deadline(provider.infer_built_in(
                entry.base_url.as_str(),
                &entry.model,
                key,
                original,
            ))
            .await;
        }
        let result = inference_stage(model_client.infer_built_in(
            &entry.base_url,
            &entry.model,
            key,
            original,
        ))
        .await?;
        if matches!(result, Err(BuiltInFailure::RejectedKey)) {
            access.invalidate(revision);
            *credential_revision = None;
        }
        result.map_err(|_| Failure::InferenceFailed)
    }

    async fn built_in_credential(
        &self,
        access: &Arc<BuiltInAccess>,
    ) -> Result<Option<(u64, Arc<Credential>)>, Failure> {
        let (revision, entry) = access.access(self.settings.revision, self.store.storage().protect);
        match entry {
            Access::Cached(entry) => Ok(Some((revision, entry))),
            Access::Acquiring(deadline, start, pending) => {
                let entry = timeout_at(deadline, async {
                    // A peer's failure must end this message even during a blocking authority read.
                    let failure = async {
                        match pending.clone().await {
                            Ok(Some(_)) => std::future::pending().await,
                            result => result,
                        }
                    };
                    tokio::select! {
                        biased;
                        result = failure => result,
                        result = async {
                            if !self.can_continue().await || !access.is_current_revision(revision) {
                                return Ok(None);
                            }
                            start.send_if_modified(|started| !std::mem::replace(started, true));
                            let entry = pending.clone().await?;
                            Ok(if self.can_continue().await { entry } else { None })
                        } => result,
                    }
                })
                .await
                .map_err(|_| Failure::AcquisitionTimedOut)??;
                let Some(entry) = entry else {
                    return Ok(None);
                };
                let inbox = self.inbox.lock().unwrap();
                let consent = self.settings.canceled.borrow();
                if !inbox.accepts(&self.message.original.pairing_id)
                    || *consent != self.settings.revision
                    || self.delivery_cancelled.is_cancelled()
                    || self
                        .message
                        .source
                        .closed()
                        .is_some_and(PopupClose::cancels_extraction)
                {
                    return Ok(None);
                }
                Ok(access
                    .publish(revision, &entry, deadline)?
                    .map(|revision| (revision, entry)))
            }
        }
    }
}

async fn infer_before_deadline(
    infer: impl Future<Output = Result<Option<String>, ()>>,
) -> Result<Option<String>, Failure> {
    inference_stage(infer)
        .await?
        .map_err(|()| Failure::InferenceFailed)
}

async fn inference_stage<T>(infer: impl Future<Output = T>) -> Result<T, Failure> {
    let deadline = Instant::now() + STAGE_LIMIT;
    match timeout_at(deadline, infer).await {
        Ok(result) if Instant::now() < deadline => Ok(result),
        _ => Err(Failure::InferenceTimedOut),
    }
}

use std::{
    io,
    sync::{Arc, Mutex},
};

use pin_glide_http::models::{ModelConfiguration, ModelCredential, ModelProviderKey};
use reqwest::{StatusCode, Url};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    sync::oneshot,
    task::{AbortHandle, JoinSet},
    time::Instant,
};
use zeroize::Zeroizing;

use super::Service;
use crate::registration::{
    ExtractionFailure, ModelAuthority, ReceiverCredential, RegistrationStore,
};

const MAX_RESPONSE_BYTES: usize = 64 * 1024;

pub(crate) struct BuiltInAccess {
    service: Service,
    receiver: ReceiverCredential,
    cache: Mutex<Cache>,
    blocking_jobs: Mutex<JoinSet<()>>,
}

struct AbortQueued(AbortHandle);

impl Drop for AbortQueued {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct Cache {
    revision: u64,
    entry: Option<Arc<Credential>>,
}

pub(crate) struct Credential {
    pub(crate) base_url: String,
    pub(crate) model: String,
    pub(crate) protected_key: Zeroizing<Vec<u8>>,
    expires_at: OffsetDateTime,
}

impl BuiltInAccess {
    pub(crate) fn new(service: &Service, receiver: &ReceiverCredential) -> Self {
        Self {
            service: service.clone(),
            receiver: receiver.clone(),
            cache: Mutex::default(),
            blocking_jobs: Mutex::default(),
        }
    }

    pub(crate) fn authorizes(&self, authority: &ModelAuthority) -> bool {
        self.receiver.authorizes_model(authority)
    }

    fn now(&self) -> OffsetDateTime {
        #[cfg(test)]
        return (self.service.model_clock)();
        #[cfg(not(test))]
        return OffsetDateTime::now_utc();
    }

    pub(crate) fn cached(&self) -> (u64, Option<Arc<Credential>>) {
        let mut cache = self.cache.lock().unwrap();
        if cache
            .entry
            .as_ref()
            .is_some_and(|entry| !entry.is_usable(self.now()))
        {
            cache.clear();
        }
        (cache.revision, cache.entry.clone())
    }

    pub(crate) fn publish(
        &self,
        revision: u64,
        entry: Arc<Credential>,
        deadline: Instant,
    ) -> Result<Option<u64>, ExtractionFailure> {
        let mut cache = self.cache.lock().unwrap();
        let usable = entry.is_usable(self.now());
        if Instant::now() >= deadline {
            return Err(ExtractionFailure::AcquisitionTimedOut);
        }
        if cache.revision != revision || !usable {
            return Ok(None);
        }
        cache.revision = cache.revision.wrapping_add(1);
        cache.entry = Some(entry);
        Ok(Some(cache.revision))
    }

    pub(crate) fn is_current(&self, revision: u64) -> bool {
        self.cache.lock().unwrap().revision == revision
    }

    pub(crate) fn usable_for_request(&self, revision: u64) -> bool {
        let (current, entry) = self.cached();
        current == revision && entry.is_some()
    }

    pub(crate) fn invalidate(&self, revision: u64) {
        let mut cache = self.cache.lock().unwrap();
        if cache.revision == revision {
            cache.clear();
        }
    }

    pub(crate) fn registration_changed(&self, store: &RegistrationStore) {
        if !store.has_model_receiver(&self.receiver) {
            self.cache.lock().unwrap().clear();
        }
    }

    pub(crate) async fn acquire(
        &self,
        protect: fn(&[u8]) -> io::Result<Vec<u8>>,
    ) -> Result<Option<Arc<Credential>>, ()> {
        let Some(mut bundle) = self.service.model_credential(&self.receiver).await? else {
            return Ok(None);
        };
        let api_key = Zeroizing::new(std::mem::take(&mut bundle.credential.api_key));
        let now = self.now();
        self.run_blocking(move || {
            Credential::protect(bundle, api_key, protect, now).map(|entry| Some(Arc::new(entry)))
        })
        .await?
    }

    pub(crate) async fn run_blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, ()> {
        let (send, receive) = oneshot::channel();
        // The caller can cancel queued work while Delivery retains running jobs through shutdown.
        let _abort = {
            let mut jobs = self.blocking_jobs.lock().unwrap();
            while jobs.try_join_next().is_some() {}
            AbortQueued(jobs.spawn_blocking(move || {
                let _ = send.send(work());
            }))
        };
        receive.await.map_err(|_| ())
    }

    pub(crate) async fn join_blocking(&self) {
        let mut jobs = std::mem::take(&mut *self.blocking_jobs.lock().unwrap());
        jobs.shutdown().await;
    }
}

impl Cache {
    fn clear(&mut self) {
        self.entry = None;
        self.revision = self.revision.wrapping_add(1);
    }
}

impl Credential {
    fn protect(
        bundle: ModelCredential,
        api_key: Zeroizing<String>,
        protect: fn(&[u8]) -> io::Result<Vec<u8>>,
        now: OffsetDateTime,
    ) -> Result<Self, ()> {
        let ModelProviderKey { expires_at, .. } = *bundle.credential;
        let ModelConfiguration {
            base_url,
            model,
            provider,
            region,
        } = *bundle.configuration;
        let expires_at = OffsetDateTime::parse(&expires_at, &Rfc3339).map_err(|_| ())?;
        let base_url = approved_base_url(&base_url).ok_or(())?;
        if api_key.trim().is_empty()
            || model.trim().is_empty()
            || provider != "bailian"
            || region != "cn-beijing"
            || !usable_expiry(expires_at, now)
        {
            return Err(());
        }
        let protected_key = protect(api_key.as_bytes()).map_err(|_| ())?;
        if protected_key.is_empty() {
            return Err(());
        }
        Ok(Self {
            base_url,
            model,
            protected_key: Zeroizing::new(protected_key),
            expires_at,
        })
    }

    fn is_usable(&self, now: OffsetDateTime) -> bool {
        usable_expiry(self.expires_at, now)
    }
}

fn usable_expiry(expires_at: OffsetDateTime, now: OffsetDateTime) -> bool {
    expires_at - now > Duration::seconds(30)
}

fn approved_base_url(value: &str) -> Option<String> {
    let (_, rest) = value.split_once("://")?;
    let (authority, path) = rest.split_once('/')?;
    let url = Url::parse(value).ok()?;
    let host = url.host_str()?;
    let approved_host = host == "dashscope.aliyuncs.com"
        || host
            .strip_suffix(".cn-beijing.maas.aliyuncs.com")
            .is_some_and(|prefix| prefix.split('.').all(|label| !label.is_empty()));
    if !approved_host
        || url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || authority.is_empty()
        || authority.contains('@')
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || path.trim_end_matches('/') != "compatible-mode/v1"
        || value.contains(['\\', '\r', '\n', '\t'])
    {
        return None;
    }
    Some(format!(
        "{}/compatible-mode/v1",
        url.origin().ascii_serialization()
    ))
}

impl Service {
    async fn model_credential(
        &self,
        receiver: &ReceiverCredential,
    ) -> Result<Option<ModelCredential>, ()> {
        let endpoint = format!("{}/v2/model/credentials", self.origin());
        let mut response = self
            .config
            .client
            .post(endpoint)
            .bearer_auth(receiver.token.as_str())
            .send()
            .await
            .map_err(|_| ())?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED => {
                receiver.reject();
                return Ok(None);
            }
            _ => return Err(()),
        }
        let mut body = Zeroizing::new(Vec::with_capacity(MAX_RESPONSE_BYTES));
        while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
            if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
                return Err(());
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map(Some).map_err(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_protected_credential_cannot_publish_at_the_acquisition_deadline() {
        let receiver = ReceiverCredential::new("receiver", "fixture-receiver").unwrap();
        let service = Service::new("https://localhost").unwrap();
        let access = BuiltInAccess::new(&service, &receiver);
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        let (revision, cached) = access.cached();
        assert!(cached.is_none());
        let entry = Arc::new(Credential {
            base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".into(),
            model: "fixture-model".into(),
            protected_key: Zeroizing::new(vec![1]),
            expires_at: access.now() + Duration::minutes(10),
        });
        tokio::time::advance(std::time::Duration::from_secs(3)).await;
        assert!(matches!(
            access.publish(revision, entry, deadline),
            Err(ExtractionFailure::AcquisitionTimedOut)
        ));
        assert!(access.cached().1.is_none());
    }
}

use std::{
    fs, io,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{Core, Storage, storage::replace_json};

const VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSource {
    #[default]
    BuiltIn,
    Custom,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SettingsSnapshot {
    pub enabled: bool,
    pub source: ModelSource,
    pub custom: Option<CustomModel>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomModel {
    pub base_url: String,
    pub model_name: String,
    pub reasoning_effort: Option<String>,
    pub has_saved_key: bool,
}

impl CustomModel {
    pub fn is_configured(&self) -> bool {
        Self::valid_base_url(&self.base_url)
            && !self.model_name.trim().is_empty()
            && self.has_saved_key
    }

    pub fn valid_base_url(value: &str) -> bool {
        Self::endpoint(value).is_some()
    }

    pub fn can_reuse_key(&self, address: &str) -> bool {
        self.has_saved_key && Self::same_origin(&self.base_url, address)
    }

    pub fn same_origin(left: &str, right: &str) -> bool {
        match (Self::endpoint(left), Self::endpoint(right)) {
            (Some(left), Some(right)) => left.origin() == right.origin(),
            _ => false,
        }
    }

    fn endpoint(value: &str) -> Option<reqwest::Url> {
        let value = value.trim();
        let (scheme, _) = value.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
            return None;
        }
        let url = reqwest::Url::parse(value).ok()?;
        let loopback = url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        ((url.scheme() == "https" || (url.scheme() == "http" && loopback))
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none())
        .then_some(url)
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SavedCustom {
    base_url: String,
    model_name: String,
    reasoning_effort: Option<String>,
    protected_api_key: Vec<u8>,
}

impl SavedCustom {
    fn model(&self) -> CustomModel {
        CustomModel {
            base_url: self.base_url.clone(),
            model_name: self.model_name.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            has_saved_key: !self.protected_api_key.is_empty(),
        }
    }

    fn can_reuse_key(&self, base_url: &str) -> bool {
        !self.protected_api_key.is_empty() && CustomModel::same_origin(&self.base_url, base_url)
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SettingsFile {
    version: u32,
    enabled: bool,
    source: ModelSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    custom: Option<SavedCustom>,
}

impl Default for SettingsFile {
    fn default() -> Self {
        Self {
            version: VERSION,
            enabled: false,
            source: ModelSource::BuiltIn,
            custom: None,
        }
    }
}

impl SettingsFile {
    fn read(path: &std::path::Path) -> io::Result<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let settings: Self = serde_json::from_slice(&bytes)?;
        if settings.version != VERSION {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(settings)
    }

    fn snapshot(&self) -> SettingsSnapshot {
        SettingsSnapshot {
            enabled: self.enabled,
            source: self.source,
            custom: self.custom.as_ref().map(SavedCustom::model),
        }
    }

    fn extraction_model(&self) -> Option<ExtractionModel> {
        if !self.enabled {
            return None;
        }
        match self.source {
            ModelSource::BuiltIn => Some(ExtractionModel::BuiltIn),
            ModelSource::Custom => {
                let custom = self.custom.as_ref()?;
                let model = custom.model();
                model
                    .is_configured()
                    .then(|| ExtractionModel::Custom(model, custom.protected_api_key.clone()))
            }
        }
    }
}

struct State {
    saved: Option<SettingsFile>,
    stopped: bool,
}

pub(crate) struct SettingsStore {
    path: PathBuf,
    state: Mutex<State>,
    canceled: watch::Sender<u64>,
    extraction: RwLock<Option<ExtractionSettings>>,
}

#[derive(Clone)]
pub(crate) struct ExtractionSettings {
    pub(crate) model: Arc<ExtractionModel>,
    pub(crate) canceled: watch::Receiver<u64>,
    pub(crate) revision: u64,
}

pub(crate) enum ExtractionModel {
    BuiltIn,
    Custom(CustomModel, Vec<u8>),
}

impl SettingsStore {
    pub(crate) fn open(path: PathBuf) -> Self {
        let saved = SettingsFile::read(&path).ok();
        let canceled = watch::Sender::new(0);
        let extraction = Self::published_extraction(saved.as_ref(), &canceled);
        Self {
            path,
            state: Mutex::new(State {
                saved,
                stopped: false,
            }),
            canceled,
            extraction: RwLock::new(extraction),
        }
    }

    pub(crate) fn snapshot(&self) -> SettingsSnapshot {
        self.state
            .lock()
            .unwrap()
            .saved
            .as_ref()
            .map_or_else(SettingsSnapshot::default, SettingsFile::snapshot)
    }

    fn update(
        &self,
        cancel: bool,
        change: impl FnOnce(&mut SettingsFile) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.stopped {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if cancel {
            self.canceled
                .send_modify(|revision| *revision = revision.wrapping_add(1));
        }
        let result = (|| {
            let mut next = match &state.saved {
                Some(saved) => saved.clone(),
                None => SettingsFile::read(&self.path)?,
            };
            change(&mut next)?;
            #[cfg(any(test, feature = "test-support"))]
            hold_test_save(&self.path)?;
            replace_json(&self.path, &next)?;
            state.saved = Some(next);
            Ok(())
        })();
        if result.is_ok() || cancel {
            *self.extraction.write().unwrap() =
                Self::published_extraction(state.saved.as_ref(), &self.canceled);
        }
        result
    }

    pub(crate) fn set_enabled(&self, enabled: bool) -> io::Result<()> {
        self.update(!enabled, |next| {
            next.enabled = enabled;
            Ok(())
        })
    }

    pub(crate) fn set_source(&self, source: ModelSource) -> io::Result<()> {
        self.update(false, |next| {
            next.source = source;
            Ok(())
        })
    }

    fn save_custom(
        &self,
        storage: &Storage,
        base_url: &str,
        model_name: &str,
        effort: &str,
        new_key: Option<&str>,
    ) -> io::Result<()> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
        let base_url = base_url.trim();
        let model_name = model_name.trim();
        if !CustomModel::valid_base_url(base_url) || model_name.is_empty() {
            return Err(invalid());
        }
        self.update(false, |next| {
            if !next.enabled || next.source != ModelSource::Custom {
                return Err(invalid());
            }
            let protected_api_key = match new_key {
                Some(key) if !key.trim().is_empty() => (storage.protect)(key.as_bytes())?,
                Some(_) => return Err(invalid()),
                None => next
                    .custom
                    .as_ref()
                    .filter(|saved| saved.can_reuse_key(base_url))
                    .map(|saved| saved.protected_api_key.clone())
                    .ok_or_else(invalid)?,
            };
            if protected_api_key.is_empty() {
                return Err(invalid());
            }
            next.custom = Some(SavedCustom {
                base_url: base_url.to_owned(),
                model_name: model_name.to_owned(),
                reasoning_effort: (!effort.trim().is_empty()).then(|| effort.to_owned()),
                protected_api_key,
            });
            Ok(())
        })
    }

    fn reveal_custom_key(
        &self,
        storage: &Storage,
        base_url: &str,
    ) -> io::Result<zeroize::Zeroizing<String>> {
        let state = self.state.lock().unwrap();
        let saved = state
            .saved
            .as_ref()
            .filter(|saved| !state.stopped && saved.enabled && saved.source == ModelSource::Custom)
            .and_then(|saved| saved.custom.as_ref())
            .filter(|saved| saved.can_reuse_key(base_url))
            .ok_or(io::ErrorKind::InvalidInput)?;
        let key = (storage.unprotect)(&saved.protected_api_key)?;
        let key = std::str::from_utf8(&key).map_err(|_| io::ErrorKind::InvalidData)?;
        if key.trim().is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(zeroize::Zeroizing::new(key.to_owned()))
    }

    pub(crate) fn extraction(&self) -> Option<ExtractionSettings> {
        self.extraction.read().unwrap().clone()
    }

    fn published_extraction(
        saved: Option<&SettingsFile>,
        canceled: &watch::Sender<u64>,
    ) -> Option<ExtractionSettings> {
        Some(ExtractionSettings {
            model: Arc::new(saved?.extraction_model()?),
            canceled: canceled.subscribe(),
            revision: *canceled.borrow(),
        })
    }

    pub(crate) fn extraction_revision(&self) -> u64 {
        *self.canceled.borrow()
    }

    pub(crate) fn cancellations(&self) -> watch::Receiver<u64> {
        self.canceled.subscribe()
    }

    pub(crate) fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        if !state.stopped {
            state.stopped = true;
            self.canceled
                .send_modify(|revision| *revision = revision.wrapping_add(1));
            *self.extraction.write().unwrap() = None;
        }
    }
}

impl Core {
    /// Commit complete Custom details. A missing new key requests origin-bound reuse.
    pub fn save_custom_model(
        &self,
        base_url: &str,
        model_name: &str,
        effort: &str,
        new_key: Option<&str>,
    ) -> io::Result<()> {
        self.settings
            .save_custom(self.storage(), base_url, model_name, effort, new_key)
    }

    /// Called by the Custom settings Show action for the current draft origin.
    pub fn reveal_custom_key(&self, base_url: &str) -> io::Result<zeroize::Zeroizing<String>> {
        self.settings.reveal_custom_key(self.storage(), base_url)
    }
}

#[cfg(any(test, feature = "test-support"))]
fn hold_test_save(path: &std::path::Path) -> io::Result<()> {
    use std::time::{Duration, Instant};

    let hold = path.with_extension("hold");
    if hold.exists() {
        fs::write(path.with_extension("accepted"), [])?;
        let deadline = Instant::now() + Duration::from_secs(15);
        while hold.exists() {
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

use std::{fs, io, path::PathBuf, sync::Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::storage::replace_json;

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
        let value = self.base_url.trim();
        let Some((scheme, _)) = value.split_once("://") else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
            return false;
        }
        let Ok(url) = reqwest::Url::parse(value) else {
            return false;
        };
        let loopback = url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        (url.scheme() == "https" || (url.scheme() == "http" && loopback))
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && !self.model_name.trim().is_empty()
            && self.has_saved_key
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
            custom: self.custom.as_ref().map(|custom| CustomModel {
                base_url: custom.base_url.clone(),
                model_name: custom.model_name.clone(),
                reasoning_effort: custom.reasoning_effort.clone(),
                has_saved_key: !custom.protected_api_key.is_empty(),
            }),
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
    canceled: watch::Sender<()>,
}

impl SettingsStore {
    pub(crate) fn open(path: PathBuf) -> Self {
        let saved = SettingsFile::read(&path).ok();
        Self {
            path,
            state: Mutex::new(State {
                saved,
                stopped: false,
            }),
            canceled: watch::channel(()).0,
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

    fn update(&self, cancel: bool, change: impl FnOnce(&mut SettingsFile)) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.stopped {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if cancel {
            self.canceled.send_replace(());
        }
        let mut next = match &state.saved {
            Some(saved) => saved.clone(),
            None => SettingsFile::read(&self.path)?,
        };
        change(&mut next);
        #[cfg(any(test, feature = "test-support"))]
        hold_test_save(&self.path)?;
        replace_json(&self.path, &next)?;
        state.saved = Some(next);
        Ok(())
    }

    pub(crate) fn set_enabled(&self, enabled: bool) -> io::Result<()> {
        self.update(!enabled, |next| next.enabled = enabled)
    }

    pub(crate) fn set_source(&self, source: ModelSource) -> io::Result<()> {
        self.update(false, |next| next.source = source)
    }

    pub(crate) fn cancellations(&self) -> watch::Receiver<()> {
        self.canceled.subscribe()
    }

    pub(crate) fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        if !state.stopped {
            state.stopped = true;
            self.canceled.send_replace(());
        }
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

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

    fn update(&self, change: impl FnOnce(&mut SettingsFile)) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.stopped {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let mut next = match &state.saved {
            Some(saved) => saved.clone(),
            None => SettingsFile::read(&self.path)?,
        };
        change(&mut next);
        replace_json(&self.path, &next)?;
        state.saved = Some(next);
        Ok(())
    }

    pub(crate) fn set_enabled(&self, enabled: bool) -> io::Result<()> {
        self.update(|next| {
            if !enabled {
                self.canceled.send_replace(());
            }
            next.enabled = enabled;
        })
    }

    pub(crate) fn set_source(&self, source: ModelSource) -> io::Result<()> {
        self.update(|next| next.source = source)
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

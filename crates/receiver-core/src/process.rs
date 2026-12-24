use std::{
    collections::{HashMap, VecDeque},
    io,
    sync::{Arc, Mutex, Weak},
};

use qrcode::QrCode;
use tokio::{sync::watch, time::Instant};

use crate::{
    Storage,
    delivery::{Inbox, PopupClose},
    pairing::{PairingOutcome, SessionState},
    registration::RegistrationStore,
    settings::{ModelSource, SettingsSnapshot, SettingsStore},
};

mod delivery_status;
mod extraction;
mod session;
pub use delivery_status::{DeliveryObserver, DeliveryStatus, LatestOtp};
#[cfg(any(test, feature = "test-support"))]
pub use extraction::{Acquisition, BuiltInInference, ExtractionProvider, Inference};
pub(crate) use session::LockedDelivery;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PairingStatus {
    Preparing,
    Waiting { seconds: u64 },
    Confirming,
    Registering,
    Finished(PairingOutcome),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub delivery: DeliveryStatus,
    pub pairing: Option<PairingStatus>,
}

mod events;
pub use events::{Command, Event};

struct State {
    pairing: Option<Arc<watch::Sender<bool>>>,
    delivery_generation: u64,
    delivery_inbox: Option<Arc<Mutex<Inbox>>>,
    qr: Option<(Arc<QrCode>, Instant)>,
    snapshot: Snapshot,
    pending: VecDeque<Event>,
    popups: HashMap<u64, Weak<watch::Sender<Option<PopupClose>>>>,
    session: session::Session,
    #[cfg(feature = "test-support")]
    popup_closes: HashMap<u64, usize>,
}

impl PairingStatus {
    pub(crate) fn countdown(deadline: Instant) -> Self {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Self::Finished(PairingOutcome::Expired);
        }
        Self::Waiting {
            seconds: remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0),
        }
    }
}

impl State {
    fn snapshot(&self) -> Snapshot {
        let mut snapshot = self.snapshot;
        if let Some((_, deadline)) = &self.qr {
            snapshot.pairing = Some(PairingStatus::countdown(*deadline));
        }
        snapshot
    }
}

#[derive(Clone)]
pub struct PairingObserver {
    commands: Arc<Commands>,
    cancel: Arc<watch::Sender<bool>>,
}

pub struct Core {
    runtime: tokio::runtime::Runtime,
    registration: RegistrationStore,
    pub(crate) settings: Arc<SettingsStore>,
    pub commands: Arc<Commands>,
}

pub struct Commands {
    stopping: watch::Sender<bool>,
    state: Mutex<State>,
    wake: Box<dyn Fn() + Send + Sync>,
    pub(crate) settings: Arc<SettingsStore>,
    provider: Mutex<Option<Arc<dyn extraction::ExtractionProvider>>>,
    model_client: crate::service::model::ModelClient,
}

impl Commands {
    pub fn popup_undisplayable(&self, order: u64) -> io::Result<()> {
        self.submit(Command::PopupClosed {
            order,
            reason: PopupClose::Evicted,
        })
    }

    pub fn submit(&self, command: Command) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if *self.stopping.borrow() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let event = match command {
            Command::CancelPairing => {
                if let Some(cancel) = &state.pairing {
                    cancel.send_replace(true);
                }
                return Ok(());
            }
            Command::SessionLocked => {
                if state.session.lock()
                    && let Some(inbox) = &state.delivery_inbox
                {
                    inbox.lock().unwrap().unlock_popup = None;
                }
                for (_, target) in state.popups.drain() {
                    if let Some(closed) = target.upgrade() {
                        closed.send_replace(Some(PopupClose::Locked));
                    }
                }
                state.pending.retain(Event::is_current);
                return Ok(());
            }
            Command::SessionUnlocked { epoch } => {
                state.session.unlock(epoch);
                self.release_unlock_popup(state);
                return Ok(());
            }
            Command::PopupClosed { order, reason } => {
                #[cfg(feature = "test-support")]
                {
                    *state.popup_closes.entry(order).or_default() += 1;
                }
                if let Some(target) = state
                    .popups
                    .remove(&order)
                    .and_then(|target| target.upgrade())
                {
                    target.send_replace(Some(reason));
                }
                state.pending.retain(Event::is_current);
                return Ok(());
            }
            Command::Refresh => {
                state.pending.retain(Event::is_current);
                Event::Refresh
            }
            Command::Delivery(delivery) => {
                self.set_delivery(state, delivery);
                return Ok(());
            }
            Command::Received(message) => {
                return self.enqueue_original(state, message, None).map(|_| ());
            }
            Command::PopupUpdate(update) => {
                if !update.is_current()
                    || !state
                        .popups
                        .get(&update.source.order())
                        .is_some_and(|target| target.ptr_eq(&Arc::downgrade(&update.source.closed)))
                {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Event::PopupUpdate(update)
            }
        };
        self.enqueue(state, event);
        Ok(())
    }

    fn enqueue(&self, mut state: std::sync::MutexGuard<'_, State>, event: Event) {
        let wake = state.pending.is_empty();
        state.pending.push_back(event);
        drop(state);
        if wake {
            (self.wake)();
        }
    }

    pub(crate) fn begin_pairing(
        self: &Arc<Self>,
        status: PairingStatus,
    ) -> Option<PairingObserver> {
        let mut state = self.state.lock().unwrap();
        if *self.stopping.borrow() {
            return None;
        }
        let cancel = Arc::new(watch::channel(false).0);
        if let Some(previous) = state.pairing.replace(cancel.clone()) {
            previous.send_replace(true);
        }
        state.qr = None;
        state.snapshot.pairing = Some(status);
        state
            .pending
            .retain(|event| !matches!(event, Event::State(snapshot) if snapshot.pairing.is_some()));
        let snapshot = state.snapshot;
        self.enqueue(state, Event::State(snapshot));
        Some(PairingObserver {
            commands: self.clone(),
            cancel,
        })
    }
}

impl PairingObserver {
    fn current(&self) -> Option<std::sync::MutexGuard<'_, State>> {
        let state = self.commands.state.lock().unwrap();
        Arc::ptr_eq(state.pairing.as_ref()?, &self.cancel).then_some(state)
    }

    pub fn status(&self) -> Option<PairingStatus> {
        self.current()?.snapshot().pairing
    }

    pub fn qr(&self) -> Option<(Arc<QrCode>, u64)> {
        let state = self.current()?;
        let PairingStatus::Waiting { seconds } = state.snapshot().pairing? else {
            return None;
        };
        if *self.cancel.borrow() {
            return None;
        }
        Some((state.qr.as_ref()?.0.clone(), seconds))
    }

    pub(crate) fn publish(
        &self,
        status: PairingStatus,
        qr: Option<(Arc<QrCode>, Instant)>,
    ) -> Option<PairingStatus> {
        let mut state = self.current()?;
        if matches!(state.snapshot.pairing, Some(PairingStatus::Finished(_))) {
            return None;
        }
        let canceled = *self.cancel.borrow();
        let status = if canceled {
            PairingStatus::Finished(PairingOutcome::Canceled)
        } else {
            status
        };
        state.qr = if canceled { None } else { qr };
        state.snapshot.pairing = Some(status);
        let snapshot = state.snapshot;
        self.commands.enqueue(state, Event::State(snapshot));
        // Waking the host releases the state lock and may start a replacement.
        self.status().filter(|current| *current == status)
    }
}

pub struct PairingAttempt {
    pub(crate) observer: PairingObserver,
}

impl Drop for PairingAttempt {
    fn drop(&mut self) {
        self.observer
            .publish(PairingStatus::Finished(PairingOutcome::Canceled), None);
    }
}

impl PairingAttempt {
    pub fn fail_registration(&self) -> PairingOutcome {
        match self
            .observer
            .publish(PairingStatus::Finished(PairingOutcome::Failed), None)
        {
            Some(PairingStatus::Finished(outcome)) => outcome,
            _ => PairingOutcome::Canceled,
        }
    }

    pub fn cancelled(&self) -> impl Future<Output = ()> + use<> {
        let mut cancel = self.observer.cancel.subscribe();
        async move {
            let _ = cancel.wait_for(|stop| *stop).await;
        }
    }

    fn current_for(
        &self,
        phase: PairingStatus,
    ) -> Result<std::sync::MutexGuard<'_, State>, PairingOutcome> {
        let state = self.observer.current().ok_or(PairingOutcome::Canceled)?;
        if state.snapshot.pairing != Some(phase) || *self.observer.cancel.borrow() {
            return Err(PairingOutcome::Canceled);
        }
        Ok(state)
    }

    pub fn discard_cancelled_registration(&self, discard: impl FnOnce()) {
        // A replacement may already be resuming the same persisted operation.
        if let Some(state) = self.observer.current()
            && state.snapshot.pairing == Some(PairingStatus::Registering)
            && *self.observer.cancel.borrow()
        {
            discard();
        }
    }

    pub(crate) fn save_at(
        &self,
        phase: PairingStatus,
        save: impl FnOnce() -> io::Result<()>,
    ) -> Result<(), PairingOutcome> {
        let _current = self.current_for(phase)?;
        save().map_err(|_| PairingOutcome::Failed)
    }

    pub fn promote<T>(&self, commit: impl FnOnce() -> io::Result<T>) -> Result<T, PairingOutcome> {
        // Cancellation and replacement take the same lock. Release it before waking the host.
        let mut state = self.current_for(PairingStatus::Registering)?;
        let committed = commit().map_err(|_| PairingOutcome::Failed)?;
        state.snapshot.pairing = Some(PairingStatus::Finished(PairingOutcome::KeyConfirmed(
            SessionState::Completed,
        )));
        let snapshot = state.snapshot;
        self.observer
            .commands
            .enqueue(state, Event::State(snapshot));
        Ok(committed)
    }
}

impl Core {
    pub fn start(
        storage: Storage,
        configured: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start_with_registration(RegistrationStore::from_storage(storage), configured, wake)
    }

    pub fn start_with_registration(
        registration: RegistrationStore,
        configured: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let delivery = if configured {
            DeliveryStatus::Unregistered
        } else {
            DeliveryStatus::Unconfigured
        };
        let snapshot = Snapshot {
            delivery,
            pairing: None,
        };
        let settings = Arc::new(SettingsStore::open(
            registration.storage().directory.join("core-settings.json"),
        ));
        let commands = Arc::new(Commands {
            stopping: watch::channel(false).0,
            state: Mutex::new(State {
                pairing: None,
                delivery_generation: 0,
                delivery_inbox: None,
                qr: None,
                snapshot,
                pending: VecDeque::from([Event::State(snapshot)]),
                popups: HashMap::new(),
                session: session::Session::default(),
                #[cfg(feature = "test-support")]
                popup_closes: HashMap::new(),
            }),
            wake: Box::new(wake),
            settings: settings.clone(),
            provider: Mutex::default(),
            model_client: Default::default(),
        });
        registration.resume_cleanup();
        (commands.wake)();
        Ok(Self {
            runtime,
            registration,
            settings,
            commands,
        })
    }

    pub fn storage(&self) -> &Storage {
        self.registration.storage()
    }

    pub fn registration(&self) -> &RegistrationStore {
        &self.registration
    }

    pub fn settings(&self) -> SettingsSnapshot {
        self.settings.snapshot()
    }

    pub fn set_extraction_enabled(&self, enabled: bool) -> io::Result<()> {
        let result = self.settings.set_enabled(enabled);
        if !enabled {
            self.commands
                .release_unlock_popup(self.commands.state.lock().unwrap());
        }
        result
    }

    pub fn set_model_source(&self, source: ModelSource) -> io::Result<()> {
        self.settings.set_source(source)
    }

    pub fn extraction_cancellations(&self) -> watch::Receiver<u64> {
        self.settings.cancellations()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.commands.state.lock().unwrap().snapshot()
    }

    #[cfg(feature = "test-support")]
    pub fn popup_close_submissions(&self, order: u64) -> usize {
        let state = self.commands.state.lock().unwrap();
        state.popup_closes.get(&order).copied().unwrap_or_default()
    }

    pub fn observe_pairing(&self) -> Option<PairingObserver> {
        let cancel = self.commands.state.lock().unwrap().pairing.clone()?;
        Some(PairingObserver {
            commands: self.commands.clone(),
            cancel,
        })
    }

    pub fn next_event(&self) -> Option<Event> {
        let mut state = self.commands.state.lock().unwrap();
        while let Some(mut event) = state.pending.pop_front() {
            if let Event::State(snapshot) = &mut event
                && matches!(snapshot.pairing, Some(PairingStatus::Waiting { .. }))
            {
                snapshot.pairing = state.snapshot().pairing;
            }
            if event.is_current() {
                return Some(event);
            }
        }
        // A host without a UI may drop an original without creating a popup.
        state.popups.retain(|_, target| target.strong_count() != 0);
        None
    }

    pub fn run(&self, operation: impl Future<Output = ()>) {
        if !*self.commands.stopping.borrow() {
            self.runtime.block_on(operation);
        }
    }

    pub async fn stopped(&self) {
        let _ = self
            .commands
            .stopping
            .subscribe()
            .wait_for(|stop| *stop)
            .await;
    }

    pub fn stop(&self) {
        self.settings.stop();
        let mut state = self.commands.state.lock().unwrap();
        if self.commands.stopping.send_replace(true) {
            return;
        }
        if let Some(cancel) = state.pairing.take() {
            cancel.send_replace(true);
        }
        state.qr = None;
        state.snapshot.pairing = None;
        state.pending.clear();
        state.popups.clear();
        if let Some(inbox) = state.delivery_inbox.take() {
            inbox.lock().unwrap().revoke();
        }
        drop(state);
        self.registration.stop_cleanup();
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.stop();
    }
}

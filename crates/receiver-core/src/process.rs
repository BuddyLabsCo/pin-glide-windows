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
    pairing::PairingOutcome,
    registration::RegistrationStore,
    settings::{ModelSource, SettingsSnapshot, SettingsStore},
};

mod delivery_status;
mod extraction;
mod pairing_operation;
mod pairing_state;
mod reception;
mod session;
pub use delivery_status::{DeliveryObserver, DeliveryStatus, LatestOtp};
#[cfg(any(test, feature = "test-support"))]
pub use extraction::{Acquisition, BuiltInInference, ExtractionProvider, Inference};
pub use pairing_operation::{PairingOperation, PairingProgress, PairingSettings, PairingStart};
pub use pairing_state::PairingAttempt;
pub use reception::ReceptionStartup;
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
    add_sender: Option<AddSender>,
    enrollment: Option<EnrollmentReception>,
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

enum AddSender {
    Bound(String),
    Revoked,
}

struct EnrollmentReception {
    recovering_receiver: bool,
    generation: Option<u64>,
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

    fn host_snapshot(&self) -> Snapshot {
        let mut snapshot = self.snapshot();
        if matches!(self.add_sender, Some(AddSender::Revoked))
            && !matches!(snapshot.pairing, Some(PairingStatus::Finished(_)))
        {
            snapshot.pairing = None;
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
    _runtime: tokio::runtime::Runtime,
    pub(crate) registration: RegistrationStore,
    reception: reception::ReceptionOwner,
    pairing_workers: Mutex<Vec<pairing_operation::Worker>>,
    pairing_operation: Mutex<Option<PairingOperation>>,
    #[cfg(test)]
    before_startup_status: Option<Box<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    after_startup_attach: Option<Box<dyn Fn() + Send + Sync>>,
    #[cfg(feature = "test-support")]
    fail_pairing_spawn: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    before_promotion: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(crate) settings: Arc<SettingsStore>,
    pub commands: Arc<Commands>,
}

pub struct Commands {
    stopping: watch::Sender<bool>,
    state: Mutex<State>,
    sender_edits: Mutex<()>,
    wake: Box<dyn Fn() + Send + Sync>,
    pub(crate) settings: Arc<SettingsStore>,
    provider: Mutex<Option<Arc<dyn extraction::ExtractionProvider>>>,
    model_client: crate::service::model::ModelClient,
}

impl Commands {
    pub(crate) fn delivery_status(&self) -> DeliveryStatus {
        self.state.lock().unwrap().snapshot.delivery
    }

    pub(crate) fn enrollment_active(&self) -> bool {
        self.state.lock().unwrap().enrollment.is_some()
    }

    pub(crate) fn lock_sender_edits(&self) -> io::Result<std::sync::MutexGuard<'_, ()>> {
        let guard = self.sender_edits.lock().unwrap();
        if *self.stopping.borrow() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(guard)
    }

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
                state.cancel_pairing();
                return Ok(());
            }
            Command::SessionLocked => {
                self.apply_session(state, None);
                return Ok(());
            }
            Command::SessionUnlocked { epoch } => {
                self.apply_session(state, Some(epoch));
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
            #[cfg(any(test, feature = "test-support"))]
            Command::Delivery(delivery) => {
                self.set_delivery(state, delivery);
                return Ok(());
            }
            #[cfg(any(test, feature = "test-support"))]
            Command::Received(message) => {
                return self.enqueue_original(state, message, None).map(|_| ());
            }
            #[cfg(any(test, feature = "test-support"))]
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

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn begin_pairing(
        self: &Arc<Self>,
        status: PairingStatus,
    ) -> Option<PairingObserver> {
        let (observer, wake) = self.replace_pairing(status, None, None)?;
        if wake {
            (self.wake)();
        }
        Some(observer)
    }

    fn replace_pairing(
        self: &Arc<Self>,
        status: PairingStatus,
        previous: Option<&PairingObserver>,
        enrollment: Option<bool>,
    ) -> Option<(PairingObserver, bool)> {
        let mut state = self.state.lock().unwrap();
        if *self.stopping.borrow() {
            return None;
        }
        if let Some(previous) = previous
            && (!state
                .pairing
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &previous.cancel))
                || !matches!(state.snapshot().pairing, Some(PairingStatus::Finished(_))))
        {
            return None;
        }
        let cancel = Arc::new(watch::channel(false).0);
        if let Some(previous) = state.pairing.replace(cancel.clone()) {
            previous.send_replace(true);
        }
        state.add_sender = None;
        state.end_enrollment();
        state.enrollment = enrollment.map(|recovering_receiver| EnrollmentReception {
            recovering_receiver,
            generation: None,
        });
        state.qr = None;
        state.snapshot.pairing = Some(status);
        state
            .pending
            .retain(|event| !matches!(event, Event::State(snapshot) if snapshot.pairing.is_some()));
        let snapshot = state.snapshot;
        let wake = state.pending.is_empty();
        state.pending.push_back(Event::State(snapshot));
        Some((
            PairingObserver {
                commands: self.clone(),
                cancel,
            },
            wake,
        ))
    }
}

impl Core {
    pub fn start(
        storage: Storage,
        configured: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start_inner(RegistrationStore::from_storage(storage), configured, wake)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn start_with_registration(
        registration: RegistrationStore,
        configured: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start_inner(registration, configured, wake)
    }

    fn start_inner(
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
                add_sender: None,
                enrollment: None,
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
            sender_edits: Mutex::new(()),
            wake: Box::new(wake),
            settings: settings.clone(),
            provider: Mutex::default(),
            model_client: Default::default(),
        });
        registration.resume_cleanup();
        (commands.wake)();
        Ok(Self {
            reception: reception::ReceptionOwner::new(
                registration.clone(),
                commands.clone(),
                runtime.handle().clone(),
            ),
            _runtime: runtime,
            registration,
            pairing_workers: Mutex::default(),
            pairing_operation: Mutex::default(),
            #[cfg(test)]
            before_startup_status: None,
            #[cfg(test)]
            after_startup_attach: None,
            #[cfg(feature = "test-support")]
            fail_pairing_spawn: Default::default(),
            #[cfg(test)]
            before_promotion: None,
            settings,
            commands,
        })
    }

    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) fn storage(&self) -> &Storage {
        self.registration.storage()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn storage(&self) -> &Storage {
        self.registration.storage()
    }

    pub fn receiver_registration(&self) -> crate::ReceiverRegistration {
        crate::ReceiverRegistration::from(self.registration.clone(), self.commands.clone())
    }

    #[cfg(any(test, feature = "test-support"))]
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

    pub fn snapshot(&self) -> Snapshot {
        self.commands.state.lock().unwrap().host_snapshot()
    }

    #[cfg(feature = "test-support")]
    pub fn popup_close_submissions(&self, order: u64) -> usize {
        let state = self.commands.state.lock().unwrap();
        state.popup_closes.get(&order).copied().unwrap_or_default()
    }

    #[cfg(any(test, feature = "test-support"))]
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

    #[cfg(test)]
    pub(crate) fn run(&self, operation: impl Future<Output = ()>) {
        if !*self.commands.stopping.borrow() {
            self._runtime.block_on(operation);
        }
    }

    pub fn stop(&self) {
        self.settings.stop();
        let edits = self.commands.sender_edits.lock().unwrap();
        let mut state = self.commands.state.lock().unwrap();
        if self.commands.stopping.send_replace(true) {
            return;
        }
        if let Some(cancel) = state.pairing.take() {
            cancel.send_replace(true);
        }
        state.enrollment = None;
        state.qr = None;
        state.snapshot.pairing = None;
        state.pending.clear();
        state.popups.clear();
        if let Some(inbox) = state.delivery_inbox.take() {
            inbox.lock().unwrap().revoke();
        }
        drop(state);
        drop(edits);
        self.stop_pairing_workers();
        self.reception.stop();
        self.registration.stop_cleanup();
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.stop();
    }
}

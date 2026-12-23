use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Mutex},
};

use crate::{Storage, delivery::ReceivedSms};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryStatus {
    Unregistered,
    Connecting,
    Ready,
    Disconnected,
    Occupied,
    Protocol,
    Heartbeat,
    Suspended,
    Credential,
    MissingCredential,
    Revoked,
    Unconfigured,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub delivery: DeliveryStatus,
}

pub enum Command {
    Refresh,
    Delivery(DeliveryStatus),
    Received(ReceivedSms),
}

pub enum Event {
    Refresh,
    State(Snapshot),
    Original(ReceivedSms),
}

impl Event {
    fn is_current(&self) -> bool {
        match self {
            Self::Original(message) => message.source.is_active(),
            Self::State(_) | Self::Refresh => true,
        }
    }
}

struct State {
    snapshot: Snapshot,
    pending: VecDeque<Event>,
}

pub struct Core {
    runtime: tokio::runtime::Runtime,
    storage: Storage,
    pub commands: Arc<Commands>,
}

pub struct Commands {
    stopping: tokio::sync::watch::Sender<bool>,
    state: Mutex<State>,
    wake: Box<dyn Fn() + Send + Sync>,
}

impl Commands {
    pub fn submit(&self, command: Command) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if *self.stopping.borrow() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let event = match command {
            Command::Refresh => {
                state.pending.retain(Event::is_current);
                Event::Refresh
            }
            Command::Delivery(delivery) => {
                if state.snapshot.delivery == delivery {
                    return Ok(());
                }
                state.snapshot.delivery = delivery;
                Event::State(state.snapshot)
            }
            Command::Received(message) => {
                if !message.source.is_active() {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                if message.original.arrival.unlocked_epoch.is_none() {
                    return Ok(());
                }
                Event::Original(message)
            }
        };
        let wake = state.pending.is_empty();
        state.pending.push_back(event);
        drop(state);
        if wake {
            (self.wake)();
        }
        Ok(())
    }
}

impl Core {
    pub fn start(
        storage: Storage,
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
        let snapshot = Snapshot { delivery };
        let commands = Arc::new(Commands {
            stopping: tokio::sync::watch::channel(false).0,
            state: Mutex::new(State {
                snapshot,
                pending: VecDeque::from([Event::State(snapshot)]),
            }),
            wake: Box::new(wake),
        });
        (commands.wake)();
        Ok(Self {
            runtime,
            storage,
            commands,
        })
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    pub fn snapshot(&self) -> Snapshot {
        self.commands.state.lock().unwrap().snapshot
    }

    pub fn next_event(&self) -> Option<Event> {
        let mut state = self.commands.state.lock().unwrap();
        while let Some(event) = state.pending.pop_front() {
            if event.is_current() {
                return Some(event);
            }
        }
        None
    }

    // The Service adapter drives each operation on its worker until cancellation finishes.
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
        let mut state = self.commands.state.lock().unwrap();
        self.commands.stopping.send_replace(true);
        state.pending.clear();
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.stop();
    }
}

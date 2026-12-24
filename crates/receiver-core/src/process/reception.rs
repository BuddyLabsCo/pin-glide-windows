use std::{io, sync::Arc, thread};

use tokio::sync::oneshot;

use super::{Command, Core, DeliveryObserver, DeliveryStatus};
use crate::{
    registration::ReceiverStartup,
    service::{
        Service,
        delivery::{ConnectivitySource, DeliveryHost, OriginalTarget, Reception},
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceptionStartup {
    Unregistered,
    Registered,
    PendingEnrollment { recovering_receiver: bool },
    Unavailable,
}

pub(super) struct ReceptionTask {
    stop: oneshot::Sender<()>,
    worker: thread::JoinHandle<()>,
    observer: Arc<DeliveryObserver>,
}

struct ReceptionEvents {
    observer: Arc<DeliveryObserver>,
    unlocked_epoch: fn() -> Option<u64>,
}

impl DeliveryHost for ReceptionEvents {
    fn unlocked_epoch(&self) -> Option<u64> {
        (self.unlocked_epoch)()
    }

    fn delivery_status(&self, status: DeliveryStatus) {
        self.observer.publish(status);
        if matches!(status, DeliveryStatus::Credential | DeliveryStatus::Revoked) {
            self.observer.refresh_registration();
        }
    }

    fn registration_changed(&self) {
        self.observer.refresh_registration();
    }
}

impl Core {
    /// Start registered reception once per process. Return pending enrollment
    /// to its caller for authentication and promotion.
    pub fn start_reception(
        &self,
        service: Option<Service>,
        connectivity: &ConnectivitySource,
        unlocked_epoch: fn() -> Option<u64>,
        test_code: fn() -> Option<&'static str>,
    ) -> io::Result<ReceptionStartup> {
        let mut task = self.reception.lock().unwrap();
        if *self.commands.stopping.borrow() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if task.is_some() {
            return Ok(ReceptionStartup::Registered);
        }
        let (decision, status) = match self.registration.startup() {
            ReceiverStartup::Registered(credential) => {
                if let Some(service) = service {
                    let observer = Arc::new(
                        self.commands
                            .begin_delivery()
                            .ok_or(io::ErrorKind::BrokenPipe)?,
                    );
                    let host = ReceptionEvents {
                        observer: observer.clone(),
                        unlocked_epoch,
                    };
                    let connectivity = connectivity.subscribe();
                    let runtime = self.runtime.handle().clone();
                    let store = self.registration.clone();
                    let commands = self.commands.clone();
                    let mut process_stop = commands.stopping.subscribe();
                    let (stop, stopping) = oneshot::channel();
                    let worker =
                        thread::Builder::new()
                            .name("reception".into())
                            .spawn(move || {
                                let inbox = Arc::default();
                                host.observer.attach_inbox(&inbox);
                                runtime.block_on(
                                    Reception::new(&service, *credential, connectivity, test_code)
                                        .receive(
                                            &store,
                                            None,
                                            &host,
                                            inbox,
                                            OriginalTarget::Events(commands),
                                            async {
                                                tokio::select! {
                                                    _ = stopping => {}
                                                    _ = process_stop.wait_for(|stop| *stop) => {}
                                                }
                                            },
                                        ),
                                );
                            })?;
                    *task = Some(ReceptionTask {
                        stop,
                        worker,
                        observer,
                    });
                    return Ok(ReceptionStartup::Registered);
                }
                (ReceptionStartup::Registered, DeliveryStatus::Unconfigured)
            }
            ReceiverStartup::UnusableCredential(status) => (ReceptionStartup::Registered, status),
            ReceiverStartup::PendingEnrollment {
                recovering_receiver,
            } => {
                return Ok(ReceptionStartup::PendingEnrollment {
                    recovering_receiver,
                });
            }
            ReceiverStartup::Unavailable => (
                ReceptionStartup::Unavailable,
                DeliveryStatus::RegistrationUnavailable,
            ),
            ReceiverStartup::Unregistered => (
                ReceptionStartup::Unregistered,
                if service.is_some() {
                    DeliveryStatus::Unregistered
                } else {
                    DeliveryStatus::Unconfigured
                },
            ),
        };
        drop(task);
        self.commands.submit(Command::Delivery(status))?;
        Ok(decision)
    }

    pub fn stop_reception(&self) {
        let mut active = self.reception.lock().unwrap();
        if let Some(task) = active.take() {
            let _ = task.stop.send(());
            let _ = task.worker.join();
            task.observer.retire_inbox();
        }
    }
}

use std::{
    io,
    sync::{Arc, Mutex, MutexGuard},
};

use tokio::sync::{oneshot, watch};

use super::{
    Core, PairingObserver, PairingOperation, PairingOutcome, PairingProgress, PairingSettings,
    PairingStart, PairingStatus, PairingWork, ProgressUpdates, Worker, worker,
};
use crate::{
    DeliveryStatus, ReceivedSms, ReceptionStartup, Service, service::delivery::OriginalTarget,
};

#[derive(Clone, Copy)]
pub(in crate::process) enum PairingRequest<'a> {
    Explicit(PairingStart, Option<&'a PairingObserver>),
    Startup(PairingStart, bool, Option<&'a PairingObserver>),
}

impl<'a> PairingRequest<'a> {
    fn previous(self) -> Option<&'a PairingObserver> {
        match self {
            Self::Explicit(_, previous) | Self::Startup(_, _, previous) => previous,
        }
    }

    fn can_attach(self) -> bool {
        matches!(
            self,
            Self::Startup(..) | Self::Explicit(PairingStart::PairOrResume, _)
        )
    }

    fn resolve(self, core: &Core) -> (PairingStart, bool) {
        let startup = || PairingStart::stored_startup(Some(&core.registration));
        match self {
            Self::Startup(start, recovering, _) => (start, recovering),
            Self::Explicit(PairingStart::PairOrResume, _) => {
                PairingStart::enrollment_startup(startup())
                    .unwrap_or((PairingStart::PairOrResume, false))
            }
            Self::Explicit(PairingStart::ResumePending, _) => (
                PairingStart::ResumePending,
                matches!(
                    startup(),
                    ReceptionStartup::PendingEnrollment {
                        recovering_receiver: true
                    }
                ),
            ),
            Self::Explicit(start, _) => (start, start == PairingStart::RecoverReceiver),
        }
    }
}

impl Core {
    pub(in crate::process) fn launch_pairing(
        &self,
        connect: impl FnOnce() -> Option<Service> + Send + 'static,
        request: PairingRequest<'_>,
        settings: PairingSettings,
        receive: Option<Arc<dyn Fn(ReceivedSms) + Send + Sync>>,
        scoped_reception: bool,
        mut current: MutexGuard<'_, Option<PairingOperation>>,
    ) -> io::Result<PairingOperation> {
        let (start, recovering_receiver) = request.resolve(self);
        let previous = request.previous();
        if let Some(operation) = current
            .as_ref()
            .filter(|operation| operation.enrollment_active())
        {
            if start == PairingStart::AddSender
                && operation.intent != PairingStart::StartupUnavailable
            {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            if previous.is_none()
                && request.can_attach()
                && (operation.intent != PairingStart::StartupUnavailable
                    || start == PairingStart::StartupUnavailable)
            {
                return Ok(operation.clone());
            }
        }
        #[cfg(any(test, feature = "test-support"))]
        let legacy_reception = start == PairingStart::Registered;
        #[cfg(not(any(test, feature = "test-support")))]
        let legacy_reception = false;
        let (observer, wake) = if legacy_reception {
            (None, false)
        } else {
            let phase = if start == PairingStart::ResumePending {
                PairingStatus::Registering
            } else {
                PairingStatus::Preparing
            };
            let (observer, wake) = self
                .commands
                .replace_pairing(
                    phase,
                    previous,
                    (start != PairingStart::AddSender && start != PairingStart::StartupUnavailable)
                        .then_some(recovering_receiver),
                )
                .ok_or(io::ErrorKind::BrokenPipe)?;
            (Some(observer), wake)
        };
        let (snapshot, progress) = watch::channel(PairingProgress::Preparing);
        let (delivery_updates, delivery) = watch::channel(DeliveryStatus::Unregistered);
        let updates = ProgressUpdates {
            snapshot,
            delivery: delivery_updates,
            delivery_observer: None,
            pairing: observer.clone(),
            settings,
            inbox: Arc::default(),
            original_target: receive.map_or_else(
                || OriginalTarget::Events(self.commands.clone()),
                OriginalTarget::Host,
            ),
        };
        #[cfg(any(test, feature = "test-support"))]
        let inbox = updates.inbox.clone();
        let work = PairingWork {
            #[cfg(test)]
            before_promotion: self.before_promotion.clone(),
            reception: self.reception.clone(),
            scoped_reception,
        };
        let (stop, stopping) = oneshot::channel();
        let mut workers = self.pairing_workers.lock().unwrap();
        if *self.commands.stopping.borrow() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        // Keep the worker from publishing progress before the operation is available.
        let (published, ready) = oneshot::channel();
        let spawned = self.spawn_pairing_worker(move || {
            if ready.blocking_recv().is_err() {
                return;
            }
            let runtime = work.reception.runtime.clone();
            let mut process_stop = work.reception.commands.stopping.subscribe();
            runtime.block_on(worker::run(work, connect, updates, start, async move {
                tokio::select! {
                    _ = stopping => {}
                    _ = process_stop.wait_for(|stop| *stop) => {}
                }
            }));
        });
        let (_worker, launch_error) = match spawned {
            Ok(worker) => {
                let worker = Worker(Arc::new(Mutex::new(Some((stop, worker)))));
                workers.retain(|worker| !worker.finished());
                workers.push(worker.clone());
                (worker, None)
            }
            Err(error) => (Worker(Arc::default()), Some(error)),
        };
        let operation = PairingOperation {
            intent: start,
            observer,
            progress,
            delivery,
            #[cfg(any(test, feature = "test-support"))]
            worker: _worker,
            #[cfg(any(test, feature = "test-support"))]
            inbox,
            #[cfg(any(test, feature = "test-support"))]
            registered_delivery: legacy_reception.then(|| self.commands.clone()),
            recovering_receiver,
        };
        if let Some(observer) = &operation.observer
            && observer.status().is_some()
        {
            *current = Some(operation.clone());
        }
        drop(workers);
        drop(current);

        match launch_error {
            None => {
                let _ = published.send(());
            }
            Some(error) => {
                let Some(observer) = &operation.observer else {
                    return Err(error);
                };
                let outcome = match start {
                    PairingStart::ResumePending | PairingStart::StartupUnavailable => {
                        PairingOutcome::EnrollmentUnavailable
                    }
                    _ => PairingOutcome::CreateFailed,
                };
                observer.publish(PairingStatus::Finished(outcome), None);
            }
        }
        if wake {
            (self.commands.wake)();
        }
        Ok(operation)
    }
}

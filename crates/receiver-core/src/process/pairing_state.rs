use std::{io, sync::Arc};

use qrcode::QrCode;
use tokio::time::Instant;

use super::{
    AddSender, DeliveryObserver, DeliveryStatus, Event, PairingObserver, PairingStatus, State,
};
use crate::pairing::{PairingOutcome, SessionState};

impl State {
    pub(super) fn cancel_pairing(&self) -> bool {
        if !matches!(self.snapshot.pairing, Some(PairingStatus::Finished(_)))
            && let Some(cancel) = &self.pairing
        {
            cancel.send_replace(true);
            return true;
        }
        false
    }

    pub(super) fn revoke_add_sender(&mut self, receiver_id: &str) {
        if matches!(&self.add_sender, Some(AddSender::Bound(receiver)) if receiver == receiver_id)
            && self.cancel_pairing()
        {
            self.add_sender = Some(AddSender::Revoked);
            self.qr = None;
            self.clear_queued_pairing_progress();
        }
    }

    fn clear_queued_pairing_progress(&mut self) {
        // Preserve queued Delivery transitions while retiring this attempt's progress.
        for event in &mut self.pending {
            if let Event::State(snapshot) = event
                && snapshot
                    .pairing
                    .is_some_and(|pairing| !matches!(pairing, PairingStatus::Finished(_)))
            {
                snapshot.pairing = None;
            }
        }
    }

    pub(super) fn end_enrollment(&mut self) {
        if let Some(enrollment) = self.enrollment.take()
            && enrollment.generation == Some(self.delivery_generation)
        {
            self.delivery_generation = self.delivery_generation.wrapping_add(1);
            self.snapshot.delivery = DeliveryStatus::Unregistered;
        }
    }
}

impl PairingObserver {
    pub(super) fn current(&self) -> Option<std::sync::MutexGuard<'_, State>> {
        let state = self.commands.state.lock().unwrap();
        Arc::ptr_eq(state.pairing.as_ref()?, &self.cancel).then_some(state)
    }

    pub(super) fn cancel_current(&self) {
        let Some(state) = self.current() else {
            return;
        };
        state.cancel_pairing();
    }

    pub(super) fn refresh_current(&self) {
        if let Some(mut state) = self.current() {
            state.pending.retain(Event::is_current);
            if !matches!(state.pending.back(), Some(Event::Refresh)) {
                self.commands.enqueue(state, Event::Refresh);
            }
        }
    }

    pub(super) fn reserve_enrollment_delivery(&self) -> Option<(DeliveryObserver, bool)> {
        let mut state = self.current()?;
        if *self.cancel.borrow() {
            return None;
        }
        state.enrollment.as_ref()?;
        let observer = self.commands.reserve_delivery_generation(&mut state);
        let generation = state.delivery_generation;
        state.enrollment.as_mut().unwrap().generation = Some(generation);
        let changed = state.snapshot.delivery != DeliveryStatus::Unregistered;
        let wake = changed && state.pending.is_empty();
        if changed {
            state.snapshot.delivery = DeliveryStatus::Unregistered;
            let snapshot = state.snapshot();
            state.pending.push_back(Event::State(snapshot));
        }
        Some((observer, wake))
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
        if status == PairingStatus::Finished(PairingOutcome::Canceled) {
            state.end_enrollment();
            state.clear_queued_pairing_progress();
        } else if matches!(status, PairingStatus::Finished(_)) {
            state.enrollment = None;
        }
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
    pub fn finish_registration(&self, outcome: PairingOutcome) -> PairingOutcome {
        match self
            .observer
            .publish(PairingStatus::Finished(outcome), None)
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

    pub(crate) fn cancellation_requested(&self) -> bool {
        *self.observer.cancel.borrow()
    }

    pub(crate) fn process_stopping(&self) -> impl Future<Output = ()> + use<> {
        let mut stopping = self.observer.commands.stopping.subscribe();
        async move {
            let _ = stopping.wait_for(|stop| *stop).await;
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

    pub(crate) fn bind_add_sender(&self, receiver_id: &str) -> Result<(), PairingOutcome> {
        let mut state = self.current_for(PairingStatus::Preparing)?;
        state.add_sender = Some(AddSender::Bound(receiver_id.to_owned()));
        Ok(())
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

    #[cfg(any(test, feature = "test-support"))]
    pub fn promote<T>(&self, commit: impl FnOnce() -> io::Result<T>) -> Result<T, PairingOutcome> {
        // Cancellation and replacement take the same lock. Release it before waking the host.
        self.promote_with(PairingStatus::Registering, commit, |_| {})
    }

    pub(crate) fn promote_with<T>(
        &self,
        phase: PairingStatus,
        commit: impl FnOnce() -> io::Result<T>,
        report_committed: impl FnOnce(&T),
    ) -> Result<T, PairingOutcome> {
        let (committed, wake) = self.promote_deferred(phase, commit, report_committed)?;
        self.notify_commit(wake);
        Ok(committed)
    }

    pub(super) fn promote_deferred<T>(
        &self,
        phase: PairingStatus,
        commit: impl FnOnce() -> io::Result<T>,
        report_committed: impl FnOnce(&T),
    ) -> Result<(T, bool), PairingOutcome> {
        let mut state = self.current_for(phase)?;
        let committed = commit().map_err(|_| PairingOutcome::Failed)?;
        report_committed(&committed);
        state.enrollment = None;
        state.snapshot.pairing = Some(PairingStatus::Finished(PairingOutcome::KeyConfirmed(
            SessionState::Completed,
        )));
        let wake = state.pending.is_empty();
        let snapshot = state.snapshot;
        state.pending.push_back(Event::State(snapshot));
        Ok((committed, wake))
    }

    pub(crate) fn notify_commit(&self, wake: bool) {
        if wake {
            (self.observer.commands.wake)();
        }
    }
}

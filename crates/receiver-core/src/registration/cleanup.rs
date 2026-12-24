use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufReader},
    path::PathBuf,
    sync::{
        LazyLock, Mutex, MutexGuard, PoisonError,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread,
    time::Duration,
};

use super::{
    ProtectedPairing, ReceiverCredential, Registration, RegistrationStore, pending_add,
    registration_writer, remove_file_if_present, replace_json,
};
use crate::storage::stage_json;

mod event;
pub use event::Cleanup;

pub(crate) enum SnapshotUpdate {
    Applied,
    Superseded,
    Deferred,
}

#[derive(Default)]
struct Queue {
    owners: usize,
    events: Vec<Cleanup>,
    worker: Option<(SyncSender<()>, thread::JoinHandle<()>)>,
}

type Pending = BTreeMap<PathBuf, Queue>;
static PENDING: LazyLock<Mutex<Pending>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn pending() -> MutexGuard<'static, Pending> {
    PENDING.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Cleanup {
    pub(super) fn revokes(&self, receiver_id: &str) -> bool {
        matches!(self, Self::Revoked { receiver_id: revoked } if revoked == receiver_id)
    }

    fn rejects(&self, receiver_id: &str, protected: &[u8]) -> bool {
        matches!(self, Self::CredentialRejected { receiver_id: id, protected_token }
            if id == receiver_id && protected_token == protected)
    }

    pub(super) fn rejects_enrollment(&self, entry: &super::Enrollment) -> bool {
        matches!(&entry.phase, crate::pairing::EnrollmentPhase::Issued(blob)
            if self.rejects(&entry.receiver_id, blob))
    }

    pub(super) fn apply(&self, registration: &mut Registration) -> bool {
        if let Self::AddSenderRollback {
            session_id,
            receiver_id,
        } = self
        {
            return registration.discard_staged_add(session_id, receiver_id);
        }
        let discard_enrollment = registration
            .enrollment
            .as_ref()
            .is_some_and(|entry| self.rejects_enrollment(entry));
        if discard_enrollment {
            registration.enrollment = None;
            registration.provisional_pairing = None;
        }
        let Some(active_receiver) = registration.receiver_id.as_deref() else {
            return discard_enrollment;
        };
        if self.revokes(active_receiver) {
            *registration = Registration {
                receiver_revoked: true,
                ..Registration::default()
            };
            return true;
        }
        if let Some(protected) = &registration.protected_receiver_token
            && self.rejects(active_receiver, protected)
        {
            return !std::mem::replace(&mut registration.receiver_credential_rejected, true)
                || discard_enrollment;
        }
        let Self::PairingRemoved {
            receiver_id,
            pairing_id,
            sender_id,
        } = self
        else {
            return discard_enrollment;
        };
        if receiver_id != active_receiver {
            return false;
        }
        let active = registration
            .active_pairings
            .get(pairing_id)
            .is_some_and(|pairing| &pairing.sender_id == sender_id);
        if active {
            registration.active_pairings.remove(pairing_id);
        }
        let provisional = registration
            .provisional_pairing
            .as_ref()
            .is_some_and(|pairing| {
                &pairing.receiver_id == receiver_id
                    && &pairing.pairing_id == pairing_id
                    && &pairing.sender_id == sender_id
            });
        if provisional {
            registration.provisional_pairing = None;
            registration.enrollment = None;
        }
        active || provisional
    }
}

impl RegistrationStore {
    pub fn record_cleanup(&self, event: Cleanup) {
        let mut queues = pending();
        let queue = queues.entry(self.path.clone()).or_default();
        self.enqueue_cleanup(queue, &[event]);
        if queue.owners == 0 {
            // Delivery can accept a final control frame while the host is joining it.
            drop(queues);
            self.flush_cleanup_on_shutdown();
        } else {
            self.wake_cleanup(queue);
        }
    }

    fn enqueue_cleanup(&self, queue: &mut Queue, events: &[Cleanup]) {
        if merge(&mut queue.events, events) {
            self.cleanup_changed();
            self.changed();
        }
    }

    pub(crate) fn replay_cleanup(&self) -> io::Result<()> {
        if self.known_cleanup()?.is_empty() {
            return Ok(());
        }
        self.flush_cleanup()
    }

    pub(crate) fn reconcile_pairings(
        &self,
        credential: &ReceiverCredential,
        revision: u64,
        remote: BTreeMap<String, String>,
        current: impl Fn() -> bool,
        notify: impl Fn(),
    ) -> io::Result<SnapshotUpdate> {
        let writer = registration_writer()?;
        if !current() {
            return Ok(SnapshotUpdate::Superseded);
        }
        let mut next = self.read()?;
        if self.revision() != revision || !credential.authorizes(&next) {
            return Ok(SnapshotUpdate::Superseded);
        }

        let receiver = credential.receiver_id();
        if next.recovery_refresh_pending {
            return self.reconcile_recovery(next, receiver, revision, remote, current, notify);
        }
        let removed: Vec<_> = next
            .active_pairings
            .iter()
            .filter(|(id, pairing)| remote.get(*id) != Some(&pairing.sender_id))
            .map(|(id, pairing)| Cleanup::PairingRemoved {
                receiver_id: receiver.to_owned(),
                pairing_id: id.clone(),
                sender_id: pairing.sender_id.clone(),
            })
            .collect();
        let mut queues = pending();
        if self.revision() != revision || !current() {
            return Ok(SnapshotUpdate::Superseded);
        }
        if !removed.is_empty() {
            let queue = queues.entry(self.path.clone()).or_default();
            self.enqueue_cleanup(queue, &removed);
            if queue.owners != 0 {
                self.wake_cleanup(queue);
            }
        }
        let revision = self.revision();
        drop(queues);
        if !removed.is_empty() {
            for event in &removed {
                event.apply(&mut next);
            }
            self.refresh_pairing_watch(
                &next,
                receiver,
                removed.iter().filter_map(|event| match event {
                    Cleanup::PairingRemoved { pairing_id, .. } => Some(pairing_id.as_str()),
                    _ => None,
                }),
            );
            notify();
        }
        drop(writer);
        if !removed.is_empty() {
            self.flush_unowned_cleanup();
        }
        self.save_repairs(remote, receiver, revision, current, notify)
    }

    fn save_repairs(
        &self,
        mut remote: BTreeMap<String, String>,
        receiver: &str,
        revision: u64,
        current: impl Fn() -> bool,
        notify: impl Fn(),
    ) -> io::Result<SnapshotUpdate> {
        let _writer = registration_writer()?;
        if self.revision() != revision || !current() {
            return Ok(SnapshotUpdate::Superseded);
        }
        let mut next = self.read()?;
        remote.retain(|id, sender| {
            next.active_pairings
                .get(id)
                .is_none_or(|pairing| &pairing.sender_id != sender)
        });
        if remote.is_empty() {
            return Ok(SnapshotUpdate::Applied);
        }
        self.normalize_for_write(&mut next)?;
        let mut outcome = SnapshotUpdate::Applied;
        if let Some(pairing) = &next.provisional_pairing
            && remote.contains_key(&pairing.pairing_id)
        {
            if next.enrollment.is_some()
                || pending_add::current_pending_add(self)
                    .is_some_and(|pending| pending.owns(pairing))
            {
                remote.remove(&pairing.pairing_id);
                outcome = SnapshotUpdate::Deferred;
            } else {
                next.provisional_pairing = None;
            }
        }
        if remote.is_empty() {
            return Ok(outcome);
        }
        let accepted = self.accepted_cleanup();
        if !accepted.is_empty() {
            self.persist_cleanup_intent(&accepted)?;
        }
        for (id, sender_id) in remote {
            let name = next.first_available_name();
            next.active_pairings.insert(
                id,
                ProtectedPairing {
                    sender_id,
                    protected_key: Vec::new(),
                    name: Some(name),
                },
            );
        }
        let stage = stage_json(&self.path, &next)?;
        {
            let _queues = pending();
            if self.revision() != revision || !current() {
                return Ok(SnapshotUpdate::Superseded);
            }
            // Later live cleanup intents overlay the replacement until they are persisted.
        }
        #[cfg(test)]
        if let Some(pause) = &self.before_repair_persist {
            pause();
        }
        stage.persist(&self.path).map_err(|error| error.error)?;
        for event in self.accepted_cleanup() {
            event.apply(&mut next);
        }
        self.refresh_pairing_watch(&next, receiver, None);
        let superseded = {
            let _queues = pending();
            let superseded = self.revision() != revision;
            self.changed();
            superseded
        };
        notify();
        Ok(if superseded {
            SnapshotUpdate::Superseded
        } else {
            outcome
        })
    }

    fn flush_unowned_cleanup(&self) {
        if pending()
            .get(&self.path)
            .is_some_and(|queue| queue.owners == 0)
        {
            self.flush_cleanup_on_shutdown();
        }
    }

    pub(crate) fn resume_cleanup(&self) {
        self.attach_cleanup_owner(|| self.cleanup_path().exists());
    }

    fn attach_cleanup_owner(&self, journal_exists: impl FnOnce() -> bool) {
        // Keep the queue alive across the filesystem probe so a final flush cannot retire it.
        let queued = {
            let mut queues = pending();
            let queue = queues.entry(self.path.clone()).or_default();
            queue.owners += 1;
            !queue.events.is_empty()
        };
        if queued || journal_exists() {
            self.wake_cleanup(pending().get_mut(&self.path).unwrap());
        }
    }

    pub(crate) fn stop_cleanup(&self) {
        let worker = {
            let mut queues = pending();
            let queue = queues.get_mut(&self.path).unwrap();
            queue.owners -= 1;
            if queue.owners > 0 {
                return;
            }
            queue.worker.take()
        };
        if let Some((wake, worker)) = worker {
            drop(wake);
            let _ = worker.join();
        }
        self.flush_cleanup_on_shutdown();
    }

    pub fn flush_cleanup_on_shutdown(&self) {
        {
            let mut queues = pending();
            let Some(queue) = queues.get(&self.path) else {
                return;
            };
            if queue.events.is_empty() {
                if queue.owners == 0 {
                    queues.remove(&self.path);
                }
                return;
            }
        }
        if let Err(error) = registration_writer().and_then(|_writer| {
            let accepted = self.accepted_cleanup();
            self.persist_cleanup_intent(&accepted)?;
            let mut queues = pending();
            if queues
                .get(&self.path)
                .is_some_and(|queue| queue.owners == 0 && queue.events == accepted)
            {
                queues.remove(&self.path);
            }
            Ok::<_, io::Error>(())
        }) {
            eprintln!(
                "Could not save Receiver cleanup before exit: {}",
                error.kind()
            );
        }
    }

    fn wake_cleanup(&self, queue: &mut Queue) {
        let (wake, _) = queue.worker.get_or_insert_with(|| {
            let (wake, work) = mpsc::sync_channel(1);
            let store = self.clone();
            (wake, thread::spawn(move || store.retry_cleanup(work)))
        });
        // One notification covers all intents queued before the next write.
        let _ = wake.try_send(());
    }

    fn retry_cleanup(&self, work: Receiver<()>) {
        while work.recv().is_ok() {
            while let Err(error) = self.flush_cleanup() {
                eprintln!(
                    "Could not persist Receiver cleanup. Will retry: {}",
                    error.kind()
                );
                if work.recv_timeout(Duration::from_secs(1)) == Err(RecvTimeoutError::Disconnected)
                {
                    return;
                }
            }
        }
    }

    fn cleanup_path(&self) -> PathBuf {
        self.path.with_extension("cleanup.json")
    }

    fn read_cleanup(&self) -> io::Result<Vec<Cleanup>> {
        match File::open(self.cleanup_path()) {
            Ok(file) => Ok(serde_json::from_reader(BufReader::new(file))?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    fn accepted_cleanup(&self) -> Vec<Cleanup> {
        pending()
            .get(&self.path)
            .map(|queue| queue.events.clone())
            .unwrap_or_default()
    }

    pub(super) fn known_cleanup(&self) -> io::Result<Vec<Cleanup>> {
        let mut durable = self.read_cleanup()?;
        if let Some(queue) = pending().get(&self.path) {
            merge(&mut durable, &queue.events);
        }
        Ok(durable)
    }

    fn flush_cleanup(&self) -> io::Result<()> {
        self.flush_cleanup_with(remove_file_if_present)
    }

    pub(crate) fn flush_cleanup_with(
        &self,
        remove_journal: impl FnOnce(&std::path::Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let _writer = registration_writer()?;
        let snapshot = self.accepted_cleanup();
        let durable = self.persist_cleanup_intent(&snapshot)?;
        let mut registration = Self::read_file(&self.path)?;
        let mut changed = false;
        for event in &durable {
            if let Some(entry) = &registration.enrollment
                && event.rejects_enrollment(entry)
                && entry.matches_staging(registration.provisional_pairing.as_ref())
            {
                let _ = super::enrollment::remember_rejection(&self.path, &entry.operation_id);
            }
            changed |= event.apply(&mut registration);
        }
        if changed {
            self.normalize_for_write(&mut registration)?;
            replace_json(&self.path, &registration)?;
        }
        for event in &durable {
            if let Cleanup::AddSenderRollback { receiver_id, .. } = event {
                self.refresh_pairing_watch(&registration, receiver_id, None);
            }
        }
        if Self::read_file(&self.enrollment_path())?.enrollment_invalidated_by(&durable) {
            remove_file_if_present(&self.enrollment_path())?;
        }
        // Newly accepted events stay visible while the committed journal is retired.
        remove_journal(&self.cleanup_path())?;
        let mut queues = pending();
        if let Some(queue) = queues.get_mut(&self.path) {
            queue.events.retain(|event| !snapshot.contains(event));
        }
        self.cleanup_changed();
        Ok(())
    }

    fn persist_cleanup_intent(&self, accepted: &[Cleanup]) -> io::Result<Vec<Cleanup>> {
        let mut durable = self.read_cleanup()?;
        if merge(&mut durable, accepted) {
            replace_json(&self.cleanup_path(), &durable)?;
        }
        Ok(durable)
    }
}

fn merge(durable: &mut Vec<Cleanup>, entries: &[Cleanup]) -> bool {
    let before = durable.len();
    for entry in entries {
        if !durable.contains(entry) {
            durable.push(entry.clone());
        }
    }
    durable.len() != before
}

mod recovery;
#[cfg(test)]
mod tests;

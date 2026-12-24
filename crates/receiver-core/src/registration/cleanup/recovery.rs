use super::{BTreeMap, Registration, RegistrationStore, SnapshotUpdate, io, stage_json};

impl RegistrationStore {
    pub(super) fn reconcile_recovery(
        &self,
        mut next: Registration,
        receiver: &str,
        revision: u64,
        remote: BTreeMap<String, String>,
        current: impl Fn() -> bool,
        notify: impl Fn(),
    ) -> io::Result<SnapshotUpdate> {
        let mut removed = Vec::new();
        next.active_pairings.retain(|id, pairing| {
            let survives = remote.get(id) == Some(&pairing.sender_id);
            if !survives {
                removed.push(id.clone());
            }
            survives
        });
        next.recovery_refresh_pending = false;
        let stage = stage_json(&self.path, &next)?;
        if self.revision() != revision || !current() {
            return Ok(SnapshotUpdate::Superseded);
        }
        stage.persist(&self.path).map_err(|error| error.error)?;
        for event in self.accepted_cleanup() {
            event.apply(&mut next);
        }
        self.refresh_pairing_watch(&next, receiver, removed.iter().map(String::as_str));
        self.changed();
        notify();
        Ok(SnapshotUpdate::Applied)
    }
}

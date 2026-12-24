use std::{
    cell::Cell,
    collections::BTreeMap,
    fmt,
    marker::PhantomData,
    sync::{Arc, atomic::Ordering},
};

use pin_glide_http::apis::pairing_api::get_receiver_pairings_response;
use reqwest::StatusCode;
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor, value::MapAccessDeserializer},
};
use tokio::sync::{Notify, watch};

use super::{DeliveryHost, DeliveryQueue, ReceiverCredential, Service, reconnect::backoff_delay};
use crate::{
    delivery::usable_correlation,
    registration::{SnapshotUpdate, pending_add},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairingList {
    items: Vec<Object<PairingIds>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PairingIds {
    pairing_id: String,
    sender_id: String,
}

struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for Fields<T> {
            type Value = Object<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }

        deserializer.deserialize_map(Fields(PhantomData))
    }
}

enum Snapshot {
    Pairings(BTreeMap<String, String>),
    CredentialRejected,
    Unavailable,
}

pub(super) enum Reconciliation {
    Complete,
    CredentialRejected,
}

impl Service {
    async fn active_pairings(&self, credential: &ReceiverCredential) -> Snapshot {
        let mut config = self.config.clone();
        config.bearer_access_token = Some(credential.token.to_string());
        let response = match get_receiver_pairings_response(&config).await {
            Ok(response) if response.status() == StatusCode::OK => response,
            Ok(response) if response.status() == StatusCode::UNAUTHORIZED => {
                return Snapshot::CredentialRejected;
            }
            _ => return Snapshot::Unavailable,
        };
        let Ok(body) = response.bytes().await else {
            return Snapshot::Unavailable;
        };
        let Ok(Object(list)) = serde_json::from_slice::<Object<PairingList>>(&body) else {
            return Snapshot::Unavailable;
        };
        let mut pairings = BTreeMap::new();
        for Object(item) in list.items {
            if !usable_correlation(&item.pairing_id)
                || !usable_correlation(&item.sender_id)
                || pairings.insert(item.pairing_id, item.sender_id).is_some()
            {
                return Snapshot::Unavailable;
            }
        }
        Snapshot::Pairings(pairings)
    }
}

pub(super) async fn reconcile(
    service: &Service,
    credential: &ReceiverCredential,
    queue: &DeliveryQueue,
    host: &dyn DeliveryHost,
    current: watch::Receiver<()>,
) -> Reconciliation {
    let Some(store) = credential.store() else {
        return Reconciliation::Complete;
    };
    let credential = Arc::new(credential.clone());
    let mut changes = store.watch_changes();
    let mut backoff = 0;
    loop {
        let revision = *changes.borrow_and_update();
        let authority = queue
            .reconciliation_job({
                let credential = credential.clone();
                let replay_cleanup = queue.replay_cleanup.clone();
                move || {
                    let store = credential.store().unwrap();
                    if replay_cleanup.load(Ordering::Acquire) {
                        store.replay_cleanup()?;
                        replay_cleanup.store(false, Ordering::Release);
                    }
                    store.committed_authority(&credential)
                }
            })
            .await;
        match authority {
            Some(Ok(false)) => return Reconciliation::Complete,
            Some(Ok(true)) => {}
            _ => {
                tokio::time::sleep(backoff_delay(&mut backoff)).await;
                continue;
            }
        }
        let snapshot = tokio::select! {
            biased;
            _ = changes.changed() => continue,
            snapshot = service.active_pairings(&credential) => snapshot,
        };
        match snapshot {
            Snapshot::CredentialRejected => {
                credential.reject();
                return Reconciliation::CredentialRejected;
            }
            Snapshot::Pairings(remote) => {
                let mut pending = pending_add::watch_pending_adds();
                let previous = pending.borrow_and_update().get(store.path()).cloned();
                match apply_snapshot(
                    credential.clone(),
                    revision,
                    remote,
                    queue,
                    host,
                    current.clone(),
                )
                .await
                {
                    Some(SnapshotUpdate::Applied) => return Reconciliation::Complete,
                    Some(SnapshotUpdate::Superseded) => continue,
                    Some(SnapshotUpdate::Deferred) => {
                        tokio::select! {
                            _ = pending.wait_for(|entries| entries.get(store.path()) != previous.as_ref()) => {}
                            _ = changes.changed() => {}
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            Snapshot::Unavailable => {}
        }
        tokio::select! {
            _ = changes.changed() => {}
            () = tokio::time::sleep(backoff_delay(&mut backoff)) => {}
        }
    }
}

async fn apply_snapshot(
    credential: Arc<ReceiverCredential>,
    revision: u64,
    remote: BTreeMap<String, String>,
    queue: &DeliveryQueue,
    host: &dyn DeliveryHost,
    current: watch::Receiver<()>,
) -> Option<SnapshotUpdate> {
    let changed = Arc::new(Notify::new());
    let on_change = changed.clone();
    let job = queue.reconciliation_job(move || {
        let store = credential.store().unwrap();
        #[cfg(any(test, feature = "test-support"))]
        if let Some(enter) = &store.before_reconcile {
            enter();
        }
        let committed_change = Cell::new(false);
        let result = store.reconcile_pairings(
            &credential,
            revision,
            remote,
            || current.has_changed().is_ok(),
            || {
                committed_change.set(true);
                on_change.notify_one();
            },
        );
        (result, committed_change.get())
    });
    let mut job = std::pin::pin!(job);
    loop {
        tokio::select! {
            biased;
            () = changed.notified() => host.registration_changed(),
            completion = &mut job => {
                let (result, committed_change) = completion?;
                if committed_change {
                    host.registration_changed();
                }
                return result.ok();
            }
        }
    }
}

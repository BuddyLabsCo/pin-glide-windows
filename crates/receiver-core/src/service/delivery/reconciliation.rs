use std::collections::BTreeMap;

use pin_glide_http::{
    apis::pairing_api::get_receiver_pairings_response, models::ReceiverPairingList,
};
use reqwest::StatusCode;

use super::{ReceiverCredential, Service, reconnect::backoff_delay};
use crate::delivery::usable_correlation;

enum Snapshot {
    Pairings(BTreeMap<String, String>),
    CredentialRejected,
    Unavailable,
}

pub(super) enum Reconciliation {
    Unchanged,
    PairingsChanged,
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
        let Ok(list) = serde_json::from_slice::<ReceiverPairingList>(&body) else {
            return Snapshot::Unavailable;
        };
        let mut pairings = BTreeMap::new();
        for item in list.items {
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
    startup: bool,
) -> Reconciliation {
    let Some(store) = credential.store() else {
        return Reconciliation::Unchanged;
    };
    let mut changes = store.watch_changes();
    let mut replay_cleanup = startup;
    let mut backoff = 0;
    loop {
        if replay_cleanup && store.replay_cleanup().is_ok() {
            replay_cleanup = false;
        }
        let revision = *changes.borrow_and_update();
        if !replay_cleanup {
            match store.committed_authority(credential) {
                Ok(true) => {}
                Ok(false) => return Reconciliation::Unchanged,
                Err(_) => {
                    tokio::time::sleep(backoff_delay(&mut backoff)).await;
                    continue;
                }
            }
            let snapshot = tokio::select! {
                biased;
                _ = changes.changed() => continue,
                snapshot = service.active_pairings(credential) => snapshot,
            };
            match snapshot {
                Snapshot::CredentialRejected => {
                    credential.reject();
                    return Reconciliation::CredentialRejected;
                }
                Snapshot::Pairings(remote) => {
                    match store.reconcile_pairings(credential, revision, remote) {
                        Ok(Some(true)) => return Reconciliation::PairingsChanged,
                        Ok(Some(false)) => return Reconciliation::Unchanged,
                        Ok(None) => continue,
                        Err(_) => {}
                    }
                }
                Snapshot::Unavailable => {}
            }
        }
        tokio::select! {
            _ = changes.changed() => {}
            () = tokio::time::sleep(backoff_delay(&mut backoff)) => {}
        }
    }
}

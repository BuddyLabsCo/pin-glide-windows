use std::io::Write;

use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

use super::*;

const REVOCATION: &str = r#"{"type":"device_revoked","version":2,"receiverId":"receiver-1"}"#;

#[test]
fn revocation_cancels_a_waiting_add_sender_without_host_dispatch() {
    let directory = tempfile::tempdir().unwrap();
    let (core, peer, settings, mut delivery) = registered(&directory);
    let (operation, mut pairing) = waiting_add(&core, &peer, &settings, "waiting");
    let attached = core.pairing_operation().unwrap();
    assert!(attached.qr().is_some());

    delivery.send(Message::text(REVOCATION)).unwrap();
    assert_peer_left(&mut delivery);
    wait_for(|| core.snapshot().delivery == DeliveryStatus::Revoked);
    assert!(operation.qr().is_none());
    assert!(attached.qr().is_none());
    assert!(core.pairing_operation().unwrap().qr().is_none());
    wait_for(|| operation.progress() == PairingProgress::Finished(PairingOutcome::Canceled));
    assert_eq!(attached.progress(), operation.progress());
    assert_delete(peer.request(), "waiting");
    assert_peer_left(&mut pairing);

    assert_revoked_events(&core);
    assert!(core.pairing_operation().unwrap().qr().is_none());
    assert_eq!(
        operation.progress(),
        PairingProgress::Finished(PairingOutcome::Canceled)
    );
}

#[test]
fn revocation_during_confirmation_retires_staged_work_before_a_late_success() {
    let directory = tempfile::tempdir().unwrap();
    let (core, peer, settings, mut delivery) = registered(&directory);
    core.set_model_source(receiver_core::ModelSource::Custom)
        .unwrap();
    let operation = peer.begin(&core, &settings, PairingStart::AddSender);
    let (mut pairing, mut state, key) = peer.scan(
        &operation,
        "confirming",
        "add_sender",
        "pairing-2",
        "sender-2",
    );
    let mut report = accept_completion(peer.request(), "confirming").into_inner();
    let registration = directory.path().join("registration.json");
    let read_saved =
        || serde_json::from_slice::<Value>(&std::fs::read(&registration).unwrap()).unwrap();
    assert_eq!(
        read_saved()["provisional_pairing"]["pairing_id"],
        "pairing-2"
    );
    send_authenticated_delivery(
        &mut delivery,
        "pairing-2",
        "sender-2",
        &key,
        ("held", 1),
        json!({"type":"verification_message","smsText":ORIGINAL}),
    );
    assert_receipt(&mut delivery, "sender-2", "held");
    state["state"] = json!("completed");
    state["receiverConfirmed"] = json!(true);
    state["senderConfirmed"] = json!(true);
    send_state(&mut pairing, &state);

    delivery.send(Message::text(REVOCATION)).unwrap();
    wait_for(|| core.snapshot().delivery == DeliveryStatus::Revoked);
    // Cancellation may close the HTTP connection before the delayed success can be written.
    let body = state.to_string();
    let _ = write!(
        report,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    wait_for(|| operation.progress() == PairingProgress::Finished(PairingOutcome::Canceled));
    assert_delete(peer.request(), "confirming");
    assert_peer_left(&mut delivery);
    assert_revoked_events(&core);
    drop(core);

    let reopened = Core::start(platform::storage(&directory), true, || {}).unwrap();
    let saved = reopened.receiver_registration().snapshot();
    assert_eq!(saved.status, RegistrationStatus::Revoked);
    assert!(saved.pairings.is_empty());
    assert!(read_saved()["provisional_pairing"].is_null());
    assert_eq!(
        reopened.settings().source,
        receiver_core::ModelSource::Custom
    );
}

fn assert_revoked_events(core: &Core) {
    let mut readiness = Vec::new();
    let mut canceled = false;
    for event in std::iter::from_fn(|| core.next_event()) {
        match event {
            Event::State(state) => {
                readiness.push(state.delivery);
                if let Some(status) = state.pairing {
                    assert_eq!(
                        status,
                        receiver_core::PairingStatus::Finished(PairingOutcome::Canceled)
                    );
                    canceled = true;
                }
            }
            Event::Original(_) => panic!("a held message became visible after revocation"),
            _ => {}
        }
    }
    assert!(canceled);
    assert!(readiness.contains(&DeliveryStatus::Ready));
    assert_eq!(readiness.last(), Some(&DeliveryStatus::Revoked));
}

#[test]
fn mismatched_revocation_leaves_add_sender_available_for_explicit_cancellation() {
    let directory = tempfile::tempdir().unwrap();
    let (core, peer, settings, mut delivery) = registered(&directory);
    let (operation, mut pairing) = waiting_add(&core, &peer, &settings, "mismatched");
    send_event(
        &mut delivery,
        json!({"type":"device_revoked","version":2,"receiverId":"another-receiver"}),
    );
    let Message::Close(Some(close)) = delivery.read().unwrap() else {
        panic!("expected Delivery to reject the mismatched Receiver");
    };
    assert_eq!(close.code, CloseCode::Protocol);
    settings.connectivity.set_suspended(true);
    assert!(operation.qr().is_some());
    assert_eq!(
        core.receiver_registration().snapshot().status,
        RegistrationStatus::Registered
    );

    operation.cancel();
    wait_for(|| operation.progress() == PairingProgress::Finished(PairingOutcome::Canceled));
    assert_delete(peer.request(), "mismatched");
    assert_peer_left(&mut pairing);
}

fn registered(directory: &tempfile::TempDir) -> (Core, ServicePeer, PairingSettings, Socket) {
    let storage = platform::storage(directory);
    std::fs::write(
        directory.path().join("registration.json"),
        json!({
            "version": 6, "receiver_id": "receiver-1",
            "protected_receiver_token": (storage.protect)(RECEIVER_TOKEN.as_bytes()).unwrap(),
            "active_pairings": {
                "pairing-1": {"sender_id":"sender-1", "name":"First", "protected_key":(storage.protect)(&[7; 32]).unwrap()}
            }
        }).to_string(),
    ).unwrap();
    let core = Core::start(storage, true, || {}).unwrap();
    let (listener, service) = listen();
    let peer = ServicePeer {
        listener,
        tls: acceptor(),
        service,
    };
    let settings = PairingSettings {
        connectivity: Default::default(),
        unlocked_epoch: || Some(1),
        test_code: || None,
    };
    assert_eq!(peer.start(&core, &settings), ReceptionStartup::Registered);
    let delivery = accept_delivery(respond_before_delivery(
        &peer.tls,
        &peer.listener,
        &pairings(false),
    ));
    peer.reconcile(RECEIVER_TOKEN, &pairings(false));
    wait_for(|| core.snapshot().delivery == DeliveryStatus::Ready);
    (core, peer, settings, delivery)
}

fn waiting_add(
    core: &Core,
    peer: &ServicePeer,
    settings: &PairingSettings,
    session: &str,
) -> (PairingOperation, Socket) {
    let operation = peer.begin(core, settings, PairingStart::AddSender);
    let (events, _) = peer.awaiting_scan(&operation, session, "add_sender");
    (operation, events)
}

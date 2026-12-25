use std::{
    io,
    io::BufReader,
    net::TcpListener,
    time::{Duration, Instant},
};

use native_tls::TlsAcceptor;
use receiver_core::{
    Command, Core, DeliveryStatus, Event, ExtractionState, PairingOperation, PairingOutcome,
    PairingProgress, PairingSettings, PairingStart, ReceptionStartup, RegistrationStatus, Service,
};
use serde_json::{Value, json};

#[path = "support/pairing_peer.rs"]
mod peer;
#[path = "support/storage.rs"]
mod platform;
#[path = "portable_host/revocation.rs"]
mod revocation;

use peer::*;

const REPLACEMENT_TOKEN: &str = "synthetic-replacement-r";
const ORIGINAL: &str = "Private synthetic SMS 581020";
const CUSTOM_KEY: &str = "synthetic-private-model-key";
const OTP: &str = "581020";

#[test]
fn portable_host_pairs_adds_restarts_recovers_and_stops() {
    let directory = tempfile::tempdir().unwrap();
    let mut storage = platform::storage(&directory);
    let (listener, service) = listen();
    let model = TcpListener::bind("127.0.0.1:0").unwrap();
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

    let core = Core::start(storage.clone(), true, || {}).unwrap();
    assert_eq!(peer.start(&core, &settings), ReceptionStartup::Unregistered);
    assert!(!core.settings().enabled);
    core.set_model_source(receiver_core::ModelSource::Custom)
        .unwrap();
    core.set_extraction_enabled(true).unwrap();
    core.save_custom_model(
        &custom_origin(&model),
        "synthetic-model",
        "",
        Some(CUSTOM_KEY),
    )
    .unwrap();
    core.set_extraction_enabled(false).unwrap();
    let enrollment = peer.begin(&core, &settings, PairingStart::PairOrResume);
    let (mut events, state, first_key) = peer.scan(
        &enrollment,
        "enroll",
        "new_receiver",
        "pairing-1",
        "sender-1",
    );
    let (pending, attached) = core
        .start_receiver(Some(peer.service.clone()), settings.clone())
        .unwrap();
    assert_eq!(
        pending,
        ReceptionStartup::PendingEnrollment {
            recovering_receiver: false
        }
    );
    assert!(attached.unwrap().enrollment_active());
    let mut report = accept_completion(peer.request(), "enroll").into_inner();
    credential_ready(&mut events, &mut report, state);
    let mut delivery = peer.redeem("enroll", RECEIVER_TOKEN);
    peer.reconcile(RECEIVER_TOKEN, &pairings(false));
    wait_for(|| core.snapshot().delivery == DeliveryStatus::Ready);
    core.receiver_registration()
        .rename_sender("pairing-1", &"First".encode_utf16().collect::<Vec<_>>())
        .unwrap();
    deliver(&core, &mut delivery, "pairing-1", "sender-1", &first_key, 1);

    let add = core.receiver_registration().pairing_action().unwrap();
    assert_eq!(add, PairingStart::AddSender);
    let canceled = peer.begin(&core, &settings, add);
    let (mut events, mut state, _) =
        peer.scan(&canceled, "cancel", "add_sender", "discarded", "sender-2");
    let _report = accept_completion(peer.request(), "cancel");
    // The milestone is on the wire while the authenticated HTTP report is still awaiting its reply.
    state["state"] = json!("completed");
    state["receiverConfirmed"] = json!(true);
    state["senderConfirmed"] = json!(true);
    send_state(&mut events, state);
    core.commands.submit(Command::CancelPairing).unwrap();
    assert_delete(peer.request(), "cancel");
    assert_peer_left(&mut events);
    wait_for(|| canceled.progress() == PairingProgress::Finished(PairingOutcome::Canceled));
    assert_eq!(core.receiver_registration().snapshot().pairings.len(), 1);

    let added = peer.begin(&core, &settings, add);
    let (mut events, mut state, second_key) =
        peer.scan(&added, "add", "add_sender", "pairing-2", "sender-2");
    let mut report = accept_completion(peer.request(), "add").into_inner();
    state["receiverConfirmed"] = json!(true);
    write_response(&mut report, "200 OK", &state);
    state["senderConfirmed"] = json!(true);
    state["state"] = json!("completed");
    send_state(&mut events, state);
    wait_for(|| {
        added.progress()
            == PairingProgress::Completed {
                pairing_id: "pairing-2".into(),
            }
    });
    deliver(
        &core,
        &mut delivery,
        "pairing-2",
        "sender-2",
        &second_key,
        2,
    );
    core.stop();
    assert_peer_left(&mut delivery);
    drop(core);

    let core = Core::start(storage.clone(), true, || {}).unwrap();
    assert_eq!(peer.start(&core, &settings), ReceptionStartup::Registered);
    let mut delivery = accept_delivery(respond_before_delivery(
        &peer.tls,
        &peer.listener,
        &pairings(true),
    ));
    peer.reconcile(RECEIVER_TOKEN, &pairings(true));
    wait_for(|| core.snapshot().delivery == DeliveryStatus::Ready);
    assert_eq!(
        core.receiver_registration()
            .sender_label("pairing-1")
            .unwrap()
            .as_deref(),
        Some("First")
    );
    deliver(&core, &mut delivery, "pairing-1", "sender-1", &first_key, 3);
    core.stop();
    assert_peer_left(&mut delivery);
    drop(core);

    storage.unprotect = |bytes| {
        let value = zeroize::Zeroizing::new(bytes.iter().map(|byte| !byte).collect::<Vec<_>>());
        if value.as_slice() == RECEIVER_TOKEN.as_bytes() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(value)
    };
    let core = Core::start(storage, true, || {}).unwrap();
    assert_eq!(peer.start(&core, &settings), ReceptionStartup::Registered);
    assert_eq!(core.snapshot().delivery, DeliveryStatus::MissingCredential);
    assert_eq!(
        core.receiver_registration().pairing_action(),
        Some(PairingStart::RecoverReceiver)
    );
    assert_recovery(&core, &settings, &peer, &model, &second_key);
}

fn assert_recovery(
    core: &Core,
    settings: &PairingSettings,
    peer: &ServicePeer,
    model: &TcpListener,
    second_key: &[u8; 32],
) {
    let recovery = peer.begin(core, settings, PairingStart::RecoverReceiver);
    let mut state = snapshot("recover", "awaiting_authorization", 30);
    state["mode"] = json!("recover_receiver");
    accept_creation(peer.request(), &state);
    let mut events = accept_events(peer.request(), "recover");
    send_state(&mut events, &state);
    wait_for(|| recovery.qr().is_some());
    state["state"] = json!("awaiting_confirmation");
    state["senderId"] = json!("sender-1");
    send_state(&mut events, &state);
    let mut report = BufReader::new(peer.request());
    let (request, headers, body) = read_request_parts(&mut report);
    assert_eq!(
        request,
        "POST /v2/pairing-sessions/recover/complete HTTP/1.1\r\n"
    );
    assert_bearer(&headers, TOKEN);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({
            "keyConfirmation":"confirmed", "retainedPairingIds":["pairing-1","pairing-2"]
        })
    );
    settings.connectivity.set_suspended(true);
    state["senderConfirmed"] = json!(true);
    state["receiverConfirmed"] = json!(true);
    credential_ready(&mut events, report.get_mut(), state);
    let mut redemption = BufReader::new(peer.request());
    peer.respond_to_redemption(&mut redemption, "recover", REPLACEMENT_TOKEN);
    wait_for(|| core.snapshot().delivery == DeliveryStatus::Suspended);
    settings.connectivity.improved();
    settings.connectivity.set_suspended(false);
    let mut delivery =
        socket::accept_socket(peer.request(), "/v2/receiver/events", REPLACEMENT_TOKEN);
    peer.reconcile(REPLACEMENT_TOKEN, &pairings(true));
    wait_for(|| core.snapshot().delivery == DeliveryStatus::Ready);
    assert_eq!(recovery.progress(), PairingProgress::RecoveryConnected);
    assert!(!core.settings().enabled);
    core.set_extraction_enabled(true).unwrap();
    let original = deliver(core, &mut delivery, "pairing-2", "sender-2", second_key, 4);
    respond_with_otp(model);
    let order = original.original.arrival.order;
    wait_for(|| {
        std::iter::from_fn(|| core.next_event()).any(|event| {
            matches!(event, Event::PopupUpdate(update) if update.source.order() == order
            && matches!(update.state, ExtractionState::Finished(Some(ref code)) if code == OTP))
        })
    });
    let latest = core
        .latest_otp()
        .expect("Custom provider made an OTP available");
    assert_eq!(latest.code(), OTP);
    assert_private_views(core);
    send_event(
        &mut delivery,
        json!({"type":"device_revoked","version":2,"receiverId":"receiver-1"}),
    );
    wait_for(|| core.snapshot().delivery == DeliveryStatus::Revoked);
    assert!(!original.source.is_active());
    assert_eq!(
        core.receiver_registration().snapshot().status,
        RegistrationStatus::Revoked
    );
    assert!(core.receiver_registration().snapshot().pairings.is_empty());
    assert!(core.latest_otp().is_none());
    assert!(!latest.is_current());
    assert_eq!(
        core.reveal_custom_key(&custom_origin(model))
            .unwrap()
            .as_str(),
        CUSTOM_KEY
    );
    core.set_extraction_enabled(false).unwrap();
    assert_peer_left(&mut delivery);
    core.stop();
    assert!(core.next_event().is_none());
    assert!(core.commands.submit(Command::SessionLocked).is_err());
}

struct ServicePeer {
    listener: TcpListener,
    tls: TlsAcceptor,
    service: Service,
}

impl ServicePeer {
    fn start(&self, core: &Core, settings: &PairingSettings) -> ReceptionStartup {
        let (startup, operation) = core
            .start_receiver(Some(self.service.clone()), settings.clone())
            .unwrap();
        assert!(operation.is_none());
        startup
    }

    fn begin(
        &self,
        core: &Core,
        settings: &PairingSettings,
        start: PairingStart,
    ) -> PairingOperation {
        core.start_pairing(Some(self.service.clone()), start, settings.clone())
            .unwrap()
    }

    fn request(&self) -> Connection {
        accept(&self.tls, &self.listener)
    }

    fn awaiting_scan(
        &self,
        operation: &PairingOperation,
        session: &str,
        mode: &str,
    ) -> (Socket, Value) {
        let mut state = snapshot(session, "awaiting_authorization", 30);
        state["mode"] = json!(mode);
        accept_creation(self.request(), &state);
        let mut events = accept_events(self.request(), session);
        send_state(&mut events, &state);
        wait_for(|| operation.qr().is_some());
        (events, state)
    }

    fn scan(
        &self,
        operation: &PairingOperation,
        session: &str,
        mode: &str,
        pairing: &str,
        sender: &str,
    ) -> (Socket, Value, [u8; 32]) {
        let (mut events, state) = self.awaiting_scan(operation, session, mode);
        let code = decode_qr(&operation.qr().unwrap().0);
        let mut state = claim(state);
        state["pairingId"] = json!(pairing);
        state["senderId"] = json!(sender);
        send_state(&mut events, &state);
        let key = sender_handshake(&mut events, &code);
        (events, state, key)
    }

    fn respond_to_redemption(
        &self,
        redemption: &mut BufReader<Connection>,
        session: &str,
        token: &str,
    ) {
        assert!(!assert_redeem(redemption, session, 0).is_empty());
        write_response(
            redemption.get_mut(),
            "200 OK",
            &json!({"receiverId":"receiver-1", "receiverToken":token}),
        );
    }

    fn redeem(&self, session: &str, token: &str) -> Socket {
        self.respond_to_redemption(&mut BufReader::new(self.request()), session, token);
        accept_delivery(self.request())
    }

    fn reconcile(&self, token: &str, items: &Value) {
        write_response(
            &mut accept_pairing_snapshot(&self.tls, &self.listener, token),
            "200 OK",
            items,
        );
    }
}

fn pairings(two: bool) -> Value {
    let mut items = vec![json!({"pairingId":"pairing-1","senderId":"sender-1"})];
    if two {
        items.push(json!({"pairingId":"pairing-2","senderId":"sender-2"}));
    }
    json!({"items":items})
}

fn deliver(
    core: &Core,
    delivery: &mut Socket,
    pairing: &str,
    sender: &str,
    key: &[u8; 32],
    seq: u8,
) -> receiver_core::ReceivedSms {
    send_authenticated_delivery(
        delivery,
        pairing,
        sender,
        key,
        (&seq.to_string(), seq),
        json!({
            "type":"verification_message", "smsText":ORIGINAL
        }),
    );
    assert_receipt(delivery, sender, &seq.to_string());
    let mut original = None;
    wait_for(|| {
        original = std::iter::from_fn(|| core.next_event()).find_map(|event| match event {
            Event::Original(message) => Some(message),
            _ => None,
        });
        original.is_some()
    });
    let original = original.unwrap();
    assert_eq!(original.original.body, ORIGINAL);
    assert_eq!(original.original.pairing_id, pairing);
    assert_private_views(core);
    original
}

fn assert_private_views(core: &Core) {
    let views = format!(
        "{:?} {:?} {:?}",
        core.snapshot(),
        core.settings(),
        core.receiver_registration().snapshot()
    );
    for secret in [ORIGINAL, OTP, RECEIVER_TOKEN, REPLACEMENT_TOKEN, CUSTOM_KEY] {
        assert!(!views.contains(secret));
    }
}

fn custom_origin(model: &TcpListener) -> String {
    format!("http://{}/v1", model.local_addr().unwrap())
}

fn respond_with_otp(model: &TcpListener) {
    let mut stream = BufReader::new(tls::accept_loopback(model));
    let (request, headers, body) = read_request_parts(&mut stream);
    assert_eq!(request, "POST /v1/chat/completions HTTP/1.1\r\n");
    assert_bearer(&headers, CUSTOM_KEY);
    assert!(String::from_utf8(body).unwrap().contains(ORIGINAL));
    write_response(
        stream.get_mut(),
        "200 OK",
        &json!({
            "choices": [{"finish_reason":"stop", "message":{"content":json!({"otp":OTP}).to_string()}}]
        }),
    );
}

#[track_caller]
fn wait_for(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "expected Receiver state");
        std::thread::sleep(Duration::from_millis(10));
    }
}

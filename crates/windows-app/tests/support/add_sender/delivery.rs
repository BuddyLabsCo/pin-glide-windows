use std::{net::TcpListener, sync::Arc};

use receiver_core::{
    Command, Core, Event,
    delivery::{ExtractionState, PopupSource, PopupUpdate},
};

use super::*;

const HELD_CAPACITY: u8 = 32;
const OLD_KEY: [u8; 32] = [21; 32];
const SPARE_KEY: [u8; 32] = [22; 32];
const SPARE_NAME: &str = "Spare";

#[derive(Clone, Copy)]
enum Scenario {
    Empty,
    Add,
    Replace,
    ReplaceAfterDeniedReconnect,
}

#[derive(Clone, Copy, PartialEq)]
enum Reconnect {
    KeepSocket,
    Accepted,
    Denied,
}

impl Scenario {
    fn reconnect(self) -> Reconnect {
        match self {
            Self::Empty | Self::Add => Reconnect::KeepSocket,
            Self::Replace => Reconnect::Accepted,
            Self::ReplaceAfterDeniedReconnect => Reconnect::Denied,
        }
    }

    fn replacing(self) -> bool {
        self.reconnect() != Reconnect::KeepSocket
    }

    fn names(self) -> (Option<&'static str>, &'static str, &'static str) {
        match self {
            Self::Empty => (None, "new", "未命名设备"),
            Self::Add => (Some("未命名设备"), "new", "未命名设备-2"),
            Self::Replace | Self::ReplaceAfterDeniedReconnect => {
                (Some("Original"), "old", "Original")
            }
        }
    }

    fn registration(self, old_name: Option<&str>) -> Value {
        let mut active = serde_json::Map::new();
        if let Some(name) = old_name {
            active.insert(
                "old-pairing".into(),
                json!({
                    "sender_id":"old-sender", "name":name, "protected_key":dpapi::protect(&OLD_KEY)
                }),
            );
        }
        if self.replacing() {
            active.insert("spare-pairing".into(), json!({
                "sender_id":"spare-sender", "name":SPARE_NAME, "protected_key":dpapi::protect(&SPARE_KEY)
            }));
        }
        json!({
            "version":4, "receiver_id":"receiver-1",
            "protected_receiver_token":dpapi::protect(RECEIVER_TOKEN.as_bytes()),
            "active_pairings":active, "provisional_pairing":null
        })
    }
}

#[test]
fn adds_a_sender_on_the_existing_receiver_and_delivery_connection() {
    exercise_add_sender(Scenario::Add);
}

#[test]
fn adds_the_first_local_sender_to_an_already_connected_empty_receiver() {
    exercise_add_sender(Scenario::Empty);
}

#[test]
fn replaces_one_sender_and_releases_held_messages_across_a_delivery_reconnect() {
    exercise_add_sender(Scenario::Replace);
}

#[test]
fn replacement_after_denied_reconnect_rejects_only_the_old_popup_update() {
    exercise_add_sender(Scenario::ReplaceAfterDeniedReconnect);
}

fn exercise_add_sender(scenario: Scenario) {
    let directory = tempdir().unwrap();
    let path = directory.path().join("registration.json");
    let (old_name, claimant, new_name) = scenario.names();
    let reconnect = scenario.reconnect();
    let original = scenario.registration(old_name);
    fs::write(&path, original.to_string()).unwrap();
    let (listener, service) = listen();
    let (qr_out, qr_in) = mpsc::channel();
    let (online, connected) = mpsc::channel();
    let (advance, release) = mpsc::channel();
    let held = if old_name.is_some() { HELD_CAPACITY } else { 1 };
    let stored_path = path.clone();
    let expected = original.clone();
    let server = std::thread::spawn(move || {
        let tls = acceptor();
        let mut live = accept_delivery(accept(&tls, &listener));
        live.send(tokio_tungstenite::tungstenite::Message::Ping(
            vec![9].into(),
        ))
        .unwrap();
        assert!(live.read().unwrap().is_pong());
        online.send(()).unwrap();
        let initial = accept_add_creation(accept(&tls, &listener), 300);
        let mut events = accept_events(accept(&tls, &listener), "add-1");
        send_state(&mut events, &initial);
        let qr = qr_in.recv().unwrap();
        let mut claimed = claim(initial);
        claimed["pairingId"] = json!("new-pairing");
        claimed["senderId"] = json!(format!("{claimant}-sender"));
        send_state(&mut events, &claimed);
        let new_key = sender_handshake(&mut events, &qr);
        let mut completed = accept_completion(accept(&tls, &listener), "add-1");
        let stored: Value = serde_json::from_slice(&fs::read(stored_path).unwrap()).unwrap();
        assert_eq!(stored["receiver_id"], expected["receiver_id"]);
        assert_eq!(
            stored["protected_receiver_token"],
            expected["protected_receiver_token"]
        );
        assert_eq!(stored["active_pairings"], expected["active_pairings"]);
        let pending = &stored["provisional_pairing"];
        assert_eq!(pending["session_id"], "add-1");
        assert_eq!(pending["receiver_id"], "receiver-1");
        assert_eq!(pending["pairing_id"], "new-pairing");
        assert_eq!(pending["sender_id"], format!("{claimant}-sender"));
        assert_eq!(dpapi::unprotect(&pending["protected_key"]), new_key);
        claimed["receiverConfirmed"] = json!(true);
        write_response(completed.get_mut(), "200 OK", &claimed);
        for sequence in 1..=held {
            deliver(
                &mut live,
                "new",
                claimant,
                &new_key,
                &body(sequence),
                sequence,
            );
        }
        if old_name.is_some() {
            for sequence in held + 1..=held + 40 {
                send_delivery(
                    &mut live,
                    "new",
                    claimant,
                    &new_key,
                    &body(sequence),
                    sequence,
                );
            }
            deliver(&mut live, "old", "old", &OLD_KEY, "Active Sender", 81);
        }
        if scenario.replacing() {
            deliver(
                &mut live,
                "spare",
                "spare",
                &SPARE_KEY,
                "Spare before reconnect",
                82,
            );
        }
        release.recv_timeout(WAIT).unwrap();
        let mut live = reconnect_delivery(reconnect, live, &tls, &listener);
        if reconnect != Reconnect::KeepSocket {
            release.recv_timeout(WAIT).unwrap();
        }
        claimed["senderConfirmed"] = json!(true);
        claimed["state"] = json!("completed");
        send_state(&mut events, claimed);
        events
            .close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "pairing_session_closed".into(),
            }))
            .unwrap();
        release.recv_timeout(WAIT).unwrap();
        if let Some(socket) = &mut live {
            if scenario.replacing() {
                deliver(socket, "old", "old", &OLD_KEY, "Retired association", 91);
            }
            deliver(socket, "new", claimant, &new_key, "New Sender", 90);
            if reconnect == Reconnect::Accepted {
                release.recv_timeout(WAIT).unwrap();
                deliver(
                    socket,
                    "new",
                    claimant,
                    &new_key,
                    "Replacement after rename",
                    92,
                );
                deliver(
                    socket,
                    "spare",
                    "spare",
                    &SPARE_KEY,
                    "Spare after rename",
                    93,
                );
            }
        }
        (live, new_key)
    });
    let core = Arc::new(
        Core::start(
            windows_app::platform_storage(directory.path().into()),
            true,
            || {},
        )
        .unwrap(),
    );
    let delivery_service = service.clone();
    let delivery = PairingOperation::start_on(
        &core,
        || Some(0),
        move || Some(delivery_service),
        PairingStart::Registered,
    );
    connected.recv_timeout(WAIT).unwrap();
    let expected = if old_name.is_some() {
        DeliveryStatus::Ready
    } else {
        DeliveryStatus::Unregistered
    };
    wait_for(
        || delivery.delivery_status() == expected,
        "connected Receiver did not report its Pairing readiness",
    );
    let add = PairingOperation::start_on(
        &core,
        || Some(0),
        move || Some(service),
        PairingStart::AddSender,
    );
    wait_for(
        || {
            let PairingProgress::Waiting { code, .. } = add.current() else {
                return false;
            };
            let qr = decode_qr(&code);
            assert_eq!(qr["receiverId"], "receiver-1");
            assert_eq!(qr["sessionId"], "add-1");
            qr_out.send(qr).unwrap();
            true
        },
        "add Sender never offered a QR",
    );
    let (old, spare) = before_promotion(&core, &delivery, &advance, reconnect, old_name);
    wait_for(
        || matches!(add.current(), PairingProgress::Completed { pairing_id } if pairing_id == "new-pairing"),
        "add Sender did not complete",
    );
    let stored: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    advance.send(()).unwrap();
    for sequence in 1..=held {
        assert_original(&core, "new-pairing", new_name, &body(sequence));
    }
    after_promotion(&core, &advance, reconnect, new_name, old.zip(spare));
    let (_live, new_key) = server.join().unwrap();
    let expected = if reconnect == Reconnect::Denied {
        DeliveryStatus::Credential
    } else {
        DeliveryStatus::Ready
    };
    wait_for(
        || delivery.delivery_status() == expected,
        &format!("expected {expected:?} after Pairing promotion"),
    );
    assert_eq!(
        stored["protected_receiver_token"],
        original["protected_receiver_token"]
    );
    assert_eq!(
        stored["active_pairings"].get("old-pairing"),
        original["active_pairings"]
            .get("old-pairing")
            .filter(|_| !scenario.replacing())
    );
    assert_eq!(
        stored["active_pairings"]["spare-pairing"],
        original["active_pairings"]["spare-pairing"]
    );
    assert_eq!(stored["active_pairings"]["new-pairing"]["name"], new_name);
    assert_eq!(
        dpapi::unprotect(&stored["active_pairings"]["new-pairing"]["protected_key"]),
        new_key
    );
    assert!(stored["provisional_pairing"].is_null());
    assert!(stored["enrollment"].is_null());
    add.shutdown();
    delivery.shutdown();
}

fn reconnect_delivery(
    reconnect: Reconnect,
    socket: Socket,
    tls: &native_tls::TlsAcceptor,
    listener: &TcpListener,
) -> Option<Socket> {
    match reconnect {
        Reconnect::Accepted => {
            drop(socket);
            let mut next = accept_delivery(accept(tls, listener));
            deliver(
                &mut next,
                "spare",
                "spare",
                &SPARE_KEY,
                "Spare after reconnect",
                83,
            );
            Some(next)
        }
        Reconnect::Denied => {
            drop(socket);
            let mut next = BufReader::new(accept(tls, listener));
            assert_eq!(
                read_request_parts(&mut next).0,
                "GET /v2/receiver/events HTTP/1.1\r\n"
            );
            write_response(
                next.get_mut(),
                "401 Unauthorized",
                &json!({"code":"credential_invalid"}),
            );
            None
        }
        Reconnect::KeepSocket => Some(socket),
    }
}

fn before_promotion(
    core: &Core,
    delivery: &PairingOperation,
    advance: &mpsc::Sender<()>,
    reconnect: Reconnect,
    old_name: Option<&str>,
) -> (Option<PopupSource>, Option<PopupSource>) {
    let old = old_name.map(|name| assert_original(core, "old-pairing", name, "Active Sender"));
    let spare = (reconnect != Reconnect::KeepSocket)
        .then(|| assert_original(core, "spare-pairing", SPARE_NAME, "Spare before reconnect"));
    assert_no_original(core);
    advance.send(()).unwrap();
    match reconnect {
        Reconnect::Accepted => {
            assert_original(core, "spare-pairing", SPARE_NAME, "Spare after reconnect");
        }
        Reconnect::Denied => wait_for(
            || delivery.delivery_status() == DeliveryStatus::Credential,
            "the replacement socket was denied",
        ),
        Reconnect::KeepSocket => return (old, spare),
    }
    assert!(old.as_ref().unwrap().is_active());
    assert!(spare.as_ref().unwrap().is_active());
    assert_no_original(core);
    advance.send(()).unwrap();
    (old, spare)
}

fn after_promotion(
    core: &Core,
    advance: &mpsc::Sender<()>,
    reconnect: Reconnect,
    new_name: &str,
    original_sources: Option<(PopupSource, PopupSource)>,
) {
    if reconnect == Reconnect::Denied {
        let (old, spare) = original_sources.unwrap();
        let update = |source| {
            Command::PopupUpdate(PopupUpdate {
                source,
                state: ExtractionState::Finished(Some("123456".into())),
            })
        };
        assert_eq!(
            core.commands.submit(update(old)).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        core.commands.submit(update(spare)).unwrap();
        return;
    }
    assert_original(core, "new-pairing", new_name, "New Sender");
    if reconnect == Reconnect::Accepted {
        let renamed = "Office";
        core.registration()
            .rename_sender("new-pairing", &renamed.encode_utf16().collect::<Vec<_>>())
            .unwrap();
        advance.send(()).unwrap();
        assert_original(core, "new-pairing", renamed, "Replacement after rename");
        assert_original(core, "spare-pairing", SPARE_NAME, "Spare after rename");
    }
}

fn assert_original(core: &Core, pairing_id: &str, label: &str, body: &str) -> PopupSource {
    let mut source = None;
    wait_for(
        || {
            while let Some(event) = core.next_event() {
                if let Event::Original(message) = event {
                    assert_eq!(message.original.pairing_id, pairing_id);
                    assert_eq!(message.sender_name, label);
                    assert_eq!(message.original.body, body);
                    source = Some(message.source);
                    return true;
                }
            }
            false
        },
        body,
    );
    source.unwrap()
}

fn assert_no_original(core: &Core) {
    assert!(
        std::iter::from_fn(|| core.next_event()).all(|event| !matches!(event, Event::Original(_)))
    );
}

fn body(sequence: u8) -> String {
    format!("Synthetic SMS {sequence}")
}

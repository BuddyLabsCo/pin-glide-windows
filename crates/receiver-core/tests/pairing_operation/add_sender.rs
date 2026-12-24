use std::{
    net::TcpListener,
    sync::{Arc, OnceLock, Weak},
};

use native_tls::TlsAcceptor;
use receiver_core::{DeliveryStatus, Event, ReceptionStartup, registration::RegistrationStore};

use super::*;

#[path = "add_sender/retirement.rs"]
mod retirement;

const OLD_KEY: [u8; 32] = [21; 32];
const SPARE_KEY: [u8; 32] = [22; 32];

struct Receiver {
    core: Arc<Core>,
    path: PathBuf,
    service: Service,
    settings: PairingSettings,
    listener: TcpListener,
    tls: TlsAcceptor,
    live: Socket,
    directory: tempfile::TempDir,
}

struct Claimed {
    operation: receiver_core::PairingOperation,
    events: Socket,
    state: Value,
    report: BufReader<Connection>,
    key: [u8; 32],
}

impl Claimed {
    fn report_receiver(&mut self) {
        self.state["receiverConfirmed"] = json!(true);
        write_response(self.report.get_mut(), "200 OK", &self.state);
    }

    fn report_sender(&mut self) {
        self.state["receiverConfirmed"] = json!(true);
        self.state["senderConfirmed"] = json!(true);
        self.state["state"] = json!("completed");
        send_state(&mut self.events, &self.state);
    }

    fn expect(&self, progress: PairingProgress) {
        wait_for(
            || self.operation.progress() == progress,
            "Add Sender outcome",
        );
    }
}

impl Receiver {
    fn start(wake: impl Fn(&Core) + Send + Sync + 'static) -> Self {
        Self::start_with(wake, |_| {})
    }

    fn start_with(
        wake: impl Fn(&Core) + Send + Sync + 'static,
        configure: impl FnOnce(&mut RegistrationStore),
    ) -> Self {
        let directory = tempdir().unwrap();
        let path = directory.path().join("registration.json");
        fs::write(&path, json!({
            "version":6, "receiver_id":"receiver-1",
            "protected_receiver_token":protect(RECEIVER_TOKEN.as_bytes()),
            "active_pairings":{
                "old-pairing":{"sender_id":"old-sender","name":"Original","protected_key":protect(&OLD_KEY)},
                "spare-pairing":{"sender_id":"spare-sender","name":"Spare","protected_key":protect(&SPARE_KEY)},
            }
        }).to_string()).unwrap();
        let mut store = RegistrationStore::from_storage(test_storage::storage(&directory));
        configure(&mut store);
        let observer = Arc::new(OnceLock::<Weak<Core>>::new());
        let on_wake = observer.clone();
        let core = Arc::new(
            Core::start_with_registration(store, true, move || {
                if let Some(core) = on_wake.get().and_then(Weak::upgrade) {
                    wake(&core);
                }
            })
            .unwrap(),
        );
        assert!(observer.set(Arc::downgrade(&core)).is_ok());
        let (listener, service) = listen();
        let tls = acceptor();
        let settings = settings();
        assert_eq!(
            core.start_reception(
                Some(service.clone()),
                &settings.connectivity,
                || Some(7),
                || None
            )
            .unwrap(),
            ReceptionStartup::Registered
        );
        let live = accept_delivery(respond_before_delivery(
            &tls,
            &listener,
            &json!({
                "items":[
                    {"pairingId":"old-pairing","senderId":"old-sender"},
                    {"pairingId":"spare-pairing","senderId":"spare-sender"},
                ]
            }),
        ));
        wait_for(
            || core.snapshot().delivery == DeliveryStatus::Ready,
            "registered Delivery",
        );
        Self {
            core,
            path,
            service,
            settings,
            listener,
            tls,
            live,
            directory,
        }
    }

    fn request(&self) -> Connection {
        accept(&self.tls, &self.listener)
    }

    fn start_add(&self) -> receiver_core::PairingOperation {
        self.core
            .start_pairing(
                Some(self.service.clone()),
                PairingStart::AddSender,
                self.settings.clone(),
            )
            .unwrap()
    }

    fn claim(&self, id: &str, pairing_id: &str, sender_id: &str) -> Claimed {
        let operation = self.start_add();
        self.accept_claim(
            operation,
            BufReader::new(self.request()),
            id,
            pairing_id,
            sender_id,
        )
    }

    fn accept_claim(
        &self,
        operation: receiver_core::PairingOperation,
        request: BufReader<Connection>,
        id: &str,
        pairing_id: &str,
        sender_id: &str,
    ) -> Claimed {
        let (events, state, key) = self.scan(&operation, request, id, pairing_id, sender_id);
        let report = accept_completion(self.request(), id);
        let staged = read_registration(&self.path);
        assert_eq!(
            staged["provisional_pairing"],
            json!({
                "session_id":id,"pairing_id":pairing_id,"sender_id":sender_id,
                "receiver_id":"receiver-1","protected_key":protect(&key),
            })
        );
        assert_ne!(staged["provisional_pairing"]["protected_key"], json!(key));
        Claimed {
            operation,
            events,
            state,
            report,
            key,
        }
    }

    fn scan(
        &self,
        operation: &receiver_core::PairingOperation,
        mut request: BufReader<Connection>,
        id: &str,
        pairing_id: &str,
        sender_id: &str,
    ) -> (Socket, Value, [u8; 32]) {
        let (line, headers, body) = read_request_parts(&mut request);
        assert_eq!(line, "POST /v2/pairing-sessions HTTP/1.1\r\n");
        assert_bearer(&headers, RECEIVER_TOKEN);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"mode":"add_sender","receiverId":"receiver-1"})
        );
        let mut state = snapshot(id, "awaiting_authorization", 300);
        state["mode"] = json!("add_sender");
        write_response(
            request.get_mut(),
            "201 Created",
            &json!({
                "session":state,"pairingToken":TOKEN,"pairingTokenExpiresAt":state["expiresAt"]
            }),
        );
        let mut events = accept_events(self.request(), id);
        send_state(&mut events, &state);
        wait_for(|| operation.qr().is_some(), "Add Sender QR");
        let qr = decode_qr(&operation.qr().unwrap().0);
        state = claim(state);
        state["pairingId"] = json!(pairing_id);
        state["senderId"] = json!(sender_id);
        send_state(&mut events, &state);
        let key = sender_handshake(&mut events, &qr);
        (events, state, key)
    }

    fn deliver(&mut self, pairing: &str, sender: &str, key: &[u8; 32], seq: u8, text: &str) {
        send_authenticated_delivery(
            &mut self.live,
            pairing,
            sender,
            key,
            (&seq.to_string(), seq),
            json!({"type":"verification_message","smsText":text}),
        );
        assert_receipt(&mut self.live, sender, &seq.to_string());
    }

    fn expect_original(&self, pairing: &str, name: &str, body: &str) {
        wait_for(
            || {
                for event in std::iter::from_fn(|| self.core.next_event()) {
                    if let Event::Original(sms) = event {
                        assert_eq!(sms.original.pairing_id, pairing);
                        assert_eq!(sms.sender_name, name);
                        assert_eq!(sms.original.body, body);
                        return true;
                    }
                }
                false
            },
            body,
        );
    }

    fn assert_no_originals(&self) {
        let original = std::iter::from_fn(|| self.core.next_event())
            .find(|event| matches!(event, Event::Original(_)));
        assert!(original.is_none(), "unexpected Original");
    }

    fn assert_registration(&self, expected: &Value) {
        let stored = read_registration(&self.path);
        for field in ["receiver_id", "protected_receiver_token", "active_pairings"] {
            assert_eq!(stored[field], expected[field], "{field}");
        }
        assert!(stored["provisional_pairing"].is_null());
    }
}

#[test]
fn adding_or_replacing_a_sender_keeps_delivery_and_releases_receipted_messages_in_order() {
    for (sender_id, name) in [("new-sender", "未命名设备"), ("old-sender", "Original")] {
        let mut receiver = Receiver::start(|_| {});
        let replacing = sender_id == "old-sender";
        let previous = read_registration(&receiver.path);
        let mut claimed = receiver.claim("completed", "new-pairing", sender_id);
        if replacing {
            claimed.report_sender();
        } else {
            claimed.report_receiver();
        }
        for seq in 1..=32 {
            receiver.deliver(
                "new-pairing",
                sender_id,
                &claimed.key,
                seq,
                &format!("Held {seq}"),
            );
        }
        send_authenticated_delivery(
            &mut receiver.live,
            "new-pairing",
            sender_id,
            &claimed.key,
            ("overflow", 33),
            json!({"type":"verification_message","smsText":"Unacknowledged"}),
        );
        receiver.deliver(
            "spare-pairing",
            "spare-sender",
            &SPARE_KEY,
            34,
            "Spare while held queue is full",
        );
        receiver.deliver(
            "old-pairing",
            "old-sender",
            &OLD_KEY,
            35,
            "Old association before commit",
        );
        receiver.expect_original("spare-pairing", "Spare", "Spare while held queue is full");
        receiver.expect_original("old-pairing", "Original", "Old association before commit");
        receiver.assert_no_originals();
        assert_eq!(claimed.operation.progress(), PairingProgress::Confirming);
        assert_eq!(
            read_registration(&receiver.path)["active_pairings"],
            previous["active_pairings"]
        );

        if replacing {
            claimed.report_receiver();
        } else {
            claimed.report_sender();
        }
        claimed.expect(PairingProgress::Completed {
            pairing_id: "new-pairing".into(),
        });
        receiver.deliver(
            "new-pairing",
            sender_id,
            &claimed.key,
            36,
            "Arrived after promotion",
        );
        for seq in 1..=32 {
            receiver.expect_original("new-pairing", name, &format!("Held {seq}"));
        }
        receiver.expect_original("new-pairing", name, "Arrived after promotion");

        let reopened = RegistrationStore::from_storage(test_storage::storage(&receiver.directory));
        assert_eq!(
            reopened.receiver_credential().unwrap().receiver_id(),
            "receiver-1"
        );
        let pairings = reopened.snapshot().unwrap().pairings;
        let names = pairings
            .iter()
            .map(|sender| (sender.pairing_id.as_str(), sender.name.as_str()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut expected =
            std::collections::BTreeMap::from([("new-pairing", name), ("spare-pairing", "Spare")]);
        if !replacing {
            expected.insert("old-pairing", "Original");
        }
        assert_eq!(names, expected);
        reopened
            .rename_sender("new-pairing", &"Office".encode_utf16().collect::<Vec<_>>())
            .unwrap();
        receiver.deliver("new-pairing", sender_id, &claimed.key, 37, "Renamed Sender");
        receiver.deliver(
            "spare-pairing",
            "spare-sender",
            &SPARE_KEY,
            38,
            "Spare after commit",
        );
        receiver.expect_original("new-pairing", "Office", "Renamed Sender");
        receiver.expect_original("spare-pairing", "Spare", "Spare after commit");
        receiver.assert_no_originals();
        let stored = read_registration(&receiver.path);
        assert_eq!(
            stored["protected_receiver_token"],
            previous["protected_receiver_token"]
        );
        assert!(stored["provisional_pairing"].is_null());
    }
}

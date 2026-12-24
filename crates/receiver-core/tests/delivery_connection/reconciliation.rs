use super::*;
use receiver_core::registration::{PairingReference, PairingSenders, RegistrationStatus};
use tokio::sync::oneshot;

const SURVIVOR: &str = r#"{"items":[{"pairingId":"fixture-pairing","senderId":"fixture-sender"}]}"#;
const BOTH: &str = r#"{"items":[{"pairingId":"fixture-pairing","senderId":"fixture-sender"},{"pairingId":"removed-pairing","senderId":"removed-sender"}]}"#;
const EMPTY: &str = r#"{"items":[]}"#;

#[test]
fn registered_startup_reconciles_while_delivery_is_offline() {
    let (directory, core) = registered_core();
    let path = directory.path().join("registration.json");
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let survivor = saved["active_pairings"]["fixture-pairing"].clone();
    saved["active_pairings"]["removed-pairing"] = json!({
        "sender_id": "removed-sender", "name": "Old Phone", "protected_key": survivor["protected_key"]
    });
    saved["active_pairings"]["replayed-pairing"] = json!({
        "sender_id": "replayed-sender", "name": "Journaled Phone", "protected_key": survivor["protected_key"]
    });
    fs::write(&path, saved.to_string()).unwrap();
    let journal = path.with_extension("cleanup.json");
    fs::write(&journal, json!([{"PairingRemoved":{
        "receiver_id":"fixture-receiver", "pairing_id":"replayed-pairing", "sender_id":"replayed-sender"
    }}]).to_string()).unwrap();

    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (stop, stopped) = mpsc::channel();
    let (refreshed, refresh) = tokio::sync::oneshot::channel();
    let peer = thread::spawn(move || {
        let tls = tls::acceptor();
        let snapshot = query(&listener, &tls);
        assert!(!journal.exists());
        reply(snapshot, "200 OK", SURVIVOR).unwrap();
        let stream = tls.accept(tls::accept_loopback(&listener)).unwrap();
        let _socket = socket::accept_socket(stream, "/v2/receiver/events", FIXTURE_TOKEN);
        respond(&listener, &tls, "200 OK", SURVIVOR);
        refreshed.send(()).unwrap();
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let credential = core.registration().receiver_credential().unwrap();
    let source = ConnectivitySource::new(Connectivity {
        suspended: true,
        ..Default::default()
    });
    let host = SyntheticDisplay(&core);
    core.run(async {
        let mut worker = DeliveryWorker::default();
        let queue = worker.start_authenticated(core.registration(), "fixture-receiver", Default::default(), OriginalTarget::Events(core.commands.clone()), || None);
        let mut connections = ConnectionLoop::new(source.subscribe());
        timeout(Duration::from_secs(8), async {
            tokio::select! {
                () = connections.receive_registered(&service, &credential, &host, queue) => panic!("registered delivery exited"),
                () = async {
                    loop {
                        let snapshot = core.registration().snapshot().unwrap();
                        if snapshot.pairings.len() == 1 {
                            assert_eq!(snapshot.status, RegistrationStatus::Registered);
                            assert_eq!(snapshot.pairings[0].name, "Fixture");
                            assert!(!snapshot.pairings[0].needs_repair);
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    assert_ne!(core.snapshot().delivery, DeliveryStatus::Ready);
                    source.set_suspended(false);
                    while core.snapshot().delivery != DeliveryStatus::Ready {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    refresh.await.unwrap();
                } => {}
            }
        }).await.unwrap();
        worker.finish(std::future::pending()).await;
    });
    drop(core);
    stop.send(()).unwrap();
    peer.join().unwrap();
    let reopened = Core::start(platform::storage(&directory), true, || {}).unwrap();
    assert_eq!(
        reopened.registration().snapshot().unwrap().pairings.len(),
        1
    );
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(saved["active_pairings"]["fixture-pairing"], survivor);
}

fn respond(
    listener: &std::net::TcpListener,
    tls: &native_tls::TlsAcceptor,
    status: &str,
    body: &str,
) {
    reply(query(listener, tls), status, body).unwrap();
}

fn query(listener: &std::net::TcpListener, tls: &native_tls::TlsAcceptor) -> impl Write + use<> {
    let mut stream = BufReader::new(tls.accept(tls::accept_loopback(listener)).unwrap());
    let (request, headers, body_sent) = socket::read_request_parts(&mut stream);
    assert_eq!(request, "GET /v2/receiver/pairings HTTP/1.1\r\n");
    assert!(headers.iter().any(|header| {
        header.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("authorization")
                && value.trim() == format!("Bearer {FIXTURE_TOKEN}")
        })
    }));
    assert!(body_sent.is_empty());
    stream.into_inner()
}

fn reply(mut stream: impl Write, status: &str, body: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

fn two_senders(core: &Core) {
    let path = core.registration().path();
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    saved["active_pairings"]["removed-pairing"] = json!({
        "sender_id": "removed-sender", "name": "Old Phone", "protected_key": (core.storage().protect)(&[8; 32]).unwrap()
    });
    fs::write(path, saved.to_string()).unwrap();
}

fn pairings(core: &Core) -> Vec<String> {
    core.registration()
        .snapshot()
        .unwrap()
        .pairings
        .into_iter()
        .map(|entry| entry.pairing_id)
        .collect()
}

async fn wait_for(mut predicate: impl FnMut() -> bool) {
    while !predicate() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn run_registered(
    core: &Core,
    service: &Service,
    power: &ConnectivitySource,
    verify: impl Future<Output = ()>,
) {
    let credential = core.registration().receiver_credential().unwrap();
    core.run(async {
        let mut worker = DeliveryWorker::default();
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let senders = core
            .registration()
            .watch_pairing_senders(credential.receiver_id(), &inbox)
            .unwrap();
        let queue = worker.start_authenticated(
            core.registration(),
            credential.receiver_id(),
            inbox.clone(),
            OriginalTarget::Events(core.commands.clone()),
            || None,
        );
        let host = LiveDisplay {
            core,
            worker: &worker,
            inbox,
            senders,
        };
        let mut connections = ConnectionLoop::new(power.subscribe());
        timeout(Duration::from_secs(18), async {
            tokio::select! {
                () = verify => {}
                () = connections.receive_registered(service, &credential, &host, queue) => {
                    assert_eq!(core.snapshot().delivery, DeliveryStatus::Credential);
                }
            }
        })
        .await
        .unwrap();
        worker.finish(std::future::pending()).await;
    });
}

struct LiveDisplay<'a> {
    core: &'a Core,
    worker: &'a DeliveryWorker,
    inbox: Arc<Mutex<Inbox>>,
    senders: Arc<PairingSenders>,
}

impl DeliveryHost for LiveDisplay<'_> {
    fn unlocked_epoch(&self) -> Option<u64> {
        Some(0)
    }

    fn delivery_status(&self, status: DeliveryStatus) {
        SyntheticDisplay(self.core).delivery_status(status);
    }

    fn control(&self, kind: &str, text: &str) -> Result<(), DeliveryStatus> {
        self.worker
            .apply_control(
                self.core.registration(),
                "fixture-receiver",
                Some(&self.senders),
                &self.inbox,
                kind,
                text,
            )
            .map(drop)
    }

    fn hold(&self, text: &str, sender_id: Option<&str>) -> bool {
        receiver_core::service::delivery::hold_pending_delivery(
            self.core.registration(),
            "fixture-receiver",
            text,
            sender_id,
        )
    }
}

fn offline() -> ConnectivitySource {
    ConnectivitySource::new(Connectivity {
        suspended: true,
        ..Default::default()
    })
}

#[test]
fn reconnect_retries_failed_snapshots_and_accepts_an_empty_list_on_a_live_socket() {
    let (directory, core) = registered_core();
    two_senders(&core);
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let power = offline();
    let (startup, started) = oneshot::channel();
    let (outage, disconnect) = mpsc::channel();
    let (failures, failed) = oneshot::channel();
    let (release, released) = mpsc::channel();
    let (empty, clear) = mpsc::channel();
    let (pinged, ping) = oneshot::channel();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let tls = tls::acceptor();
        let upgrade = || {
            socket::accept_socket(
                tls.accept(tls::accept_loopback(&listener)).unwrap(),
                "/v2/receiver/events",
                FIXTURE_TOKEN,
            )
        };
        respond(&listener, &tls, "200 OK", BOTH);
        startup.send(()).unwrap();
        let mut first = upgrade();
        respond(&listener, &tls, "200 OK", BOTH);
        disconnect.recv_timeout(Duration::from_secs(5)).unwrap();
        first.close(None).unwrap();
        let mut second = upgrade();
        respond(&listener, &tls, "503 Service Unavailable", EMPTY);
        let mut truncated = query(&listener, &tls);
        write!(
            truncated,
            "HTTP/1.1 200 OK\r\nContent-Length: 50\r\nConnection: close\r\n\r\n{EMPTY}"
        )
        .unwrap();
        drop(truncated);
        let fresh = query(&listener, &tls);
        failures.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(5)).unwrap();
        reply(fresh, "200 OK", SURVIVOR).unwrap();
        second.send(readiness::fixture_frame()).unwrap();
        let receipt = second.read().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(receipt.to_text().unwrap()).unwrap()["messageId"],
            "readiness"
        );
        clear.recv_timeout(Duration::from_secs(5)).unwrap();
        second.close(None).unwrap();
        let mut third = upgrade();
        respond(&listener, &tls, "200 OK", EMPTY);
        third.send(Message::Ping(vec![42].into())).unwrap();
        assert_eq!(third.read().unwrap(), Message::Pong(vec![42].into()));
        pinged.send(()).unwrap();
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    run_registered(&core, &service, &power, async {
        started.await.unwrap();
        power.set_suspended(false);
        wait_for(|| core.snapshot().delivery == DeliveryStatus::Ready).await;
        outage.send(()).unwrap();
        failed.await.unwrap();
        assert_eq!(pairings(&core), ["fixture-pairing", "removed-pairing"]);
        release.send(()).unwrap();
        wait_for(|| pairings(&core) == ["fixture-pairing"]).await;
        wait_for(|| std::iter::from_fn(|| core.next_event()).any(|event| matches!(event, Event::Original(message) if message.original.body == "Synthetic status fixture" && message.sender_name == "Fixture"))).await;
        empty.send(()).unwrap();
        ping.await.unwrap();
        wait_for(|| {
            pairings(&core).is_empty() && core.snapshot().delivery == DeliveryStatus::Unregistered
        })
        .await;
        assert!(core.registration().receiver_credential().is_ok());
    });
    stop.send(()).unwrap();
    server.join().unwrap();
    drop(core);
    let reopened = Core::start(platform::storage(&directory), true, || {}).unwrap();
    assert!(pairings(&reopened).is_empty());
    assert!(reopened.registration().receiver_credential().is_ok());
}

#[test]
fn live_removal_and_add_sender_promotion_supersede_in_flight_snapshots() {
    let (_directory, core) = registered_core();
    two_senders(&core);
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let power = offline();
    let (startup, started) = oneshot::channel();
    let (query_two, second) = oneshot::channel();
    let (superseded, sent) = oneshot::channel();
    let (apply, applied) = mpsc::channel();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let tls = tls::acceptor();
        respond(&listener, &tls, "200 OK", BOTH);
        startup.send(()).unwrap();
        let mut delivery = socket::accept_socket(
            tls.accept(tls::accept_loopback(&listener)).unwrap(),
            "/v2/receiver/events",
            FIXTURE_TOKEN,
        );
        let before_removal = query(&listener, &tls);
        delivery.send(Message::text(json!({
            "type": "pairing_removed", "version": 2, "pairingId": "removed-pairing", "senderId": "removed-sender"
        }).to_string())).unwrap();
        let before_promotion = query(&listener, &tls);
        query_two.send(()).unwrap();
        let fresh = query(&listener, &tls);
        let _ = reply(before_removal, "200 OK", BOTH);
        let _ = reply(before_promotion, "200 OK", SURVIVOR);
        delivery.send(Message::Ping(vec![11].into())).unwrap();
        assert_eq!(delivery.read().unwrap(), Message::Pong(vec![11].into()));
        superseded.send(()).unwrap();
        applied.recv_timeout(Duration::from_secs(5)).unwrap();
        let promoted = r#"{"items":[{"pairingId":"fixture-pairing","senderId":"fixture-sender"},{"pairingId":"new-pairing","senderId":"new-sender"},{"pairingId":"repair","senderId":"removed-sender"}]}"#;
        reply(fresh, "200 OK", promoted).unwrap();
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    run_registered(&core, &service, &power, async {
        started.await.unwrap();
        power.set_suspended(false);
        second.await.unwrap();
        let reference = PairingReference {
            session_id: "add",
            receiver_id: "fixture-receiver",
            pairing_id: "new-pairing",
            sender_id: "new-sender",
        };
        let store = core.registration();
        store
            .commit_provisional(&reference, &[9; 32], true)
            .unwrap();
        assert_eq!(
            store
                .finish_add_sender("add", "fixture-receiver", true)
                .unwrap()
                .as_deref(),
            Some("new-pairing")
        );
        sent.await.unwrap();
        assert_eq!(pairings(&core), ["fixture-pairing", "new-pairing"]);
        apply.send(()).unwrap();
        wait_for(|| pairings(&core) == ["fixture-pairing", "new-pairing", "repair"]).await;
        let devices = store.snapshot().unwrap().pairings;
        assert!(!devices[1].needs_repair);
        assert!(devices[2].needs_repair);
    });
    stop.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn startup_accepts_401_headers_with_no_pairings_and_a_stalled_body() {
    let (directory, core) = registered_core();
    let path = core.registration().path();
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    saved["active_pairings"] = json!({});
    fs::write(path, saved.to_string()).unwrap();
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut request = query(&listener, &tls::acceptor());
        request
            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 100\r\n\r\n")
            .unwrap();
        request.flush().unwrap();
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    run_registered(&core, &service, &offline(), std::future::pending());
    stop.send(()).unwrap();
    server.join().unwrap();
    assert_eq!(
        core.registration().snapshot().unwrap().status,
        RegistrationStatus::MissingCredential
    );
    drop(core);
    let reopened = Core::start(platform::storage(&directory), true, || {}).unwrap();
    assert_eq!(
        reopened.registration().snapshot().unwrap().status,
        RegistrationStatus::MissingCredential
    );
}

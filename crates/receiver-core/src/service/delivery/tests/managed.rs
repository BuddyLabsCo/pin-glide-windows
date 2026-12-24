use std::{
    fs,
    io::{BufReader, Write},
    sync::{Arc, Mutex, OnceLock, Weak, mpsc},
    thread,
    time::Duration,
};

use serde_json::json;
use tokio_tungstenite::tungstenite::error::ProtocolError;

use super::*;
use crate::{
    Core, DeliveryObserver, Event, ReceptionStartup, Storage,
    service::tests::{socket, tls},
};

#[path = "../../../../tests/support/delivery_sender.rs"]
mod delivery_sender;

const TOKEN: &str = "shutdown-fixture";
const KEY: [u8; 32] = [29; 32];
const DEADLINE: Duration = Duration::from_secs(6);

struct PausedKey {
    entered: Option<mpsc::Sender<()>>,
    release: Option<mpsc::Receiver<()>>,
    lookups: usize,
}

static PAUSE: Mutex<Option<PausedKey>> = Mutex::new(None);

struct Display(Arc<DeliveryObserver>);

impl DeliveryHost for Display {
    fn unlocked_epoch(&self) -> Option<u64> {
        Some(2)
    }

    fn delivery_status(&self, status: DeliveryStatus) {
        self.0.publish(status);
    }
}

#[test]
fn core_closes_and_joins_registered_and_promoted_reception_with_a_blocked_key_lookup() {
    for promoted in [false, true] {
        shutdown_with_backlog(promoted);
    }
}

fn shutdown_with_backlog(promoted: bool) {
    let directory = tempfile::tempdir().unwrap();
    let storage = Storage {
        directory: directory.path().to_owned(),
        protect: |bytes| Ok(bytes.to_vec()),
        unprotect: |bytes| {
            if bytes == KEY {
                let resume = PAUSE.lock().unwrap().as_mut().and_then(|pause| {
                    pause.lookups += 1;
                    pause
                        .entered
                        .take()
                        .map(|entered| (entered, pause.release.take().unwrap()))
                });
                if let Some((entered, resume)) = resume {
                    entered.send(()).unwrap();
                    resume.recv_timeout(DEADLINE).unwrap();
                }
            }
            Ok(zeroize::Zeroizing::new(bytes.to_vec()))
        },
    };
    fs::write(directory.path().join("registration.json"), json!({
        "version": 4, "receiver_id": "receiver", "protected_receiver_token": TOKEN.as_bytes(),
        "active_pairings": {"pair": {"sender_id": "sender", "name": "Fixture", "protected_key": KEY}}
    }).to_string()).unwrap();
    let receiver = Arc::new(OnceLock::<Weak<Core>>::new());
    let (published, originals) = mpsc::channel();
    let wake_receiver = receiver.clone();
    let core = Arc::new(
        Core::start(storage, true, move || {
            if let Some(core) = wake_receiver.get().and_then(Weak::upgrade) {
                while let Some(event) = core.next_event() {
                    if let Event::Original(message) = event {
                        let _ = published.send(message.original.body);
                    }
                }
            }
        })
        .unwrap(),
    );
    receiver.set(Arc::downgrade(&core)).unwrap();
    assert!(matches!(core.next_event(), Some(Event::State(_))));
    let power = ConnectivitySource::new(Connectivity {
        suspended: !promoted,
        ..Default::default()
    });
    let (listener, origin) = tls::listen("localhost");
    let service = Service::with_trusted_root(&origin, tls::TEST_CA).unwrap();
    let (preflight, queried) = mpsc::channel();
    let (deliver, delivering) = mpsc::channel();
    let (queued, backlog) = mpsc::channel();
    let (closed, closure) = mpsc::channel();
    let peer = thread::spawn(move || {
        let tls = tls::acceptor();
        let accept = || {
            tls.accept(tls::accept_loopback_with_timeout(&listener, DEADLINE))
                .unwrap()
        };
        if !promoted {
            reply_to_snapshot(accept());
            preflight.send(()).unwrap();
        }
        let mut delivery = socket::accept_socket(accept(), "/v2/receiver/events", TOKEN);
        reply_to_snapshot(accept());
        let sender = delivery_sender::DeliverySender {
            receiver: "receiver",
            sender: "sender",
            pairing: "pair",
            key: KEY,
        };
        sender.send_and_expect_receipt(&mut delivery, 1, "before shutdown");
        delivering.recv_timeout(DEADLINE).unwrap();
        sender.send_and_expect_receipt(&mut delivery, 2, "blocked lookup");
        sender.send_and_expect_receipt(&mut delivery, 3, "backlog");
        queued.send(()).unwrap();
        let disconnected = delivery.read();
        assert!(
            matches!(
                disconnected,
                Ok(Message::Close(_))
                    | Err(SocketError::ConnectionClosed
                        | SocketError::Protocol(ProtocolError::ResetWithoutClosingHandshake))
            ),
            "{disconnected:?}"
        );
        closed.send(()).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    });

    if promoted {
        core.run(async {
            let credential = core.registration().receiver_credential().unwrap();
            let mut reception = Reception::new(&service, credential, power.subscribe(), || None);
            let socket = reception.open_enrollment(|_| {}).await.unwrap();
            let observer = Arc::new(core.commands.begin_delivery().unwrap());
            let finished = core
                .adopt_reception(
                    reception,
                    socket,
                    observer.clone(),
                    Display(observer),
                    (
                        Arc::default(),
                        OriginalTarget::Events(core.commands.clone()),
                    ),
                )
                .unwrap();
            drop(finished);
        });
    } else {
        assert_eq!(
            core.start_reception(Some(service), &power, || Some(2), || None)
                .unwrap(),
            ReceptionStartup::Registered
        );
        queried.recv_timeout(DEADLINE).unwrap();
        power.set_suspended(false);
    }
    let deadline = std::time::Instant::now() + DEADLINE;
    while core.snapshot().delivery != DeliveryStatus::Ready {
        assert!(
            std::time::Instant::now() < deadline,
            "Core never became ready"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(originals.recv_timeout(DEADLINE).unwrap(), "before shutdown");
    let (enter, entered) = mpsc::channel();
    let (release, released) = mpsc::channel();
    *PAUSE.lock().unwrap() = Some(PausedKey {
        entered: Some(enter),
        release: Some(released),
        lookups: 0,
    });
    deliver.send(()).unwrap();
    entered.recv_timeout(DEADLINE).unwrap();
    backlog.recv_timeout(DEADLINE).unwrap();
    thread::scope(|scope| {
        let (finished, stopped) = mpsc::channel();
        let core = &core;
        scope.spawn(move || {
            if promoted {
                core.stop_reception();
            } else {
                core.stop();
            }
            finished.send(()).unwrap();
        });
        let socket_closed = closure.recv_timeout(DEADLINE);
        let waiting_for_worker = stopped.recv_timeout(Duration::from_millis(100));
        release.send(()).unwrap();
        socket_closed.unwrap();
        assert_eq!(waiting_for_worker, Err(mpsc::RecvTimeoutError::Timeout));
        stopped.recv_timeout(DEADLINE).unwrap();
    });
    peer.join().unwrap();
    assert_eq!(PAUSE.lock().unwrap().take().unwrap().lookups, 1);
    assert_eq!(originals.try_recv(), Err(mpsc::TryRecvError::Empty));
}

fn reply_to_snapshot(stream: impl std::io::Read + Write) {
    let mut stream = BufReader::new(stream);
    let (request, headers, _) = socket::read_request_parts(&mut stream);
    assert_eq!(request, "GET /v2/receiver/pairings HTTP/1.1\r\n");
    assert!(headers.iter().any(|header| header.eq_ignore_ascii_case("Authorization: Bearer shutdown-fixture\r\n")));
    let body = r#"{"items":[{"pairingId":"pair","senderId":"sender"}]}"#;
    write!(stream.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    stream.get_mut().flush().unwrap();
}

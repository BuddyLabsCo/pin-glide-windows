use std::{sync::mpsc, time::Duration};

use tokio::{
    sync::oneshot,
    time::{Instant, timeout},
};

use super::*;
use crate::{
    fixture::{acceptor, listen, socket, tls::accept_loopback_with_timeout},
    service::pairing_operation::tests::progress_channel,
};
use receiver_core::{
    DeliveryStatus, registration::ReceiverCredential, service::delivery::Reception,
};

#[tokio::test]
async fn an_unanswered_resume_probe_replaces_the_socket_without_backoff() {
    const TOKEN: &str = "fixture-r";
    let (listener, service) = listen();
    let (replacement, replaced) = oneshot::channel();
    let (stop, stopped) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let acceptor = acceptor();
        let accept = || {
            let stream = acceptor
                .accept(accept_loopback_with_timeout(
                    &listener,
                    Duration::from_secs(8),
                ))
                .unwrap();
            socket::accept_socket(stream, "/v2/receiver/events", TOKEN)
        };
        let mut unresponsive = accept();
        let probe = unresponsive.read().unwrap();
        assert!(probe.is_ping());
        let started = Instant::now();
        let _replacement = accept();
        replacement.send(started.elapsed()).unwrap();
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("registration.json");
    std::fs::write(
        &path,
        r#"{"version":4,"active_pairings":{"fixture":{"sender_id":"sender","protected_key":[]}}}"#,
    )
    .unwrap();
    let store = crate::storage::registration_at(path);
    let (updates, _) = progress_channel();
    let mut status = updates.delivery.subscribe();
    let power = ConnectivitySource::default();
    let mut reconnect = Reception::new(
        &service,
        ReceiverCredential::new("fixture", TOKEN).unwrap(),
        power.subscribe(),
        || None,
    );
    let connection = reconnect
        .open_enrollment(|status| updates.delivery_status(status))
        .await
        .unwrap();
    let (end, ending) = oneshot::channel();
    timeout(Duration::from_secs(8), async {
        tokio::join!(
            updates.receive(&mut reconnect, &store, Some(connection), async {
                let _ = ending.await;
            }),
            async {
                status
                    .wait_for(|status| *status == DeliveryStatus::Unregistered)
                    .await
                    .unwrap();
                power.set_suspended(true);
                status
                    .wait_for(|status| *status == DeliveryStatus::Suspended)
                    .await
                    .unwrap();
                power.set_suspended(false);
                let elapsed = replaced.await.unwrap();
                assert!(
                    elapsed < Duration::from_millis(5700),
                    "replacement took {elapsed:?}"
                );
                status
                    .wait_for(|status| *status == DeliveryStatus::Unregistered)
                    .await
                    .unwrap();
                end.send(()).unwrap();
            }
        );
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    server.join().unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn a_resume_close_reconnects_before_the_authentication_backlog_drains() {
    use serde_json::json;
    use tokio_tungstenite::tungstenite::Message;

    const TOKEN: &str = "fixture-r";
    let (listener, service) = listen();
    let (replacement, replaced) = oneshot::channel();
    let (receipt_sent, receipt_received) = oneshot::channel();
    let (continue_sending, may_send) = mpsc::channel();
    let (stop, stopped) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let acceptor = acceptor();
        let accept = || {
            let stream = acceptor
                .accept(accept_loopback_with_timeout(
                    &listener,
                    Duration::from_secs(5),
                ))
                .unwrap();
            socket::accept_socket(stream, "/v2/receiver/events", TOKEN)
        };
        let mut first = accept();
        send_sms(&mut first, 1, "first");
        receipt_sent.send(()).unwrap();
        assert!(first.read().unwrap().is_ping());
        first.send(Message::Close(None)).unwrap();
        let mut second = accept();
        replacement.send(()).unwrap();
        may_send.recv_timeout(Duration::from_secs(5)).unwrap();
        send_sms(&mut second, 2, "second");
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("registration.json");
    let store = crate::storage::registration_at(path.clone());
    std::fs::write(
        &path,
        json!({
            "version": 4,
            "receiver_id": "fixture",
            "active_pairings": {
                "pairing": {
                    "sender_id": "sender",
                    "name": "Fixture",
                    "protected_key": (store.storage().protect)(&[b'K'; 32]).unwrap(),
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let (mut updates, _) = progress_channel();
    let (send, mut originals) = tokio::sync::mpsc::unbounded_channel();
    updates.original_target = receiver_core::service::delivery::OriginalTarget::Host(
        std::sync::Arc::new(move |message| send.send(message.original).unwrap()),
    );
    let inbox = updates.inbox.clone();
    let (blocked, held) = oneshot::channel();
    let (release, released) = mpsc::channel();
    let block_authentication = std::thread::spawn(move || {
        let guard = inbox.lock().unwrap();
        blocked.send(()).unwrap();
        let _ = released.recv();
        drop(guard);
    });
    held.await.unwrap();
    let mut status = updates.delivery.subscribe();
    let power = ConnectivitySource::default();
    let mut reconnect = Reception::new(
        &service,
        ReceiverCredential::new("fixture", TOKEN).unwrap(),
        power.subscribe(),
        || None,
    );
    let connection = reconnect
        .open_enrollment(|status| updates.delivery_status(status))
        .await
        .unwrap();
    let (end, ending) = oneshot::channel();
    timeout(Duration::from_secs(4), async {
        tokio::join!(
            updates.receive(&mut reconnect, &store, Some(connection), async {
                let _ = ending.await;
            }),
            async {
                receipt_received.await.unwrap();
                status
                    .wait_for(|status| *status == DeliveryStatus::Ready)
                    .await
                    .unwrap();
                power.set_suspended(true);
                status
                    .wait_for(|status| *status == DeliveryStatus::Suspended)
                    .await
                    .unwrap();
                power.set_suspended(false);
                replaced.await.unwrap();
                release.send(()).unwrap();
                let first = originals.recv().await.unwrap();
                assert_eq!(first.body, "first");
                continue_sending.send(()).unwrap();
                let second = originals.recv().await.unwrap();
                assert_eq!(second.body, "second");
                assert!(second.arrival.order > first.arrival.order);
                assert_eq!(first.source_time, second.source_time);
                assert_eq!(updates.inbox.lock().unwrap().latest(), None);
                end.send(()).unwrap();
            }
        );
    })
    .await
    .unwrap();
    block_authentication.join().unwrap();
    stop.send(()).unwrap();
    server.join().unwrap();
}

#[cfg(windows)]
fn send_sms(
    socket: &mut tokio_tungstenite::tungstenite::WebSocket<
        native_tls::TlsStream<std::net::TcpStream>,
    >,
    sequence: u8,
    text: &str,
) {
    use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::Message;

    let nonce = [sequence; 12];
    let cipher = Aes256Gcm::new_from_slice(&[b'K'; 32]).unwrap();
    let sms = json!({
        "type": "verification_message", "smsText": text, "receivedAt": "2026-11-23T00:00:00Z",
    });
    let ciphertext = cipher
        .encrypt(&Nonce::from(nonce), sms.to_string().as_bytes())
        .unwrap();
    let message_id = sequence.to_string();
    socket.send(Message::text(json!({
        "type": "delivery", "version": 2, "cryptoVersion": 1, "nonce": STANDARD.encode(nonce),
        "ciphertext": STANDARD.encode(ciphertext), "messageId": message_id,
        "receiverId": "fixture", "pairingId": "pairing", "senderId": "sender",
    }).to_string())).unwrap();
    let frame = socket.read().unwrap();
    let receipt: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(
        receipt,
        json!({
            "type": "receipt", "version": 2, "senderId": "sender", "messageId": message_id,
        })
    );
}

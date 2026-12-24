use std::time::Duration;

use receiver_core::{
    DeliveryStatus,
    registration::ReceiverCredential,
    service::delivery::{ConnectivitySource, Reception},
};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
#[tokio::test]
async fn checks_the_existing_socket_after_resume() {
    use std::sync::mpsc;
    use tokio::sync::oneshot;

    use crate::{
        fixture::{acceptor, listen, socket, tls::accept_loopback},
        service::pairing_operation::tests::progress_channel,
    };

    const TOKEN: &str = "fixture-r";
    let (listener, service) = listen();
    let (acknowledged, pong) = oneshot::channel();
    let (stop, stopped) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let stream = acceptor().accept(accept_loopback(&listener)).unwrap();
        let mut socket = socket::accept_socket(stream, "/v2/receiver/events", TOKEN);
        assert!(matches!(socket.read().unwrap(), Message::Ping(_)));
        socket.flush().unwrap();
        acknowledged.send(()).unwrap();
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
    let power = ConnectivitySource::default();
    let (updates, _progress) = progress_channel();
    let mut status = updates.delivery.subscribe();
    let credential = ReceiverCredential::new("fixture", TOKEN).unwrap();
    let mut receiver = Reception::new(&service, credential, power.subscribe(), || None);
    let connection = receiver
        .open_enrollment(|status| updates.delivery_status(status))
        .await
        .unwrap();
    let (end, ending) = oneshot::channel();
    timeout(Duration::from_secs(5), async {
        tokio::join!(
            updates.receive(&mut receiver, &store, Some(connection), async {
                let _ = ending.await;
            }),
            async {
                power.set_suspended(true);
                status
                    .wait_for(|state| *state == DeliveryStatus::Suspended)
                    .await
                    .unwrap();
                power.set_suspended(false);
                pong.await.unwrap();
                status
                    .wait_for(|state| *state == DeliveryStatus::Unregistered)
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

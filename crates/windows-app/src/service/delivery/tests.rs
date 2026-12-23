use std::time::Duration;

use super::*;
use crate::service::reconnect::Connectivity;
use receiver_core::service::delivery::DeliveryConnection;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
#[tokio::test]
async fn checks_the_existing_socket_after_resume() {
    use std::sync::mpsc;
    use tokio::sync::oneshot;

    use crate::service::{
        pairing_operation::tests::progress_channel,
        tests::{accept_loopback, acceptor, listen, local_service, socket},
    };

    const TOKEN: &str = "fixture-r";
    let (listener, origin) = listen("localhost");
    let service = local_service(&origin);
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
    let connection = DeliveryConnection::open(&service, TOKEN).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("registration.json");
    std::fs::write(
        &path,
        r#"{"version":4,"active_pairings":{"fixture":{"sender_id":"sender","protected_key":[]}}}"#,
    )
    .unwrap();
    let store = RegistrationStore::new(path);
    let (power, mut state) = watch::channel(Connectivity::default());
    let (updates, _progress) = progress_channel();
    let mut status = updates.delivery.subscribe();
    let authenticate = start_processing(&store, &updates, "fixture".into());
    let run = async {
        connection
            .run(
                &authenticate,
                &mut ReceiverPower(&mut state),
                &authenticate.queue,
            )
            .await
    };
    timeout(Duration::from_secs(5), async {
        tokio::select! {
            loss = run => panic!("socket ended before the resume check: {loss:?}"),
            () = async {
                power.send_modify(|state| state.suspended = true);
                status.wait_for(|state| *state == DeliveryStatus::Suspended).await.unwrap();
                power.send_modify(|state| {
                    state.suspended = false;
                    state.resumes += 1;
                });
                pong.await.unwrap();
                status.wait_for(|state| *state == DeliveryStatus::Ready).await.unwrap();
            } => {}
        }
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    server.join().unwrap();
}

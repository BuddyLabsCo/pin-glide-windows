use std::{
    pin::Pin,
    task::{Context, Poll},
};

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use tokio::time::{Instant, timeout};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Error as SocketError, Message, protocol::Role},
};

use super::*;
mod extraction;
mod fixtures;
mod policy_close;
mod processing;
mod readiness;
mod reconciliation;

#[tokio::test]
async fn delivery_worker_joins_after_cancellation_with_an_open_queue() {
    let mut worker = DeliveryWorker::default();
    let (started, running) = tokio::sync::oneshot::channel();
    let (finished, mut joined) = tokio::sync::oneshot::channel();
    let _queue = worker.start(None, move |_deliveries, cancelled| async move {
        started.send(()).unwrap();
        cancelled.cancelled().await;
        finished.send(()).unwrap();
    });
    running.await.unwrap();
    timeout(WRITE_LIMIT, worker.finish(async {})).await.unwrap();
    joined.try_recv().unwrap();
}

#[tokio::test]
async fn delivery_worker_retains_its_task_if_finishing_is_interrupted() {
    let mut worker = DeliveryWorker::default();
    let (cancelled, stopping) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let (finished, mut joined) = tokio::sync::oneshot::channel();
    let _queue = worker.start(None, move |_deliveries, cancel| async move {
        cancel.cancelled().await;
        cancelled.send(()).unwrap();
        released.await.unwrap();
        finished.send(()).unwrap();
    });
    timeout(WRITE_LIMIT, async {
        tokio::select! {
            () = worker.finish(async {}) => panic!("the task was still running"),
            result = stopping => result.unwrap(),
        }
    })
    .await
    .unwrap();
    let finish = worker.finish(std::future::pending());
    tokio::pin!(finish);
    tokio::select! {
        biased;
        () = &mut finish => panic!("the interrupted finish lost its task"),
        () = tokio::task::yield_now() => {}
    }
    release.send(()).unwrap();
    timeout(WRITE_LIMIT, finish).await.unwrap();
    joined.try_recv().unwrap();
}

#[tokio::test]
async fn attempts_the_receipt_before_handing_off_authentication() {
    for fail in [false, true] {
        let (queue, mut deliveries) = DeliveryQueue::channel();
        let (attempted, receipt_attempt) = tokio::sync::oneshot::channel();
        let socket = ReceiptSocket {
            attempted: Some(attempted),
            fail,
            read: false,
        };
        let mut transport = Transport::new(socket, &TestHost, &queue);
        let mut state = TestHost;
        let verify = async {
            let mut receipt_attempt = receipt_attempt;
            let delivery = deliveries.recv().await.unwrap();
            assert_eq!(receipt_attempt.try_recv().unwrap(), "message");
            assert!(delivery.incoming.text.contains("\"messageId\":\"message\""));
        };
        timeout(WRITE_LIMIT, async {
            if fail {
                let (loss, ()) = tokio::join!(transport.run(&mut state), verify);
                assert_eq!(loss.status, DeliveryStatus::Disconnected);
            } else {
                tokio::select! {
                    loss = transport.run(&mut state) => panic!("connection ended: {loss:?}"),
                    () = verify => {}
                }
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn invalid_version_type_or_correlation_closes_without_a_receipt() {
    for (version, kind, sender, id) in [
        (1, "delivery", "sender", "id"),
        (2, "receipt", "sender", "id"),
        (2, "delivery", "sender", " "),
        (2, "delivery", "", "id"),
    ] {
        let (queue, Deliveries(mut deliveries)) = DeliveryQueue::channel();
        let (client, peer) = tokio::io::duplex(4096);
        let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let mut transport = Transport::new(socket, &TestHost, &queue);
        let mut state = TestHost;
        let frame = serde_json::json!({
            "version": version, "type": kind, "senderId": sender, "messageId": id,
        });
        peer.send(Message::text(frame.to_string())).await.unwrap();
        let loss = timeout(WRITE_LIMIT, transport.run(&mut state))
            .await
            .unwrap();
        assert_eq!(loss.status, DeliveryStatus::Protocol);
        assert!(peer.next().await.unwrap().unwrap().is_close());
        assert!(deliveries.try_recv().is_err());
    }
}

struct ReceiptSocket {
    attempted: Option<tokio::sync::oneshot::Sender<String>>,
    fail: bool,
    read: bool,
}

impl Stream for ReceiptSocket {
    type Item = Result<Message, SocketError>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if std::mem::replace(&mut self.read, true) {
            return Poll::Pending;
        }
        Poll::Ready(Some(Ok(Message::text(
            r#"{"type":"delivery","version":2,"senderId":"sender","messageId":"message","receiverId":42,"pairingId":false}"#,
        ))))
    }
}

impl Sink<Message> for ReceiptSocket {
    type Error = SocketError;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(mut self: Pin<&mut Self>, frame: Message) -> Result<(), Self::Error> {
        let receipt: Receipt = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(receipt.reserved_type, "receipt");
        assert_eq!(receipt.version, 2);
        assert_eq!(receipt.sender_id, "sender");
        self.attempted
            .take()
            .unwrap()
            .send(receipt.message_id)
            .unwrap();
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(if self.fail {
            Err(SocketError::ConnectionClosed)
        } else {
            Ok(())
        })
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test(start_paused = true)]
async fn silent_peer_times_out_after_successive_heartbeats() {
    let (queue, _receive) = DeliveryQueue::channel();
    let (client, peer) = tokio::io::duplex(4096);
    let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
    let mut transport = Transport::new(socket, &TestHost, &queue);
    let mut state = TestHost;
    let replies = std::cell::Cell::new(0);

    let loss = timeout(Duration::from_secs(70), async {
        tokio::select! {
            loss = transport.run(&mut state) => loss,
            () = async {
                for sequence in 0..3 {
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    let payload = vec![sequence];
                    peer.send(Message::Ping(payload.clone().into())).await.unwrap();
                    assert_eq!(
                        timeout(Duration::from_secs(5), peer.next()).await.unwrap().unwrap().unwrap(),
                        Message::Pong(payload.into()),
                    );
                    replies.set(replies.get() + 1);
                }
                std::future::pending::<()>().await;
            } => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert_eq!(replies.get(), 3);
    assert_eq!(loss.status, DeliveryStatus::Heartbeat);
}

#[tokio::test(start_paused = true)]
async fn echoes_the_ping_on_the_wire_during_a_delayed_receipt() {
    let (queue, _receive) = DeliveryQueue::channel();
    let (client, peer) = tokio::io::duplex(4096);
    let (blocked, receipt_blocked) = tokio::sync::oneshot::channel();
    let client = DelayedWrite {
        stream: client,
        blocked: Some(blocked),
        delay: Box::pin(tokio::time::sleep(Duration::from_secs(4))),
    };
    let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
    let mut transport = Transport::new(socket, &TestHost, &queue);
    let mut state = TestHost;
    let payload = vec![17, 0, 42, 255];
    tokio::select! {
        loss = transport.run(&mut state) => panic!("connection ended: {loss:?}"),
        () = async {
            peer.send(delivery_frame("delayed")).await.unwrap();
            receipt_blocked.await.unwrap();
            let ping_sent = Instant::now();
            peer.send(Message::Ping(payload.clone().into())).await.unwrap();
            timeout(WRITE_LIMIT, async {
                assert_receipt(peer.next().await.unwrap().unwrap(), "delayed");
                assert_eq!(peer.next().await.unwrap().unwrap(), Message::Pong(payload.into()));
            }).await.unwrap();
            assert_eq!(ping_sent.elapsed(), Duration::from_secs(4));
        } => {}
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_authentication_defers_receipts_without_blocking_pong() {
    let (queue, mut deliveries) = DeliveryQueue::channel();
    let (client, peer) = tokio::io::duplex(16 * 1024);
    let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
    let mut transport = Transport::new(socket, &TestHost, &queue);
    let mut state = TestHost;
    let burst = MAX_PENDING_DELIVERIES + 8;
    let payload = vec![20, 27];
    tokio::select! {
        loss = transport.run(&mut state) => panic!("connection ended: {loss:?}"),
        () = async {
            for sequence in 0..burst {
                peer.send(delivery_frame(&sequence.to_string())).await.unwrap();
            }
            for sequence in 0..MAX_PENDING_DELIVERIES {
                assert_receipt(peer.next().await.unwrap().unwrap(), &sequence.to_string());
            }
            peer.send(Message::Ping(payload.clone().into())).await.unwrap();
            assert_eq!(
                timeout(WRITE_LIMIT, peer.next()).await.unwrap().unwrap().unwrap(),
                Message::Pong(payload.into()),
            );
            for sequence in 0..burst {
                let delivery = deliveries.recv().await.unwrap();
                let header: EventHeader = serde_json::from_str(&delivery.incoming.text).unwrap();
                assert_eq!(header.message_id.unwrap(), sequence.to_string());
                drop(delivery);
                if sequence + MAX_PENDING_DELIVERIES < burst {
                    let next = sequence + MAX_PENDING_DELIVERIES;
                    assert_receipt(peer.next().await.unwrap().unwrap(), &next.to_string());
                }
            }
        } => {}
    }
}

#[tokio::test(start_paused = true)]
async fn excess_unacknowledged_deliveries_end_the_connection_without_reserving_more_capacity() {
    let (queue, Deliveries(mut deliveries)) = DeliveryQueue::channel();
    let (client, peer) = tokio::io::duplex(16 * 1024);
    let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
    let mut transport = Transport::new(socket, &TestHost, &queue);
    let mut state = TestHost;
    let (loss, ()) = timeout(WRITE_LIMIT, async {
        tokio::join!(transport.run(&mut state), async {
            for sequence in 0..MAX_PENDING_DELIVERIES {
                let id = sequence.to_string();
                peer.send(delivery_frame(&id)).await.unwrap();
                assert_receipt(peer.next().await.unwrap().unwrap(), &id);
            }
            for sequence in MAX_PENDING_DELIVERIES..=2 * MAX_PENDING_DELIVERIES {
                peer.send(delivery_frame(&sequence.to_string()))
                    .await
                    .unwrap();
            }
        })
    })
    .await
    .unwrap();
    assert_eq!(loss.status, DeliveryStatus::Disconnected);
    for sequence in 0..MAX_PENDING_DELIVERIES {
        let queued = deliveries.try_recv().unwrap();
        let header: EventHeader = serde_json::from_str(queued.text()).unwrap();
        assert_eq!(header.message_id.unwrap(), sequence.to_string());
    }
    assert!(deliveries.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_stalled_receipt_write_ends_at_the_write_deadline() {
    let (queue, _receive) = DeliveryQueue::channel();
    let (client, peer) = tokio::io::duplex(4096);
    let (blocked, receipt_blocked) = tokio::sync::oneshot::channel();
    let client = DelayedWrite {
        stream: client,
        blocked: Some(blocked),
        delay: Box::pin(tokio::time::sleep(WRITE_LIMIT * 2)),
    };
    let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
    let mut transport = Transport::new(socket, &TestHost, &queue);
    let mut state = TestHost;
    let (loss, started) = tokio::join!(transport.run(&mut state), async {
        peer.send(delivery_frame("stalled")).await.unwrap();
        receipt_blocked.await.unwrap();
        Instant::now()
    });
    assert_eq!(loss.status, DeliveryStatus::Heartbeat);
    assert_eq!(started.elapsed(), WRITE_LIMIT);
}

#[test]
fn stopping_core_closes_a_stalled_receipt_and_joins_pending_authentication() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixtures::PausedAuthentication {
        directory: _directory,
        core,
        entered,
        release,
    } = fixtures::PausedAuthentication::new();
    let published = Arc::new(AtomicUsize::new(0));
    let observed = published.clone();
    let mut worker = DeliveryWorker::default();
    let cancellation = worker.cancellation();
    core.run(async {
        let inbox = Arc::new(Mutex::new(crate::delivery::Inbox::default()));
        let queue = worker.start_authenticated(
            core.registration(),
            "receiver",
            inbox.clone(),
            OriginalTarget::Host(Arc::new(move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
            })),
            None,
            || None,
        );
        let (client, peer) = tokio::io::duplex(4096);
        let (blocked, receipt_blocked) = tokio::sync::oneshot::channel();
        let client = DelayedWrite {
            stream: client,
            blocked: Some(blocked),
            delay: Box::pin(tokio::time::sleep(WRITE_LIMIT * 2)),
        };
        let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let mut state = TestHost;
        let (loss, (), ()) = timeout(WRITE_LIMIT, async {
            tokio::join!(
                async {
                    Transport::new(socket, &TestHost, queue)
                        .run(&mut state)
                        .await
                },
                core.stop_delivery_when(&cancellation, std::future::pending()),
                async {
                    peer.send(fixtures::encrypted_original()).await.unwrap();
                    receipt_blocked.await.unwrap();
                    entered.await.unwrap();
                    core.stop();
                },
            )
        })
        .await
        .unwrap();
        assert_eq!(loss.status, DeliveryStatus::Disconnected);
        assert!(matches!(
            timeout(Duration::from_secs(1), peer.next()).await.unwrap(),
            None | Some(Err(_)) | Some(Ok(Message::Close(_)))
        ));
        assert!(
            timeout(
                Duration::from_millis(50),
                worker.finish(std::future::pending())
            )
            .await
            .is_err()
        );
        release.send(()).unwrap();
        timeout(WRITE_LIMIT, worker.finish(std::future::pending()))
            .await
            .unwrap();
    });
    assert_eq!(published.load(Ordering::SeqCst), 0);
    assert!(core.next_event().is_none());
}

fn delivery_frame(id: &str) -> Message {
    Message::text(
        serde_json::json!({
            "type": "delivery", "version": 2, "senderId": "sender", "messageId": id,
        })
        .to_string(),
    )
}

fn assert_receipt(frame: Message, id: &str) {
    let receipt: Receipt = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(receipt.reserved_type, "receipt");
    assert_eq!(receipt.version, 2);
    assert_eq!(receipt.message_id, id);
}

struct DelayedWrite {
    stream: DuplexStream,
    blocked: Option<tokio::sync::oneshot::Sender<()>>,
    delay: Pin<Box<tokio::time::Sleep>>,
}

impl AsyncRead for DelayedWrite {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(context, buf)
    }
}

impl AsyncWrite for DelayedWrite {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.delay.as_mut().poll(context).is_pending() {
            if let Some(blocked) = self.blocked.take() {
                blocked.send(()).unwrap();
            }
            return Poll::Pending;
        }
        Pin::new(&mut self.stream).poll_write(context, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}

struct TestHost;

impl DeliveryHost for TestHost {
    fn unlocked_epoch(&self) -> Option<u64> {
        Some(0)
    }
    fn delivery_status(&self, _: DeliveryStatus) {}
    fn control(&self, _: &str, _: &str) -> Result<(), DeliveryStatus> {
        Ok(())
    }
    fn hold(&self, _: &str, _: Option<&str>) -> bool {
        false
    }
}

impl Power for TestHost {
    fn current(&self) -> (bool, u64) {
        (false, 0)
    }
    async fn changed(&mut self, _: bool, _: u64) {
        std::future::pending().await
    }
}

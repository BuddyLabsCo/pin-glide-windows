use std::{io::BufReader, net::TcpListener, time::Duration};

use super::tls;
use crate::{
    Core,
    pairing::EnrollmentPhase,
    registration::{Enrollment, PairingReference, RegistrationStore},
    service::Service,
};

pub fn service_peer() -> (TcpListener, Service) {
    let (listener, origin) = tls::listen("localhost");
    (
        listener,
        Service::with_trusted_root(&origin, tls::TEST_CA).unwrap(),
    )
}

pub fn provider_peer(core: &Core) -> TcpListener {
    let (listener, _) = tls::listen("localhost");
    core.set_test_model_client(|client| {
        client
            .tls_certs_only([reqwest::Certificate::from_pem(tls::TEST_CA).unwrap()])
            // The loopback certificate is for localhost. Keep provider URL validation in Core.
            .tls_danger_accept_invalid_hostnames(true)
            .resolve("dashscope.aliyuncs.com", listener.local_addr().unwrap())
    });
    listener
}

pub fn accept(listener: &TcpListener) -> BufReader<native_tls::TlsStream<std::net::TcpStream>> {
    BufReader::new(
        tls::acceptor()
            .accept(tls::accept_loopback(listener))
            .unwrap(),
    )
}

pub fn assert_still_open(stream: &BufReader<native_tls::TlsStream<std::net::TcpStream>>) {
    let socket = stream.get_ref().get_ref();
    let previous = socket.read_timeout().unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let peek = socket.peek(&mut [0]);
    socket.set_read_timeout(previous).unwrap();
    assert!(
        matches!(&peek, Err(error) if matches!(error.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)),
        "{peek:?}"
    );
}

pub const REPLACEMENT_R: &str = "replacement-receiver-token";
pub const REPLACEMENT_KEY: &str = "replacement-provider-key";

pub fn replace_receiver(store: &RegistrationStore, origin: &str) {
    store
        .commit_provisional(
            &PairingReference {
                session_id: "replacement-session",
                receiver_id: "receiver",
                pairing_id: "replacement-pairing",
                sender_id: "replacement-sender",
            },
            &[8; 32],
            false,
        )
        .unwrap();
    let protect = store.storage().protect;
    let enrollment = Enrollment::new(
        origin.into(),
        "replacement-session".into(),
        "receiver".into(),
        "replacement-operation".into(),
        std::time::SystemTime::now() + Duration::from_secs(60),
        protect(b"replacement-pairing-token").unwrap(),
    );
    store
        .save_enrollment(&enrollment, &enrollment.phase)
        .unwrap();
    store
        .save_enrollment(
            &enrollment,
            &EnrollmentPhase::Issued(protect(REPLACEMENT_R.as_bytes()).unwrap()),
        )
        .unwrap();
    assert_eq!(
        store
            .finish_enrollment(&enrollment.operation_id, true)
            .unwrap()
            .as_deref(),
        Some("replacement-pairing")
    );
}

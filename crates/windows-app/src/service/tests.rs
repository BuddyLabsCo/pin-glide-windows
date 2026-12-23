use super::Service;
use crate::fixture::tls::TEST_CA;
pub(crate) use crate::fixture::{
    socket,
    tls::{accept_loopback, accept_loopback_with_timeout, acceptor, listen},
};

pub(crate) fn local_service(origin: &str) -> Service {
    Service::with_trusted_root(origin, TEST_CA).unwrap()
}

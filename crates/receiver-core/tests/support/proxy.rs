use super::{Service, client_builder};

pub fn monitored_service(
    root: &[u8],
    origin: &str,
    upgraded: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Service {
    let proxy = std::env::var("HTTPS_PROXY").unwrap();
    let service = reqwest::Url::parse(origin).unwrap().origin();
    let client = client_builder()
        .tls_certs_only([reqwest::Certificate::from_pem(root).unwrap()])
        .proxy(reqwest::Proxy::custom(move |url| {
            (url.origin() != service || upgraded.load(std::sync::atomic::Ordering::Acquire))
                .then(|| proxy.clone())
        }));
    Service::with_builder(origin, client).unwrap()
}

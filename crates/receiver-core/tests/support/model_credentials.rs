use std::io::{self, BufRead, Read, Write};

use serde_json::{Value, json};

use super::socket::read_request_parts;

pub const KEY: &str = "synthetic-temporary-model-key";
pub const MODEL: &str = "synthetic-bailian-model";
pub const BASE_URL: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";

pub fn bundle(expires_at: &str) -> Value {
    json!({
        "credential": {"apiKey": KEY, "expiresAt": expires_at},
        "configuration": {
            "baseUrl": format!("{BASE_URL}///"),
            "model": MODEL, "provider": "bailian", "region": "cn-beijing"
        }
    })
}

pub fn assert_disconnected(stream: &mut impl Read) {
    match stream.read(&mut [0]) {
        Ok(0) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            ) => {}
        result => panic!("expected the held HTTP request to disconnect: {result:?}"),
    }
}

pub fn assert_request(stream: &mut impl BufRead, receiver_token: &str) {
    let (headers, body) = assert_authorized_post(stream, "/v2/model/credentials", receiver_token);
    assert!(headers.iter().all(|header| {
        !header
            .to_ascii_lowercase()
            .starts_with("transfer-encoding:")
    }));
    assert!(body.is_empty());
}

fn assert_authorized_post(
    stream: &mut impl BufRead,
    path: &str,
    token: &str,
) -> (Vec<String>, Vec<u8>) {
    let (line, headers, body) = read_request_parts(stream);
    assert_eq!(line, format!("POST {path} HTTP/1.1\r\n"));
    assert_eq!(
        headers
            .iter()
            .filter_map(|header| {
                let (name, value) = header.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then_some(value.trim())
            })
            .collect::<Vec<_>>(),
        [format!("Bearer {token}")]
    );
    (headers, body)
}

pub fn respond(stream: &mut impl Write, status: &str, body: &Value) {
    let body = body.to_string();
    write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    stream.flush().unwrap();
}

#[cfg(test)]
#[allow(
    dead_code,
    reason = "Core alone exercises the regional fixture and protection gates"
)]
pub mod core {
    use std::{
        io,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        time::Duration,
    };

    use serde_json::{Value, json};
    use tokio::sync::oneshot;

    pub const REGIONAL: (&str, &str, &str) = (
        "https://test.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
        "regional-model",
        "other-temporary-key",
    );

    pub fn assert_provider_request(stream: &mut impl io::BufRead, key: &str) -> Value {
        let (headers, body) =
            super::assert_authorized_post(stream, "/compatible-mode/v1/chat/completions", key);
        assert!(
            headers
                .iter()
                .any(|header| header.eq_ignore_ascii_case("host: dashscope.aliyuncs.com\r\n"))
        );
        assert!(
            headers
                .iter()
                .any(|header| header.eq_ignore_ascii_case("content-type: application/json\r\n"))
        );
        serde_json::from_slice(&body).unwrap()
    }

    pub fn regional_bundle(expires_at: &str) -> Value {
        let (_, model, key) = REGIONAL;
        let mut refreshed = super::bundle(expires_at);
        refreshed["configuration"]["baseUrl"] =
            json!("https://test.cn-beijing.maas.aliyuncs.com:443/compatible-mode/v1/");
        refreshed["configuration"]["model"] = json!(model);
        refreshed["credential"]["apiKey"] = json!(key);
        refreshed
    }

    type Gate = (oneshot::Sender<()>, mpsc::Receiver<()>);
    static NEXT_PROTECTION: Mutex<Option<Gate>> = Mutex::new(None);

    pub fn gate_next() -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (started, observed) = oneshot::channel();
        let (release, wait) = mpsc::channel();
        assert!(
            NEXT_PROTECTION
                .lock()
                .unwrap()
                .replace((started, wait))
                .is_none()
        );
        (observed, release)
    }

    pub fn protect(bytes: &[u8]) -> io::Result<Vec<u8>> {
        let gate = NEXT_PROTECTION.lock().unwrap().take();
        if let Some((started, wait)) = gate {
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(8)).unwrap();
        }
        assert_eq!(bytes, super::KEY.as_bytes());
        Ok(bytes.iter().map(|byte| !byte).collect())
    }

    static FIRST_PROTECTION: AtomicBool = AtomicBool::new(true);
    static CHECK_PENDING: AtomicBool = AtomicBool::new(false);

    pub fn protect_then_gate_authority(key: &[u8]) -> io::Result<Vec<u8>> {
        assert_eq!(key, super::KEY.as_bytes());
        if FIRST_PROTECTION.swap(false, Ordering::SeqCst) {
            CHECK_PENDING.store(true, Ordering::SeqCst);
        }
        Ok(key.iter().map(|byte| !byte).collect())
    }

    pub fn gate_post_protection_authority(
        entered: oneshot::Sender<()>,
        resume: mpsc::Receiver<()>,
    ) -> Arc<dyn Fn() + Send + Sync> {
        let gate = Mutex::new(Some((entered, resume)));
        Arc::new(move || {
            if CHECK_PENDING.swap(false, Ordering::SeqCst) {
                let (entered, resume) = gate.lock().unwrap().take().unwrap();
                entered.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        })
    }
}

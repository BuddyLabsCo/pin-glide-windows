use std::{io, time::Duration};

use receiver_core::{Core, ModelSource};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

pub(super) const KEY: &str = "fixture-model-key";
pub(super) const MODEL: &str = "fixture-model";

pub(super) async fn configure(core: &Core, effort: &str) -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    core.set_extraction_enabled(true).unwrap();
    core.set_model_source(ModelSource::Custom).unwrap();
    core.save_custom_model(&base_url(&listener), MODEL, effort, Some(KEY))
        .unwrap();
    listener
}

pub(super) fn base_url(listener: &TcpListener) -> String {
    format!("http://{}/provider/v1/", listener.local_addr().unwrap())
}

pub(super) async fn request(listener: &TcpListener, key: &str) -> (TcpStream, Value) {
    timeout(Duration::from_secs(2), async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert_eq!(line, "POST /provider/v1/chat/completions HTTP/1.1\r\n");
        let mut headers = reqwest::header::HeaderMap::new();
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(
                name.parse::<reqwest::header::HeaderName>().unwrap(),
                value.trim().parse().unwrap(),
            );
        }
        assert_eq!(headers["authorization"], format!("Bearer {key}"));
        assert_eq!(headers["content-type"], "application/json");
        let size = headers["content-length"].to_str().unwrap().parse().unwrap();
        let mut request = vec![0; size];
        reader.read_exact(&mut request).await.unwrap();
        (
            reader.into_inner(),
            serde_json::from_slice(&request).unwrap(),
        )
    })
    .await
    .expect("expected one direct request to the configured Custom provider")
}

pub(super) fn reply(content: &str) -> String {
    json!({
        "choices": [{"finish_reason": "stop", "message": {"content": content}}]
    })
    .to_string()
}

pub(super) fn response(status: &str, body: &str) -> String {
    let size = body.len();
    format!("HTTP/1.1 {status}\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n{body}")
}

pub(super) async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    stream
        .write_all(response(status, body).as_bytes())
        .await
        .unwrap();
}

pub(super) async fn send_allowing_disconnect(stream: &mut TcpStream, response: &str) {
    if let Err(error) = stream.write_all(response.as_bytes()).await {
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
            ),
            "{error}"
        );
    }
}

pub(super) fn chunked_response(first: &str, last: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{first}\r\n{:x}\r\n{last}\r\n0\r\n\r\n",
        first.len(),
        last.len(),
    )
}

pub(super) async fn assert_no_request(listener: &TcpListener) {
    assert!(
        timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err(),
        "unexpected additional request to the Custom provider"
    );
}

pub(super) async fn assert_disconnected(stream: &mut TcpStream) {
    let result = timeout(Duration::from_secs(2), stream.read(&mut [0]))
        .await
        .expect("the provider request should close promptly");
    assert!(
        matches!(result, Ok(0))
            || result.is_err_and(|error| error.kind() == io::ErrorKind::ConnectionReset)
    );
}

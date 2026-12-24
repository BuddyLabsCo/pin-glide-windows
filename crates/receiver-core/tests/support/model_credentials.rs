use std::io::{BufRead, Write};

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

pub fn assert_request(stream: &mut impl BufRead, receiver_token: &str) {
    let (line, headers, body) = read_request_parts(stream);
    assert_eq!(line, "POST /v2/model/credentials HTTP/1.1\r\n");
    assert_eq!(
        headers
            .iter()
            .filter_map(|header| {
                let (name, value) = header.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then_some(value.trim())
            })
            .collect::<Vec<_>>(),
        [format!("Bearer {receiver_token}")]
    );
    assert!(headers.iter().all(|header| {
        !header
            .to_ascii_lowercase()
            .starts_with("transfer-encoding:")
    }));
    assert!(body.is_empty());
}

pub fn respond(stream: &mut impl Write, status: &str, body: &Value) {
    let body = body.to_string();
    write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    stream.flush().unwrap();
}

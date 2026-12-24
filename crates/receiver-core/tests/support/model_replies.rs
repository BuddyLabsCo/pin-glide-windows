use serde_json::json;

pub(super) fn reply(content: &str) -> String {
    otp_reply(content).to_string()
}

pub(super) fn otp_reply(content: &str) -> serde_json::Value {
    json!({"choices": [{"finish_reason": "stop", "message": {"content": content}}]})
}

pub(super) fn response(status: &str, body: &str) -> String {
    let size = body.len();
    format!("HTTP/1.1 {status}\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n{body}")
}

pub(super) fn chunked_response(first: &str, last: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{first}\r\n{:x}\r\n{last}\r\n0\r\n\r\n",
        first.len(),
        last.len(),
    )
}

pub(super) fn invalid_replies() -> [String; 24] {
    let choice = json!({
        "finish_reason": "stop",
        "message": {"content": r#"{"otp":"AB07"}"#}
    });
    [
            reply(r#"{"otp":""}"#),
            reply(r#"{"otp":"  "}"#),
            reply(r#"{"otp":"ab07"}"#),
            reply(r#"{"otp":"AB0"}"#),
            reply(r#"{"otp":"AB07ABCDE"}"#),
            reply(r#"{"otp":"AB-07"}"#),
            reply(r#"{"otp":"汉AB07"}"#),
            reply(r#"{"otp":["AB07"]}"#),
            reply(r#"{"otp":"AB07","extra":true}"#),
            reply(r#"{"otp":"AB07","otp":"AB07"}"#),
            reply(r#"{"otp":"AB07"} {"otp":"AB07"}"#),
            reply(r#"{"otp":"AB07""#),
            reply(r#"{"other":"AB07"}"#),
            reply(r#"["AB07"]"#),
            reply("Sure, {\"otp\":\"AB07\"}"),
            reply("```json\n{\"otp\":\"AB07\"}\n```"),
            r#"{"choices":[]}"#.into(),
            json!({"choices": [choice, choice]}).to_string(),
            r#"{"choices":[{"finish_reason":"length","message":{"content":"{\"otp\":\"AB07\"}"}}]}"#.into(),
            r#"{"choices":[{"finish_reason":"stop","message":{"refusal":false,"content":"{\"otp\":\"AB07\"}"}}]}"#.into(),
            r#"{"choices":[{"finish_reason":"stop","message":{"content":{"otp":"AB07"}}}]}"#.into(),
            r#"{"choices":[{"finish_reason":"length","finish_reason":"stop","message":{"content":"{\"otp\":\"AB07\"}"}}]}"#.into(),
            r#"{"choices":[{"finish_reason":"stop","message":["{\"otp\":\"AB07\"}",null]}]}"#.into(),
            r#"{"choices":[{"finish_reason":"stop","message":{"content":"{\"otp\":\"AB07\"}"}}]"#.into(),
        ]
}

pub(super) fn boundary_reply() -> String {
    let valid = r#"{"choices":[{"finish_reason":"stop","message":{"refusal":null,"content":" \n{\"otp\":\" ABCD \"}\t"}}]}"#;
    format!("{valid}{}", " ".repeat(64 * 1024 - valid.len()))
}

use std::io::{BufReader, Read};

use super::socket::read_request_parts;

pub fn read_query<S: Read>(stream: S, credential: &str) -> S {
    let mut stream = BufReader::new(stream);
    let (request, headers, body) = read_request_parts(&mut stream);
    let expected = format!("Bearer {credential}");
    assert_eq!(request, "GET /v2/receiver/pairings HTTP/1.1\r\n");
    assert!(headers.iter().any(|header| {
        header.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("authorization") && value.trim() == expected
        })
    }));
    assert!(body.is_empty());
    stream.into_inner()
}

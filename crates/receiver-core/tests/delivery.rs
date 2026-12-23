use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD};
use receiver_core::delivery::{Arrival, Envelope, Inbox, Original, ReceiveError, Sms};
use std::time::{Duration, UNIX_EPOCH};

fn receive(
    inbox: &mut Inbox,
    pairing: &str,
    plaintext: &str,
    seconds: u64,
    order: u64,
) -> Result<Original, ReceiveError> {
    let key = [7; 32];
    let nonce = [3; 12];
    let ciphertext = Aes256Gcm::new((&key).into())
        .encrypt(&Nonce::from(nonce), plaintext.as_bytes())
        .unwrap();
    inbox.receive(
        Arrival {
            time: UNIX_EPOCH + Duration::from_secs(seconds),
            order,
            unlocked_epoch: Some(0),
        },
        Envelope {
            pairing_id: pairing,
            crypto_version: 1,
            nonce: &STANDARD.encode(nonce),
            ciphertext: &STANDARD.encode(ciphertext),
        },
        |id| match id {
            "phone" | "spare" => Some(zeroize::Zeroizing::new(key)),
            "other" => Some(zeroize::Zeroizing::new([8; 32])),
            _ => None,
        },
    )
}

#[test]
fn removal_clears_only_the_owning_code_and_keeps_its_order() {
    let mut inbox = Inbox::default();
    let sms = r#"{"type":"verification_message","smsText":"Synthetic SMS"}"#;
    let first = receive(&mut inbox, "phone", sms, 10, 1).unwrap();
    inbox.record_code(&first, "123456");
    inbox.remove_pairing("spare".into());
    assert_eq!(inbox.latest(), Some("123456"));
    assert_eq!(
        receive(&mut inbox, "spare", sms, 11, 2).err(),
        Some(ReceiveError::PairingKeyUnavailable)
    );

    let mut inbox = Inbox::default();
    let original = receive(&mut inbox, "spare", sms, 9, 1).unwrap();
    inbox.record_code(&original, "123456");
    let original = receive(&mut inbox, "phone", sms, 10, 2).unwrap();
    inbox.record_code(&original, "123456");
    inbox.remove_pairing("phone".into());
    assert_eq!(inbox.latest(), None);
    let original = receive(&mut inbox, "spare", sms, 9, 3).unwrap();
    inbox.record_code(&original, "123456");
    assert_eq!(inbox.latest(), None);
    let original = receive(&mut inbox, "spare", sms, 11, 4).unwrap();
    inbox.record_code(&original, "123456");
    assert_eq!(inbox.latest(), Some("123456"));
    inbox.revoke();
    assert_eq!(inbox.latest(), None);
    assert_eq!(
        receive(&mut inbox, "spare", sms, 12, 5).err(),
        Some(ReceiveError::PairingKeyUnavailable)
    );
}

#[test]
fn authenticated_original_needs_only_sms_text_and_ignores_sender_codes() {
    let mut inbox = Inbox::default();
    let sms = r#"{"type":"verification_message","smsText":"Original\n body"}"#;
    assert_eq!(
        receive(&mut inbox, "other", sms, 1, 1).err(),
        Some(ReceiveError::AuthenticationFailed)
    );
    let displayed = receive(&mut inbox, "phone", sms, 1, 2).unwrap();
    assert_eq!(displayed.body, "Original\n body");
    assert_eq!(inbox.latest(), None);
    for invalid in [
        r#"{"type":"verification_message","smsText":null}"#,
        r#"{"type":"verification_message","smsText":42}"#,
        r#"{"type":"verification_message","otp":"123456"}"#,
        r#"{"type":"key_confirmation","smsText":"message","otp":"1234"}"#,
    ] {
        assert_eq!(
            receive(&mut inbox, "phone", invalid, 4, 3).err(),
            Some(ReceiveError::InvalidPlaintext)
        );
    }
    let with_code =
        r#"{"type":"verification_message","smsText":"Parcel delivered","otp":"123456"}"#;
    let displayed = receive(&mut inbox, "phone", with_code, 5, 4).unwrap();
    assert_eq!(displayed.body, "Parcel delivered");
    assert_eq!(displayed.source_time, UNIX_EPOCH + Duration::from_secs(5));
    assert!(Sms::from(displayed).otp.is_empty());
    assert_eq!(inbox.latest(), None);
}

#[test]
fn latest_uses_source_milliseconds_then_arrival_order_with_unusable_time_fallback() {
    let mut inbox = Inbox::default();
    let mut deliver = |order, seconds, timestamp| {
        let sms = serde_json::json!({
            "type": "verification_message", "smsText": "Test SMS", "receivedAt": timestamp
        });
        receive(&mut inbox, "phone", &sms.to_string(), seconds, order).unwrap()
    };
    let newer = deliver(3, 8, "1970-01-01T00:00:03.123Z");
    let older = deliver(4, 9, "1970-01-01T00:00:03.120Z");
    let earlier = deliver(2, 7, "1970-01-01T00:00:03.123Z");
    let fallback = deliver(1, 5, "invalid");
    let early = deliver(5, 6, "0001-01-01T00:00:00Z");
    assert_eq!(
        early.source_time,
        UNIX_EPOCH
            .checked_sub(Duration::from_secs(62_135_596_800))
            .unwrap_or(early.arrival.time)
    );
    assert_eq!(newer.source_time, UNIX_EPOCH + Duration::from_millis(3123));
    assert_eq!(fallback.source_time, fallback.arrival.time);
    inbox.record_code(&newer, "123456");
    inbox.record_code(&older, "234567");
    inbox.record_code(&earlier, "345678");
    inbox.record_code(&fallback, "");
    assert_eq!(inbox.latest(), Some("123456"));
    inbox.record_code(&fallback, "456789");
    assert_eq!(inbox.latest(), Some("456789"));
}

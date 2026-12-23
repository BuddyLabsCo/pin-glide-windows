use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;
use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

use receiver_core::{Core, Event};
use std::fs;
use windows_app::service::PairingOperation;

use super::{
    fixture::{Socket, assert_receipt, send_event},
    support,
};

pub(super) fn assert_delivery_receipts(delivery: &mut Socket, key: &[u8]) {
    let cipher = Aes256Gcm::new_from_slice(key).unwrap();
    let encrypt =
        |nonce, sms: &[u8]| STANDARD.encode(cipher.encrypt(&Nonce::from(nonce), sms).unwrap());
    let nonce = [17; 12];
    let ciphertext = encrypt(
        nonce,
        br#"{"type":"verification_message","smsText":"Synthetic SMS"}"#,
    );
    let bad_plaintext_nonce = [18; 12];
    let bad_plaintext = encrypt(
        bad_plaintext_nonce,
        br#"{"type":"verification_message","smsText":123456}"#,
    );
    let envelope = |message_id: &str, nonce: String, ciphertext: String| {
        json!({
            "type":"delivery", "version":2, "senderId":"sender-1", "messageId":message_id,
            "receiverId":"receiver-1", "pairingId":"pairing-1", "cryptoVersion":1,
            "nonce":nonce, "ciphertext":ciphertext,
        })
    };
    let mut wrong_receiver = envelope("receiver", STANDARD.encode(nonce), ciphertext.clone());
    wrong_receiver["receiverId"] = json!("another-receiver");
    let mut wrong_sender = envelope("sender", STANDARD.encode(nonce), ciphertext.clone());
    wrong_sender["senderId"] = json!("another-sender");
    for envelope in [
        envelope("bad-body", "not-base64".into(), "not-base64".into()),
        json!({
            "type":"delivery", "version":2, "senderId":"sender-1", "messageId":"missing-body",
        }),
        envelope("valid-body", STANDARD.encode(nonce), ciphertext.clone()),
        wrong_receiver,
        wrong_sender,
        envelope("bad-tag", STANDARD.encode([19; 12]), ciphertext),
        envelope(
            "bad-plaintext",
            STANDARD.encode(bad_plaintext_nonce),
            bad_plaintext,
        ),
    ] {
        let sender = envelope["senderId"].as_str().unwrap().to_owned();
        let message = envelope["messageId"].as_str().unwrap().to_owned();
        send_event(delivery, envelope);
        assert_receipt(delivery, &sender, &message);
    }
    send_event(
        delivery,
        json!({"type":"delivery", "version":2, "messageId":"no-sender"}),
    );
    assert!(matches!(
        delivery.read().unwrap(),
        Message::Close(Some(frame)) if frame.code == CloseCode::Protocol
    ));
}

pub(super) fn assert_original(operation: &PairingOperation, core: &Core, path: &std::path::Path) {
    let log = path.with_file_name("diagnostics.log");
    support::wait_for(
        || fs::read(&log).is_ok_and(|diagnostics| diagnostics.ends_with(b" InvalidPlaintext\n")),
        "the delivery worker did not finish processing the fixture messages",
    );
    let mut originals = std::iter::from_fn(|| core.next_event()).filter_map(|event| match event {
        Event::Original(message) => Some(message),
        _ => None,
    });
    let message = originals.next().expect("one authenticated SMS");
    assert_eq!(message.original.arrival.unlocked_epoch, Some(7));
    assert_eq!(message.original.body, "Synthetic SMS");
    assert_eq!(message.original.pairing_id, "pairing-1");
    assert_eq!(message.sender_name, "未命名设备");
    assert!(message.source.is_active());
    assert!(originals.next().is_none());
    assert!(operation.latest_otp().is_none());
    assert_eq!(
        fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|line| {
                let (timestamp, category) = line.split_once(' ').unwrap();
                let timestamp = time::OffsetDateTime::parse(
                    timestamp,
                    &time::format_description::well_known::Rfc3339,
                )
                .unwrap();
                assert_eq!(timestamp.offset(), time::UtcOffset::UTC);
                category
            })
            .collect::<Vec<_>>(),
        [
            "InvalidEncoding",
            "InvalidEnvelope",
            "ReceiverMismatch",
            "PairingKeyUnavailable",
            "AuthenticationFailed",
            "InvalidPlaintext"
        ],
    );
}

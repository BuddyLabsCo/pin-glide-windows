use std::io::{Read, Write};

use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{Message, WebSocket};

pub struct DeliverySender {
    pub receiver: &'static str,
    pub sender: &'static str,
    pub pairing: &'static str,
    pub key: [u8; 32],
}

impl DeliverySender {
    pub fn frame(&self, sequence: u8, body: &str) -> Message {
        let nonce = [sequence; 12];
        let plaintext = json!({"type":"verification_message","smsText":body}).to_string();
        let ciphertext = Aes256Gcm::new((&self.key).into())
            .encrypt(&Nonce::from(nonce), plaintext.as_bytes())
            .unwrap();
        Message::text(
            json!({
                "type":"delivery","version":2,"receiverId":self.receiver,"senderId":self.sender,
                "pairingId":self.pairing,"messageId":sequence.to_string(),"cryptoVersion":1,
                "nonce":STANDARD.encode(nonce),"ciphertext":STANDARD.encode(ciphertext)
            })
            .to_string(),
        )
    }

    pub fn send_and_expect_receipt(
        &self,
        socket: &mut WebSocket<impl Read + Write>,
        sequence: u8,
        body: &str,
    ) {
        socket.send(self.frame(sequence, body)).unwrap();
        let receipt = socket.read().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(receipt.to_text().unwrap()).unwrap(),
            json!({"type":"receipt","version":2,"senderId":self.sender,"messageId":sequence.to_string()}),
        );
    }
}

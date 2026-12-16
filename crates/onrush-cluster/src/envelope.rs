use serde::{Deserialize, Serialize};

/// The 32-byte iroh endpoint identity, kept as raw bytes so the wire format is
/// independent of iroh's type names.
pub type EndpointBytes = [u8; 32];

/// Correlation id. Unused in v1 (always sequential), reserved for `call`/reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageId(pub u64);

/// What kind of message this is. v1 only ever sends `Cast`; the other variants
/// are reserved so adding them later is a non-breaking wire change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageKind {
    /// One-way broadcast (the only kind sent in v1).
    Cast,
    /// Reserved: a request expecting a reply.
    Call,
    /// Reserved: a reply to a `Call`.
    Reply,
    /// Reserved: a peer-down liveness notification.
    Down,
}

/// A message on the cluster wire. Fields beyond `topic`/`payload` are present
/// from day one so future call/reply + liveness are additive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub kind: MessageKind,
    pub id: MessageId,
    pub reply_to: Option<MessageId>,
    pub sender: EndpointBytes,
    pub topic: String,
    pub payload: Vec<u8>,
}

impl Envelope {
    /// Serialize with postcard.
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("envelope serializes")
    }

    /// Deserialize a postcard-encoded envelope.
    pub fn decode(bytes: &[u8]) -> Result<Self, postcard::Error> {
        postcard::from_bytes(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cast_envelope_round_trips() {
        let env = Envelope {
            kind: MessageKind::Cast,
            id: MessageId(7),
            reply_to: None,
            sender: [9u8; 32],
            topic: "post:42".to_string(),
            payload: b"changed".to_vec(),
        };
        let bytes = env.encode();
        let decoded = Envelope::decode(&bytes).expect("decodes");
        assert_eq!(decoded, env);
    }

    #[test]
    fn decode_rejects_garbage() {
        assert!(Envelope::decode(&[0xff, 0x00, 0x13]).is_err());
    }
}

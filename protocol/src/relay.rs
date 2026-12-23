//! Relay wire protocol — the messages exchanged between a node (or gateway)
//! and the relay server at `wss://relay.teale.com/ws`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::hardware::NodeCapabilities;

// ── Outgoing ────────────────────────────────────────────────────────

// Register carries a NodeCapabilities which itself embeds HardwareCapability
// (~300 bytes). Box it so the enum doesn't pay that size on every variant.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum OutgoingRelayMessage {
    Register {
        register: Box<RegisterPayload>,
    },
    Discover {
        discover: DiscoverPayload,
    },
    RelayOpen {
        #[serde(rename = "relayOpen")]
        relay_open: RelaySessionPayload,
    },
    RelayReady {
        #[serde(rename = "relayReady")]
        relay_ready: RelaySessionPayload,
    },
    RelayData {
        #[serde(rename = "relayData")]
        relay_data: RelayDataPayload,
    },
    RelayClose {
        #[serde(rename = "relayClose")]
        relay_close: RelaySessionPayload,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterPayload {
    #[serde(rename = "nodeID")]
    pub node_id: String,
    pub public_key: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "wgPublicKey"
    )]
    pub wg_public_key: Option<String>,
    pub display_name: String,
    pub capabilities: NodeCapabilities,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverPayload {
    #[serde(rename = "requestingNodeID")]
    pub requesting_node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<DiscoverFilter>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverFilter {
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "modelID")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "minRAMGB")]
    pub min_ram_gb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_tier: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelaySessionPayload {
    // Swift encodes `nodeID`/`sessionID` with CAP-ID (Apple naming) rather
    // than default camelCase `nodeId`/`sessionId`. Keep these renames
    // explicit so the Rust side wire-matches the Mac app.
    #[serde(rename = "fromNodeID")]
    pub from_node_id: String,
    #[serde(rename = "toNodeID")]
    pub to_node_id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
}

// ── Signed session open ─────────────────────────────────────────────
//
// A node id is the hex ed25519 public key of its sender, so a sender can
// prove a `relayOpen` is its own with no key exchange: it adds `timestamp`
// (unix seconds, a JSON number) and `signature` (hex ed25519 over the bytes
// of `relay_open_signing_string`) to the open. Receivers that do not check
// them ignore the two extra fields.

/// The exact bytes a signed `relayOpen` signs.
pub fn relay_open_signing_string(
    from_node_id: &str,
    to_node_id: &str,
    session_id: &str,
    timestamp: i64,
) -> String {
    format!("teale-relay-open-v1:{from_node_id}:{to_node_id}:{session_id}:{timestamp}")
}

/// True when `signature_hex` is a valid ed25519 signature (strict
/// verification) by the key whose hex is `from_node_id` over
/// `relay_open_signing_string(from_node_id, to_node_id, session_id, timestamp)`.
pub fn verify_relay_open(
    from_node_id: &str,
    to_node_id: &str,
    session_id: &str,
    timestamp: i64,
    signature_hex: &str,
) -> bool {
    let Ok(key_bytes) = hex::decode(from_node_id) else {
        return false;
    };
    let Ok(key_arr): Result<[u8; 32], _> = key_bytes.try_into() else {
        return false;
    };
    let Ok(verifying_key) = ed25519_dalek::VerifyingKey::from_bytes(&key_arr) else {
        return false;
    };
    let Ok(sig_bytes) = hex::decode(signature_hex) else {
        return false;
    };
    let Ok(sig_arr): Result<[u8; 64], _> = sig_bytes.as_slice().try_into() else {
        return false;
    };
    let signature = ed25519_dalek::Signature::from_bytes(&sig_arr);
    let message = relay_open_signing_string(from_node_id, to_node_id, session_id, timestamp);
    verifying_key
        .verify_strict(message.as_bytes(), &signature)
        .is_ok()
}

/// The proof fields of a received `relayOpen`, read from the raw relay
/// message (`IncomingRelayMessage::RelayOpen` carries only the addresses).
/// A field that is missing or of the wrong type reads as `None`; a
/// timestamp must be a JSON integer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayOpenProof {
    pub timestamp: Option<i64>,
    pub signature: Option<String>,
}

impl RelayOpenProof {
    pub fn from_message(raw: &str) -> Self {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return Self::default();
        };
        let open = &v["relayOpen"];
        Self {
            timestamp: open["timestamp"].as_i64(),
            signature: open["signature"].as_str().map(str::to_string),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayDataPayload {
    #[serde(rename = "fromNodeID")]
    pub from_node_id: String,
    #[serde(rename = "toNodeID")]
    pub to_node_id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    /// Base64-encoded JSON ClusterMessage (Swift `Data` default encoding).
    pub data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerNotificationPayload {
    #[serde(rename = "nodeID")]
    pub node_id: String,
    #[serde(rename = "displayName")]
    pub display_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayErrorPayload {
    pub code: String,
    pub message: String,
    #[serde(default, rename = "retryAfterSeconds")]
    pub retry_after_seconds: Option<u64>,
}

// ── Incoming ────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum IncomingRelayMessage {
    RegisterAck { node_id: String },
    DiscoverResponse { peers: Vec<Value> },
    RelayOpen(RelaySessionPayload),
    RelayReady(RelaySessionPayload),
    RelayData(RelayDataPayload),
    RelayClose(RelaySessionPayload),
    PeerJoined(PeerNotificationPayload),
    PeerLeft(PeerNotificationPayload),
    Error(RelayErrorPayload),
    Unknown(String),
}

impl IncomingRelayMessage {
    pub fn parse(raw: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(raw).ok()?;
        let obj = v.as_object()?;

        if let Some(payload) = obj.get("registerAck") {
            let node_id = payload.get("nodeID")?.as_str()?.to_string();
            return Some(Self::RegisterAck { node_id });
        }
        if let Some(payload) = obj.get("discoverResponse") {
            let peers = payload.get("peers")?.as_array()?.clone();
            return Some(Self::DiscoverResponse { peers });
        }
        if let Some(payload) = obj.get("relayOpen") {
            let p: RelaySessionPayload = serde_json::from_value(payload.clone()).ok()?;
            return Some(Self::RelayOpen(p));
        }
        if let Some(payload) = obj.get("relayReady") {
            let p: RelaySessionPayload = serde_json::from_value(payload.clone()).ok()?;
            return Some(Self::RelayReady(p));
        }
        if let Some(payload) = obj.get("relayData") {
            let p: RelayDataPayload = serde_json::from_value(payload.clone()).ok()?;
            return Some(Self::RelayData(p));
        }
        if let Some(payload) = obj.get("relayClose") {
            let p: RelaySessionPayload = serde_json::from_value(payload.clone()).ok()?;
            return Some(Self::RelayClose(p));
        }
        if let Some(payload) = obj.get("peerJoined") {
            let p: PeerNotificationPayload = serde_json::from_value(payload.clone()).ok()?;
            return Some(Self::PeerJoined(p));
        }
        if let Some(payload) = obj.get("peerLeft") {
            let p: PeerNotificationPayload = serde_json::from_value(payload.clone()).ok()?;
            return Some(Self::PeerLeft(p));
        }
        if let Some(payload) = obj.get("error") {
            let p: RelayErrorPayload = serde_json::from_value(payload.clone()).ok()?;
            return Some(Self::Error(p));
        }

        let kind = obj.keys().next()?.to_string();
        Some(Self::Unknown(kind))
    }
}

#[cfg(test)]
mod tests {
    use super::{relay_open_signing_string, verify_relay_open, RelayOpenProof};
    use ed25519_dalek::{Signer, SigningKey};

    // Fixed vector: the key from seed [7; 32]. The public key and the
    // signature were computed independently with OpenSSL 3.0.13
    // (`openssl pkeyutl -sign -rawin`) over the signing string below.
    const FROM: &str = "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c";
    const SESSION: &str = "00000000-0000-4000-8000-000000000001";
    const TIMESTAMP: i64 = 1_766_500_000;
    const SIGNATURE: &str = "650680c931a2a5421973f7944c25adcc40526ca3626c83d4b8b651596662a92fec3abf2bb7350ff3fa54b5967408ad0a016bf5e341abcc13880652b0de7f1002";

    fn to() -> String {
        "ab".repeat(32)
    }

    #[test]
    fn signed_open_fixed_vector() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        assert_eq!(hex::encode(key.verifying_key().as_bytes()), FROM);
        let text = relay_open_signing_string(FROM, &to(), SESSION, TIMESTAMP);
        assert_eq!(
            text,
            format!("teale-relay-open-v1:{FROM}:{}:{SESSION}:1766500000", to())
        );
        assert_eq!(hex::encode(key.sign(text.as_bytes()).to_bytes()), SIGNATURE);
        assert!(verify_relay_open(
            FROM,
            &to(),
            SESSION,
            TIMESTAMP,
            SIGNATURE
        ));
    }

    #[test]
    fn signed_open_refuses_any_change() {
        let other = hex::encode(
            SigningKey::from_bytes(&[8u8; 32])
                .verifying_key()
                .as_bytes(),
        );
        let mut flipped = hex::decode(SIGNATURE).unwrap();
        flipped[10] ^= 1;
        let flipped = hex::encode(flipped);
        let cases: [(&str, String, &str, i64, &str); 8] = [
            (&other, to(), SESSION, TIMESTAMP, SIGNATURE),
            (FROM, "cd".repeat(32), SESSION, TIMESTAMP, SIGNATURE),
            (
                FROM,
                to(),
                "00000000-0000-4000-8000-000000000002",
                TIMESTAMP,
                SIGNATURE,
            ),
            (FROM, to(), SESSION, TIMESTAMP + 1, SIGNATURE),
            (FROM, to(), SESSION, TIMESTAMP, &flipped),
            (FROM, to(), SESSION, TIMESTAMP, &SIGNATURE[..126]),
            (FROM, to(), SESSION, TIMESTAMP, "not hex"),
            (&FROM[..62], to(), SESSION, TIMESTAMP, SIGNATURE),
        ];
        for (from, to, session, timestamp, signature) in cases {
            assert!(
                !verify_relay_open(from, &to, session, timestamp, signature),
                "accepted {from} {to} {session} {timestamp} {signature}"
            );
        }
    }

    #[test]
    fn signed_open_verification_is_strict() {
        // The identity point as a public key, with R = identity and s = 0:
        // plain (cofactorless) verification accepts this for ANY message;
        // strict verification refuses the small-order key.
        let mut identity = [0u8; 32];
        identity[0] = 1;
        let mut signature = [0u8; 64];
        signature[0] = 1;
        let from = hex::encode(identity);
        let message = relay_open_signing_string(&from, &to(), SESSION, TIMESTAMP);
        let key = ed25519_dalek::VerifyingKey::from_bytes(&identity).unwrap();
        use ed25519_dalek::Verifier;
        assert!(key
            .verify(
                message.as_bytes(),
                &ed25519_dalek::Signature::from_bytes(&signature)
            )
            .is_ok());
        assert!(!verify_relay_open(
            &from,
            &to(),
            SESSION,
            TIMESTAMP,
            &hex::encode(signature)
        ));
    }

    #[test]
    fn open_proof_fields_are_read_from_the_raw_message() {
        let proof = RelayOpenProof::from_message(
            r#"{"relayOpen":{"fromNodeID":"a","toNodeID":"b","sessionID":"s","timestamp":1766500000,"signature":"00ff"}}"#,
        );
        assert_eq!(proof.timestamp, Some(1_766_500_000));
        assert_eq!(proof.signature.as_deref(), Some("00ff"));
        for raw in [
            r#"{"relayOpen":{"fromNodeID":"a","toNodeID":"b","sessionID":"s"}}"#,
            r#"{"relayOpen":{"timestamp":1766500000.5,"signature":7}}"#,
            r#"{"relayOpen":{"timestamp":"1766500000","signature":null}}"#,
            "not json",
        ] {
            assert_eq!(
                RelayOpenProof::from_message(raw),
                RelayOpenProof::default(),
                "{raw}"
            );
        }
    }
}

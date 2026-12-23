//! `[relay] sign_session_open` through the real relay client: `spawn`
//! connects to a relay stand-in on loopback, and the test reads the
//! `relayOpen` the gateway writes to the socket.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use super::spawn;
use crate::config::{Config, ReliabilityConfig};
use crate::identity::GatewayIdentity;
use crate::registry::Registry;

async fn next(frames: &mut mpsc::UnboundedReceiver<String>) -> String {
    tokio::time::timeout(Duration::from_secs(20), frames.recv())
        .await
        .expect("the gateway sent nothing")
        .expect("relay stand-in closed")
}

/// Start the gateway's relay client against a stand-in, open one session,
/// and return (gateway node id, target, session id, the relayOpen text).
async fn first_open(relay_keys: &str) -> (String, String, String, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (frames_tx, mut frames) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(message)) = ws.next().await {
            if let Message::Text(text) = message {
                let _ = frames_tx.send(text.to_string());
            }
        }
    });

    let config: Config = toml::from_str(&format!(
        "[relay]\nurl = \"ws://127.0.0.1:{port}/ws\"\n{relay_keys}\n"
    ))
    .unwrap();
    let dir = std::env::temp_dir().join(format!("teale-open-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key_path = dir.join("gateway.key");
    let identity = Arc::new(GatewayIdentity::load_or_create(key_path.to_str().unwrap()).unwrap());
    let gateway = identity.node_id();
    let registry = Registry::new(ReliabilityConfig::default());
    let handle = spawn(&config, identity, registry).await.unwrap();

    // Sends before the connection is up are dropped: wait for the register.
    while !next(&mut frames).await.contains("\"register\"") {}

    let target = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let session = uuid::Uuid::new_v4().to_string();
    let _ready = handle.begin_open(&target, &session).unwrap();
    let open = loop {
        let frame = next(&mut frames).await;
        if frame.contains("\"relayOpen\"") {
            break frame;
        }
    };
    let _ = std::fs::remove_dir_all(&dir);
    (gateway, target, session, open)
}

#[tokio::test]
async fn relay_open_is_unchanged_without_sign_session_open() {
    for keys in ["", "sign_session_open = false"] {
        let (gateway, target, session, open) = first_open(keys).await;
        let expected = serde_json::json!({
            "relayOpen": {
                "fromNodeID": gateway,
                "toNodeID": target,
                "sessionID": session,
            }
        });
        assert_eq!(open, expected.to_string(), "keys: {keys:?}");
    }
}

#[tokio::test]
async fn signed_relay_open_carries_a_timestamp_and_a_signature_that_verify() {
    let (gateway, target, session, open) = first_open("sign_session_open = true").await;
    let value: serde_json::Value = serde_json::from_str(&open).unwrap();
    let fields = &value["relayOpen"];
    assert_eq!(fields["fromNodeID"], gateway);
    assert_eq!(fields["toNodeID"], target);
    assert_eq!(fields["sessionID"], session);
    let timestamp = fields["timestamp"]
        .as_i64()
        .unwrap_or_else(|| panic!("no integer timestamp: {open}"));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!(
        (now - timestamp).abs() <= 5,
        "timestamp {timestamp}, now {now}"
    );
    let signature = fields["signature"]
        .as_str()
        .unwrap_or_else(|| panic!("no signature: {open}"));
    assert!(teale_protocol::verify_relay_open(
        &gateway, &target, &session, timestamp, signature
    ));
    assert!(!teale_protocol::verify_relay_open(
        &gateway,
        &target,
        &session,
        timestamp + 1,
        signature
    ));
    // The same proof as the node reads it from the raw message.
    let proof = teale_protocol::RelayOpenProof::from_message(&open);
    assert_eq!(proof.timestamp, Some(timestamp));
    assert_eq!(proof.signature.as_deref(), Some(signature));
}

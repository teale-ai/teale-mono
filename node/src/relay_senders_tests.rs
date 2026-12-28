//! `[relay] allowed_senders` through the real relay session: a relay
//! stand-in on loopback drives `run_relay_session` (its read task answers
//! session opens, its main loop dispatches relay data to
//! `handle_relay_data`), and a backend stand-in counts the completions the
//! node asks it for.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Notify, Semaphore};
use tokio_tungstenite::tungstenite::Message;

use super::{run_relay_session, Config};
use crate::backend::Backend;
use crate::cluster::NodeRuntimeState;
use crate::identity::NodeIdentity;

pub(crate) fn random_node_id() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Backend stand-in: counts every POST /v1/chat/completions and answers it
/// with one chunk, then `[DONE]` once a `release` permit is free.
async fn counting_backend(release: Arc<Semaphore>) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let counter = counter.clone();
            let release = release.clone();
            tokio::spawn(async move {
                let request = read_request(&mut stream).await;
                if !request.starts_with("POST /v1/chat/completions ") {
                    let body = r#"{"detail":"Not Found"}"#;
                    let response = format!(
                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    return;
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let chunk =
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n";
                let _ = stream.write_all(format!("{head}{chunk}").as_bytes()).await;
                let _ = stream.flush().await;
                let _permit = release.acquire().await;
                let _ = stream.write_all(b"data: [DONE]\n\n").await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (port, hits)
}

/// Read one HTTP request: the head, then `Content-Length` bytes of body.
async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&buffer).to_string();
        if let Some(head_end) = text.find("\r\n\r\n") {
            let length = text[..head_end]
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if buffer.len() >= head_end + 4 + length {
                return text;
            }
        }
    }
    String::from_utf8_lossy(&buffer).to_string()
}

/// One node on a relay stand-in, with the stand-in's two ends.
pub(crate) struct Harness {
    pub(crate) node_id: String,
    to_node: mpsc::UnboundedSender<Value>,
    from_node: mpsc::UnboundedReceiver<Value>,
    hits: Arc<AtomicUsize>,
    pub(crate) release: Arc<Semaphore>,
    shutdown: Arc<Notify>,
    session: tokio::task::JoinHandle<anyhow::Result<()>>,
    dir: std::path::PathBuf,
}

impl Harness {
    /// `relay_keys`: extra lines for the node's `[relay]` table.
    /// `release_permits`: completions that finish without waiting.
    pub(crate) async fn start(relay_keys: &str, release_permits: usize) -> Self {
        let release = Arc::new(Semaphore::new(release_permits));
        let (backend_port, hits) = counting_backend(release.clone()).await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_port = listener.local_addr().unwrap().port();
        let (to_node, mut to_node_rx) = mpsc::unbounded_channel::<Value>();
        let (from_node_tx, from_node) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let (mut write, mut read) = ws.split();
            loop {
                tokio::select! {
                    incoming = read.next() => match incoming {
                        Some(Ok(Message::Text(text))) => {
                            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                                let _ = from_node_tx.send(value);
                            }
                        }
                        Some(Ok(_)) => {}
                        _ => break,
                    },
                    outgoing = to_node_rx.recv() => match outgoing {
                        Some(value) => {
                            if write.send(Message::Text(value.to_string())).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    },
                }
            }
        });

        let config: Config = toml::from_str(&format!(
            r#"
            [relay]
            url = "ws://127.0.0.1:{relay_port}/ws"
            {relay_keys}

            [llama]
            binary = "unused"
            model = "unused"
            model_id = "org/model"
            port = {backend_port}

            [node]
            display_name = "senders"
            "#
        ))
        .unwrap();

        let dir = std::env::temp_dir().join(format!("teale-senders-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let identity = NodeIdentity::load_or_create_in(dir.join("id.key")).unwrap();
        let node_id = identity.node_id();
        let state = Arc::new(NodeRuntimeState::new(4));
        let proxy = crate::inference::InferenceProxy::new(backend_port, "org/model", "org/model");
        proxy.mark_ready_for_tests(true);
        let llama = config.llama.clone().unwrap();
        let swap = crate::swap::SwapManager::new(
            Backend::Http(proxy),
            None,
            "org/model".to_string(),
            None,
            llama.clone(),
            vec![],
            state.clone(),
        );
        let hardware = crate::hardware::detect_hardware(&config.node);
        let capabilities = crate::hardware::build_capabilities(
            hardware.clone(),
            Some("org/model"),
            4,
            vec![],
            None,
            None,
        );
        let status = Arc::new(crate::status_server::StatusState::new(
            "senders".to_string(),
            hardware,
            dir.clone(),
            crate::model_registry::RegistryStore::new(dir.join("model-registry.json")),
            crate::model_registry::PersistedRegistry {
                privacy_filter_mode: crate::privacy_filter::PrivacyFilterMode::Off,
                ..Default::default()
            },
            swap.clone(),
            Some(llama),
            crate::account_session::AccountSessionStore::in_data_dir(&dir),
            config.relay.url.clone(),
            state.clone(),
        ));
        let shutdown = Arc::new(Notify::new());
        let stop = shutdown.clone();
        let session = tokio::spawn(async move {
            let device_info = json!({ "name": "senders" });
            run_relay_session(
                &config,
                &identity,
                "senders",
                &capabilities,
                &swap,
                &state,
                &device_info,
                status,
                stop,
            )
            .await
        });

        let mut harness = Self {
            node_id,
            to_node,
            from_node,
            hits,
            release,
            shutdown,
            session,
            dir,
        };
        harness.next_where(|m| m.get("register").is_some()).await;
        harness
    }

    pub(crate) fn send(&self, message: Value) {
        self.to_node.send(message).unwrap();
    }

    /// Everything the node sends until `done` matches (inclusive).
    pub(crate) async fn until(&mut self, done: impl Fn(&Value) -> bool) -> Vec<Value> {
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let message = tokio::time::timeout_at(deadline, self.from_node.recv())
                .await
                .unwrap_or_else(|_| panic!("timed out; the node sent {seen:#?}"))
                .expect("relay stand-in closed");
            let last = done(&message);
            seen.push(message);
            if last {
                return seen;
            }
        }
    }

    async fn next_where(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        self.until(wanted).await.pop().unwrap()
    }

    pub(crate) fn backend_hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    pub(crate) async fn stop(self) {
        self.shutdown.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.session).await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn open(from: &str, to: &str, session: &str) -> Value {
    json!({ "relayOpen": { "fromNodeID": from, "toNodeID": to, "sessionID": session } })
}

pub(crate) fn close(from: &str, to: &str, session: &str) -> Value {
    json!({ "relayClose": { "fromNodeID": from, "toNodeID": to, "sessionID": session } })
}

pub(crate) fn data(from: &str, to: &str, session: &str, message: Value) -> Value {
    let encoded = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        serde_json::to_vec(&message).unwrap(),
    );
    json!({ "relayData": {
        "fromNodeID": from, "toNodeID": to, "sessionID": session, "data": encoded
    } })
}

pub(crate) fn inference_request(request_id: &str) -> Value {
    json!({ "inferenceRequest": {
        "requestID": request_id,
        "request": {
            "model": "org/model",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true
        },
        "streaming": true
    } })
}

pub(crate) fn hello() -> Value {
    json!({ "hello": { "deviceInfo": {}, "protocolVersion": 1 } })
}

pub(crate) fn load_model(request_id: &str) -> Value {
    json!({ "loadModel": { "requestID": request_id, "modelID": "org/other-model" } })
}

/// The cluster message inside a relayData the node sent, as
/// `{kind: payload}` (the node wraps payloads in Swift's `{"_0": ...}`).
pub(crate) fn cluster(message: &Value) -> Option<Value> {
    let data = message.get("relayData")?;
    let bytes = teale_protocol::decode_relay_data(&data["data"])?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let (kind, payload) = value.as_object()?.iter().next()?;
    let payload = payload.get("_0").unwrap_or(payload).clone();
    Some(json!({ kind.clone(): payload }))
}

/// The node's final answer to `request_id`: inferenceComplete or inferenceError.
pub(crate) fn answers(request_id: &str) -> impl Fn(&Value) -> bool + '_ {
    move |message| {
        cluster(message).is_some_and(|c| {
            ["inferenceComplete", "inferenceError"]
                .iter()
                .any(|kind| c[kind]["requestID"] == request_id)
        })
    }
}

/// Every message in `seen` the node addressed to `peer`.
pub(crate) fn sent_to<'a>(seen: &'a [Value], peer: &str) -> Vec<&'a Value> {
    seen.iter()
        .filter(|m| {
            m.as_object()
                .and_then(|o| o.values().next())
                .is_some_and(|payload| payload["toNodeID"] == peer)
        })
        .collect()
}

#[tokio::test]
async fn allowed_senders_serves_a_listed_sender_and_nothing_from_an_unlisted_one() {
    let gateway = random_node_id();
    let stranger = random_node_id();
    // Listed in upper case: ids are compared without regard to case.
    let keys = format!("allowed_senders = [\"{}\"]", gateway.to_uppercase());
    let mut node = Harness::start(&keys, 8).await;
    let me = node.node_id.clone();

    node.send(open(&stranger, &me, "s-stranger"));
    node.send(data(
        &stranger,
        &me,
        "s-stranger",
        inference_request("r-stranger"),
    ));
    node.send(data(&stranger, &me, "s-stranger", load_model("l-stranger")));
    node.send(data(&stranger, &me, "s-stranger", hello()));
    // The listed sender's request ends the scenario: the node handles relay
    // messages in order, so the stranger's were all handled before it.
    node.send(open(&gateway, &me, "s-gateway"));
    node.send(data(
        &gateway,
        &me,
        "s-gateway",
        inference_request("r-gateway"),
    ));
    let seen = node.until(answers("r-gateway")).await;

    let to_gateway = sent_to(&seen, &gateway);
    assert!(
        to_gateway.iter().any(|m| m.get("relayReady").is_some()),
        "the listed sender's open was not answered: {seen:#?}"
    );
    assert!(
        to_gateway
            .iter()
            .any(|m| cluster(m).is_some_and(|c| c["inferenceComplete"]["requestID"] == "r-gateway")),
        "the listed sender was not served: {seen:#?}"
    );
    let to_stranger = sent_to(&seen, &stranger);
    assert!(
        to_stranger.is_empty(),
        "the unlisted sender got answers (relayReady, a served request, a loadModel reply or a helloAck): {to_stranger:#?}"
    );
    assert_eq!(
        node.backend_hits(),
        1,
        "only the listed sender's request may reach the backend"
    );
    node.stop().await;
}

#[tokio::test]
async fn an_unlisted_senders_close_does_not_end_a_listed_senders_request() {
    let gateway = random_node_id();
    let stranger = random_node_id();
    let keys = format!("allowed_senders = [\"{gateway}\"]");
    // No free permit: the backend holds the stream open after one chunk.
    let mut node = Harness::start(&keys, 0).await;
    let me = node.node_id.clone();

    node.send(open(&gateway, &me, "s-gateway"));
    node.send(data(
        &gateway,
        &me,
        "s-gateway",
        inference_request("r-gateway"),
    ));
    node.until(|m| cluster(m).is_some_and(|c| c.get("inferenceChunk").is_some()))
        .await;
    // A close naming the request's session, from another sender.
    node.send(close(&stranger, &me, "s-gateway"));
    // The main loop answers this hello only after it handled the close.
    node.send(data(&gateway, &me, "s-gateway", hello()));
    node.until(|m| cluster(m).is_some_and(|c| c.get("helloAck").is_some()))
        .await;
    node.release.add_permits(1);
    let seen = node.until(answers("r-gateway")).await;

    assert!(
        seen.iter()
            .any(|m| cluster(m).is_some_and(|c| c["inferenceComplete"]["requestID"] == "r-gateway")),
        "the request was ended by an unlisted sender's close: {seen:#?}"
    );
    node.stop().await;
}

#[tokio::test]
async fn without_allowed_senders_every_sender_is_served_as_before() {
    let stranger = random_node_id();
    let mut node = Harness::start("", 8).await;
    let me = node.node_id.clone();

    node.send(open(&stranger, &me, "s-stranger"));
    node.send(data(&stranger, &me, "s-stranger", load_model("l-stranger")));
    node.send(data(
        &stranger,
        &me,
        "s-stranger",
        inference_request("r-stranger"),
    ));
    let seen = node.until(answers("r-stranger")).await;

    let to_stranger = sent_to(&seen, &stranger);
    assert!(to_stranger
        .iter()
        .any(|m| m["relayReady"]["sessionID"] == "s-stranger"));
    assert!(to_stranger
        .iter()
        .any(|m| cluster(m).is_some_and(|c| c["inferenceComplete"]["requestID"] == "r-stranger")));
    assert_eq!(node.backend_hits(), 1);
    node.stop().await;
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A relayOpen signed the way a gateway with `sign_session_open` signs it.
pub(crate) fn signed_open(
    key: &ed25519_dalek::SigningKey,
    to: &str,
    session: &str,
    timestamp: i64,
) -> Value {
    use ed25519_dalek::Signer;
    let from = hex::encode(key.verifying_key().as_bytes());
    let text = teale_protocol::relay_open_signing_string(&from, to, session, timestamp);
    let signature = hex::encode(key.sign(text.as_bytes()).to_bytes());
    json!({ "relayOpen": {
        "fromNodeID": from, "toNodeID": to, "sessionID": session,
        "timestamp": timestamp, "signature": signature
    } })
}

#[tokio::test]
async fn require_signed_open_answers_and_serves_only_a_proven_session() {
    let gateway_key = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
    let other_key = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
    let gateway = hex::encode(gateway_key.verifying_key().as_bytes());
    let other = hex::encode(other_key.verifying_key().as_bytes());
    let keys = format!("allowed_senders = [\"{gateway}\"]\nrequire_signed_open = true");
    let mut node = Harness::start(&keys, 8).await;
    let me = node.node_id.clone();
    let now = unix_now();

    let mut forged = signed_open(&other_key, &me, "s-forged", now);
    forged["relayOpen"]["fromNodeID"] = json!(gateway);
    let refused_opens = [
        ("s-unsigned", open(&gateway, &me, "s-unsigned")),
        ("s-forged", forged),
        (
            "s-late",
            signed_open(&gateway_key, &me, "s-late", now - 301),
        ),
        // Far past the window: at +301 one tick of the clock brings it inside.
        (
            "s-early",
            signed_open(&gateway_key, &me, "s-early", now + 600),
        ),
        // Signed for another node: the signature covers the receiver.
        (
            "s-elsewhere",
            signed_open(&gateway_key, &random_node_id(), "s-elsewhere", now),
        ),
        // A valid signature, but by a sender that is not listed.
        (
            "s-unlisted",
            signed_open(&other_key, &me, "s-unlisted", now),
        ),
    ];
    for (session, message) in refused_opens {
        let from = message["relayOpen"]["fromNodeID"]
            .as_str()
            .unwrap()
            .to_string();
        node.send(message);
        node.send(data(
            &from,
            &me,
            session,
            inference_request(&format!("r-{session}")),
        ));
    }
    // Data on a session that was never opened, naming the listed sender.
    node.send(data(&gateway, &me, "s-never", inference_request("r-never")));
    // A valid open: answered, and its request served.
    node.send(signed_open(&gateway_key, &me, "s-good", now));
    node.send(data(&gateway, &me, "s-good", inference_request("r-good")));
    let mut seen = node.until(answers("r-good")).await;

    // The gateway closes the session; a second open of the same session id
    // (a replay of the valid one) is refused, and data on it is dropped.
    node.send(close(&gateway, &me, "s-good"));
    node.send(signed_open(&gateway_key, &me, "s-good", now));
    node.send(data(&gateway, &me, "s-good", inference_request("r-replay")));
    // A fresh valid session ends the scenario: its hello is answered by the
    // main loop after everything above was handled.
    node.send(signed_open(&gateway_key, &me, "s-marker", now));
    node.send(data(&gateway, &me, "s-marker", hello()));
    seen.extend(
        node.until(|m| cluster(m).is_some_and(|c| c.get("helloAck").is_some()))
            .await,
    );

    let readies: Vec<&str> = seen
        .iter()
        .filter_map(|m| m["relayReady"]["sessionID"].as_str())
        .collect();
    assert_eq!(readies, ["s-good", "s-marker"], "answered opens: {seen:#?}");
    let answered: Vec<Value> = seen
        .iter()
        .filter_map(cluster)
        .filter(|c| c.as_object().is_some_and(|o| !o.contains_key("helloAck")))
        .collect();
    assert_eq!(
        answered.len(),
        2,
        "only r-good may be served (one chunk, one complete): {answered:#?}"
    );
    assert!(answered
        .iter()
        .all(|c| c.as_object().unwrap().values().next().unwrap()["requestID"] == "r-good"));
    assert!(sent_to(&seen, &other).is_empty());
    assert_eq!(node.backend_hits(), 1);
    node.stop().await;
}

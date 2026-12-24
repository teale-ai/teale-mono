//! Ids in relay messages are logged in short form. The relay forwards ids as
//! the sender wrote them, so they need not be ASCII. These tests drive the
//! real `run_relay_session` against a relay stand-in on loopback, with the
//! INFO logging the node always installs (log arguments are only evaluated
//! when the level is on), send one message whose id holds a multi-byte
//! character across the cut, and then check that the session goes on: a
//! request from a well-formed sender is still answered.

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

/// 64 characters; byte 16 falls inside the euro sign (bytes 15..18).
fn wide_node_id() -> String {
    format!("{}\u{20ac}{}", "a".repeat(15), "b".repeat(48))
}

/// Byte 8 falls inside the euro sign (bytes 7..10).
const WIDE_SESSION_ID: &str = "s-relay\u{20ac}-1";

fn random_node_id() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// INFO logging for this test's thread. `#[tokio::test]` runs every task it
/// spawns on that thread, so the relay session logs through it too.
fn info_logging() -> tracing::subscriber::DefaultGuard {
    tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_test_writer()
            .finish(),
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
struct Harness {
    node_id: String,
    to_node: mpsc::UnboundedSender<Value>,
    from_node: mpsc::UnboundedReceiver<Value>,
    hits: Arc<AtomicUsize>,
    release: Arc<Semaphore>,
    shutdown: Arc<Notify>,
    session: tokio::task::JoinHandle<anyhow::Result<()>>,
    dir: std::path::PathBuf,
}

impl Harness {
    /// `release_permits`: completions that finish without waiting.
    async fn start(release_permits: usize) -> Self {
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

            [llama]
            binary = "unused"
            model = "unused"
            model_id = "org/model"
            port = {backend_port}

            [node]
            display_name = "relay-ids"
            "#
        ))
        .unwrap();

        let dir = std::env::temp_dir().join(format!("teale-relay-ids-{}", uuid::Uuid::new_v4()));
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
            "relay-ids".to_string(),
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
            let device_info = json!({ "name": "relay-ids" });
            run_relay_session(
                &config,
                &identity,
                "relay-ids",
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
        harness.until(|m| m.get("register").is_some()).await;
        harness
    }

    fn send(&self, message: Value) {
        self.to_node.send(message).unwrap();
    }

    /// Everything the node sends until `done` matches (inclusive).
    async fn until(&mut self, done: impl Fn(&Value) -> bool) -> Vec<Value> {
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let message = match tokio::time::timeout_at(deadline, self.from_node.recv()).await {
                Ok(Some(message)) => message,
                Ok(None) => panic!(
                    "the relay connection ended (relay session finished: {}); the node sent {seen:#?}",
                    self.session.is_finished()
                ),
                Err(_) => panic!(
                    "timed out (relay session finished: {}); the node sent {seen:#?}",
                    self.session.is_finished()
                ),
            };
            let last = done(&message);
            seen.push(message);
            if last {
                return seen;
            }
        }
    }

    /// A request from a well-formed sender is answered with
    /// inferenceComplete, and the relay session is still running.
    async fn still_serves(&mut self, session_id: &str, request_id: &str) {
        let peer = random_node_id();
        let node_id = self.node_id.clone();
        self.send(open(&peer, &node_id, session_id));
        self.send(data(
            &peer,
            &node_id,
            session_id,
            inference_request(request_id),
        ));
        let seen = self.until(answers(request_id)).await;
        let answer = cluster(seen.last().unwrap()).unwrap();
        assert_eq!(
            answer["inferenceComplete"]["requestID"], request_id,
            "{answer}"
        );
        assert!(!self.session.is_finished());
    }

    fn backend_hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    async fn stop(self) {
        self.shutdown.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.session).await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn open(from: &str, to: &str, session: &str) -> Value {
    json!({ "relayOpen": { "fromNodeID": from, "toNodeID": to, "sessionID": session } })
}

fn close(from: &str, to: &str, session: &str) -> Value {
    json!({ "relayClose": { "fromNodeID": from, "toNodeID": to, "sessionID": session } })
}

fn data(from: &str, to: &str, session: &str, message: Value) -> Value {
    let encoded = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        serde_json::to_vec(&message).unwrap(),
    );
    json!({ "relayData": {
        "fromNodeID": from, "toNodeID": to, "sessionID": session, "data": encoded
    } })
}

fn inference_request(request_id: &str) -> Value {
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

/// The cluster message inside a relayData the node sent, as
/// `{kind: payload}` (the node wraps payloads in Swift's `{"_0": ...}`).
fn cluster(message: &Value) -> Option<Value> {
    let data = message.get("relayData")?;
    let bytes = teale_protocol::decode_relay_data(&data["data"])?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let (kind, payload) = value.as_object()?.iter().next()?;
    let payload = payload.get("_0").unwrap_or(payload).clone();
    Some(json!({ kind.clone(): payload }))
}

/// The node's final answer to `request_id`: inferenceComplete or inferenceError.
fn answers(request_id: &str) -> impl Fn(&Value) -> bool + '_ {
    move |message| {
        cluster(message).is_some_and(|c| {
            ["inferenceComplete", "inferenceError"]
                .iter()
                .any(|kind| c[kind]["requestID"] == request_id)
        })
    }
}

/// Send `message`, then check that the session still serves a request.
async fn session_goes_on_after(message: Value) {
    let _log = info_logging();
    let mut node = Harness::start(8).await;
    node.send(message);
    node.still_serves("s-after", "r-after").await;
    assert_eq!(node.backend_hits(), 1);
    node.stop().await;
}

#[tokio::test]
async fn peer_joined_with_a_non_ascii_node_id() {
    session_goes_on_after(json!({ "peerJoined": {
        "nodeID": wide_node_id(), "displayName": "peer"
    } }))
    .await;
}

#[tokio::test]
async fn peer_left_with_a_non_ascii_node_id() {
    session_goes_on_after(json!({ "peerLeft": {
        "nodeID": wide_node_id(), "displayName": "peer"
    } }))
    .await;
}

#[tokio::test]
async fn register_ack_with_a_non_ascii_node_id() {
    session_goes_on_after(json!({ "registerAck": { "nodeID": wide_node_id() } })).await;
}

#[tokio::test]
async fn relay_open_with_a_non_ascii_sender() {
    session_goes_on_after(open(&wide_node_id(), "x", "s-open")).await;
}

#[tokio::test]
async fn relay_open_with_a_non_ascii_session_id() {
    session_goes_on_after(open(&random_node_id(), "x", WIDE_SESSION_ID)).await;
}

#[tokio::test]
async fn relay_close_with_a_non_ascii_sender() {
    session_goes_on_after(close(&wide_node_id(), "x", "s-close")).await;
}

#[tokio::test]
async fn relay_close_with_a_non_ascii_session_id() {
    session_goes_on_after(close(&random_node_id(), "x", WIDE_SESSION_ID)).await;
}

#[tokio::test]
async fn relay_data_hello_from_a_non_ascii_sender() {
    let hello = json!({ "hello": { "deviceInfo": {}, "protocolVersion": 1 } });
    session_goes_on_after(data(&wide_node_id(), "x", "s-hello", hello)).await;
}

#[tokio::test]
async fn relay_data_that_does_not_decode_from_a_non_ascii_sender() {
    session_goes_on_after(json!({ "relayData": {
        "fromNodeID": wide_node_id(), "toNodeID": "x", "sessionID": "s-data", "data": 7
    } }))
    .await;
}

#[tokio::test]
async fn inference_request_from_a_non_ascii_sender_is_served() {
    let _log = info_logging();
    let mut node = Harness::start(8).await;
    let sender = wide_node_id();
    let node_id = node.node_id.clone();
    node.send(data(
        &sender,
        &node_id,
        "s-wide",
        inference_request("r-wide"),
    ));
    let seen = node.until(answers("r-wide")).await;
    let answer = seen.last().unwrap();
    assert_eq!(answer["relayData"]["toNodeID"], sender.as_str());
    assert!(cluster(answer).unwrap()["inferenceComplete"].is_object());
    node.still_serves("s-after", "r-after").await;
    assert_eq!(node.backend_hits(), 2);
    node.stop().await;
}

#[tokio::test]
async fn peer_not_found_naming_a_non_ascii_peer_with_a_request_in_flight() {
    let _log = info_logging();
    // No permits: the first request stays in flight until it is aborted.
    let mut node = Harness::start(0).await;
    let sender = wide_node_id();
    let node_id = node.node_id.clone();
    node.send(data(
        &sender,
        &node_id,
        "s-wide",
        inference_request("r-wide"),
    ));
    node.until(|m| cluster(m).is_some_and(|c| c["inferenceChunk"]["requestID"] == "r-wide"))
        .await;
    node.send(json!({ "error": {
        "code": "peer_not_found",
        "message": format!("Peer {sender} is not connected")
    } }));
    node.release.add_permits(8);
    node.still_serves("s-after", "r-after").await;
    assert_eq!(node.backend_hits(), 2);
    node.stop().await;
}

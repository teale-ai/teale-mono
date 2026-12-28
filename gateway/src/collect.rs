//! Collect a full completion from one device, out of band.
//!
//! Shared by the probation benchmark (benchmark.rs), the stranger shadow
//! replay (shadow.rs) and the operator's node bench (handlers/node_bench.rs):
//! open a session to a specific node, send one non-client request, aggregate
//! the streamed chunks. `collect_completion` returns text + timing or an
//! error; `collect_measured` returns a record of ids, counts and times on
//! every outcome. This mirrors the probe.rs dispatch shape but returns the
//! output instead of only observing latency - kept generic so every
//! out-of-band caller shares one session-lifecycle implementation
//! (`NodeSession`: admit/open/register/send/close/dec, with cleanup on every
//! failure path).

use std::time::Duration;

use serde::{Serialize, Serializer};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::Instant;
use uuid::Uuid;

use teale_protocol::{openai::ChatCompletionRequest, ClusterMessage, InferenceRequestPayload};

use crate::handlers::chat::chunk_carries_output;
use crate::relay_client::{PendingSession, SessionEvent, SESSION_CHANNEL_CAPACITY};
use crate::state::AppState;

const OPEN_TIMEOUT: Duration = Duration::from_secs(8);

/// How relay_client words an open the relay refused because it holds no such
/// peer.
const PEER_NOT_CONNECTED: &str = "peer not connected";

/// Characters kept of a text the node chose (its error message, the
/// backend's response id).
const NODE_TEXT_CHARS: usize = 300;

/// Bytes kept of the answer when a caller asks for it.
const TEXT_BYTES: usize = 4096;

/// An open session to one node, counted as in flight there. Dropping it
/// closes the session and gives the count back, exactly once on every path.
struct NodeSession<'a> {
    state: &'a AppState,
    node_id: &'a str,
    session_id: String,
}

impl<'a> NodeSession<'a> {
    async fn open(state: &'a AppState, node_id: &'a str) -> anyhow::Result<Self> {
        state.registry.admit(node_id, false, None);
        match state.relay.open_session(node_id, OPEN_TIMEOUT).await {
            Ok(session_id) => Ok(Self {
                state,
                node_id,
                session_id,
            }),
            Err(err) => {
                state.registry.dec_in_flight(node_id, false);
                Err(err)
            }
        }
    }

    /// Send the session's one request; its events arrive on the receiver.
    fn send(
        &self,
        request_id: String,
        request: ChatCompletionRequest,
        capacity: usize,
    ) -> anyhow::Result<mpsc::Receiver<SessionEvent>> {
        let (chunks_tx, rx) = mpsc::channel(capacity);
        self.state.relay.register_session(PendingSession {
            request_id: request_id.clone(),
            device_node_id: self.node_id.to_string(),
            session_id: self.session_id.clone(),
            chunks_tx,
        });
        self.state.relay.send_cluster(
            self.node_id,
            &self.session_id,
            &ClusterMessage::InferenceRequest(Box::new(InferenceRequestPayload {
                request_id,
                request,
                streaming: true,
            })),
        )?;
        Ok(rx)
    }
}

impl Drop for NodeSession<'_> {
    fn drop(&mut self) {
        self.state
            .relay
            .close_session(self.node_id, &self.session_id);
        self.state.registry.dec_in_flight(self.node_id, false);
    }
}

pub struct CollectedCompletion {
    pub text: String,
    pub ttft_ms: u64,
    pub completion_tokens: u64,
}

pub async fn collect_completion(
    state: &AppState,
    node_id: &str,
    model_id: &str,
    request: ChatCompletionRequest,
) -> anyhow::Result<CollectedCompletion> {
    let request_timeout = Duration::from_secs(state.config.reliability.request_timeout_seconds);
    let ttft_deadline = Duration::from_secs(state.config.reliability.ttft_deadline_seconds);

    let session = match NodeSession::open(state, node_id).await {
        Ok(session) => session,
        Err(err) => anyhow::bail!("relay open: {}", err),
    };
    let mut rx = match session.send(Uuid::new_v4().to_string(), request, 64) {
        Ok(rx) => rx,
        Err(err) => anyhow::bail!("relay send: {}", err),
    };

    let started = Instant::now();
    let mut first_token_at: Option<Instant> = None;
    let mut text = String::new();
    let mut chunk_count = 0u64;

    let result = loop {
        let deadline = if first_token_at.is_some() {
            request_timeout
        } else {
            ttft_deadline
        };
        match tokio::time::timeout(deadline, rx.recv()).await {
            Ok(Some(SessionEvent::Chunk(chunk))) => {
                if first_token_at.is_none() {
                    first_token_at = Some(Instant::now());
                }
                chunk_count += 1;
                if let Some(delta) = chunk
                    .get("choices")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("delta"))
                    .and_then(|d| d.get("content"))
                    .and_then(|c| c.as_str())
                {
                    text.push_str(delta);
                }
            }
            Ok(Some(SessionEvent::Complete { tokens_out })) => {
                let Some(first_token_at) = first_token_at else {
                    break Err(anyhow::anyhow!("completed without a first token"));
                };
                break Ok(CollectedCompletion {
                    text,
                    ttft_ms: first_token_at.duration_since(started).as_millis() as u64,
                    completion_tokens: tokens_out.map(|v| v as u64).unwrap_or(chunk_count).max(1),
                });
            }
            Ok(Some(SessionEvent::Error { message, .. })) => {
                break Err(anyhow::anyhow!("upstream error: {}", message));
            }
            Ok(Some(SessionEvent::Disconnect(reason))) => {
                break Err(anyhow::anyhow!("disconnect: {}", reason));
            }
            Ok(None) => break Err(anyhow::anyhow!("channel closed")),
            Err(_) => {
                let phase = if first_token_at.is_some() {
                    "timeout mid-stream"
                } else {
                    "ttft timeout"
                };
                break Err(anyhow::anyhow!("{}", phase));
            }
        }
    };

    let _ = model_id;
    result
}

/// How a measured request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The node's completion message, after at least one chunk.
    Ok,
    /// The node refused the request because its queue is full.
    NodeBusy,
    /// The relay holds no such peer.
    NodeNotConnected,
    /// The session open failed in any other way.
    OpenTimeout,
    /// The request never left the gateway.
    SendFailed,
    /// Any other error on the session, or a completion without a chunk.
    NodeError,
    /// No chunk within the first-chunk limit.
    NoFirstChunk,
    /// No end within the total limit.
    Stalled,
    /// The session was closed, or the relay connection dropped.
    Disconnected,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NodeBusy => "node_busy",
            Self::NodeNotConnected => "node_not_connected",
            Self::OpenTimeout => "open_timeout",
            Self::SendFailed => "send_failed",
            Self::NodeError => "node_error",
            Self::NoFirstChunk => "no_first_chunk",
            Self::Stalled => "stalled",
            Self::Disconnected => "disconnected",
        }
    }
}

impl Serialize for Outcome {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MeasuredError {
    /// The node's error code as relay_client gives it; None for a failure
    /// the gateway saw itself.
    pub code: Option<String>,
    /// At most 300 characters.
    pub message: String,
}

impl MeasuredError {
    fn new(code: Option<String>, message: &str) -> Self {
        Self {
            code,
            message: message.chars().take(NODE_TEXT_CHARS).collect(),
        }
    }
}

/// When a measured request is given up, both counted from its send.
#[derive(Debug, Clone, Copy)]
pub struct MeasureLimits {
    pub first_chunk: Duration,
    pub total: Duration,
}

/// What one request to one node did. Counts and times seen before a failure
/// are kept.
#[derive(Debug, Clone, Serialize)]
pub struct MeasuredCompletion {
    /// `requestID` of the request: the id the node logs, and its `user` field.
    pub relay_request_id: String,
    /// None when no session opened; then nothing was sent to the node.
    pub relay_session_id: Option<String>,
    /// `id` of the first chunk that has one (at most 300 characters).
    pub backend_response_id: Option<String>,
    pub outcome: Outcome,
    pub error: Option<MeasuredError>,
    /// Unix milliseconds when the request was sent. When no session opened:
    /// when the open failed.
    pub started_at_ms: u64,
    pub open_ms: u64,
    /// From the send to the first chunk of any kind.
    pub first_chunk_ms: Option<u64>,
    /// From the send to the first chunk that carries output.
    pub first_output_ms: Option<u64>,
    /// From the send to the end; 0 when no session opened.
    pub total_ms: u64,
    pub chunks: u64,
    /// Chunks that carry output (`chunk_carries_output`).
    pub output_chunks: u64,
    /// Bytes of content, reasoning, reasoning_content and tool-call argument
    /// text, added up as the chunks pass.
    pub output_bytes: u64,
    /// `tokensOut` of the node's completion message.
    pub node_reported_tokens: Option<u32>,
    /// The last `usage` object the backend sent, as received.
    pub backend_usage: Option<Value>,
    pub backend_prompt_tokens: Option<u64>,
    pub backend_completion_tokens: Option<u64>,
    pub finish_reason: Option<String>,
    /// The start of the answer's content, only when the caller asked for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Send one request to one node and report what it did. Never fails: every
/// way it can end is an `Outcome`. The request is made to stream, to report
/// usage, and to carry its own relay request id as `user`.
pub async fn collect_measured(
    state: &AppState,
    node_id: &str,
    mut request: ChatCompletionRequest,
    limits: MeasureLimits,
    keep_text: bool,
) -> MeasuredCompletion {
    let mut seen = MeasuredCompletion {
        relay_request_id: Uuid::new_v4().to_string(),
        relay_session_id: None,
        backend_response_id: None,
        outcome: Outcome::Ok,
        error: None,
        started_at_ms: 0,
        open_ms: 0,
        first_chunk_ms: None,
        first_output_ms: None,
        total_ms: 0,
        chunks: 0,
        output_chunks: 0,
        output_bytes: 0,
        node_reported_tokens: None,
        backend_usage: None,
        backend_prompt_tokens: None,
        backend_completion_tokens: None,
        finish_reason: None,
        text: keep_text.then(String::new),
    };
    request.stream = Some(true);
    request.stream_options = Some(serde_json::json!({ "include_usage": true }));
    request.user = Some(seen.relay_request_id.clone());

    let opening = Instant::now();
    let opened = NodeSession::open(state, node_id).await;
    seen.open_ms = elapsed_ms(opening);
    let sent = match &opened {
        Ok(session) => {
            seen.relay_session_id = Some(session.session_id.clone());
            session
                .send(
                    seen.relay_request_id.clone(),
                    request,
                    SESSION_CHANNEL_CAPACITY,
                )
                .map_err(|err| (Outcome::SendFailed, err.to_string()))
        }
        Err(err) => {
            let text = err.to_string();
            if text.starts_with(PEER_NOT_CONNECTED) {
                Err((Outcome::NodeNotConnected, text))
            } else {
                Err((Outcome::OpenTimeout, text))
            }
        }
    };
    let started = Instant::now();
    seen.started_at_ms = unix_ms();
    let (outcome, error) = match sent {
        Ok(mut rx) => seen.drain(&mut rx, started, limits).await,
        Err((outcome, text)) => (outcome, Some(MeasuredError::new(None, &text))),
    };
    seen.total_ms = elapsed_ms(started);
    seen.outcome = outcome;
    seen.error = error;
    seen.finish();
    seen
}

impl MeasuredCompletion {
    /// Count the session's events until it ends or a limit passes.
    async fn drain(
        &mut self,
        rx: &mut mpsc::Receiver<SessionEvent>,
        started: Instant,
        limits: MeasureLimits,
    ) -> (Outcome, Option<MeasuredError>) {
        let failed = |outcome, code, message: &str| {
            let error = MeasuredError::new(code, message);
            (outcome, Some(error))
        };
        loop {
            let (limit, late) = if self.chunks == 0 && limits.first_chunk <= limits.total {
                (limits.first_chunk, Outcome::NoFirstChunk)
            } else {
                (limits.total, Outcome::Stalled)
            };
            // The clock is asked first: a node that always has the next chunk
            // ready does not outrun the limit.
            let event = tokio::select! {
                biased;
                () = tokio::time::sleep_until(started + limit) => {
                    let what = if late == Outcome::Stalled { "end" } else { "chunk" };
                    let message = format!("no {what} within {} s", limit.as_secs());
                    return failed(late, None, &message);
                }
                event = rx.recv() => event,
            };
            match event {
                Some(SessionEvent::Chunk(chunk)) => self.count(&chunk, elapsed_ms(started)),
                Some(SessionEvent::Complete { tokens_out }) => {
                    self.node_reported_tokens = tokens_out;
                    if self.chunks == 0 {
                        return failed(Outcome::NodeError, None, "completed without a chunk");
                    }
                    return (Outcome::Ok, None);
                }
                Some(SessionEvent::Error { message, code }) => {
                    let outcome = if code.as_deref() == Some("queuefull") {
                        Outcome::NodeBusy
                    } else {
                        Outcome::NodeError
                    };
                    return failed(outcome, code, &message);
                }
                Some(SessionEvent::Disconnect(reason)) => {
                    return failed(Outcome::Disconnected, None, &reason);
                }
                None => return failed(Outcome::Disconnected, None, "channel closed"),
            }
        }
    }

    fn count(&mut self, chunk: &Value, at_ms: u64) {
        self.chunks += 1;
        self.first_chunk_ms.get_or_insert(at_ms);
        if chunk_carries_output(chunk) {
            self.output_chunks += 1;
            self.first_output_ms.get_or_insert(at_ms);
        }
        self.output_bytes += output_bytes(chunk);
        if self.backend_response_id.is_none() {
            self.backend_response_id = chunk
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(|id| id.chars().take(NODE_TEXT_CHARS).collect());
        }
        if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_object()) {
            self.backend_usage = Some(usage.clone());
        }
        if let Some(reason) = chunk
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
        {
            self.finish_reason = Some(reason.to_string());
        }
        if let (Some(text), Some(content)) = (
            self.text.as_mut().filter(|text| text.len() < TEXT_BYTES),
            chunk
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str),
        ) {
            text.push_str(content);
        }
    }

    /// Read the counts out of the usage, and cut the text to its limit.
    fn finish(&mut self) {
        let count = |key: &str| self.backend_usage.as_ref()?.get(key)?.as_u64();
        self.backend_prompt_tokens = count("prompt_tokens");
        self.backend_completion_tokens = count("completion_tokens");
        if let Some(text) = &mut self.text {
            let mut end = text.len().min(TEXT_BYTES);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
    }
}

fn output_bytes(chunk: &Value) -> u64 {
    let Some(delta) = chunk.pointer("/choices/0/delta") else {
        return 0;
    };
    let len = |text: Option<&Value>| text.and_then(Value::as_str).map_or(0, str::len) as u64;
    let arguments: u64 = delta
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|call| len(call.pointer("/function/arguments")))
        .sum();
    len(delta.get("content"))
        + len(delta.get("reasoning"))
        + len(delta.get("reasoning_content"))
        + arguments
}

fn elapsed_ms(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use std::sync::Arc;

    use serde_json::{json, Value};
    use teale_protocol::IncomingRelayMessage;
    use tokio::sync::broadcast;
    use tokio_tungstenite::tungstenite::Message;

    use crate::auth::TokenTable;
    use crate::config::Config;
    use crate::db::open_in_memory;
    use crate::model_metrics::ModelMetricsTracker;
    use crate::registry::Registry;
    use crate::relay_client::RelayHandle;
    use crate::scheduler::Scheduler;
    use crate::state::ShareKeyIssuers;

    pub(crate) const NODE: &str =
        "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    /// The far side of the relay: every frame the gateway sent, and a way to
    /// play the node a session was opened to.
    pub(crate) struct FarSide {
        pub state: AppState,
        sent: mpsc::UnboundedReceiver<Message>,
    }

    /// One opened session, seen from the node.
    pub(crate) struct NodeSide {
        pub node_id: String,
        pub session_id: String,
        /// `requestID` of the registered session.
        pub request_id: String,
        /// The `inferenceRequest` payload the node received.
        pub received: Value,
        events: mpsc::Sender<SessionEvent>,
    }

    impl NodeSide {
        pub async fn send(&self, event: SessionEvent) {
            self.events.send(event).await.expect("someone is listening");
        }

        pub async fn chunk(&self, chunk: Value) {
            self.send(SessionEvent::Chunk(chunk)).await;
        }

        pub async fn content(&self, text: &str) {
            self.chunk(json!({ "choices": [{ "delta": { "content": text } }] }))
                .await;
        }

        pub async fn complete(&self, tokens_out: Option<u32>) {
            self.send(SessionEvent::Complete { tokens_out }).await;
        }

        pub async fn error(&self, message: &str, code: Option<&str>) {
            self.send(SessionEvent::Error {
                message: message.into(),
                code: code.map(str::to_string),
            })
            .await;
        }
    }

    impl FarSide {
        pub fn new() -> Self {
            let cfg = Config::defaults();
            let (relay, sent) = RelayHandle::test_handle_with_outbox();
            let state = AppState {
                config: cfg.clone(),
                tokens: TokenTable::default(),
                registry: Registry::new(cfg.reliability.clone()),
                scheduler: Arc::new(Scheduler::new(cfg.scheduler.clone())),
                relay,
                catalog: Arc::new(vec![]),
                db: Some(open_in_memory().unwrap()),
                group_tx: broadcast::channel(8).0,
                model_metrics: Arc::new(ModelMetricsTracker::new()),
                share_key_issuers: ShareKeyIssuers::from_env("TEALE_COLLECT_TEST_ISSUERS"),
                providers: crate::providers::ProvidersHandle::empty_for_test(),
                identity: None,
                pin_join_limiter: Default::default(),
                challenge_limiter: Default::default(),
                started_at: std::time::Instant::now(),
            };
            Self { state, sent }
        }

        /// The payload of the next frame, which must be a `kind`.
        pub async fn frame(&mut self, kind: &str) -> Value {
            let next = tokio::time::timeout(Duration::from_secs(60), self.sent.recv());
            let Ok(Some(Message::Text(text))) = next.await else {
                panic!("expected a {kind} frame")
            };
            let mut frame: Value = serde_json::from_str(&text).unwrap();
            assert!(frame.get(kind).is_some(), "expected {kind}, got {frame}");
            frame[kind].take()
        }

        /// The next session open: (node id, session id).
        pub async fn open(&mut self) -> (String, String) {
            let open = self.frame("relayOpen").await;
            let id = |key: &str| open[key].as_str().unwrap().to_string();
            (id("toNodeID"), id("sessionID"))
        }

        /// Answer the next session open with relayReady and receive its request.
        pub async fn accept(&mut self) -> NodeSide {
            let (node_id, session_id) = self.open().await;
            assert!(self.state.relay.test_signal_ready(&session_id));
            let data = self.frame("relayData").await;
            assert_eq!(data["toNodeID"], node_id);
            assert_eq!(data["sessionID"], session_id);
            let raw = teale_protocol::decode_relay_data(&data["data"]).unwrap();
            let mut message: Value = serde_json::from_slice(&raw).unwrap();
            let received = message["inferenceRequest"]["_0"].take();
            let (request_id, device, events) =
                self.state.relay.test_pending_session(&session_id).unwrap();
            assert_eq!(device, node_id);
            NodeSide {
                node_id,
                session_id,
                request_id,
                received,
                events,
            }
        }

        /// The relay's answer to a session open for a peer it does not hold.
        pub async fn peer_not_found(&self, node_id: &str) {
            self.state
                .relay
                .test_incoming(
                    &self.state.registry,
                    IncomingRelayMessage::Error(teale_protocol::RelayErrorPayload {
                        code: "peer_not_found".into(),
                        message: format!("Peer {node_id} is not connected"),
                        retry_after_seconds: None,
                    }),
                )
                .await;
        }

        /// The session was closed exactly once, nothing else was sent, and
        /// the node's in-flight count is back to zero.
        pub async fn assert_released(&mut self, node_id: &str, session_id: &str) {
            let close = self.frame("relayClose").await;
            assert_eq!(close["toNodeID"], node_id);
            assert_eq!(close["sessionID"], session_id);
            self.assert_silent();
            assert!(self.state.relay.test_pending_session(session_id).is_none());
            assert_eq!(self.state.registry.in_flight(node_id), 0);
        }

        pub fn assert_silent(&mut self) {
            assert!(self.sent.try_recv().is_err(), "an unexpected frame");
        }

        /// The relay client is gone: every later send fails.
        pub fn hang_up(&mut self) {
            self.sent.close();
        }
    }

    pub(crate) fn chat_request() -> ChatCompletionRequest {
        serde_json::from_value(json!({
            "model": "test/model",
            "messages": [{ "role": "user", "content": "the prompt" }],
            "max_tokens": 64,
        }))
        .unwrap()
    }

    /// Runs `collect_completion` against a node played by `script`, checks
    /// that the session was released, and returns its result.
    async fn collected<F, Fut>(script: F) -> Result<CollectedCompletion, String>
    where
        F: FnOnce(NodeSide) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let mut far = FarSide::new();
        let state = far.state.clone();
        let mut session_id = String::new();
        let (result, ()) = tokio::join!(
            collect_completion(&state, NODE, "test/model", chat_request()),
            async {
                let node = far.accept().await;
                assert_eq!(node.node_id, NODE);
                assert_eq!(state.registry.in_flight(NODE), 1);
                assert_eq!(node.received["requestID"], node.request_id);
                assert_eq!(node.received["streaming"], true);
                assert_eq!(
                    node.received["request"],
                    serde_json::to_value(chat_request()).unwrap()
                );
                session_id.clone_from(&node.session_id);
                script(node).await;
            }
        );
        far.assert_released(NODE, &session_id).await;
        result.map_err(|err| err.to_string())
    }

    #[tokio::test]
    async fn collect_completion_takes_the_nodes_token_count() {
        let done = collected(|node| async move {
            node.chunk(json!({ "choices": [{ "delta": { "role": "assistant" } }] }))
                .await;
            node.content("Hello").await;
            node.content(" there").await;
            node.complete(Some(7)).await;
        })
        .await
        .unwrap();
        assert_eq!(done.text, "Hello there");
        assert_eq!(done.completion_tokens, 7);
        assert!(done.ttft_ms < 5_000);
    }

    #[tokio::test]
    async fn collect_completion_counts_chunks_when_the_node_reports_none() {
        let done = collected(|node| async move {
            node.chunk(json!({ "choices": [{ "delta": { "role": "assistant" } }] }))
                .await;
            node.content("Hello").await;
            node.content(" there").await;
            node.complete(None).await;
        })
        .await
        .unwrap();
        assert_eq!(done.text, "Hello there");
        assert_eq!(done.completion_tokens, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn collect_completion_error_texts() {
        let failed = |result: Result<CollectedCompletion, String>| result.err().unwrap();

        let upstream = collected(|node| async move {
            node.content("part").await;
            node.error("backend exploded", Some("internalerror")).await;
        });
        assert_eq!(failed(upstream.await), "upstream error: backend exploded");

        let empty = collected(|node| async move { node.complete(Some(3)).await });
        assert_eq!(failed(empty.await), "completed without a first token");

        let closed = collected(|node| async move {
            node.send(SessionEvent::Disconnect("peer closed session".into()))
                .await;
        });
        assert_eq!(failed(closed.await), "disconnect: peer closed session");

        // Nothing at all, then nothing after the first chunk.
        let silent = collected(|_node| async {});
        assert_eq!(failed(silent.await), "ttft timeout");
        let stuck = collected(|node| async move { node.content("part").await });
        assert_eq!(failed(stuck.await), "timeout mid-stream");
    }

    #[tokio::test(start_paused = true)]
    async fn collect_completion_waits_its_configured_deadlines() {
        let reliability = Config::defaults().reliability;
        let started = tokio::time::Instant::now();
        let _ = collected(|_node| async {}).await;
        assert_eq!(
            started.elapsed().as_secs(),
            reliability.ttft_deadline_seconds
        );

        let started = tokio::time::Instant::now();
        let _ = collected(|node| async move { node.content("part").await }).await;
        assert_eq!(
            started.elapsed().as_secs(),
            reliability.request_timeout_seconds
        );
    }

    #[tokio::test(start_paused = true)]
    async fn collect_completion_open_and_send_failures() {
        // The relay does not hold the peer: no session, nothing to close.
        let mut far = FarSide::new();
        let state = far.state.clone();
        let (result, ()) = tokio::join!(
            collect_completion(&state, NODE, "test/model", chat_request()),
            async {
                let (node_id, _) = far.open().await;
                far.peer_not_found(&node_id).await;
            }
        );
        assert_eq!(
            result.err().unwrap().to_string(),
            format!("relay open: peer not connected: {NODE}")
        );
        far.assert_silent();
        assert_eq!(state.registry.in_flight(NODE), 0);

        // The peer never answers the open.
        let started = tokio::time::Instant::now();
        let mut session_id = String::new();
        let (result, ()) = tokio::join!(
            collect_completion(&state, NODE, "test/model", chat_request()),
            async { session_id = far.open().await.1 }
        );
        assert_eq!(
            result.err().unwrap().to_string(),
            "relay open: timeout waiting for relayReady"
        );
        assert_eq!(started.elapsed(), Duration::from_secs(8));
        far.assert_released(NODE, &session_id).await;

        // The relay client goes away between the open and the send.
        let (result, ()) = tokio::join!(
            collect_completion(&state, NODE, "test/model", chat_request()),
            async {
                let (_, opened) = far.open().await;
                far.hang_up();
                assert!(state.relay.test_signal_ready(&opened));
                session_id = opened;
            }
        );
        assert_eq!(
            result.err().unwrap().to_string(),
            "relay send: relay outbox closed"
        );
        assert!(state.relay.test_pending_session(&session_id).is_none());
        assert_eq!(state.registry.in_flight(NODE), 0);
    }
}

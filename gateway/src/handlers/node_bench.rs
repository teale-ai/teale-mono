//! POST /v1/admin/node-bench - one chat request to one node, named by its id.
//! GET /v1/admin/node-bench/records - what those requests did, one row each.
//!
//! Measures a node before anyone decides to admit it as supply: the request
//! goes to that node and no other, whether or not the registry knows it, and
//! the answer is a record of its ids, the token counts the node and its
//! backend reported, and its timings. A node the registry holds is refused:
//! the route is for nodes that serve no buyer. Nothing here is billed, and
//! nothing here admits a node.

use std::convert::Infallible;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{post, MethodRouter};
use axum::{Extension, Json};
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, SemaphorePermit};

use teale_protocol::openai::ChatCompletionRequest;

use crate::auth::AuthPrincipal;
use crate::collect::{collect_measured, MeasureLimits, MeasuredCompletion};
use crate::error::GatewayError;
use crate::handlers::admin::require_static;
use crate::node_bench_record::{self, NodeBenchRecord};
use crate::state::AppState;

const NODE_ID_RULE: &str = "node_id must be 64 lower-case hex characters";
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_TOKENS: u32 = 4096;
const FIRST_TOKEN_TIMEOUT_S: std::ops::RangeInclusive<u64> = 10..=900;
const TOTAL_TIMEOUT_S: std::ops::RangeInclusive<u64> = 10..=1700;

/// Requests of this route in flight in the whole process.
const MAX_IN_FLIGHT: usize = 2;
static IN_FLIGHT: Semaphore = Semaphore::const_new(MAX_IN_FLIGHT);

/// The route with its body limit.
pub fn route() -> MethodRouter<AppState> {
    post(node_bench).layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeBenchReq {
    /// Node id: 64 lower-case hex characters.
    node_id: String,
    /// The caller's label for a series of requests, and its own number in it.
    run: String,
    #[serde(default)]
    seq: Option<i64>,
    request: ChatCompletionRequest,
    /// Seconds from the send to the first chunk, and to the end.
    #[serde(default = "default_first_token_timeout_s")]
    first_token_timeout_s: u64,
    #[serde(default = "default_total_timeout_s")]
    total_timeout_s: u64,
    /// Answer with the first 4 KiB of the content as `text`.
    #[serde(default)]
    include_text: bool,
}

fn default_first_token_timeout_s() -> u64 {
    150
}
fn default_total_timeout_s() -> u64 {
    300
}

#[derive(Debug, Serialize)]
struct NodeBenchRes {
    run: String,
    seq: Option<i64>,
    node_id: String,
    max_tokens: u32,
    #[serde(flatten)]
    measured: MeasuredCompletion,
}

/// A request that passed every rule, with its `max_tokens`.
fn parse(body: Result<Bytes, BytesRejection>) -> Result<(NodeBenchReq, u32), GatewayError> {
    let bad = |message: String| Err(GatewayError::BadRequest(message));
    let body = match body {
        Ok(body) => body,
        Err(err) if err.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return bad(format!("the body must be at most {MAX_BODY_BYTES} bytes"));
        }
        Err(err) => return bad(err.body_text()),
    };
    let req: NodeBenchReq =
        serde_json::from_slice(&body).map_err(|err| GatewayError::BadRequest(err.to_string()))?;
    if !is_node_id(&req.node_id) {
        return bad(NODE_ID_RULE.into());
    }
    if !is_run_label(&req.run) {
        return bad("run must be 1 to 64 characters of A-Z a-z 0-9 . _ -".into());
    }
    if req.request.model.as_deref().unwrap_or("").trim().is_empty() {
        return bad("request.model is required".into());
    }
    if req.request.messages.is_empty() {
        return bad("request.messages must not be empty".into());
    }
    let max_tokens = match req.request.max_tokens {
        Some(max_tokens) if (1..=MAX_TOKENS).contains(&max_tokens) => max_tokens,
        _ => return bad(format!("request.max_tokens must be 1 to {MAX_TOKENS}")),
    };
    for (name, value, allowed) in [
        (
            "first_token_timeout_s",
            req.first_token_timeout_s,
            FIRST_TOKEN_TIMEOUT_S,
        ),
        ("total_timeout_s", req.total_timeout_s, TOTAL_TIMEOUT_S),
    ] {
        if !allowed.contains(&value) {
            return bad(format!(
                "{name} must be {} to {}",
                allowed.start(),
                allowed.end()
            ));
        }
    }
    Ok((req, max_tokens))
}

fn is_node_id(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_run_label(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The answer is an event stream: keep-alive comments while the node works,
/// then one `data:` event with the record, whatever the outcome.
async fn node_bench(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, GatewayError> {
    require_static(&principal)?;
    let (req, max_tokens) = parse(body)?;
    if state
        .registry
        .snapshot_devices()
        .iter()
        .any(|device| device.node_id == req.node_id)
    {
        return Err(GatewayError::Conflict(
            "the registry holds this node; node-bench only takes a node it does not hold".into(),
        ));
    }
    let permit = IN_FLIGHT.try_acquire().map_err(|_| {
        GatewayError::RateLimited(format!(
            "{MAX_IN_FLIGHT} node-bench requests are already in flight"
        ))
    })?;

    // On a task of its own: a caller that goes away does not cancel it.
    let task = tokio::spawn(run(state, req, max_tokens, permit));
    let stream = async_stream::stream! {
        if let Ok(record) = task.await {
            let data = serde_json::to_string(&record).unwrap_or_default();
            yield Ok(Event::default().data(data));
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

async fn run(
    state: AppState,
    req: NodeBenchReq,
    max_tokens: u32,
    _permit: SemaphorePermit<'static>,
) -> NodeBenchRes {
    let limits = MeasureLimits {
        first_chunk: Duration::from_secs(req.first_token_timeout_s),
        total: Duration::from_secs(req.total_timeout_s),
    };
    let model_id = req.request.model.clone().unwrap_or_default();
    let measured =
        collect_measured(&state, &req.node_id, req.request, limits, req.include_text).await;
    // Ids, counts and times only: never the prompt, the answer or the node's
    // error message.
    tracing::info!(
        run = %req.run,
        seq = req.seq,
        node = %req.node_id,
        relay_request_id = %measured.relay_request_id,
        backend_response_id = measured.backend_response_id.as_deref(),
        outcome = measured.outcome.as_str(),
        error_code = measured.error.as_ref().and_then(|e| e.code.as_deref()),
        backend_prompt_tokens = measured.backend_prompt_tokens,
        backend_completion_tokens = measured.backend_completion_tokens,
        output_chunks = measured.output_chunks,
        node_reported_tokens = measured.node_reported_tokens,
        first_output_ms = measured.first_output_ms,
        total_ms = measured.total_ms,
        "node bench request finished"
    );
    let answer = NodeBenchRes {
        run: req.run,
        seq: req.seq,
        node_id: req.node_id,
        max_tokens,
        measured,
    };
    if let Some(pool) = state.db.clone() {
        node_bench_record::spawn_insert(pool, answer.to_record(model_id));
    }
    answer
}

impl NodeBenchRes {
    /// The row kept of this answer.
    fn to_record(&self, model_id: String) -> NodeBenchRecord {
        let int = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        let measured = &self.measured;
        NodeBenchRecord {
            id: 0,
            ts: crate::db::unix_now(),
            run: self.run.clone(),
            seq: self.seq,
            node_id: self.node_id.clone(),
            model_id,
            relay_request_id: measured.relay_request_id.clone(),
            backend_response_id: measured.backend_response_id.clone(),
            outcome: measured.outcome.as_str().to_string(),
            error_code: measured.error.as_ref().and_then(|e| e.code.clone()),
            backend_prompt_tokens: measured.backend_prompt_tokens.map(int),
            backend_completion_tokens: measured.backend_completion_tokens.map(int),
            chunks: int(measured.chunks),
            output_chunks: int(measured.output_chunks),
            node_reported_tokens: measured.node_reported_tokens.map(i64::from),
            output_bytes: int(measured.output_bytes),
            max_tokens: i64::from(self.max_tokens),
            first_chunk_ms: measured.first_chunk_ms.map(int),
            first_output_ms: measured.first_output_ms.map(int),
            total_ms: int(measured.total_ms),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RecordsQuery {
    /// Node id (required).
    pub node_id: Option<String>,
    /// Only this run (default: every run).
    pub run: Option<String>,
    /// Unix seconds, inclusive (default 0).
    pub since: Option<i64>,
    /// Unix seconds, exclusive (default: no upper bound).
    pub until: Option<i64>,
    /// Rows to answer, 1..=10000 (default 1000).
    pub limit: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct RecordsRes {
    pub rows: Vec<NodeBenchRecord>,
}

/// The node-bench records of one node, oldest first.
pub async fn records(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    query: Result<Query<RecordsQuery>, QueryRejection>,
) -> Result<Json<RecordsRes>, GatewayError> {
    require_static(&principal)?;
    let Query(q) = query.map_err(|err| GatewayError::BadRequest(err.body_text()))?;
    let node_id = q
        .node_id
        .filter(|id| is_node_id(id))
        .ok_or_else(|| GatewayError::BadRequest(NODE_ID_RULE.into()))?;
    let limit = q.limit.unwrap_or(node_bench_record::DEFAULT_LIST_LIMIT);
    if limit == 0 || limit > node_bench_record::MAX_LIST_LIMIT {
        return Err(GatewayError::BadRequest(format!(
            "limit must be 1 to {}",
            node_bench_record::MAX_LIST_LIMIT
        )));
    }
    let pool = state
        .db
        .as_ref()
        .ok_or_else(|| GatewayError::Other(anyhow::anyhow!("db not initialized")))?;
    let rows = node_bench_record::list(
        pool,
        &node_id,
        q.run.as_deref(),
        q.since.unwrap_or(0),
        q.until,
        limit,
    )
    .map_err(|e| GatewayError::Other(anyhow::anyhow!("node-bench records: {}", e)))?;
    Ok(Json(RecordsRes { rows }))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;

    use axum::body::{to_bytes, Body};
    use axum::http::{header, Request};
    use axum::response::Response;
    use axum::Router;
    use serde_json::{json, Value};
    use teale_protocol::{IncomingRelayMessage, NodeCapabilities, RelaySessionPayload};
    use tokio::sync::{Mutex, MutexGuard};
    use tower::ServiceExt;

    use crate::api_keys::ApiKeyRole;
    use crate::auth::PrincipalKind;
    use crate::collect::tests::{FarSide, NodeSide, NODE};
    use crate::relay_client::SessionEvent;

    const OTHER: &str = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";

    fn operator() -> PrincipalKind {
        PrincipalKind::Static {
            scope: "internal".into(),
        }
    }

    fn body(node_id: &str) -> Value {
        json!({
            "node_id": node_id,
            "run": "run-1",
            "seq": 7,
            "request": {
                "model": "test/model",
                "messages": [{ "role": "user", "content": "the secret prompt" }],
                "max_tokens": 64,
                "stream": false,
                "stream_options": { "include_usage": false },
                "user": "someone",
                "reasoning_effort": "low",
            },
        })
    }

    /// The route on a gateway whose relay the test plays. The two permits
    /// are the process's, so these tests take turns.
    struct Bench {
        far: FarSide,
        _turn: MutexGuard<'static, ()>,
    }

    impl Bench {
        async fn new() -> Self {
            static TURN: Mutex<()> = Mutex::const_new(());
            let _turn = TURN.lock().await;
            assert_eq!(IN_FLIGHT.available_permits(), MAX_IN_FLIGHT);
            Self {
                far: FarSide::new(),
                _turn,
            }
        }

        async fn post_as(&self, principal: PrincipalKind, body: String) -> Response {
            Router::new()
                .route("/v1/admin/node-bench", route())
                .layer(Extension(AuthPrincipal { kind: principal }))
                .with_state(self.far.state.clone())
                .oneshot(
                    Request::post("/v1/admin/node-bench")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
        }

        /// Post a body the route accepts.
        async fn post(&self, body: Value) -> Response {
            let response = self.post_as(operator(), body.to_string()).await;
            assert_eq!(response.status(), StatusCode::OK);
            response
        }

        /// Post a body the route refuses: the usual JSON error, and nothing
        /// went to the relay.
        async fn refused(&mut self, principal: PrincipalKind, body: String) -> (StatusCode, Value) {
            let response = self.post_as(principal, body).await;
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            let answer: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(answer["error"]["message"].is_string(), "{answer}");
            self.far.assert_silent();
            (status, answer["error"].clone())
        }

        /// One request to `NODE`, played by `script`; its record, once the
        /// session is released and both permits are free.
        async fn record<F, Fut>(&mut self, body: Value, script: F) -> Value
        where
            F: FnOnce(NodeSide) -> Fut,
            Fut: std::future::Future<Output = ()>,
        {
            let response = self.post(body).await;
            let node = self.far.accept().await;
            assert_eq!(node.node_id, NODE);
            assert_eq!(self.far.state.registry.in_flight(NODE), 1);
            assert_eq!(IN_FLIGHT.available_permits(), MAX_IN_FLIGHT - 1);
            let (session_id, request_id) = (node.session_id.clone(), node.request_id.clone());
            script(node).await;
            let record = read(response).await;
            assert_eq!(record["relay_session_id"], session_id);
            assert_eq!(record["relay_request_id"], request_id);
            self.far.assert_released(NODE, &session_id).await;
            assert_eq!(IN_FLIGHT.available_permits(), MAX_IN_FLIGHT);
            record
        }

        /// The records of `NODE`, once `count` are written.
        async fn rows(&self, count: usize) -> Vec<NodeBenchRecord> {
            let pool = self.far.state.db.as_ref().unwrap();
            for _ in 0..2_000 {
                let rows = node_bench_record::list(pool, NODE, None, 0, None, 100).unwrap();
                if rows.len() >= count {
                    assert_eq!(rows.len(), count);
                    return rows;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("the row was never written")
        }

        async fn get_records(&self, principal: PrincipalKind, query: &str) -> (StatusCode, Value) {
            let path = "/v1/admin/node-bench/records";
            let response = Router::new()
                .route(path, axum::routing::get(records))
                .layer(Extension(AuthPrincipal { kind: principal }))
                .with_state(self.far.state.clone())
                .oneshot(
                    Request::get(format!("{path}{query}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }

        async fn session_closed_by_peer(&self, session_id: &str) {
            self.far
                .state
                .relay
                .test_incoming(
                    &self.far.state.registry,
                    IncomingRelayMessage::RelayClose(RelaySessionPayload {
                        from_node_id: NODE.into(),
                        to_node_id: "test-node".into(),
                        session_id: session_id.into(),
                    }),
                )
                .await;
        }

        fn supply(&self, node_id: &str, employee: bool, probation: bool) {
            let caps: NodeCapabilities = serde_json::from_value(json!({
                "hardware": {
                    "chipFamily": "m3Max",
                    "chipName": "test",
                    "totalRAMGB": 64.0,
                    "gpuCoreCount": 40,
                    "memoryBandwidthGBs": 300.0,
                    "tier": 1,
                },
                "loadedModels": ["test/model"],
                "maxModelSizeGB": 48.0,
                "isAvailable": true,
            }))
            .unwrap();
            self.far.state.registry.upsert_device_with_tier(
                node_id.into(),
                "supply".into(),
                caps,
                employee,
                probation,
            );
        }
    }

    /// The record of an answer: comments, exactly one `data:` event, the end.
    async fn read(response: Response) -> Value {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let mut lines = text
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with(':'));
        let data = lines.next().unwrap().strip_prefix("data: ").unwrap();
        assert_eq!(lines.next(), None, "one event, no [DONE]: {text}");
        serde_json::from_str(data).unwrap()
    }

    fn delta(delta: Value) -> Value {
        json!({ "id": "chatcmpl-1", "choices": [{ "delta": delta }] })
    }

    fn usage(prompt: u64, completion: u64) -> Value {
        json!({
            "id": "chatcmpl-1",
            "choices": [],
            "usage": {
                "prompt_tokens": prompt,
                "completion_tokens": completion,
                "prompt_tokens_details": { "cached_tokens": 0 },
            },
        })
    }

    async fn sleep(seconds: u64) {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_outside_the_registry_answers_with_every_id_count_and_time() {
        let mut bench = Bench::new().await;
        bench.supply(OTHER, false, false);
        let state = bench.far.state.clone();
        let world = || {
            let conn = state.db.as_ref().unwrap().lock();
            let rows = ["ledger", "account_ledger", "balances"].map(|table| {
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
            });
            let devices: Vec<_> = state
                .registry
                .snapshot_devices()
                .into_iter()
                .map(|d| (d.node_id.clone(), d.is_quarantined()))
                .collect();
            (rows, devices)
        };
        let before = world();

        let asked_at_ms = crate::db::unix_now() * 1000;
        let record = bench
            .record(body(NODE), |node| async move {
                // The request as given, but for the three fields the gateway sets.
                let sent = &node.received["request"];
                assert_eq!(node.received["requestID"], node.request_id);
                assert_eq!(sent["stream"], true);
                assert_eq!(sent["stream_options"], json!({ "include_usage": true }));
                assert_eq!(sent["user"], node.request_id);
                assert_eq!(sent["model"], "test/model");
                assert_eq!(sent["max_tokens"], 64);
                assert_eq!(sent["reasoning_effort"], "low");
                assert_eq!(sent["messages"], body(NODE)["request"]["messages"]);

                sleep(2).await;
                node.chunk(delta(json!({ "role": "assistant" }))).await;
                sleep(1).await;
                node.chunk(delta(json!({ "reasoning": "hm" }))).await;
                node.chunk(delta(json!({ "reasoning_content": "hmm" })))
                    .await;
                node.chunk(delta(json!({ "content": "héllo" }))).await;
                node.chunk(json!({
                    "id": "chatcmpl-2",
                    "choices": [{
                        "delta": { "tool_calls": [
                            { "function": { "name": "lookup", "arguments": "{}" } },
                            { "function": { "arguments": "xyz" } },
                        ] },
                        "finish_reason": "tool_calls",
                    }],
                }))
                .await;
                sleep(1).await;
                node.chunk(usage(48, 12)).await;
                node.complete(Some(6)).await;
            })
            .await;

        let field = |key: &str| record[key].clone();
        assert_eq!(field("run"), "run-1");
        assert_eq!(field("seq"), 7);
        assert_eq!(field("node_id"), NODE);
        assert_eq!(field("max_tokens"), 64);
        assert_eq!(field("backend_response_id"), "chatcmpl-1");
        assert_eq!(field("outcome"), "ok");
        assert_eq!(field("error"), Value::Null);
        assert!(field("started_at_ms").as_i64().unwrap() >= asked_at_ms);
        assert_eq!(field("open_ms"), 0);
        assert_eq!(field("first_chunk_ms"), 2_000);
        assert_eq!(field("first_output_ms"), 3_000);
        assert_eq!(field("total_ms"), 4_000);
        assert_eq!(field("chunks"), 6);
        assert_eq!(field("output_chunks"), 4);
        assert_eq!(field("output_bytes"), 2 + 3 + 6 + 2 + 3);
        assert_eq!(field("node_reported_tokens"), 6);
        assert_eq!(field("backend_usage"), usage(48, 12)["usage"]);
        assert_eq!(field("backend_prompt_tokens"), 48);
        assert_eq!(field("backend_completion_tokens"), 12);
        assert_eq!(field("finish_reason"), "tool_calls");
        assert!(record.get("text").is_none(), "only when asked for");

        assert_eq!(world(), before, "nothing billed, nothing admitted");
    }

    #[tokio::test]
    async fn packed_chunks_keep_the_backends_own_count() {
        let mut bench = Bench::new().await;
        let record = bench
            .record(body(NODE), |node| async move {
                for text in ["one two three", " four five six", " seven", " eight"] {
                    node.content(text).await;
                }
                node.chunk(usage(9, 12)).await;
                node.complete(Some(5)).await;
            })
            .await;
        assert_eq!(record["output_chunks"], 4);
        assert_eq!(record["backend_completion_tokens"], 12);

        // A backend that reports no usage and no id.
        let record = bench
            .record(body(NODE), |node| async move {
                node.chunk(json!({ "choices": [{ "delta": { "content": "hi" } }], "usage": null }))
                    .await;
                node.complete(None).await;
            })
            .await;
        assert_eq!(record["outcome"], "ok");
        for key in [
            "backend_usage",
            "backend_prompt_tokens",
            "backend_completion_tokens",
            "backend_response_id",
            "node_reported_tokens",
            "finish_reason",
        ] {
            assert_eq!(record.get(key), Some(&Value::Null), "{key}");
        }
    }

    #[tokio::test]
    async fn include_text_answers_the_first_4_kib_cut_on_a_character() {
        let mut bench = Bench::new().await;
        let mut asked = body(NODE);
        asked["include_text"] = json!(true);
        let record = bench
            .record(asked.clone(), |node| async move {
                node.content("a").await;
                node.chunk(delta(json!({ "reasoning": "not content" })))
                    .await;
                // Two bytes each: the 4 KiB fall inside a character.
                node.content(&"é".repeat(3_000)).await;
                node.content("tail").await;
                node.complete(None).await;
            })
            .await;
        assert_eq!(record["text"], format!("a{}", "é".repeat(2_047)));
        assert_eq!(record["output_bytes"], 1 + 11 + 6_000 + 4);

        let record = bench
            .record(asked, |node| async move {
                node.error("no", None).await;
            })
            .await;
        assert_eq!(record["text"], "");
    }

    #[tokio::test]
    async fn an_error_from_the_node_is_busy_or_an_error() {
        let mut bench = Bench::new().await;
        let record = bench
            .record(body(NODE), |node| async move {
                node.error("queue full", Some("queuefull")).await;
            })
            .await;
        assert_eq!(record["outcome"], "node_busy");
        assert_eq!(
            record["error"],
            json!({ "code": "queuefull", "message": "queue full" })
        );
        assert_eq!(record["chunks"], 0);

        let long = "é".repeat(400);
        let record = bench
            .record(body(NODE), |node| async move {
                node.error(&long, Some("modelnotloaded")).await;
            })
            .await;
        assert_eq!(record["outcome"], "node_error");
        assert_eq!(record["error"]["code"], "modelnotloaded");
        assert_eq!(record["error"]["message"], "é".repeat(300));

        let record = bench
            .record(body(NODE), |node| async move {
                node.chunk(delta(json!({ "content": "part" }))).await;
                node.chunk(usage(9, 1)).await;
                node.error("backend exploded", None).await;
            })
            .await;
        assert_eq!(record["outcome"], "node_error");
        assert_eq!(
            record["error"],
            json!({ "code": null, "message": "backend exploded" })
        );
        assert_eq!(record["chunks"], 2);
        assert_eq!(record["output_chunks"], 1);
        assert_eq!(record["output_bytes"], 4);
        assert_eq!(record["backend_completion_tokens"], 1);
        assert_eq!(record["backend_response_id"], "chatcmpl-1");

        // A completion that no chunk came before.
        let record = bench
            .record(
                body(NODE),
                |node| async move { node.complete(Some(3)).await },
            )
            .await;
        assert_eq!(record["outcome"], "node_error");
        assert_eq!(record["node_reported_tokens"], 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_node_ends_at_the_limits() {
        let mut bench = Bench::new().await;
        // The defaults, 150 s and 300 s, counted from the send.
        let record = bench.record(body(NODE), |_node| async {}).await;
        assert_eq!(record["outcome"], "no_first_chunk");
        assert_eq!(record["total_ms"], 150_000);
        assert_eq!(record["first_chunk_ms"], Value::Null);

        let one_chunk_a_minute = |node: NodeSide| async move {
            tokio::spawn(async move {
                for _ in 0..4 {
                    sleep(60).await;
                    node.content("part").await;
                }
            });
        };
        let record = bench.record(body(NODE), one_chunk_a_minute).await;
        assert_eq!(record["outcome"], "stalled");
        assert_eq!(record["total_ms"], 300_000);
        assert_eq!(record["first_output_ms"], 60_000);
        assert_eq!(record["output_chunks"], 4);

        let mut asked = body(NODE);
        asked["first_token_timeout_s"] = json!(20);
        asked["total_timeout_s"] = json!(40);
        let record = bench.record(asked.clone(), |_node| async {}).await;
        assert_eq!(record["outcome"], "no_first_chunk");
        assert_eq!(record["total_ms"], 20_000);

        // A total limit below the first-chunk limit ends the wait first.
        asked["first_token_timeout_s"] = json!(60);
        let record = bench.record(asked, |_node| async {}).await;
        assert_eq!(record["outcome"], "stalled");
        assert_eq!(record["total_ms"], 40_000);
    }

    #[tokio::test]
    async fn a_closed_session_is_disconnected() {
        let mut bench = Bench::new().await;
        // The node closes the session, through the relay client's own reader.
        let response = bench.post(body(NODE)).await;
        let node = bench.far.accept().await;
        node.content("part").await;
        bench.session_closed_by_peer(&node.session_id).await;
        let record = read(response).await;
        assert_eq!(record["outcome"], "disconnected");
        assert_eq!(record["error"]["message"], "peer closed session");
        assert_eq!(record["output_chunks"], 1);
        bench.far.assert_released(NODE, &node.session_id).await;

        // The relay connection drops: what the relay client then delivers.
        let record = bench
            .record(body(NODE), |node| async move {
                node.send(SessionEvent::Disconnect("relay disconnected".into()))
                    .await;
            })
            .await;
        assert_eq!(record["outcome"], "disconnected");
        assert_eq!(
            record["error"],
            json!({ "code": null, "message": "relay disconnected" })
        );
    }

    /// `node_not_connected` rests on the text relay_client gives a refused
    /// open; the refusal here goes through relay_client's own dispatch.
    /// No other device is ever tried, though two hold the model.
    #[tokio::test(start_paused = true)]
    async fn a_node_that_is_not_there_is_an_outcome_and_never_another_node() {
        let mut bench = Bench::new().await;
        bench.supply(OTHER, false, false);
        bench.supply(&"ab".repeat(32), false, false);

        let response = bench.post(body(NODE)).await;
        let (node_id, _) = bench.far.open().await;
        assert_eq!(node_id, NODE);
        bench.far.peer_not_found(NODE).await;
        let record = read(response).await;
        assert_eq!(record["outcome"], "node_not_connected");
        assert_eq!(
            record["error"],
            json!({ "code": null, "message": format!("peer not connected: {NODE}") })
        );
        assert_eq!(record["relay_session_id"], Value::Null);
        assert!(record["relay_request_id"].is_string());
        assert_eq!(record["total_ms"], 0);
        assert!(record["started_at_ms"].as_u64().unwrap() > 0);
        bench.far.assert_silent();

        let response = bench.post(body(NODE)).await;
        let (node_id, session_id) = bench.far.open().await;
        assert_eq!(node_id, NODE);
        let record = read(response).await;
        assert_eq!(record["outcome"], "open_timeout");
        assert_eq!(record["open_ms"], 8_000);
        assert_eq!(record["relay_session_id"], Value::Null);
        bench.far.assert_released(NODE, &session_id).await;

        // The relay client goes away between the open and the send.
        let response = bench.post(body(NODE)).await;
        let (node_id, session_id) = bench.far.open().await;
        assert_eq!(node_id, NODE);
        bench.far.hang_up();
        assert!(bench.far.state.relay.test_signal_ready(&session_id));
        let record = read(response).await;
        assert_eq!(record["outcome"], "send_failed");
        assert_eq!(record["relay_session_id"], session_id);

        let state = &bench.far.state;
        assert!(state.relay.test_pending_session(&session_id).is_none());
        assert_eq!(state.registry.in_flight(NODE), 0);
        assert_eq!(IN_FLIGHT.available_permits(), MAX_IN_FLIGHT);
    }

    #[tokio::test]
    async fn only_a_static_bearer_passes() {
        let mut bench = Bench::new().await;
        for principal in [
            PrincipalKind::Device {
                device_id: "dev".into(),
            },
            PrincipalKind::ApiKey {
                key_id: "key".into(),
                account_user_id: "account".into(),
                role: ApiKeyRole::Provisioning,
                credit_limit: None,
                usage_credits: 0,
            },
        ] {
            // Before the body is looked at.
            for body in [body(NODE).to_string(), "nonsense".into()] {
                let (status, error) = bench.refused(principal.clone(), body).await;
                assert_eq!(status, StatusCode::FORBIDDEN);
                assert_eq!(error["code"], "forbidden");
            }
        }
    }

    #[tokio::test]
    async fn a_node_the_registry_holds_is_refused_in_every_tier() {
        for (employee, probation) in [(false, false), (true, false), (false, true)] {
            let mut bench = Bench::new().await;
            bench.supply(NODE, employee, probation);
            let (status, error) = bench.refused(operator(), body(NODE).to_string()).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(error["code"], "conflict");
            assert_eq!(bench.far.state.registry.in_flight(NODE), 0);
        }
    }

    #[tokio::test]
    async fn a_field_outside_the_rules_is_a_bad_request() {
        let mut bench = Bench::new().await;
        let without = |path: &str| {
            let mut asked = body(NODE);
            let (parent, key) = path.rsplit_once('/').unwrap();
            let parent = asked.pointer_mut(parent).unwrap();
            parent.as_object_mut().unwrap().remove(key).unwrap();
            asked.to_string()
        };
        let with = |path: &str, value: Value| {
            let mut asked = body(NODE);
            let (parent, key) = path.rsplit_once('/').unwrap();
            asked.pointer_mut(parent).unwrap()[key] = value;
            asked.to_string()
        };
        let mut bad = vec![String::new(), "[]".into(), "{".into()];
        bad.extend(["/node_id", "/run", "/request"].map(without));
        bad.extend(["/request/model", "/request/messages", "/request/max_tokens"].map(without));
        for (path, value) in [
            ("/node_id", json!(NODE[1..])),
            ("/node_id", json!(NODE.to_uppercase())),
            ("/node_id", json!(format!("{NODE}0"))),
            ("/node_id", json!("g".repeat(64))),
            ("/run", json!("")),
            ("/run", json!("a".repeat(65))),
            ("/run", json!("two words")),
            ("/run", json!("line\nbreak")),
            ("/run", json!("é")),
            ("/seq", json!("7")),
            ("/request/model", json!(" ")),
            ("/request/messages", json!([])),
            ("/request/max_tokens", json!(0)),
            ("/request/max_tokens", json!(4097)),
            ("/request/max_tokens", json!(-1)),
            ("/first_token_timeout_s", json!(9)),
            ("/first_token_timeout_s", json!(901)),
            ("/total_timeout_s", json!(9)),
            ("/total_timeout_s", json!(1701)),
            ("/total_timeout_s", json!(10.5)),
            ("/include_text", json!("yes")),
            // A misspelled option is not dropped silently.
            ("/total_timeout", json!(60)),
        ] {
            bad.push(with(path, value));
        }
        // One byte over the limit; the padding is JSON white space.
        let fits = body(NODE).to_string();
        let padding = " ".repeat(MAX_BODY_BYTES - fits.len());
        bad.push(format!("{fits}{padding} "));
        for asked in bad {
            let shown: String = asked.chars().take(400).collect();
            let (status, error) = bench.refused(operator(), asked).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{shown}");
            assert_eq!(error["code"], "invalid_request");
        }

        // The edges of the rules, and a body of exactly the limit.
        let mut edge = body(NODE);
        edge["run"] = json!(format!("A.z_9-{}", "a".repeat(58)));
        edge["request"]["max_tokens"] = json!(4096);
        edge["first_token_timeout_s"] = json!(900);
        edge["total_timeout_s"] = json!(1700);
        edge.as_object_mut().unwrap().remove("seq");
        for asked in [edge.to_string(), format!("{fits}{padding}")] {
            let response = bench.post_as(operator(), asked).await;
            assert_eq!(response.status(), StatusCode::OK);
            let node = bench.far.accept().await;
            node.error("done", None).await;
            read(response).await;
            bench.far.assert_released(NODE, &node.session_id).await;
        }
    }

    #[tokio::test]
    async fn a_third_request_waits_for_no_one() {
        let mut bench = Bench::new().await;
        let first = bench.post(body(NODE)).await;
        let first_node = bench.far.accept().await;
        let second = bench.post(body(OTHER)).await;
        let second_node = bench.far.accept().await;

        let (status, error) = bench.refused(operator(), body(NODE).to_string()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(error["code"], "rate_limited");

        first_node.error("done", None).await;
        read(first).await;
        bench
            .far
            .assert_released(NODE, &first_node.session_id)
            .await;

        let third = bench.post(body(NODE)).await;
        let third_node = bench.far.accept().await;
        for (node, response) in [(second_node, second), (third_node, third)] {
            node.error("done", None).await;
            read(response).await;
            bench
                .far
                .assert_released(&node.node_id, &node.session_id)
                .await;
        }
    }

    #[tokio::test]
    async fn a_caller_that_goes_away_does_not_cancel_the_request() {
        let mut bench = Bench::new().await;
        let response = bench.post(body(NODE)).await;
        let node = bench.far.accept().await;
        drop(response);
        tokio::task::yield_now().await;
        assert_eq!(IN_FLIGHT.available_permits(), MAX_IN_FLIGHT - 1);
        node.content("hello").await;
        node.complete(Some(1)).await;
        bench.far.assert_released(NODE, &node.session_id).await;
        // The permit is the last thing the task gives back.
        let both = IN_FLIGHT.acquire_many(MAX_IN_FLIGHT as u32);
        let both = tokio::time::timeout(Duration::from_secs(60), both).await;
        drop(both.expect("the permit was never given back"));
        let rows = bench.rows(1).await;
        assert_eq!(rows[0].relay_request_id, node.request_id);
        assert_eq!(rows[0].outcome, "ok");
    }

    #[derive(Clone, Default)]
    struct Log(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Everything logged at INFO or above on this thread, as it is printed.
    fn log_lines() -> (tracing::subscriber::DefaultGuard, impl Fn() -> Vec<String>) {
        let log = Log::default();
        let out = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || out.clone())
            .finish();
        let lines = move || {
            let bytes = std::mem::take(&mut *log.0.lock().unwrap());
            let text = String::from_utf8(bytes).unwrap();
            text.lines().map(str::to_string).collect()
        };
        (tracing::subscriber::set_default(subscriber), lines)
    }

    #[tokio::test(start_paused = true)]
    async fn one_line_is_logged_with_ids_and_counts_and_no_text() {
        let mut bench = Bench::new().await;
        let (_guard, lines) = log_lines();

        let record = bench
            .record(body(NODE), |node| async move {
                sleep(2).await;
                node.chunk(delta(json!({ "content": "the secret answer" })))
                    .await;
                node.chunk(usage(48, 12)).await;
                node.complete(Some(2)).await;
            })
            .await;
        let logged = lines();
        let [line] = &logged[..] else {
            panic!("expected one line: {logged:?}")
        };
        let request_id = record["relay_request_id"].as_str().unwrap();
        for part in [
            " INFO ",
            "node bench request finished",
            "run=run-1",
            "seq=7",
            &format!("node={NODE}"),
            &format!("relay_request_id={request_id}"),
            "backend_response_id=\"chatcmpl-1\"",
            "outcome=\"ok\"",
            "backend_prompt_tokens=48",
            "backend_completion_tokens=12",
            "output_chunks=1",
            "node_reported_tokens=2",
            "first_output_ms=2000",
            "total_ms=2000",
        ] {
            assert!(line.contains(part), "{part} is missing: {line}");
        }
        assert!(!line.contains("secret"), "{line}");

        // A failure: the node's code, never its message. An id cannot start
        // a line of its own.
        bench
            .record(body(NODE), |node| async move {
                node.chunk(json!({ "id": "a\nb", "choices": [] })).await;
                node.error("the secret prompt was refused", Some("internalerror"))
                    .await;
            })
            .await;
        let logged = lines();
        let [line] = &logged[..] else {
            panic!("expected one line: {logged:?}")
        };
        assert!(line.contains("outcome=\"node_error\""), "{line}");
        assert!(line.contains("error_code=\"internalerror\""), "{line}");
        assert!(!line.contains("secret"), "{line}");
    }

    #[tokio::test]
    async fn every_dispatched_request_leaves_one_row_and_a_refused_one_none() {
        let mut bench = Bench::new().await;
        let started = crate::db::unix_now();
        let ok = bench
            .record(body(NODE), |node| async move {
                node.chunk(delta(json!({ "role": "assistant" }))).await;
                node.chunk(delta(json!({ "content": "the secret answer" })))
                    .await;
                node.chunk(usage(48, 12)).await;
                node.complete(Some(3)).await;
            })
            .await;
        bench.rows(1).await;
        let mut asked = body(NODE);
        asked["run"] = json!("run-2");
        asked.as_object_mut().unwrap().remove("seq");
        let busy = bench
            .record(asked, |node| async move {
                node.error("the secret prompt had to wait", Some("queuefull"))
                    .await;
            })
            .await;
        bench.rows(2).await;
        let response = bench.post(body(NODE)).await;
        bench.far.open().await;
        bench.far.peer_not_found(NODE).await;
        let gone = read(response).await;
        let rows = bench.rows(3).await;

        // Every column that is a field of the answer holds what was answered.
        for (row, answer) in rows.iter().zip([&ok, &busy, &gone]) {
            let row = serde_json::to_value(row).unwrap();
            for (column, value) in row.as_object().unwrap() {
                match column.as_str() {
                    "id" => {}
                    "ts" => assert!(value.as_i64().unwrap() >= started),
                    "model_id" => assert_eq!(value, "test/model"),
                    "error_code" => assert_eq!(value, &answer["error"]["code"]),
                    _ => assert_eq!(Some(value), answer.get(column), "{column}"),
                }
            }
        }
        let outcomes: Vec<_> = rows.iter().map(|r| r.outcome.as_str()).collect();
        assert_eq!(outcomes, ["ok", "node_busy", "node_not_connected"]);
        assert_eq!(rows[0].backend_completion_tokens, Some(12));
        assert_eq!(rows[1].error_code.as_deref(), Some("queuefull"));
        assert_eq!(rows[1].seq, None);
        let kept = serde_json::to_string(&rows).unwrap();
        assert!(!kept.contains("secret"), "{kept}");

        // A refused request leaves none, and does not write one later.
        bench.supply(NODE, false, false);
        let (status, _) = bench.refused(operator(), body(NODE).to_string()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        tokio::time::sleep(Duration::from_millis(100)).await;
        bench.rows(3).await;
    }

    #[tokio::test]
    async fn a_failed_insert_warns_once_and_the_request_still_answers() {
        let mut bench = Bench::new().await;
        let pool = bench.far.state.db.clone().unwrap();
        pool.lock()
            .execute_batch("DROP TABLE node_bench_records")
            .unwrap();
        let (_guard, lines) = log_lines();
        let record = bench
            .record(body(NODE), |node| async move {
                node.content("hello").await;
                node.complete(Some(1)).await;
            })
            .await;
        assert_eq!(record["outcome"], "ok");

        let mut logged = lines();
        for _ in 0..2_000 {
            if logged.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            logged.extend(lines());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        logged.extend(lines());
        assert_eq!(logged.len(), 2, "{logged:?}");
        assert!(logged[0].contains("node bench request finished"));
        assert!(logged[1].contains("node bench record insert failed"));
        assert!(logged[1].contains(record["relay_request_id"].as_str().unwrap()));
    }

    #[tokio::test]
    async fn the_records_route_filters_by_node_run_and_time() {
        let bench = Bench::new().await;
        let pool = bench.far.state.db.as_ref().unwrap();
        let insert = |node_id: &str, run: &str, ts: i64, seq: i64| {
            let record = NodeBenchRecord {
                id: 0,
                ts,
                run: run.into(),
                seq: Some(seq),
                node_id: node_id.into(),
                model_id: "test/model".into(),
                relay_request_id: format!("request-{seq}"),
                backend_response_id: None,
                outcome: "ok".into(),
                error_code: None,
                backend_prompt_tokens: None,
                backend_completion_tokens: None,
                chunks: 1,
                output_chunks: 1,
                node_reported_tokens: None,
                output_bytes: 1,
                max_tokens: 64,
                first_chunk_ms: Some(1),
                first_output_ms: Some(1),
                total_ms: 1,
            };
            node_bench_record::insert(pool, &record).unwrap();
        };
        // Written out of time order.
        insert(NODE, "a", 300, 3);
        insert(NODE, "a", 100, 1);
        insert(NODE, "b", 200, 2);
        insert(NODE, "a", 300, 4);
        insert(OTHER, "a", 150, 9);

        for (filter, expected) in [
            ("", vec![1, 2, 3, 4]),
            ("&run=a", vec![1, 3, 4]),
            ("&run=c", vec![]),
            ("&since=200", vec![2, 3, 4]),
            ("&until=300", vec![1, 2]),
            ("&since=100&until=200", vec![1]),
            ("&limit=2", vec![1, 2]),
            ("&run=a&since=101&limit=10000", vec![3, 4]),
        ] {
            let query = format!("?node_id={NODE}{filter}");
            let (status, answer) = bench.get_records(operator(), &query).await;
            assert_eq!(status, StatusCode::OK, "{filter}");
            let rows = answer["rows"].as_array().unwrap();
            let seqs: Vec<i64> = rows.iter().map(|r| r["seq"].as_i64().unwrap()).collect();
            assert_eq!(seqs, expected, "{filter}");
            assert!(rows.iter().all(|r| r["node_id"] == NODE));
        }

        for query in [
            String::new(),
            "?run=a".into(),
            "?node_id=".into(),
            "?node_id=abc".into(),
            format!("?node_id={NODE}&limit=0"),
            format!("?node_id={NODE}&limit=10001"),
            format!("?node_id={NODE}&since=yesterday"),
        ] {
            let (status, answer) = bench.get_records(operator(), &query).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            assert_eq!(answer["error"]["code"], "invalid_request");
        }
        let device = PrincipalKind::Device {
            device_id: "dev".into(),
        };
        let query = format!("?node_id={NODE}");
        let (status, answer) = bench.get_records(device, &query).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(answer["error"]["code"], "forbidden");
    }
}

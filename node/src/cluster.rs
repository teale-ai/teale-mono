//! Node-side cluster message handlers.
//!
//! Types are in `teale_protocol::cluster`; this file wires the node's
//! behaviour when an `inferenceRequest` / `heartbeat` / `hello` arrives.
//!
//! Reliability primitives live here too: bounded channels, concurrency cap,
//! model pre-check, real heartbeat state.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;
use tokio::sync::Semaphore;
use tracing::{debug, error, info, warn};

use teale_protocol::{
    decode_relay_data, now_reference_seconds, ClusterMessage, HeartbeatPayload, HelloAckPayload,
    InferenceErrorCode, InferenceErrorPayload, InferenceRequestPayload, ModelLoadErrorPayload,
    ThermalLevel,
};

use crate::relay::{RelayClient, RelayDataPayload};
use crate::swap::SwapManager;

/// Shared, in-process node state surfaced into heartbeats.
///
/// Invariants: atomics are the source of truth; `HeartbeatPayload`
/// rendered from them matches protocol expectations.
pub struct NodeRuntimeState {
    pub device_id: String,
    pub queue_depth: AtomicU32,
    pub is_generating: AtomicBool,
    pub user_paused: AtomicBool,
    pub on_ac_power: AtomicBool,
    pub battery_gated: bool,
    pub throttle_level: AtomicU32, // 0 (paused) .. 100 (full)
    pub thermal_level: AtomicU32,  // encoded ThermalLevel ordinal
    pub completed_requests: AtomicU64,
    pub failed_requests: AtomicU64,
    pub total_completion_tokens: AtomicU64,
    pub total_completion_seconds_micros: AtomicU64, // sum of completion durations in microseconds
    pub shutting_down: AtomicBool,
    pub semaphore: Arc<Semaphore>,
    /// PIN-over-DIN admission priority, sharing `semaphore`.
    pub pin_gate: Arc<crate::pin::gate::PriorityGate>,
    /// DIN requests currently waiting for a serving permit (bounded
    /// queue; see handle_inference_request step 1).
    pub din_waiters: AtomicU32,
    /// Max DIN requests allowed to wait for a permit; beyond this,
    /// admission fails fast with QueueFull.
    pub din_queue_depth: AtomicU32,
    /// Max seconds a queued DIN request waits for a permit.
    pub din_queue_timeout_secs: AtomicU64,
    /// Live inference worker tasks by relay session id (#229), each with
    /// its target peer id. RelayClose - or a peer_not_found / peerLeft
    /// naming the target (#237) - aborts the worker so a dead client
    /// stops consuming GPU.
    pub inference_tasks: InferenceTaskMap,
}

/// In-flight inference worker entry: target peer id, request id, task
/// handle. The peer id drives peer-scoped aborts (#237); the request id
/// gives every abort path its per-request outcome line.
type InferenceTaskEntry = (String, String, tokio::task::JoinHandle<()>);
type InferenceTaskMap = std::sync::Mutex<std::collections::HashMap<String, InferenceTaskEntry>>;

impl NodeRuntimeState {
    pub fn new(max_concurrent: u32) -> Self {
        let semaphore = Arc::new(Semaphore::new(max_concurrent as usize));
        Self {
            device_id: uuid::Uuid::new_v4().to_string(),
            queue_depth: AtomicU32::new(0),
            is_generating: AtomicBool::new(false),
            user_paused: AtomicBool::new(false),
            on_ac_power: AtomicBool::new(true),
            battery_gated: false,
            throttle_level: AtomicU32::new(100),
            thermal_level: AtomicU32::new(thermal_to_ord(ThermalLevel::Nominal)),
            completed_requests: AtomicU64::new(0),
            failed_requests: AtomicU64::new(0),
            total_completion_tokens: AtomicU64::new(0),
            total_completion_seconds_micros: AtomicU64::new(0),
            shutting_down: AtomicBool::new(false),
            semaphore: semaphore.clone(),
            pin_gate: crate::pin::gate::PriorityGate::new(semaphore),
            din_waiters: AtomicU32::new(0),
            din_queue_depth: AtomicU32::new(2),
            din_queue_timeout_secs: AtomicU64::new(600),
            inference_tasks: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    pub fn with_din_queue(self, depth: u32, timeout_secs: u64) -> Self {
        self.din_queue_depth.store(depth, Ordering::Relaxed);
        self.din_queue_timeout_secs
            .store(timeout_secs, Ordering::Relaxed);
        self
    }

    /// Try to join the bounded DIN queue. false = waiter pool full; the
    /// caller should fail fast with QueueFull.
    pub fn try_join_din_queue(&self) -> bool {
        let waiting = self.din_waiters.fetch_add(1, Ordering::Relaxed) + 1;
        if waiting > self.din_queue_depth.load(Ordering::Relaxed) {
            self.din_waiters.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    pub fn leave_din_queue(&self) {
        self.din_waiters.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn with_power_gating(mut self, battery_gated: bool, on_ac_power: bool) -> Self {
        self.battery_gated = battery_gated;
        self.on_ac_power.store(on_ac_power, Ordering::Relaxed);
        self
    }

    pub fn can_supply(&self) -> bool {
        !self.user_paused.load(Ordering::Relaxed)
            && (!self.battery_gated || self.on_ac_power.load(Ordering::Relaxed))
    }

    pub fn ewma_tokens_per_second(&self) -> Option<f64> {
        let tokens = self.total_completion_tokens.load(Ordering::Relaxed) as f64;
        let secs =
            self.total_completion_seconds_micros.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        if secs < 0.001 || tokens < 1.0 {
            return None;
        }
        Some(tokens / secs)
    }

    pub fn thermal_level(&self) -> ThermalLevel {
        ord_to_thermal(self.thermal_level.load(Ordering::Relaxed))
    }

    pub fn set_thermal_level(&self, level: ThermalLevel) {
        self.thermal_level
            .store(thermal_to_ord(level), Ordering::Relaxed);
    }

    pub fn heartbeat_payload(&self, loaded_models: Vec<String>) -> HeartbeatPayload {
        HeartbeatPayload {
            device_id: self.device_id.clone(),
            timestamp: now_reference_seconds(),
            thermal_level: self.thermal_level(),
            throttle_level: self.throttle_level.load(Ordering::Relaxed),
            loaded_models,
            is_generating: self.is_generating.load(Ordering::Relaxed),
            queue_depth: self.queue_depth.load(Ordering::Relaxed),
            ewma_tokens_per_second: self.ewma_tokens_per_second(),
        }
    }
}

fn thermal_to_ord(t: ThermalLevel) -> u32 {
    match t {
        ThermalLevel::Nominal => 0,
        ThermalLevel::Fair => 1,
        ThermalLevel::Serious => 2,
        ThermalLevel::Critical => 3,
    }
}

fn ord_to_thermal(v: u32) -> ThermalLevel {
    match v {
        1 => ThermalLevel::Fair,
        2 => ThermalLevel::Serious,
        3 => ThermalLevel::Critical,
        _ => ThermalLevel::Nominal,
    }
}

/// Dispatch a decoded relayData payload.
pub async fn handle_relay_data(
    relay: &RelayClient,
    payload: &RelayDataPayload,
    swap: &Arc<SwapManager>,
    state: &Arc<NodeRuntimeState>,
    device_info_json: &Value,
) {
    let data_bytes = match decode_relay_data(&payload.data) {
        Some(b) => b,
        None => {
            warn!(
                "Failed to decode relay data from {}",
                short(&payload.from_node_id)
            );
            return;
        }
    };

    let message = match ClusterMessage::parse(&data_bytes) {
        Some(m) => m,
        None => {
            let preview = String::from_utf8_lossy(&data_bytes[..200.min(data_bytes.len())]);
            warn!("Failed to parse ClusterMessage: {}", preview);
            return;
        }
    };

    let from = &payload.from_node_id;
    let session = &payload.session_id;

    match message {
        ClusterMessage::Hello(_) => {
            info!("Received hello from {}, sending helloAck", short(from));
            let ack = ClusterMessage::HelloAck(HelloAckPayload {
                device_info: device_info_json.clone(),
                protocol_version: 1,
                loaded_models: swap.loaded_models().await,
            });
            send(relay, from, session, &ack);
        }

        ClusterMessage::Heartbeat(_) => {
            let loaded = swap.loaded_models().await;
            let ack = ClusterMessage::HeartbeatAck(state.heartbeat_payload(loaded));
            send(relay, from, session, &ack);
        }

        ClusterMessage::InferenceRequest(req) => {
            if state.shutting_down.load(Ordering::Relaxed) {
                reply_err(
                    relay,
                    from,
                    session,
                    &req.request_id,
                    "node is shutting down",
                    Some(InferenceErrorCode::Unavailable),
                );
                return;
            }
            if !state.can_supply() {
                reply_err(
                    relay,
                    from,
                    session,
                    &req.request_id,
                    "node is paused",
                    Some(InferenceErrorCode::Unavailable),
                );
                return;
            }
            // Run inference on its own task so the relay message pump keeps
            // processing other sessions (#229). The pin_gate semaphore is
            // the real concurrency cap (fail-fast QueueFull when full);
            // before this, the inline await serialized every request behind
            // the running one and max_concurrent never engaged.
            let relay_handle = relay.clone();
            let from_owned = from.to_string();
            let session_owned = session.to_string();
            let swap_owned = swap.clone();
            let state_owned = state.clone();
            let session_key = session_owned.clone();
            let request_id_owned = req.request_id.clone();
            let handle = tokio::spawn(async move {
                handle_inference_request(
                    &relay_handle,
                    &from_owned,
                    &session_owned,
                    *req,
                    &swap_owned,
                    &state_owned,
                )
                .await;
                state_owned
                    .inference_tasks
                    .lock()
                    .unwrap()
                    .remove(&session_key);
            });
            state.inference_tasks.lock().unwrap().insert(
                session.to_string(),
                (from.to_string(), request_id_owned, handle),
            );
        }

        ClusterMessage::LoadModel(req) => {
            let in_flight = state.queue_depth.load(Ordering::Relaxed);
            if in_flight > 0 {
                warn!(
                    "Rejecting swap to {} - {} inference request(s) in flight",
                    req.model_id, in_flight
                );
                let reply = ClusterMessage::ModelLoadError(ModelLoadErrorPayload {
                    request_id: req.request_id.clone(),
                    model_id: req.model_id.clone(),
                    reason: format!(
                        "node busy: {} inference request(s) in flight; retry when idle",
                        in_flight
                    ),
                });
                send(relay, from, session, &reply);
                return;
            }
            let sm = swap.clone();
            let relay_node = from.to_string();
            let relay_session = session.to_string();
            let relay_handle = relay.clone();
            let request_id = req.request_id.clone();
            let model_id = req.model_id.clone();
            // Run the swap off the message-pump task so the relay keeps
            // receiving other traffic. `swap` drains the queue and does a
            // subprocess dance; it can take tens of seconds.
            tokio::spawn(async move {
                let reply = match sm.swap(request_id, model_id).await {
                    Ok(loaded) => ClusterMessage::ModelLoaded(loaded),
                    Err(err) => ClusterMessage::ModelLoadError(err),
                };
                let value = reply.to_value();
                match relay_handle.send_cluster_message(&relay_node, &relay_session, &value) {
                    Ok(()) => note_send_success(),
                    Err(e) => log_send_failure("send swap result", &e),
                }
            });
        }

        ClusterMessage::Unknown { kind, .. } => {
            debug!("Ignoring unknown cluster message type: {}", kind);
        }

        _ => {
            // HelloAck / HeartbeatAck / InferenceChunk/Complete/Error / ModelLoaded*
            // are responses — a supply node doesn't expect to receive them.
        }
    }
}

/// #299: should a pre-first-token idle-watchdog fire re-arm instead of
/// killing? Yes when the backend reports any slot busy: the request is
/// then queued behind in-flight work (llama-server queues internally
/// across slots, and heavy turns routinely run multi-minute) or running
/// its own long cold prefill - silence is expected, not a hang. No
/// (kill) when the backend is fully idle: zero chunks with nothing
/// processing is the #257 hung-stream case. No (kill) when occupancy is
/// unreadable: a backend without /slots or a failed read keeps the #257
/// policy.
pub(crate) fn pre_first_token_queued(occupancy: Option<(u32, u32)>) -> bool {
    matches!(occupancy, Some((busy, _)) if busy > 0)
}

async fn handle_inference_request(
    relay: &RelayClient,
    from: &str,
    session: &str,
    req: InferenceRequestPayload,
    swap: &Arc<SwapManager>,
    state: &Arc<NodeRuntimeState>,
) {
    let request_id = req.request_id.clone();

    // 1. Concurrency cap: serve up to max_concurrent, then QUEUE (bounded)
    // instead of dropping. Co-residency (#309) makes transient saturation
    // structural, and a waiting request holds no slot and no backend
    // connection, so the wait is cheap; #314 keeps the watchdog honest
    // once the request is admitted. The waiter pool is capped; beyond it,
    // fail fast with QueueFull as before. PIN priority is preserved: new
    // DIN queue joins are refused while a PIN waits (gate door, spec §9).
    let permit = match state.pin_gate.try_acquire_din() {
        Some(p) => p,
        None => {
            if !state.try_join_din_queue() {
                warn!(
                    "Queue full ({} DIN waiting) - dropping request {}",
                    state.din_waiters.load(Ordering::Relaxed),
                    request_id
                );
                state.failed_requests.fetch_add(1, Ordering::Relaxed);
                reply_err(
                    relay,
                    from,
                    session,
                    &request_id,
                    "queue full",
                    Some(InferenceErrorCode::QueueFull),
                );
                return;
            }
            let queued_at = Instant::now();
            info!(
                "Inference request {} queued - slots busy ({} waiting)",
                request_id,
                state.din_waiters.load(Ordering::Relaxed)
            );
            let waited = state
                .pin_gate
                .acquire_din(std::time::Duration::from_secs(
                    state.din_queue_timeout_secs.load(Ordering::Relaxed),
                ))
                .await;
            state.leave_din_queue();
            match waited {
                Some(p) => {
                    info!(
                        "Inference request {} admitted after {}s in queue",
                        request_id,
                        queued_at.elapsed().as_secs()
                    );
                    p
                }
                None => {
                    warn!(
                        "Queue wait timed out after {}s - dropping request {}",
                        queued_at.elapsed().as_secs(),
                        request_id
                    );
                    state.failed_requests.fetch_add(1, Ordering::Relaxed);
                    reply_err(
                        relay,
                        from,
                        session,
                        &request_id,
                        "queue wait timed out",
                        Some(InferenceErrorCode::QueueFull),
                    );
                    return;
                }
            }
        }
    };

    state.queue_depth.fetch_add(1, Ordering::Relaxed);
    state.is_generating.store(true, Ordering::Relaxed);

    // Guard decrements on drop — covers error paths.
    struct QueueGuard(Arc<NodeRuntimeState>);
    impl Drop for QueueGuard {
        fn drop(&mut self) {
            self.0.queue_depth.fetch_sub(1, Ordering::Relaxed);
            if self.0.queue_depth.load(Ordering::Relaxed) == 0 {
                self.0.is_generating.store(false, Ordering::Relaxed);
            }
        }
    }
    let _guard = QueueGuard(state.clone());
    // Keep Windows out of idle sleep while this request is generating
    // (refcounted; released when the request ends on any path).
    #[cfg(windows)]
    let _wake = crate::power_win::WakeLock::acquire();

    // 2. Model pre-check: fail typed instead of hitting the backend with a wrong model.
    if let Some(requested_model) = req.request.model.as_deref() {
        let loaded = swap.loaded_models().await;
        if !model_matches_any(requested_model, &loaded) {
            warn!(
                "Model pre-check failed: requested {} but loaded {:?}",
                requested_model, loaded
            );
            state.failed_requests.fetch_add(1, Ordering::Relaxed);
            reply_err(
                relay,
                from,
                session,
                &request_id,
                &format!(
                    "model '{}' not loaded on this node (loaded: {:?})",
                    requested_model, loaded
                ),
                Some(InferenceErrorCode::ModelNotLoaded),
            );
            return;
        }
    }

    info!(
        "Inference request {} from {} (queue_depth={})",
        request_id,
        short(from),
        state.queue_depth.load(Ordering::Relaxed)
    );

    let started = Instant::now();
    let mut token_count: u64 = 0;

    match swap.stream_completion(&req.request).await {
        Ok(mut rx) => {
            let mut first_token_logged = false;
            // Every stream ends with a terminal event (#255): Finished on a
            // natural end, Failed on the 900s budget cap or a mid-stream
            // read/decode error. A bare channel close is treated as a
            // failure too - never as a silent completion.
            let mut terminal: Option<Result<(), String>> = None;
            // Idle watchdog (#257): a session that produces zero chunks
            // holds its backend slot hostage until the stream budget -
            // observed 15min on 512g8 from a direct relay client that never
            // closed. 120s is far below the budget; post-first-token stalls
            // get a larger 300s. Both are env-overridable. Dropping rx on
            // the timeout fires the #258 consumer-gone path, so the backend
            // request cancels now.
            // #299: 120s is NOT above every legitimate pre-first-token
            // wait - llama-server queues internally across slots, so a
            // request co-admitted under #303 sharing can sit silent behind
            // another slot's multi-minute turn. A pre-first-token fire
            // confirms against /slots first: any slot busy means queued,
            // not hung, so re-arm (the stream budget still bounds the
            // total wait); only an idle or unreadable backend confirms
            // the #257 hang and kills.
            let first_chunk_idle = std::time::Duration::from_secs(
                std::env::var("TEALE_FIRST_CHUNK_IDLE_SECONDS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(120),
            );
            let inter_chunk_idle = std::time::Duration::from_secs(
                std::env::var("TEALE_INTER_CHUNK_IDLE_SECONDS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(300),
            );
            loop {
                let idle_cap = if first_token_logged {
                    inter_chunk_idle
                } else {
                    first_chunk_idle
                };
                let event = match tokio::time::timeout(idle_cap, rx.recv()).await {
                    Ok(Some(event)) => event,
                    Ok(None) => break, // bare channel close: handled as failure below
                    Err(_) => {
                        let phase = if first_token_logged {
                            "mid-stream"
                        } else {
                            "pre-first-token"
                        };
                        // #299: pre-first-token silence with a busy backend
                        // is a queued request, not a hung stream - re-arm
                        // (the stream budget still bounds the wait).
                        if !first_token_logged
                            && pre_first_token_queued(swap.backend_slots_occupancy().await)
                        {
                            info!(
                                "Inference request {} pre-first-token watchdog re-armed: backend busy, request queued (#299)",
                                request_id
                            );
                            continue;
                        }
                        terminal = Some(Err(format!(
                            "idle watchdog: no chunk for {}s ({})",
                            idle_cap.as_secs(),
                            phase
                        )));
                        break;
                    }
                };
                let chunk_json = match event {
                    crate::backend::StreamEvent::Chunk(c) => c,
                    crate::backend::StreamEvent::Finished => {
                        terminal = Some(Ok(()));
                        break;
                    }
                    crate::backend::StreamEvent::Failed(e) => {
                        terminal = Some(Err(e));
                        break;
                    }
                };
                if !first_token_logged {
                    first_token_logged = true;
                    info!(
                        "Inference request {} first token in {}ms",
                        request_id,
                        started.elapsed().as_millis()
                    );
                }
                token_count += 1;
                let msg = ClusterMessage::InferenceChunk(teale_protocol::InferenceChunkPayload {
                    request_id: request_id.clone(),
                    chunk: chunk_json,
                });
                send(relay, from, session, &msg);
            }

            match terminal {
                Some(Ok(())) => {
                    let elapsed = started.elapsed();
                    state
                        .total_completion_tokens
                        .fetch_add(token_count, Ordering::Relaxed);
                    state
                        .total_completion_seconds_micros
                        .fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
                    state.completed_requests.fetch_add(1, Ordering::Relaxed);

                    let done = ClusterMessage::InferenceComplete(
                        teale_protocol::InferenceCompletePayload {
                            request_id: request_id.clone(),
                            tokens_in: None,
                            tokens_out: Some(token_count as u32),
                        },
                    );
                    send(relay, from, session, &done);
                    info!(
                        "Inference request {} completed ({} tokens in {:?})",
                        request_id, token_count, elapsed
                    );
                }
                Some(Err(e)) => {
                    state.failed_requests.fetch_add(1, Ordering::Relaxed);
                    // Name the stream budget when it fired: the reqwest
                    // total timeout surfaces as a transport decode error,
                    // which reads like a backend fault. When elapsed has
                    // reached the budget, say so (Citadel had to subtract
                    // timestamps to attribute a 900.06s failure).
                    let elapsed = started.elapsed();
                    let budget =
                        std::time::Duration::from_secs(crate::inference::STREAM_BUDGET_SECONDS);
                    if elapsed + std::time::Duration::from_secs(5) >= budget {
                        error!(
                            "Inference request {} failed after {} token(s): stream cap {}s reached ({})",
                            request_id,
                            token_count,
                            crate::inference::STREAM_BUDGET_SECONDS,
                            e
                        );
                    } else {
                        error!(
                            "Inference request {} failed after {} token(s): {}",
                            request_id, token_count, e
                        );
                    }
                    reply_err(
                        relay,
                        from,
                        session,
                        &request_id,
                        &e,
                        Some(InferenceErrorCode::InternalError),
                    );
                }
                None => {
                    state.failed_requests.fetch_add(1, Ordering::Relaxed);
                    error!(
                        "Inference request {} stream closed with no terminal event after {} token(s)",
                        request_id, token_count
                    );
                    reply_err(
                        relay,
                        from,
                        session,
                        &request_id,
                        "backend stream closed without an outcome",
                        Some(InferenceErrorCode::InternalError),
                    );
                }
            }
        }
        Err(e) => {
            error!("Inference error for {}: {}", request_id, e);
            state.failed_requests.fetch_add(1, Ordering::Relaxed);
            reply_err(
                relay,
                from,
                session,
                &request_id,
                &e.to_string(),
                Some(InferenceErrorCode::InternalError),
            );
        }
    }

    drop(permit);
}

/// Tolerant match: accept `owner/name` and bare `name` variants because
/// OpenRouter/HF/llama-server all use different forms.
pub(crate) fn model_matches_any(requested: &str, loaded: &[String]) -> bool {
    let requested_norm = normalize_model_id(requested);
    loaded.iter().any(|loaded| {
        normalize_model_id(loaded) == requested_norm || loaded_contains(loaded, requested)
    })
}

fn loaded_contains(loaded: &str, requested: &str) -> bool {
    // llama-server often serves with a file path as model id; allow substring match.
    loaded.contains(requested) || requested.contains(loaded)
}

fn normalize_model_id(id: &str) -> String {
    id.rsplit('/').next().unwrap_or(id).trim().to_lowercase()
}

fn reply_err(
    relay: &RelayClient,
    to: &str,
    session: &str,
    request_id: &str,
    message: &str,
    code: Option<InferenceErrorCode>,
) {
    let err = ClusterMessage::InferenceError(InferenceErrorPayload {
        request_id: request_id.to_string(),
        error_message: message.to_string(),
        code,
    });
    send(relay, to, session, &err);
}

/// Send-failure log throttle (#238). A dead relay socket fails once per
/// streamed chunk - Citadel counted 629 identical lines in one 42s outage
/// window, burying the signal lines around it. First failure logs
/// immediately; repeats inside the interval are counted and folded into
/// one summary line; the first successful send after failures logs one
/// recovery line and resets the throttle.
struct SendFailureThrottle {
    last_log: Option<Instant>,
    suppressed: u64,
    failures_since_ok: u64,
}

const SEND_FAILURE_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

static SEND_FAILURE_THROTTLE: std::sync::Mutex<SendFailureThrottle> =
    std::sync::Mutex::new(SendFailureThrottle {
        last_log: None,
        suppressed: 0,
        failures_since_ok: 0,
    });

impl SendFailureThrottle {
    /// Record one failed send. Returns what to log: the bare error on a
    /// fresh line, or the error plus the suppressed count when failures
    /// have accumulated since the last emitted line.
    fn on_failure(&mut self, now: Instant) -> Option<Option<u64>> {
        self.failures_since_ok += 1;
        let due = self
            .last_log
            .is_none_or(|t| now.duration_since(t) >= SEND_FAILURE_LOG_INTERVAL);
        if due {
            let suppressed = std::mem::take(&mut self.suppressed);
            self.last_log = Some(now);
            Some(if suppressed > 0 {
                Some(suppressed)
            } else {
                None
            })
        } else {
            self.suppressed += 1;
            None
        }
    }

    /// Record one successful send. Returns the failure count to report on
    /// the recovery line, or None when there is nothing to recover from.
    fn on_success(&mut self) -> Option<u64> {
        if self.failures_since_ok == 0 {
            return None;
        }
        let failures = self.failures_since_ok;
        self.failures_since_ok = 0;
        self.suppressed = 0;
        self.last_log = None;
        Some(failures)
    }
}

/// Throttled send-failure log shared by every relay send path in this
/// module (#238): the per-chunk stream below and the swap-result reply.
fn log_send_failure(context: &str, err: &dyn std::fmt::Display) {
    let mut st = SEND_FAILURE_THROTTLE.lock().unwrap();
    match st.on_failure(Instant::now()) {
        Some(Some(suppressed)) => error!(
            "{}: {} ({} further send failure(s) suppressed)",
            context, err, suppressed
        ),
        Some(None) => error!("{}: {}", context, err),
        None => {}
    }
}

fn note_send_success() {
    let mut st = SEND_FAILURE_THROTTLE.lock().unwrap();
    if let Some(failures) = st.on_success() {
        info!("relay send recovered after {} failed send(s)", failures);
    }
}

fn send(relay: &RelayClient, to_node_id: &str, session_id: &str, message: &ClusterMessage) {
    let value = message.to_value();
    match relay.send_cluster_message(to_node_id, session_id, &value) {
        Ok(()) => note_send_success(),
        Err(e) => log_send_failure("Failed to send cluster message", &e),
    }
}

pub(crate) fn short(node_id: &str) -> &str {
    char_prefix(node_id, 16)
}

/// At most `max_chars` characters of `text`, cut on a character boundary.
/// Ids in log lines come from the relay or a peer and need not be ASCII.
pub(crate) fn char_prefix(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// Abort one in-flight worker with its per-request outcome line: every
/// request must end in exactly one outcome - completed, failed, or
/// aborted - so the abort paths log the request id and count the failure
/// here, the same accounting #255 gave stream endings. Returns true when
/// a worker was found.
fn abort_one_locked(
    tasks: &mut std::collections::HashMap<String, InferenceTaskEntry>,
    state: &NodeRuntimeState,
    session: &str,
    reason: &str,
) -> bool {
    let Some((_, request_id, handle)) = tasks.remove(session) else {
        return false;
    };
    handle.abort();
    state.failed_requests.fetch_add(1, Ordering::Relaxed);
    warn!("Inference request {} aborted: {}", request_id, reason);
    true
}

/// Abort the in-flight worker for one session (#229 relayClose path).
/// Returns true when a worker was found and aborted.
pub fn abort_session(state: &NodeRuntimeState, session_id: &str, reason: &str) -> bool {
    let mut tasks = state.inference_tasks.lock().unwrap();
    abort_one_locked(&mut tasks, state, session_id, reason)
}

/// Abort in-flight inference workers whose target peer is `peer_id`
/// (#237): once the relay says a peer is gone (peer_not_found) or left,
/// requests toward it are generating into the void. Returns how many
/// workers were aborted.
pub fn abort_sessions_to_peer(state: &NodeRuntimeState, peer_id: &str) -> usize {
    let mut tasks = state.inference_tasks.lock().unwrap();
    let doomed: Vec<String> = tasks
        .iter()
        .filter(|(_, (from, _, _))| from == peer_id)
        .map(|(session, _)| session.clone())
        .collect();
    let mut aborted = 0;
    for session in doomed {
        if abort_one_locked(&mut tasks, state, &session, "consumer peer unreachable") {
            aborted += 1;
        }
    }
    aborted
}

/// Abort every in-flight inference worker (#237): the relay connection
/// itself is gone, so no chunk can reach any consumer - each in-flight
/// request already failed from the consumer's side, and letting it run to
/// "completion" would burn compute and count a request as served that was
/// never delivered. Aborted workers are counted as failed, not completed.
/// Returns how many workers were aborted.
pub fn abort_all_inference(state: &NodeRuntimeState) -> usize {
    let sessions: Vec<String> = state
        .inference_tasks
        .lock()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let mut aborted = 0;
    for session in sessions {
        let mut tasks = state.inference_tasks.lock().unwrap();
        if abort_one_locked(&mut tasks, state, &session, "relay connection lost") {
            aborted += 1;
        }
    }
    aborted
}

/// Parse the peer id out of a relay `peer_not_found` error message
/// ("Peer <id> is not connected", relay/server.ts).
pub fn peer_not_found_id(message: &str) -> Option<&str> {
    message
        .strip_prefix("Peer ")?
        .strip_suffix(" is not connected")
}

#[cfg(test)]
mod tests {
    use super::{
        char_prefix, peer_not_found_id, pre_first_token_queued, short, SendFailureThrottle,
        SEND_FAILURE_LOG_INTERVAL,
    };
    use std::time::Instant;

    #[test]
    fn char_prefix_cuts_on_character_boundaries() {
        assert_eq!(char_prefix("", 16), "");
        assert_eq!(char_prefix("abc", 16), "abc");
        assert_eq!(char_prefix("abc", 0), "");
        assert_eq!(char_prefix("abcdefgh", 8), "abcdefgh");
        assert_eq!(char_prefix("abcdefghi", 8), "abcdefgh");
        // The euro sign is three bytes; byte 16 falls inside it.
        let wide = format!("{}\u{20ac}{}", "a".repeat(15), "b".repeat(48));
        let cut = format!("{}\u{20ac}", "a".repeat(15));
        assert_eq!(char_prefix(&wide, 16), cut);
        assert_eq!(short(&wide), cut);
        let euros = "\u{20ac}".repeat(6);
        assert_eq!(char_prefix(&euros, 16), euros);
        assert_eq!(char_prefix(&euros, 5), "\u{20ac}".repeat(5));
        // Characters, not grapheme clusters: a combining accent counts as
        // one, so a cut may fall between it and its letter.
        let combining = "e\u{301}".repeat(5);
        assert_eq!(char_prefix(&combining, 3), "e\u{301}e");
        assert_eq!(char_prefix(&combining, 4), "e\u{301}e\u{301}");
    }

    #[test]
    fn din_queue_join_leave_respects_depth() {
        let state = super::NodeRuntimeState::new(2);
        assert!(state.try_join_din_queue());
        assert!(state.try_join_din_queue());
        // Pool full (default depth 2): third join fails fast.
        assert!(!state.try_join_din_queue());
        assert_eq!(
            state.din_waiters.load(std::sync::atomic::Ordering::Relaxed),
            2
        );
        state.leave_din_queue();
        assert!(state.try_join_din_queue());
        // Configurable depth.
        let state = super::NodeRuntimeState::new(2).with_din_queue(0, 600);
        assert!(!state.try_join_din_queue());
    }

    #[test]
    fn pre_first_token_queued_only_when_backend_busy() {
        // Any slot processing: queued behind in-flight work, or own long
        // cold prefill - re-arm (#299).
        assert!(pre_first_token_queued(Some((1, 2))));
        assert!(pre_first_token_queued(Some((2, 2))));
        // Backend idle but the stream is silent: the #257 hang - kill.
        assert!(!pre_first_token_queued(Some((0, 2))));
        // No slot visibility (non-llama backend or failed read): keep #257.
        assert!(!pre_first_token_queued(None));
    }

    #[test]
    fn parses_peer_not_found_message() {
        assert_eq!(
            peer_not_found_id("Peer e8e5a748b6fc9a92 is not connected"),
            Some("e8e5a748b6fc9a92")
        );
        assert_eq!(peer_not_found_id("rate limited"), None);
        assert_eq!(peer_not_found_id("Peer x is not connecte"), None);
    }

    #[test]
    fn send_failure_throttle_first_logs_then_suppresses() {
        let t0 = Instant::now();
        let mut th = SendFailureThrottle {
            last_log: None,
            suppressed: 0,
            failures_since_ok: 0,
        };
        // First failure logs immediately with no suppressed count.
        assert_eq!(th.on_failure(t0), Some(None));
        // Repeats inside the interval are suppressed and counted.
        assert_eq!(th.on_failure(t0), None);
        assert_eq!(th.on_failure(t0), None);
        // After the interval, one summary line carries the count.
        let t1 = t0 + SEND_FAILURE_LOG_INTERVAL;
        assert_eq!(th.on_failure(t1), Some(Some(2)));
        // Window re-arms after a summary line.
        assert_eq!(th.on_failure(t1), None);
    }

    #[test]
    fn send_failure_throttle_recovers_on_success() {
        let t0 = Instant::now();
        let mut th = SendFailureThrottle {
            last_log: None,
            suppressed: 0,
            failures_since_ok: 0,
        };
        assert_eq!(th.on_success(), None);
        assert_eq!(th.on_failure(t0), Some(None));
        th.on_failure(t0);
        th.on_failure(t0);
        assert_eq!(th.on_success(), Some(3));
        // State fully reset: next failure logs as a fresh first line, and
        // recovering from it reports exactly that one failure, then nothing.
        assert_eq!(th.on_failure(t0), Some(None));
        assert_eq!(th.on_success(), Some(1));
        assert_eq!(th.on_success(), None);
    }
}

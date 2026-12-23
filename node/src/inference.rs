//! HTTP-proxy backend for llama-server / mnn-llm subprocesses.
//!
//! Concurrency: the backend itself is thread-safe; per-node concurrency is
//! gated by `NodeRuntimeState.semaphore` in cluster.rs.
//!
//! Channels use a bounded mpsc so that a slow relay path back-pressures the
//! SSE-reader task instead of growing unboundedly.

use serde_json::Value;
use std::process::Stdio;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use teale_protocol::openai::ChatCompletionRequest;

use crate::backend::StreamEvent;
use crate::config::{Ds4Config, LlamaConfig, MnnConfig};

/// Bounded channel capacity for streaming chunks back to the dispatcher.
/// Chosen so a 2048-token response can buffer without blocking, but fast
/// enough that a stalled consumer observable backpressure within ~100ms.
pub const CHUNK_CHANNEL_CAPACITY: usize = 64;

/// Total per-request budget (prefill + generation) for the backend
/// client. Deliberately far above the gateway's policy timeouts so the
/// node never cuts off a long generation the gateway explicitly allowed.
/// Surfaced in per-request failure lines when a stream dies at the cap
/// (see cluster.rs) so the reason names the cap, not the raw transport
/// error the budget fires as.
///
/// Raised 900 -> 1800 (Sep 7): Citadel measured four 900s cap deaths in
/// one night on 512g8 - long answers that cleared prefill fast, then
/// starved at 4-6.5 tok/s beside heavy resident contexts and died at
/// 3.8-5.9k tokens. At cap 2 with a 60k-class context resident, any
/// answer over ~3.5k tokens could not finish inside 900s. 1800 covers
/// ~8-11k tokens at those rates. The raise is the INTERIM lever; the
/// real fix is generation-aware heavy-hold (#247). Cost: a genuinely
/// hung backend stream now holds a slot up to 1800s - mitigated because
/// consumer aborts cancel the backend request (#258/#260), so this
/// budget is only the backstop for a backend that hangs while the
/// consumer is still attached.
///
/// The value is defined once in `teale_protocol` so the gateway's
/// first-token ceiling and heavy-hold TTL stay consistent with it.
pub use teale_protocol::STREAM_BUDGET_SECONDS;

fn http_backend_streaming_enabled() -> bool {
    match std::env::var("TEALE_HTTP_BACKEND_STREAMING") {
        Ok(value) => {
            let normalized = value.trim().to_ascii_lowercase();
            !matches!(normalized.as_str(), "0" | "false" | "off" | "no")
        }
        Err(_) => true,
    }
}

fn assistant_text_from_completion(response: &Value) -> String {
    let Some(choice) = response.get("choices").and_then(|choices| choices.get(0)) else {
        return String::new();
    };

    if let Some(text) = choice
        .get("message")
        .and_then(|message| message.get("content"))
        .and_then(|content| content.as_str())
    {
        return text.to_string();
    }

    if let Some(text) = choice.get("text").and_then(|content| content.as_str()) {
        return text.to_string();
    }

    String::new()
}

fn is_mobile_environment() -> bool {
    cfg!(target_os = "android")
        || std::env::var("ANDROID_ROOT").is_ok()
        || std::path::Path::new("/system/build.prop").exists()
}

/// HTTP proxy to llama-server / mnn-llm subprocess running on localhost.
#[derive(Clone)]
pub struct InferenceProxy {
    base_url: String,
    advertised_model_id: String,
    backend_model_id: String,
    client: reqwest::Client,
    ready: Arc<AtomicBool>,
    /// An API key rides on every request (only to word a start failure).
    sends_api_key: bool,
    /// `[llama] busy_metrics_url`: None = no busy check.
    busy_check: Option<Arc<crate::busy_check::BusyCheck>>,
}

/// One start probe's answer about the configured model.
enum ProbeAnswer {
    /// The path is not served (404/405): ask the next one.
    NotServed,
    Ready,
    /// The backend answered and the model is not ready: what was seen.
    NotReady(String),
}

impl InferenceProxy {
    pub fn new(port: u16, advertised_model_id: &str, backend_model_id: &str) -> Self {
        Self {
            base_url: format!("http://127.0.0.1:{}", port),
            advertised_model_id: advertised_model_id.to_string(),
            backend_model_id: backend_model_id.to_string(),
            client: backend_client(reqwest::header::HeaderMap::new()),
            ready: Arc::new(AtomicBool::new(false)),
            sends_api_key: false,
            busy_check: None,
        }
    }

    /// Send `Authorization: Bearer <api_key>` on every request to the
    /// backend (probes, /slots, completions): a backend started with an API
    /// key, such as vLLM with `--api-key`, refuses `/v1` requests without it.
    pub fn with_api_key(mut self, api_key: Option<&str>) -> anyhow::Result<Self> {
        let Some(key) = api_key.map(str::trim).filter(|key| !key.is_empty()) else {
            return Ok(self);
        };
        let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| anyhow::anyhow!("api_key is not a valid HTTP header value"))?;
        value.set_sensitive(true);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::AUTHORIZATION, value);
        self.client = backend_client(headers);
        self.sends_api_key = true;
        Ok(self)
    }

    /// Read a shared backend's Prometheus page before each request is
    /// passed on (`[llama] busy_metrics_url`, `busy_waiting_metric`).
    /// Unset URL: no check.
    pub fn with_busy_check(
        mut self,
        metrics_url: Option<&str>,
        waiting_metric: Option<&str>,
    ) -> anyhow::Result<Self> {
        self.busy_check =
            crate::busy_check::BusyCheck::new(metrics_url, waiting_metric)?.map(Arc::new);
        Ok(self)
    }

    /// The busy check, when one is configured.
    pub fn busy_check(&self) -> Option<Arc<crate::busy_check::BusyCheck>> {
        self.busy_check.clone()
    }

    pub fn loaded_models(&self) -> Vec<String> {
        if self.is_ready() {
            vec![self.advertised_model_id.clone()]
        } else {
            vec![]
        }
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn mark_ready_for_tests(&self, ready: bool) {
        self.set_ready(ready);
    }

    /// Wait for backend to become healthy (up to timeout_secs). On timeout
    /// the error says what the last probe saw.
    pub async fn wait_for_health(&self, timeout_secs: u64) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(timeout_secs);
        let mut last_seen = "no probe finished".to_string();

        loop {
            if tokio::time::Instant::now() > deadline {
                self.set_ready(false);
                anyhow::bail!(
                    "backend health check timed out after {}s: {}",
                    timeout_secs,
                    last_seen
                );
            }
            match self.probe_backend_model().await {
                Ok(ProbeAnswer::Ready) => {
                    self.set_ready(true);
                    info!(
                        "backend is healthy at {} with model {}",
                        self.base_url, self.backend_model_id
                    );
                    return Ok(());
                }
                Ok(ProbeAnswer::NotReady(seen)) => last_seen = seen,
                Ok(ProbeAnswer::NotServed) => {
                    let paths = "/ollama/api/ps, /v1/models and /health";
                    last_seen =
                        format!("{} serves none of {paths} (HTTP 404 or 405)", self.base_url);
                }
                Err(err) => {
                    debug!("backend health probe failed: {}", err);
                    let unreadable = err
                        .downcast_ref::<reqwest::Error>()
                        .is_some_and(|e| e.is_decode() || e.is_body());
                    last_seen = if unreadable {
                        format!("unreadable answer from {}: {:#}", self.base_url, err)
                    } else {
                        format!(
                            "nothing answered at {} ({})",
                            self.base_url,
                            err.root_cause()
                        )
                    };
                }
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
        }
    }

    /// Fire a tiny completion right after the backend reports healthy, so the
    /// first real request doesn't pay the cold cost of a fresh (re)load:
    /// weights get paged into the OS cache and the backend's sampling/context
    /// paths get exercised. Best-effort - a failed warm-up must never block
    /// readiness, it just means the first real request runs cold. (#281)
    pub async fn warm_up(&self) {
        let started = tokio::time::Instant::now();
        let url = format!("{}/v1/chat/completions", self.base_url);
        let body = serde_json::json!({
            "model": self.backend_model_id,
            "messages": [{"role": "user", "content": "warm"}],
            "max_tokens": 1,
            "stream": false,
        });
        match self.client.post(&url).json(&body).send().await {
            Ok(resp) => info!(
                "backend warm-up finished in {:?} (status {})",
                started.elapsed(),
                resp.status()
            ),
            Err(e) => warn!("backend warm-up failed (non-fatal): {}", e),
        }
    }

    pub async fn refresh_ready(&self) -> bool {
        if self.is_ready() {
            return true;
        }

        match self.backend_model_is_ready().await {
            Ok(ready) => {
                self.set_ready(ready);
                if ready {
                    info!(
                        "backend recovered at {} with model {}",
                        self.base_url, self.backend_model_id
                    );
                }
                ready
            }
            Err(err) => {
                debug!("backend readiness refresh failed: {}", err);
                self.set_ready(false);
                false
            }
        }
    }

    /// Stream a chat completion. Returns a **bounded** receiver — back-pressure
    /// propagates to the SSE reader task when the consumer is slow.
    /// `request_id` goes to the backend as `X-Request-Id` (pass only an id
    /// that `backend_request_id` accepted).
    pub async fn stream_completion(
        &self,
        request: &ChatCompletionRequest,
        request_id: Option<&str>,
    ) -> anyhow::Result<mpsc::Receiver<StreamEvent>> {
        let url = format!("{}/v1/chat/completions", self.base_url);

        let mut body = serde_json::to_value(request)?;
        body["model"] = Value::String(self.backend_model_id.clone());
        let streaming_enabled = http_backend_streaming_enabled();
        if streaming_enabled {
            body["stream"] = Value::Bool(true);
        } else {
            let object = body
                .as_object_mut()
                .expect("chat completion request must serialize to object");
            object.remove("stream");
            object.remove("stream_options");
        }

        let mut post = self.client.post(&url).json(&body);
        if let Some(request_id) = request_id {
            post = post.header("X-Request-Id", request_id);
        }
        let response = post.send().await.map_err(|e| {
            self.set_ready(false);
            anyhow::anyhow!("backend request failed: {}", e)
        })?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            anyhow::bail!("backend returned {}: {}", status, text);
        }
        self.set_ready(true);

        let (tx, rx) = mpsc::channel::<StreamEvent>(CHUNK_CHANNEL_CAPACITY);

        if !streaming_enabled {
            let advertised_model_id = self.advertised_model_id.clone();
            tokio::spawn(async move {
                let response_json = match tokio::select! {
                    r = response.json::<Value>() => r,
                    // Consumer aborted or went away pre-completion: drop the
                    // backend request so llama-server frees the slot now
                    // instead of at the 900s budget cap (#258).
                    _ = tx.closed() => {
                        debug!("chunk receiver gone before body - cancelling backend request");
                        return;
                    }
                } {
                    Ok(value) => value,
                    Err(e) => {
                        debug!("non-stream completion decode failed: {}", e);
                        let _ = tx
                            .send(StreamEvent::Failed(format!(
                                "non-stream completion decode failed: {}",
                                e
                            )))
                            .await;
                        return;
                    }
                };

                let content = assistant_text_from_completion(&response_json);
                let chunk = serde_json::json!({
                    "id": response_json.get("id").cloned().unwrap_or(Value::Null),
                    "object": "chat.completion.chunk",
                    "created": response_json.get("created").cloned().unwrap_or(Value::Null),
                    "model": advertised_model_id,
                    "choices": [{
                        "index": 0,
                        "delta": { "content": content },
                        "finish_reason": Value::Null
                    }],
                    "usage": response_json.get("usage").cloned().unwrap_or(Value::Null)
                });

                if tx.send(StreamEvent::Chunk(chunk)).await.is_err() {
                    debug!("chunk receiver dropped before synthesized chunk");
                    return;
                }
                let _ = tx.send(StreamEvent::Finished).await;
            });

            return Ok(rx);
        }

        tokio::spawn(async move {
            let mut stream = response.bytes_stream();
            let mut buffer = String::new();

            use futures_util::StreamExt;
            loop {
                let chunk = tokio::select! {
                    item = stream.next() => item,
                    // Consumer aborted or went away mid-stream (relayClose,
                    // peer_not_found, connection loss): dropping `response`
                    // here closes the backend HTTP request, and llama-server
                    // frees the slot on client disconnect (#258). Without
                    // this the reader parked in stream.next() kept the slot
                    // until the 900s cap.
                    _ = tx.closed() => {
                        debug!("chunk receiver gone mid-stream - cancelling backend stream");
                        return;
                    }
                };
                let Some(chunk) = chunk else {
                    // The backend closed the stream without a [DONE]
                    // terminator - not a clean completion; say so instead of
                    // letting the receiver read a bare channel close as
                    // success (#255).
                    let _ = tx
                        .send(StreamEvent::Failed(
                            "backend stream ended without [DONE]".to_string(),
                        ))
                        .await;
                    return;
                };
                match chunk {
                    Ok(bytes) => {
                        buffer.push_str(&String::from_utf8_lossy(&bytes));

                        while let Some(line_end) = buffer.find('\n') {
                            let line = buffer[..line_end].trim().to_string();
                            buffer = buffer[line_end + 1..].to_string();

                            if let Some(data) = line.strip_prefix("data: ") {
                                if data == "[DONE]" {
                                    let _ = tx.send(StreamEvent::Finished).await;
                                    return;
                                }
                                if let Ok(parsed) = serde_json::from_str::<Value>(data) {
                                    // `.send().await` is the backpressure point:
                                    // if the relay consumer is slow, we stall here
                                    // instead of growing an unbounded buffer.
                                    if tx.send(StreamEvent::Chunk(parsed)).await.is_err() {
                                        debug!("chunk receiver dropped — stopping SSE reader");
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        // A mid-stream read failure (client-side timeout -
                        // this is where the 900s budget lands - connection
                        // reset, decode error) is not evidence the backend
                        // is down - llama-server may be serving fine. The
                        // health probes own readiness; do NOT flip ready
                        // here. The consumer owns the request-id log line
                        // and the failed-count accounting (#255).
                        debug!("SSE stream error: {}", e);
                        let _ = tx
                            .send(StreamEvent::Failed(format!("backend stream error: {}", e)))
                            .await;
                        return;
                    }
                }
            }
        });

        Ok(rx)
    }

    async fn backend_model_is_ready(&self) -> anyhow::Result<bool> {
        Ok(matches!(
            self.probe_backend_model().await?,
            ProbeAnswer::Ready
        ))
    }

    /// The probes in order (/ollama/api/ps, /v1/models, /health): the first
    /// path the backend serves decides.
    async fn probe_backend_model(&self) -> anyhow::Result<ProbeAnswer> {
        let answer = self.backend_model_ready_via_ollama_ps().await?;
        if !matches!(answer, ProbeAnswer::NotServed) {
            return Ok(answer);
        }
        let answer = self.backend_model_ready_via_openai_models().await?;
        if !matches!(answer, ProbeAnswer::NotServed) {
            return Ok(answer);
        }
        self.backend_healthy_via_health().await
    }

    /// A probe path answered with an error status. Never names the key.
    fn status_seen(&self, path: &str, status: reqwest::StatusCode) -> ProbeAnswer {
        let why = match status {
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
                if self.sends_api_key =>
            {
                ": the server refused the configured [llama] api_key"
            }
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                ": the server asks for an API key: set [llama] api_key"
            }
            _ => "",
        };
        ProbeAnswer::NotReady(format!("HTTP {status} from {path}{why}"))
    }

    /// Live llama.cpp /slots occupancy: (busy, total), or None when the
    /// backend has no /slots endpoint or the read fails. Self-reported in
    /// the heartbeat so PIN-path sessions stop being invisible to
    /// occupancy accounting (#273). Bounded hard at 5s so a hung backend
    /// can't stall the heartbeat.
    pub async fn slots_occupancy(&self) -> Option<(u32, u32)> {
        let url = format!("{}/slots", self.base_url);
        let read = async {
            let response = self.client.get(&url).send().await.ok()?;
            if !response.status().is_success() {
                return None;
            }
            let payload = response.json::<Value>().await.ok()?;
            let slots = payload.as_array()?;
            let total = slots.len() as u32;
            let busy = slots
                .iter()
                .filter(|s| {
                    s.get("is_processing")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                })
                .count() as u32;
            Some((busy, total))
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), read)
            .await
            .ok()
            .flatten()
    }

    async fn backend_model_ready_via_ollama_ps(&self) -> anyhow::Result<ProbeAnswer> {
        let path = "/ollama/api/ps";
        let response = self
            .client
            .get(format!("{}{}", self.base_url, path))
            .send()
            .await?;
        match response.status() {
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED => {
                Ok(ProbeAnswer::NotServed)
            }
            status if !status.is_success() => Ok(self.status_seen(path, status)),
            _ => {
                let payload = response.json::<Value>().await?;
                if model_id_in_ollama_ps(&payload, &self.backend_model_id) {
                    return Ok(ProbeAnswer::Ready);
                }
                Ok(ProbeAnswer::NotReady(format!(
                    "{path} answered, but no model in it is {:?}: {}",
                    self.backend_model_id,
                    ids_listed(&ollama_ps_model_ids(&payload))
                )))
            }
        }
    }

    async fn backend_model_ready_via_openai_models(&self) -> anyhow::Result<ProbeAnswer> {
        let path = "/v1/models";
        let response = self
            .client
            .get(format!("{}{}", self.base_url, path))
            .send()
            .await?;
        match response.status() {
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED => {
                Ok(ProbeAnswer::NotServed)
            }
            status if !status.is_success() => Ok(self.status_seen(path, status)),
            _ => {
                let payload = response.json::<Value>().await?;
                let wanted = [
                    self.backend_model_id.as_str(),
                    self.advertised_model_id.as_str(),
                ];
                if model_id_in_openai_models(&payload, &wanted) {
                    return Ok(ProbeAnswer::Ready);
                }
                let wanted = if wanted[0] == wanted[1] {
                    format!("{:?}", wanted[0])
                } else {
                    format!("{:?} or {:?}", wanted[0], wanted[1])
                };
                Ok(ProbeAnswer::NotReady(format!(
                    "{path} answered, but none of its ids is {wanted}: {}",
                    ids_listed(&openai_model_ids(&payload))
                )))
            }
        }
    }

    async fn backend_healthy_via_health(&self) -> anyhow::Result<ProbeAnswer> {
        let path = "/health";
        let response = self
            .client
            .get(format!("{}{}", self.base_url, path))
            .send()
            .await?;
        match response.status() {
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED => {
                Ok(ProbeAnswer::NotServed)
            }
            status if status.is_success() => Ok(ProbeAnswer::Ready),
            status => Ok(self.status_seen(path, status)),
        }
    }
}

/// Up to five of the model ids a backend listed, for a start failure.
fn ids_listed(ids: &[&str]) -> String {
    if ids.is_empty() {
        return "it lists none".to_string();
    }
    let shown: Vec<String> = ids.iter().take(5).map(|id| format!("{id:?}")).collect();
    match ids.len().saturating_sub(5) {
        0 => format!("it lists {}", shown.join(", ")),
        more => format!("it lists {} and {more} more", shown.join(", ")),
    }
}

/// The relay request id as the backend's `X-Request-Id`, so a supplier can
/// find a Teale request in the backend's own log (vLLM names the completion
/// `chatcmpl-<id>`). The id comes from a relay peer: only 1 to 128
/// characters of `A-Z a-z 0-9 . _ -` are passed on; anything else is None.
pub fn backend_request_id(request_id: &str) -> Option<&str> {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    (!request_id.is_empty() && request_id.len() <= 128 && request_id.chars().all(plain))
        .then_some(request_id)
}

fn backend_client(headers: reqwest::header::HeaderMap) -> reqwest::Client {
    reqwest::Client::builder()
        // Total request budget, prefill + generation (see
        // STREAM_BUDGET_SECONDS for the current value and why).
        .timeout(std::time::Duration::from_secs(STREAM_BUDGET_SECONDS))
        .default_headers(headers)
        .build()
        .expect("reqwest client build failed")
}

fn ollama_ps_model_ids(payload: &Value) -> Vec<&str> {
    payload
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| payload.as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|model| {
            model
                .get("model")
                .or_else(|| model.get("name"))
                .and_then(Value::as_str)
        })
        .collect()
}

fn model_id_in_ollama_ps(payload: &Value, expected_model_id: &str) -> bool {
    ollama_ps_model_ids(payload).contains(&expected_model_id)
}

fn openai_model_ids(payload: &Value) -> Vec<&str> {
    payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|model| model.get("id").and_then(Value::as_str))
        .collect()
}

fn model_id_in_openai_models(payload: &Value, expected_model_ids: &[&str]) -> bool {
    openai_model_ids(payload)
        .iter()
        .any(|model_id| expected_model_ids.contains(model_id))
}

/// Give backend children their own process group on Windows. NSSM stops the
/// service by sending Ctrl+C to its console; a child in the node's group
/// would die on that same event before the node's graceful drain finished.
/// A new process group has Ctrl+C disabled, so the child keeps serving until
/// the node shuts it down after the drain.
#[cfg_attr(not(windows), allow(unused_variables))]
fn isolate_from_console_ctrl(cmd: &mut Command) {
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
}

/// Build the `Command` for llama-server (does not spawn).
pub fn build_llama_command(config: &LlamaConfig) -> anyhow::Result<Command> {
    if config.context_size > 4096 && is_mobile_environment() {
        tracing::warn!(
            "Context size {} may cause memory pressure on mobile. Consider 2048-4096 for Android devices.",
            config.context_size
        );
    }

    let mut cmd = Command::new(&config.binary);
    cmd.arg("--model")
        .arg(&config.model)
        .arg("--port")
        .arg(config.port.to_string())
        .arg("--n-gpu-layers")
        .arg(config.gpu_layers.to_string())
        .arg("--ctx-size")
        .arg(config.context_size.to_string())
        .arg("--host")
        .arg("127.0.0.1");

    for arg in &config.extra_args {
        cmd.arg(arg);
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    isolate_from_console_ctrl(&mut cmd);
    Ok(cmd)
}

/// Spawn llama-server once; intended for direct use (tests). Prefer
/// `Supervisor::spawn` in production for restart-on-crash.
pub fn spawn_llama_server(config: &LlamaConfig) -> anyhow::Result<Child> {
    info!(
        "Starting llama-server: binary={}, model={}, port={}, gpu_layers={}",
        config.binary, config.model, config.port, config.gpu_layers
    );
    let mut cmd = build_llama_command(config)?;
    let mut child = cmd.spawn().map_err(|e| {
        anyhow::anyhow!("Failed to spawn llama-server at '{}': {}", config.binary, e)
    })?;

    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let reader = BufReader::new(stderr);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                info!("[llama-server] {}", line);
            }
        });
    }

    Ok(child)
}

/// Build the `Command` for ds4-server (does not spawn).
pub fn build_ds4_command(config: &Ds4Config) -> anyhow::Result<Command> {
    let mut cmd = Command::new(&config.binary);
    cmd.arg("--model")
        .arg(&config.model)
        .arg("--port")
        .arg(config.port.to_string())
        .arg("--ctx")
        .arg(config.context_size.to_string())
        .arg("--host")
        .arg("127.0.0.1");

    if let Some(threads) = config.threads {
        cmd.arg("--threads").arg(threads.to_string());
    }
    if let Some(dir) = config.kv_disk_dir.as_ref().filter(|s| !s.trim().is_empty()) {
        cmd.arg("--kv-disk-dir").arg(dir);
    }
    if let Some(space_mb) = config.kv_disk_space_mb {
        cmd.arg("--kv-disk-space-mb").arg(space_mb.to_string());
    }
    for arg in &config.extra_args {
        cmd.arg(arg);
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    isolate_from_console_ctrl(&mut cmd);
    Ok(cmd)
}

pub fn build_mnn_command(config: &MnnConfig) -> anyhow::Result<Command> {
    if config.context_size > 4096 && is_mobile_environment() {
        tracing::warn!(
            "Context size {} may cause memory pressure on mobile. Consider 1024-2048 for MNN on Android devices.",
            config.context_size
        );
    }

    let mut cmd = Command::new(&config.binary);
    cmd.arg("--model_dir")
        .arg(&config.model_dir)
        .arg("--port")
        .arg(config.port.to_string())
        .arg("--max_length")
        .arg(config.context_size.to_string());

    if let Some(ref backend_type) = config.backend_type {
        cmd.arg("--backend_type").arg(backend_type);
    }

    for arg in &config.extra_args {
        cmd.arg(arg);
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    isolate_from_console_ctrl(&mut cmd);
    Ok(cmd)
}

pub fn spawn_mnn_server(config: &MnnConfig) -> anyhow::Result<Child> {
    info!(
        "Starting mnn_llm: binary={}, model_dir={}, port={}",
        config.binary, config.model_dir, config.port
    );
    let mut cmd = build_mnn_command(config)?;
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("Failed to spawn mnn_llm at '{}': {}", config.binary, e))?;

    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let reader = BufReader::new(stderr);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                info!("[mnn_llm] {}", line);
            }
        });
    }

    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::{model_id_in_ollama_ps, model_id_in_openai_models, InferenceProxy};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn loaded_models_require_ready_backend() {
        let proxy = InferenceProxy::new(11436, "moonshotai/kimi-k2.6", "unsloth/Kimi-K2.6");
        assert!(proxy.loaded_models().is_empty());

        proxy.mark_ready_for_tests(true);
        assert_eq!(
            proxy.loaded_models(),
            vec!["moonshotai/kimi-k2.6".to_string()]
        );
        assert!(proxy.is_ready());
    }

    #[test]
    fn ollama_ps_probe_requires_expected_backend_model() {
        let payload = serde_json::json!({
            "models": [
                { "model": "unsloth/Kimi-K2.6" },
                { "model": "other/model" }
            ]
        });
        assert!(model_id_in_ollama_ps(&payload, "unsloth/Kimi-K2.6"));
        assert!(!model_id_in_ollama_ps(&payload, "moonshotai/kimi-k2.6"));
    }

    #[test]
    fn openai_models_probe_matches_backend_or_advertised_model() {
        let payload = serde_json::json!({
            "data": [
                { "id": "moonshotai/kimi-k2.6" },
                { "id": "qwen/qwen3.6-35b-a3b" }
            ]
        });
        assert!(model_id_in_openai_models(
            &payload,
            &["unsloth/Kimi-K2.6", "moonshotai/kimi-k2.6"]
        ));
        assert!(!model_id_in_openai_models(&payload, &["unsloth/Kimi-K2.6"]));
    }

    #[tokio::test]
    async fn refresh_ready_recovers_from_models_probe() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = [0u8; 1024];
                let read = stream.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]);
                let response = if request.starts_with("GET /ollama/api/ps ") {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
                } else if request.starts_with("GET /v1/models ") {
                    let body = serde_json::json!({
                        "data": [{ "id": "moonshotai/kimi-k2.6" }]
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_string()
                };
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let proxy = InferenceProxy::new(port, "moonshotai/kimi-k2.6", "moonshotai/kimi-k2.6");
        assert!(!proxy.is_ready());
        assert!(proxy.refresh_ready().await);
        assert!(proxy.is_ready());
        assert_eq!(
            proxy.loaded_models(),
            vec!["moonshotai/kimi-k2.6".to_string()]
        );
    }
}

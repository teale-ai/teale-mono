use serde::Deserialize;

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub relay: RelayConfig,
    /// Employee-machine throttling (Windows only today).
    #[serde(default)]
    pub power: PowerConfig,
    /// Inference backend: "llama" (default), "mnn", "litert", or "ds4"
    #[serde(default = "default_backend")]
    pub backend: String,
    pub llama: Option<LlamaConfig>,
    pub mnn: Option<MnnConfig>,
    pub litert: Option<LiteRtConfig>,
    pub ds4: Option<Ds4Config>,
    #[serde(default)]
    pub control: ControlConfig,
    pub node: NodeConfig,
    /// Private Inference Network membership (optional).
    #[serde(default)]
    pub pin: PinConfig,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct PinConfig {
    /// `false` starts no PIN runtime at all: no UDP data-plane listener, no
    /// STUN endpoint discovery, no PIN control-plane sync. Unset (or `true`)
    /// starts it as before.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Preseeded join code for mass IT deployment: on startup, if this
    /// device is not yet a member of any network, it auto-submits a join
    /// request with this code and waits for admin approval.
    #[serde(default)]
    pub join_code: Option<String>,
    /// Pinned gateway Ed25519 pubkey (hex) for netmap verification.
    /// When omitted the key is pinned on first use (TOFU) and persisted.
    #[serde(default)]
    pub gateway_pubkey: Option<String>,
    /// Data directory override for netmap cache / usage queue.
    #[serde(default)]
    pub data_dir: Option<String>,
    /// UDP port for the PIN data plane. 0 = ephemeral.
    #[serde(default)]
    pub port: u16,
    /// Offer this device as an exit node for every PIN it is an active
    /// member of: fellow members may route SOCKS5-over-Noise byte streams
    /// out through this machine. Device-sovereign, default off. Bytes are
    /// metered per consumer for exit-bandwidth settlement (#171).
    #[serde(default)]
    pub offer_exit: bool,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RelayConfig {
    #[serde(default = "default_relay_url")]
    pub url: String,
    /// Node ids (64 hex characters each, any case) whose relay traffic
    /// this node takes. When set, a session open or a cluster message from
    /// any other sender is dropped unanswered. Unset: every sender is
    /// served, as before.
    #[serde(default)]
    pub allowed_senders: Option<Vec<String>>,
    /// Take a session open only when it is signed by its sender (a node
    /// id is the sender's ed25519 public key): a fresh timestamp, a valid
    /// signature, a session id not seen before. Relay data then counts only
    /// on such a session, from the sender that opened it. Needs
    /// `allowed_senders`. Default false.
    #[serde(default)]
    pub require_signed_open: bool,
}

#[derive(Debug, Deserialize, Clone)]
pub struct LlamaConfig {
    pub binary: String,
    /// Path to the GGUF file on disk. Used as the `--model` arg to
    /// llama-server; NEVER advertised to the relay as a model id.
    pub model: String,
    /// Model id to send to the local HTTP backend. Defaults to the
    /// advertised `model_id`, but exo clusters often need a different
    /// local slug than the canonical gateway catalog id.
    #[serde(default)]
    pub backend_model_id: Option<String>,
    /// Canonical model id advertised to the relay (and via it to the
    /// OpenRouter gateway). Must match an entry in
    /// `gateway/models.yaml` — e.g. `"meta-llama/llama-3.1-8b-instruct"`.
    /// Falls back to the GGUF filename stem when omitted, which will
    /// NOT match the gateway catalog and should only be used for dev.
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default = "default_gpu_layers")]
    pub gpu_layers: i32,
    #[serde(default = "default_context_size")]
    pub context_size: u32,
    #[serde(default = "default_llama_port")]
    pub port: u16,
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// API key of a backend that requires one (an already running vLLM
    /// started with `--api-key`): sent as `Authorization: Bearer <key>` on
    /// every request to it. Unset: no header.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Prometheus page of a backend other clients share (vLLM:
    /// `http://127.0.0.1:8000/metrics`). When set, the node reads it just
    /// before it passes a request on and answers queue-full at once while
    /// `busy_waiting_metric` is above zero. Unset: no check, no request.
    #[serde(default)]
    pub busy_metrics_url: Option<String>,
    /// Gauge of waiting requests on that page, summed over its label sets.
    /// Unset: `vllm:num_requests_waiting`.
    #[serde(default)]
    pub busy_waiting_metric: Option<String>,
}

impl LlamaConfig {
    /// Resolve the id to advertise. Prefer the explicit `model_id`;
    /// fall back to the GGUF filename stem with a runtime warning.
    pub fn resolved_model_id(&self) -> String {
        if let Some(id) = self.model_id.as_ref().filter(|s| !s.trim().is_empty()) {
            return id.clone();
        }
        let stem = std::path::Path::new(&self.model)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| self.model.clone());
        tracing::warn!(
            "[llama] model_id not set in config — falling back to GGUF stem '{}'. \
            This will NOT match the OpenRouter gateway catalog; set model_id explicitly.",
            stem
        );
        stem
    }

    pub fn resolved_backend_model_id(&self) -> String {
        self.backend_model_id
            .as_ref()
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| self.resolved_model_id())
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct Ds4Config {
    pub binary: String,
    /// Path to the DS4-specific DeepSeek V4 Flash GGUF. This is passed to
    /// ds4-server as --model and is never advertised as the gateway model id.
    pub model: String,
    /// Canonical model id advertised to the relay and gateway.
    #[serde(default)]
    pub model_id: Option<String>,
    /// Model id sent to ds4-server. ds4-server exposes deepseek-v4-flash
    /// locally even when Teale advertises a canonical gateway id.
    #[serde(default)]
    pub backend_model_id: Option<String>,
    #[serde(default = "default_ds4_context_size")]
    pub context_size: u32,
    #[serde(default = "default_ds4_port")]
    pub port: u16,
    #[serde(default)]
    pub kv_disk_dir: Option<String>,
    #[serde(default)]
    pub kv_disk_space_mb: Option<u32>,
    #[serde(default)]
    pub threads: Option<u32>,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

impl Ds4Config {
    pub fn resolved_model_id(&self) -> String {
        self.model_id
            .as_ref()
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| "deepseek-ai/deepseek-v4-flash".to_string())
    }

    pub fn resolved_backend_model_id(&self) -> String {
        self.backend_model_id
            .as_ref()
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| "deepseek-v4-flash".to_string())
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct ControlConfig {
    #[serde(default = "default_control_port")]
    pub port: u16,
    #[serde(default = "default_registry_path")]
    pub registry_path: String,
    // Legacy Supabase sign-in settings. Supabase was decommissioned; the
    // companion signs in with the gateway email code. Still parsed so older
    // teale-node.toml files load, but ignored.
    #[serde(default)]
    #[allow(dead_code)]
    pub supabase_url: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub supabase_anon_key: String,
    #[serde(default = "default_supabase_redirect_url")]
    #[allow(dead_code)]
    pub supabase_redirect_url: String,
}

impl Default for ControlConfig {
    fn default() -> Self {
        Self {
            port: default_control_port(),
            registry_path: default_registry_path(),
            supabase_url: String::new(),
            supabase_anon_key: String::new(),
            supabase_redirect_url: default_supabase_redirect_url(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct MnnConfig {
    pub binary: String,
    pub model_dir: String,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub backend_type: Option<String>,
    #[serde(default = "default_mnn_context_size")]
    pub context_size: u32,
    #[serde(default = "default_mnn_port")]
    pub port: u16,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct LiteRtConfig {
    #[serde(default)]
    pub binary: Option<String>,
    pub model: String,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub backend_type: Option<String>,
    #[serde(default = "default_litert_context_size")]
    pub context_size: u32,
    #[serde(default)]
    pub cache_dir: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct NodeConfig {
    pub display_name: String,
    #[serde(default)]
    pub gpu_backend: Option<String>,
    #[serde(default)]
    pub gpu_vram_gb: Option<f64>,
    /// Max concurrent inference requests the node accepts.
    /// Defaults: 2 for mini/Pro, 4 for Max/Ultra — tune per deployment.
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent_requests: u32,
    /// Max DIN requests allowed to queue for a serving slot before new
    /// ones fail fast (default 2). Co-residency (#309) makes transient
    /// saturation structural; a queued request holds no slot and no
    /// backend connection while it waits.
    #[serde(default = "default_din_queue_depth")]
    pub din_queue_depth: u32,
    /// Max seconds a queued DIN request waits for a slot (default 600,
    /// about two heavy turns).
    #[serde(default = "default_din_queue_timeout_secs")]
    pub din_queue_timeout_secs: u64,
    /// Advertised but not loaded-at-boot models. Ultra-only; gateway can issue
    /// `loadModel` to swap to any of these. Leave empty on non-Ultra nodes.
    #[serde(default)]
    pub swappable_models: Vec<String>,
    /// Graceful shutdown budget in seconds. SIGTERM handler waits up to this
    /// long for in-flight requests to complete before killing subprocesses.
    #[serde(default = "default_shutdown_timeout")]
    pub shutdown_timeout_seconds: u64,
    /// Heartbeat emission interval in seconds (default 10).
    #[serde(default = "default_heartbeat_interval")]
    pub heartbeat_interval_seconds: u64,
}

fn default_backend() -> String {
    "llama".to_string()
}
fn default_control_port() -> u16 {
    11437
}
fn default_registry_path() -> String {
    "config/model-registry.json".to_string()
}
fn default_supabase_redirect_url() -> String {
    "teale://auth/callback".to_string()
}
fn default_relay_url() -> String {
    "wss://relay.teale.com/ws".to_string()
}
fn default_gpu_layers() -> i32 {
    999
}
fn default_context_size() -> u32 {
    8192
}
fn default_mnn_context_size() -> u32 {
    2048
}
fn default_ds4_context_size() -> u32 {
    100000
}
fn default_llama_port() -> u16 {
    11436
}
fn default_mnn_port() -> u16 {
    // Not 11437 (control API) or 11438 (ds4), 11439 (privacy-filter helper)
    // or 11441 (desktop tray IPC).
    11440
}
fn default_ds4_port() -> u16 {
    11438
}
fn default_litert_context_size() -> u32 {
    4096
}
fn default_max_concurrent() -> u32 {
    2
}
fn default_din_queue_depth() -> u32 {
    2
}
fn default_din_queue_timeout_secs() -> u64 {
    600
}
fn default_shutdown_timeout() -> u64 {
    30
}
fn default_heartbeat_interval() -> u64 {
    10
}

impl Config {
    pub fn load(path: &str) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("Failed to read config file '{}': {}", path, e))?;
        let config: Config = toml::from_str(&content)?;

        match config.backend.as_str() {
            "llama" => {
                if config.llama.is_none() {
                    anyhow::bail!("[llama] config section is required when backend = \"llama\"");
                }
            }
            "mnn" => {
                if config.mnn.is_none() {
                    anyhow::bail!("[mnn] config section is required when backend = \"mnn\"");
                }
            }
            "litert" => {
                if config.litert.is_none() {
                    anyhow::bail!("[litert] config section is required when backend = \"litert\"");
                }
            }
            "ds4" => {
                if config.ds4.is_none() {
                    anyhow::bail!("[ds4] config section is required when backend = \"ds4\"");
                }
            }
            other => {
                anyhow::bail!(
                    "Unknown backend '{}'. Supported: \"llama\", \"mnn\", \"litert\", \"ds4\"",
                    other
                );
            }
        }
        crate::relay_gate::SenderPolicy::from_config(&config.relay)?;

        Ok(config)
    }
}

/// Employee-machine supply throttling. Windows-only today: a poller in
/// `power_win` reads these knobs and drives `NodeRuntimeState.throttle_level`
/// (0 = paused, 100 = full), which the gateway scheduler already multiplies
/// into routing scores - a throttled node simply stops being picked.
#[derive(Debug, Deserialize, Clone)]
pub struct PowerConfig {
    /// Pause supply while average CPU usage over the window exceeds the
    /// threshold. Default on: supply must never degrade the host machine.
    #[serde(default = "default_pause_on_cpu_busy")]
    pub pause_on_cpu_busy: bool,
    #[serde(default = "default_cpu_busy_threshold_pct")]
    pub cpu_busy_threshold_pct: u32,
    #[serde(default = "default_cpu_busy_window_secs")]
    pub cpu_busy_window_secs: u64,
    /// When true, supply only while the user is idle (no keyboard/mouse
    /// input for `idle_after_secs`). Off by default; CPU-busy gating is
    /// the baseline protection.
    #[serde(default)]
    pub idle_only: bool,
    #[serde(default = "default_idle_after_secs")]
    pub idle_after_secs: u64,
}

fn default_pause_on_cpu_busy() -> bool {
    true
}
fn default_cpu_busy_threshold_pct() -> u32 {
    70
}
fn default_cpu_busy_window_secs() -> u64 {
    180
}
fn default_idle_after_secs() -> u64 {
    300
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            pause_on_cpu_busy: default_pause_on_cpu_busy(),
            cpu_busy_threshold_pct: default_cpu_busy_threshold_pct(),
            cpu_busy_window_secs: default_cpu_busy_window_secs(),
            idle_only: false,
            idle_after_secs: default_idle_after_secs(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_supabase_control_fields_still_parse() {
        let toml = r#"
            [relay]
            url = "wss://relay.teale.com/ws"

            [llama]
            binary = "llama-server"
            model = ""

            [control]
            port = 11437
            supabase_url = "https://example.supabase.co"
            supabase_anon_key = "anon"
            supabase_redirect_url = "teale://auth/callback"

            [node]
            display_name = "test"
        "#;
        let config: Config = toml::from_str(toml).expect("legacy config parses");
        assert_eq!(config.control.port, 11437);
    }

    #[test]
    fn default_ports_do_not_collide() {
        let ports = [
            default_llama_port(),
            default_control_port(),
            default_ds4_port(),
            default_mnn_port(),
            11439, // privacy-filter helper
            11441, // desktop tray IPC
        ];
        for (i, a) in ports.iter().enumerate() {
            for b in &ports[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }
}

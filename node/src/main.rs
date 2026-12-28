// TODO(cleanup): pre-existing dead-code, too-many-arguments, and
// collapsible-match violations that accumulated during teale-mono
// consolidation. Suppressed crate-wide so CI
// (`cargo clippy --all-targets -- -D warnings`) can pass. Removing the
// dead_code allow still surfaces ~20 unused items (mostly pin/, cluster.rs,
// inference.rs helpers); clean those up in a focused follow-up.
#![allow(dead_code)]
#![allow(clippy::too_many_arguments)]
#![allow(clippy::collapsible_match)]

mod account_session;
mod backend;
mod busy_check;
mod cluster;
mod config;
mod gateway_wallet;
mod hardware;
mod identity;
mod inference;
mod litert;
mod model_registry;
mod pin;
#[cfg(windows)]
mod power_win;
mod privacy_filter;
mod relay;
mod relay_gate;
mod secure_file;
mod status_server;
mod supervisor;
mod swap;
mod windows_model_catalog;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use serde_json::Value;
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;
use tracing::{error, info, warn};

use teale_protocol::IncomingRelayMessage;

use crate::account_session::AccountSessionStore;
use crate::backend::Backend;
use crate::cluster::NodeRuntimeState;
use crate::config::Config;
use crate::hardware::{build_capabilities, detect_hardware};
use crate::identity::NodeIdentity;
use crate::inference::{build_ds4_command, build_llama_command, build_mnn_command, InferenceProxy};
use crate::model_registry::RegistryStore;
use crate::relay::RelayClient;
use crate::supervisor::Supervisor;
use crate::swap::{ModelSlot, SwapManager};
use crate::windows_model_catalog::{context_for_model, model_by_id};

/// Relay reconnect backoff: exponential with jitter so a fleet that lost the
/// relay at the same moment does not reconnect in lock-step, and never
/// shorter than a server-provided `Retry-After`.
#[derive(Debug)]
struct ReconnectBackoff {
    failures: u32,
}

impl ReconnectBackoff {
    const BASE: Duration = Duration::from_secs(2);
    const MAX: Duration = Duration::from_secs(120);
    /// A session that stayed up this long was healthy; start over from BASE.
    const HEALTHY_SESSION: Duration = Duration::from_secs(60);

    fn new() -> Self {
        Self { failures: 0 }
    }

    fn reset(&mut self) {
        self.failures = 0;
    }

    /// Delay before the next attempt; `jitter` is uniform in [0, 1). The
    /// result lies in [cap/2, cap) where cap = min(BASE * 2^failures, MAX).
    fn next_delay(&mut self, retry_after: Option<Duration>, jitter: f64) -> Duration {
        let cap = Self::BASE
            .saturating_mul(1u32 << self.failures.min(6))
            .min(Self::MAX);
        self.failures = self.failures.saturating_add(1);
        let delay = cap.mul_f64(0.5 + 0.5 * jitter.clamp(0.0, 1.0));
        match retry_after {
            Some(server_wait) => delay.max(server_wait),
            None => delay,
        }
    }
}

#[derive(Debug)]
struct RelayBackoffState {
    register_backoff_until: Option<Instant>,
    discover_backoff_until: Option<Instant>,
    last_discover_at: Option<Instant>,
    min_discover_interval: Duration,
}

impl RelayBackoffState {
    fn new() -> Self {
        Self {
            register_backoff_until: None,
            discover_backoff_until: None,
            last_discover_at: None,
            min_discover_interval: Duration::from_secs(300),
        }
    }

    fn note_rate_limit(&mut self, message: &str, retry_after_seconds: Option<u64>) {
        let retry_after = Duration::from_secs(retry_after_seconds.unwrap_or(15).max(5));
        let until = Instant::now() + retry_after;
        let lower = message.to_ascii_lowercase();

        if lower.contains("register") {
            self.register_backoff_until = Some(until);
        } else if lower.contains("discover") {
            self.discover_backoff_until = Some(until);
        } else {
            self.register_backoff_until = Some(until);
            self.discover_backoff_until = Some(until);
        }
    }

    fn can_register(&self) -> bool {
        self.register_backoff_until
            .map(|until| Instant::now() >= until)
            .unwrap_or(true)
    }

    fn can_discover(&self) -> bool {
        let now = Instant::now();
        if self
            .discover_backoff_until
            .map(|until| now < until)
            .unwrap_or(false)
        {
            return false;
        }
        self.last_discover_at
            .map(|last| now.duration_since(last) >= self.min_discover_interval)
            .unwrap_or(true)
    }

    fn mark_discover_sent(&mut self) {
        self.last_discover_at = Some(Instant::now());
    }
}

#[derive(Parser)]
#[command(
    name = "teale-node",
    about = "Cross-platform TealeNet supply node agent"
)]
struct Args {
    /// Path to config file (TOML)
    #[arg(short, long, default_value = "teale-node.toml")]
    config: String,

    /// Skip launching inference backend (connect to existing instance)
    #[arg(long, alias = "no-llama")]
    no_backend: bool,

    /// Override display name
    #[arg(long)]
    name: Option<String>,

    /// Machine-readable output for subcommands
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Manage Private Inference Networks (join, approve, devices, models…)
    #[command(subcommand)]
    Pin(pin::cli::PinCommand),
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();
    let mut config = Config::load(&args.config)?;

    // Subcommands talk to an already-running node's local API and exit.
    if let Some(Command::Pin(command)) = args.command {
        return pin::cli::run(command, config.control.port, args.json).await;
    }

    info!("teale-node v{}", env!("CARGO_PKG_VERSION"));

    let identity = Arc::new(NodeIdentity::load_or_create()?);
    info!("Node ID: {}", identity.node_id());

    let hw = detect_hardware(&config.node);
    info!(
        "Hardware: {} ({}) — {:.1} GB RAM, tier {}",
        hw.chip_name, hw.chip_family, hw.total_ram_gb, hw.tier
    );

    let registry_store = RegistryStore::new(&config.control.registry_path);
    let model_dir = infer_model_dir(&config);
    let registry = registry_store.load_or_init_with_legacy(
        config.llama.as_ref().map(|l| l.model.as_str()),
        config.llama.as_ref().and_then(|l| l.model_id.as_deref()),
        &model_dir,
    )?;

    if let Some(active_model_id) = registry.active_model_id.as_ref() {
        if let Some(path) = registry
            .models
            .get(active_model_id)
            .and_then(|record| record.downloaded_file_path.as_deref())
            .filter(|path| !path.trim().is_empty())
            .filter(|path| std::path::Path::new(path).exists())
        {
            if let Some(llama) = config.llama.as_mut() {
                llama.model = path.to_string();
                llama.model_id = Some(active_model_id.clone());
            }
        }
    }

    if let Some(llama) = config.llama.as_mut() {
        if matches!(hw.gpu_backend.as_deref(), Some("cpu")) {
            llama.gpu_layers = 0;
        }
        if let Some(active_model_id) = registry.active_model_id.as_ref() {
            if let Some(model) = model_by_id(active_model_id) {
                llama.context_size =
                    context_for_model(&model, hw.total_ram_gb, hw.gpu_backend.as_deref());
            }
        }
    }

    let initial_on_ac = initial_on_ac_power();
    let state = Arc::new(
        NodeRuntimeState::new(config.node.max_concurrent_requests)
            .with_power_gating(cfg!(windows), initial_on_ac)
            .with_din_queue(
                config.node.din_queue_depth,
                config.node.din_queue_timeout_secs,
            ),
    );
    info!(
        "Runtime: max_concurrent={}, din_queue(depth={}, timeout={}s), heartbeat_every={}s, shutdown_timeout={}s",
        config.node.max_concurrent_requests,
        config.node.din_queue_depth,
        config.node.din_queue_timeout_secs,
        config.node.heartbeat_interval_seconds,
        config.node.shutdown_timeout_seconds
    );

    // Start inference backend (supervised — restarts on crash).
    let (backend, model_id, supervisor_opt) = start_backend(&config, &args).await?;
    let initial_context_size = if model_id.is_empty() {
        None
    } else {
        match config.backend.as_str() {
            "litert" => config.litert.as_ref().map(|c| c.context_size),
            "mnn" => config.mnn.as_ref().map(|c| c.context_size),
            "ds4" => config.ds4.as_ref().map(|c| c.context_size),
            _ => config.llama.as_ref().map(|c| c.context_size),
        }
    };

    // Build the SwapManager: owns the current backend + supervisor and can
    // swap to any of `config.node.swappable_models` on `loadModel` requests.
    // For non-Ultra nodes this is still constructed but with an empty
    // whitelist — `loadModel` then always returns NotInWhitelist cleanly.
    let llama_base = config.llama.clone().unwrap_or_else(default_llama_stub);
    let swap_slots: Vec<ModelSlot> = config
        .node
        .swappable_models
        .iter()
        .map(|e| ModelSlot::parse(e))
        .collect();
    let swap_model_ids: Vec<String> = swap_slots.iter().map(|s| s.model_id.clone()).collect();
    let swap_manager = SwapManager::new(
        backend,
        supervisor_opt,
        model_id.clone(),
        initial_context_size,
        llama_base,
        swap_slots,
        state.clone(),
    );
    info!(
        "SwapManager ready (loaded={}, swappable={})",
        model_id,
        swap_model_ids.len()
    );

    // Laptop-contributor power state. Only Windows participates today —
    // Mac app uses its own lid-close UX, Android supply is phone-only.
    // `None` means "don't gate on battery" (desktops, Mac Studios, Swift).
    #[cfg(windows)]
    let ac_state = {
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(initial_on_ac));
        power_win::spawn_ac_poller(flag.clone());
        if !initial_on_ac {
            warn!("Starting on battery power — supply will remain paused until AC restored");
        }
        Some(flag)
    };
    #[cfg(not(windows))]
    let ac_state: Option<Arc<std::sync::atomic::AtomicBool>> = None;

    // Employee-machine throttling (#167): CPU-pressure and (optionally)
    // user-idle gating. Windows only; on other platforms the throttle stays
    // at the NodeRuntimeState default of 100 (full supply).
    #[cfg(windows)]
    let throttle_state = {
        let flag = Arc::new(std::sync::atomic::AtomicU32::new(100));
        let p = &config.power;
        power_win::spawn_throttle_poller(
            power_win::ThrottleConfig {
                pause_on_cpu_busy: p.pause_on_cpu_busy,
                cpu_busy_threshold_pct: p.cpu_busy_threshold_pct,
                cpu_busy_window_secs: p.cpu_busy_window_secs,
                idle_only: p.idle_only,
                idle_after_secs: p.idle_after_secs,
            },
            flag.clone(),
        );
        Some(flag)
    };
    #[cfg(not(windows))]
    let throttle_state: Option<Arc<std::sync::atomic::AtomicU32>> = None;

    let loaded_models = swap_manager_loaded_models_from_registry(&registry, &config);
    let effective_context = initial_context_size;
    let capabilities = build_capabilities(
        hw,
        loaded_models.first().map(String::as_str),
        config.node.max_concurrent_requests,
        swap_model_ids,
        effective_context,
        Some(initial_on_ac),
    );

    // Localhost status endpoint for the desktop companion shells. It stays
    // loopback-only so it remains inert on any non-loopback-listening
    // deployments.
    let tray_status = Arc::new(status_server::StatusState::new(
        config.node.display_name.clone(),
        capabilities.hardware.clone(),
        model_dir,
        registry_store,
        registry,
        swap_manager.clone(),
        config.llama.clone(),
        AccountSessionStore::in_data_dir(&crate::identity::data_dir()),
        config.relay.url.clone(),
        state.clone(),
    ));
    if !loaded_models.is_empty() {
        tray_status.mark_supplying_now();
    }
    tray_status.clear_starting().await;
    status_server::spawn(tray_status.clone(), config.control.port);
    // Private Inference Network runtime: membership sync, encrypted data
    // plane, PIN-first admission, model-policy reconciliation.
    match pin::runtime::spawn_pin_runtime(
        &config,
        identity.clone(),
        state.clone(),
        swap_manager.clone(),
        tray_status.clone(),
    )
    .await
    {
        Ok(Some(runtime)) => {
            info!(
                "PIN runtime up (udp port {}, wg pubkey {})",
                runtime.transport_port,
                runtime.identity.wg_pubkey_hex()
            );
        }
        Ok(None) => {}
        Err(err) => warn!("PIN runtime disabled: {err:#}"),
    }

    if let Err(err) = gateway_wallet::spawn(
        tray_status.clone(),
        identity.clone(),
        config.relay.url.clone(),
    ) {
        warn!("wallet sync disabled: {err:#}");
        tray_status
            .set_gateway_wallet_error(format!("wallet sync disabled: {err:#}"))
            .await;
    }

    if ac_state.is_some() || throttle_state.is_some() {
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                if let Some(ac) = &ac_state {
                    state
                        .on_ac_power
                        .store(ac.load(Ordering::SeqCst), Ordering::SeqCst);
                }
                if let Some(th) = &throttle_state {
                    state
                        .throttle_level
                        .store(th.load(Ordering::SeqCst), Ordering::SeqCst);
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
    }

    let device_info = build_device_info(&config, identity.as_ref(), &capabilities);

    let display_name = args
        .name
        .unwrap_or_else(|| config.node.display_name.clone());

    // Signal handling — set state.shutting_down on SIGINT/SIGTERM.
    let shutdown_signal = Arc::new(Notify::new());
    install_signal_handlers(state.clone(), shutdown_signal.clone());

    // Reconnect loop
    let mut reconnect = ReconnectBackoff::new();
    loop {
        if state.shutting_down.load(Ordering::Relaxed) {
            break;
        }

        let session_started = Instant::now();
        let session_result = run_relay_session(
            &config,
            identity.as_ref(),
            &display_name,
            &capabilities,
            &swap_manager,
            &state,
            &device_info,
            tray_status.clone(),
            shutdown_signal.clone(),
        )
        .await;

        if state.shutting_down.load(Ordering::Relaxed) {
            info!("Shutdown requested — not reconnecting");
            break;
        }

        match session_result {
            Ok(()) => {
                info!("Relay session ended cleanly");
                break;
            }
            Err(e) => {
                if session_started.elapsed() >= ReconnectBackoff::HEALTHY_SESSION {
                    reconnect.reset();
                }
                let retry_after = e
                    .downcast_ref::<relay::RelayConnectError>()
                    .and_then(|err| err.retry_after);
                let delay = reconnect.next_delay(retry_after, rand::random::<f64>());
                error!(
                    "Relay session error: {}. Reconnecting in {:.1}s...",
                    e,
                    delay.as_secs_f64()
                );
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = shutdown_signal.notified() => {
                        info!("Shutdown requested during backoff");
                        break;
                    }
                }
            }
        }
    }

    // Graceful shutdown: drain in-flight requests up to `shutdown_timeout_seconds`.
    drain_in_flight(&state, config.node.shutdown_timeout_seconds).await;

    // Kill the current subprocess cleanly via the swap manager.
    info!("shutting down swap manager");
    swap_manager.shutdown().await;

    info!("teale-node exited cleanly");
    Ok(())
}

fn default_llama_stub() -> config::LlamaConfig {
    // Used only as a template when non-llama backends are active, so that
    // SwapManager still constructs. It won't ever be used to spawn because
    // the whitelist is empty for non-llama backends.
    config::LlamaConfig {
        binary: "llama-server".to_string(),
        model: "".to_string(),
        backend_model_id: None,
        model_id: None,
        gpu_layers: 999,
        context_size: 4096,
        port: 11436,
        extra_args: vec![],
        api_key: None,
        busy_metrics_url: None,
        busy_waiting_metric: None,
    }
}

async fn start_backend(
    config: &Config,
    args: &Args,
) -> anyhow::Result<(Backend, String, Option<Supervisor>)> {
    match config.backend.as_str() {
        "litert" => {
            let litert_config = config.litert.as_ref().unwrap();
            let engine = litert::LiteRtEngine::new(litert_config)?;
            let model_id = engine
                .loaded_models()
                .into_iter()
                .next()
                .unwrap_or_default();
            Ok((Backend::LiteRt(engine), model_id, None))
        }

        backend_name => {
            let (port, model_id, backend_model_id, api_key, busy_check) = match backend_name {
                "mnn" => {
                    let mnn = config.mnn.as_ref().unwrap();
                    let mid = mnn.model_id.clone().unwrap_or_else(|| {
                        std::path::Path::new(&mnn.model_dir)
                            .file_name()
                            .map(|f| f.to_string_lossy().to_string())
                            .unwrap_or_else(|| mnn.model_dir.clone())
                    });
                    (mnn.port, mid.clone(), mid, None, (None, None))
                }
                "ds4" => {
                    let ds4 = config.ds4.as_ref().unwrap();
                    if ds4.model.trim().is_empty() {
                        return Ok((Backend::Unavailable, String::new(), None));
                    }
                    (
                        ds4.port,
                        ds4.resolved_model_id(),
                        ds4.resolved_backend_model_id(),
                        None,
                        (None, None),
                    )
                }
                _ => {
                    let llama = config.llama.as_ref().unwrap();
                    if llama.model.trim().is_empty() {
                        return Ok((Backend::Unavailable, String::new(), None));
                    }
                    (
                        llama.port,
                        llama.resolved_model_id(),
                        llama.resolved_backend_model_id(),
                        llama.api_key.as_deref(),
                        (
                            llama.busy_metrics_url.as_deref(),
                            llama.busy_waiting_metric.as_deref(),
                        ),
                    )
                }
            };

            let (busy_metrics_url, busy_waiting_metric) = busy_check;
            let inference = InferenceProxy::new(port, &model_id, &backend_model_id)
                .with_api_key(api_key)?
                .with_busy_check(busy_metrics_url, busy_waiting_metric)?;

            let supervisor_opt = if args.no_backend {
                info!(
                    "--no-backend set, connecting to existing backend on port {}",
                    port
                );
                inference.wait_for_health(10).await?;
                None
            } else {
                let sup = match backend_name {
                    "mnn" => {
                        let mnn = config.mnn.as_ref().unwrap().clone();
                        Supervisor::spawn("mnn_llm", move || {
                            let mut cmd = build_mnn_command(&mnn)?;
                            let mut child = cmd
                                .spawn()
                                .map_err(|e| anyhow::anyhow!("spawn mnn_llm: {}", e))?;
                            attach_stderr_logger(&mut child, "mnn_llm");
                            Ok(child)
                        })
                    }
                    "ds4" => {
                        let ds4 = config.ds4.as_ref().unwrap().clone();
                        Supervisor::spawn("ds4-server", move || {
                            let mut cmd = build_ds4_command(&ds4)?;
                            let mut child = cmd
                                .spawn()
                                .map_err(|e| anyhow::anyhow!("spawn ds4-server: {}", e))?;
                            attach_stderr_logger(&mut child, "ds4-server");
                            Ok(child)
                        })
                    }
                    _ => {
                        let llama = config.llama.as_ref().unwrap().clone();
                        Supervisor::spawn("llama-server", move || {
                            let mut cmd = build_llama_command(&llama)?;
                            let mut child = cmd
                                .spawn()
                                .map_err(|e| anyhow::anyhow!("spawn llama-server: {}", e))?;
                            attach_stderr_logger(&mut child, "llama-server");
                            Ok(child)
                        })
                    }
                };
                info!("Waiting for {} to become healthy...", backend_name);
                inference.wait_for_health(120).await?;
                inference.warm_up().await;
                Some(sup)
            };

            Ok((Backend::Http(inference), model_id, supervisor_opt))
        }
    }
}

fn attach_stderr_logger(child: &mut tokio::process::Child, tag: &'static str) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let reader = BufReader::new(stderr);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::info!("[{}] {}", tag, line);
            }
        });
    }
}

async fn run_relay_session(
    config: &Config,
    identity: &NodeIdentity,
    display_name: &str,
    capabilities: &teale_protocol::NodeCapabilities,
    swap: &Arc<SwapManager>,
    state: &Arc<NodeRuntimeState>,
    device_info: &Value,
    tray_status: Arc<status_server::StatusState>,
    shutdown_signal: Arc<Notify>,
) -> anyhow::Result<()> {
    let gate = relay_gate::RelayGate::from_config(
        &config.relay,
        &state.relay_gate_memory,
        &identity.node_id(),
    )?;
    let (relay, mut incoming) =
        RelayClient::connect(&config.relay.url, identity, gate.clone()).await?;
    let relay = Arc::new(relay);
    let relay_backoff = Arc::new(Mutex::new(RelayBackoffState::new()));

    let mut initial_capabilities = capabilities.clone();
    initial_capabilities.loaded_models = swap.loaded_models().await;
    initial_capabilities.is_available =
        swap.is_ready().await && state.can_supply() && !state.shutting_down.load(Ordering::Relaxed);
    initial_capabilities.on_ac_power = Some(state.on_ac_power.load(Ordering::Relaxed));
    relay.register(identity, display_name, &initial_capabilities)?;
    tray_status.mark_relay_connected(true);

    // Periodic re-register: keeps relay's capability cache fresh for the gateway's
    // `discover` poll. Cheap (few hundred bytes per interval) and simpler than
    // introducing a new broadcast message type the relay would have to understand.
    let heartbeat_task = {
        let relay = relay.clone();
        let identity_hex = identity.node_id();
        let signature = identity.sign_node_id();
        let pubkey = identity.public_key_hex();
        let display_name = display_name.to_string();
        let capabilities = capabilities.clone();
        let interval = config.node.heartbeat_interval_seconds;
        let state = state.clone();
        let swap = swap.clone();
        let tray_status = tray_status.clone();
        let relay_backoff = relay_backoff.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(interval));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await; // consume the immediate first tick
            loop {
                ticker.tick().await;
                if state.shutting_down.load(Ordering::Relaxed) {
                    break;
                }
                // Rebuild capabilities snapshot with live model list + runtime state.
                let mut snapshot = capabilities.clone();
                snapshot.loaded_models = swap.loaded_models().await;
                snapshot.is_available = swap.is_ready().await
                    && state.can_supply()
                    && !state.shutting_down.load(Ordering::Relaxed);
                snapshot.effective_context = swap.current_context_size().await;
                snapshot.on_ac_power = Some(state.on_ac_power.load(Ordering::Relaxed));
                let (slots_busy, slots_total) = match swap.backend_slots_occupancy().await {
                    Some((busy, total)) => (Some(busy), Some(total)),
                    None => (None, None),
                };
                snapshot.backend_slots_busy = slots_busy;
                snapshot.backend_slots_total = slots_total;
                if !relay_backoff.lock().await.can_register() {
                    tracing::debug!("heartbeat re-register skipped during relay backoff");
                    continue;
                }
                if let Err(e) = relay.register_signed(
                    &identity_hex,
                    &pubkey,
                    &display_name,
                    &snapshot,
                    &signature,
                ) {
                    tray_status.mark_relay_connected(false);
                    tracing::warn!("heartbeat re-register failed: {}", e);
                    continue;
                }
                tray_status.mark_relay_connected(true);
                tracing::trace!(
                    "heartbeat tick: queue_depth={}, is_generating={}, ewma_tps={:?}",
                    state.queue_depth.load(Ordering::Relaxed),
                    state.is_generating.load(Ordering::Relaxed),
                    state.ewma_tokens_per_second(),
                );
            }
        })
    };

    info!("Waiting for relay messages...");

    let result = loop {
        tokio::select! {
            _ = shutdown_signal.notified() => {
                info!("Shutdown signal received inside relay loop");
                tray_status.mark_relay_connected(false);
                tray_status.clear_last_error().await;
                break Ok(());
            }
            msg_opt = incoming.recv() => {
                let Some(msg) = msg_opt else {
                    tray_status.mark_relay_connected(false);
                    tray_status.set_last_error("Relay connection lost").await;
                    // The socket is dead: in-flight streams can no longer
                    // deliver a single chunk, so cancel them before
                    // reconnecting (#237). Leaving them to run burns compute
                    // and counts never-delivered requests as completed.
                    let aborted = cluster::abort_all_inference(state);
                    if aborted > 0 {
                        warn!(
                            "Relay connection lost - aborted {} in-flight inference request(s) (counted as failed)",
                            aborted
                        );
                    }
                    break Err(anyhow::anyhow!("Relay connection lost"));
                };
                tray_status.mark_relay_connected(true);
                tray_status.clear_last_error().await;
                dispatch(&relay, msg, swap, state, device_info, &relay_backoff, gate.as_ref()).await;
            }
        }
    };

    heartbeat_task.abort();
    tray_status.mark_relay_connected(false);
    result
}

async fn dispatch(
    relay: &Arc<RelayClient>,
    msg: IncomingRelayMessage,
    swap: &Arc<SwapManager>,
    state: &Arc<NodeRuntimeState>,
    device_info: &Value,
    relay_backoff: &Arc<Mutex<RelayBackoffState>>,
    gate: Option<&relay_gate::RelayGate>,
) {
    match msg {
        IncomingRelayMessage::RegisterAck { node_id } => {
            info!(
                "Registered with relay (nodeID: {}...)",
                cluster::short(&node_id)
            );
            let should_discover = {
                let mut backoff = relay_backoff.lock().await;
                if backoff.can_discover() {
                    backoff.mark_discover_sent();
                    true
                } else {
                    false
                }
            };
            if should_discover {
                let _ = relay.discover();
            } else {
                tracing::debug!("discover skipped after registerAck during relay backoff");
            }
        }

        IncomingRelayMessage::DiscoverResponse { peers } => {
            info!("Discovered {} peer(s)", peers.len());
        }

        IncomingRelayMessage::RelayOpen(session) => {
            info!(
                "Relay session opened by {}... (session: {}...)",
                cluster::short(&session.from_node_id),
                cluster::char_prefix(&session.session_id, 8)
            );
            // relayReady is sent inline by the relay read task (relay.rs) so
            // it never queues behind inference; only session bookkeeping
            // happens here.
        }

        IncomingRelayMessage::RelayData(data) => {
            cluster::handle_relay_data(relay, &data, swap, state, device_info, gate).await;
        }

        IncomingRelayMessage::RelayClose(session) => {
            if gate.is_some_and(|gate| !gate.admit_close(&session)) {
                return;
            }
            info!(
                "Relay session closed: {}...",
                cluster::char_prefix(&session.session_id, 8)
            );
            // Abort any in-flight inference worker for this session (#229):
            // the client is gone, stop burning GPU on it. The helper logs
            // the per-request outcome line and counts the failure.
            cluster::abort_session(state, &session.session_id, "consumer closed the session");
        }

        IncomingRelayMessage::PeerJoined(peer) => {
            info!(
                "Peer joined: {} ({}...)",
                peer.display_name,
                cluster::short(&peer.node_id)
            );
        }

        IncomingRelayMessage::PeerLeft(peer) => {
            info!(
                "Peer left: {} ({}...)",
                peer.display_name,
                cluster::short(&peer.node_id)
            );
            // Requests toward a departed peer are generating into the
            // void; stop them (#237).
            let aborted = cluster::abort_sessions_to_peer(state, &peer.node_id);
            if aborted > 0 {
                info!(
                    "Aborted {} in-flight inference request(s) toward departed peer",
                    aborted
                );
            }
        }

        IncomingRelayMessage::Error(err) => {
            error!("Relay error: {} — {}", err.code, err.message);
            if err.code == "rate_limited" {
                relay_backoff
                    .lock()
                    .await
                    .note_rate_limit(&err.message, err.retry_after_seconds);
            }
            // The relay answers a send to a disconnected peer with
            // peer_not_found instead of synthesizing relayClose per
            // session (the relay is session-stateless), so this is the
            // node's only signal for a dead consumer (#237).
            if err.code == "peer_not_found" {
                if let Some(peer_id) = cluster::peer_not_found_id(&err.message) {
                    let aborted = cluster::abort_sessions_to_peer(state, peer_id);
                    if aborted > 0 {
                        warn!(
                            "Aborted {} in-flight inference request(s) toward unreachable peer {}...",
                            aborted,
                            cluster::short(peer_id)
                        );
                    }
                }
            }
        }

        IncomingRelayMessage::Unknown(kind) => {
            warn!("Unknown relay message type: {}", kind);
        }

        _ => {}
    }
}

fn build_device_info(
    config: &Config,
    _identity: &NodeIdentity,
    capabilities: &teale_protocol::NodeCapabilities,
) -> Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "name": config.node.display_name,
        "hardware": capabilities.hardware,
        "registeredAt": teale_protocol::now_reference_seconds(),
        "lastSeenAt": teale_protocol::now_reference_seconds(),
        "isCurrentDevice": true,
        "loadedModels": capabilities.loaded_models
    })
}

fn infer_model_dir(config: &Config) -> std::path::PathBuf {
    if let Some(dir) = config.llama.as_ref().and_then(|llama| {
        let path = std::path::Path::new(&llama.model);
        if llama.model.trim().is_empty() {
            None
        } else {
            path.parent().map(|p| p.to_path_buf())
        }
    }) {
        return dir;
    }
    config
        .ds4
        .as_ref()
        .and_then(|ds4| {
            let path = std::path::Path::new(&ds4.model);
            if ds4.model.trim().is_empty() {
                None
            } else {
                path.parent().map(|p| p.to_path_buf())
            }
        })
        .unwrap_or_else(|| std::path::PathBuf::from("models"))
}

fn swap_manager_loaded_models_from_registry(
    registry: &crate::model_registry::PersistedRegistry,
    config: &Config,
) -> Vec<String> {
    if let Some(active) = registry.active_model_id.clone() {
        return vec![active];
    }
    config
        .llama
        .as_ref()
        .and_then(|llama| {
            if llama.model.trim().is_empty() {
                None
            } else {
                Some(vec![llama.resolved_model_id()])
            }
        })
        .or_else(|| {
            config.ds4.as_ref().and_then(|ds4| {
                if ds4.model.trim().is_empty() {
                    None
                } else {
                    Some(vec![ds4.resolved_model_id()])
                }
            })
        })
        .unwrap_or_default()
}

fn initial_on_ac_power() -> bool {
    if let Ok(value) = std::env::var("TEALE_FORCE_ON_AC_POWER") {
        let normalized = value.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "1" | "true" | "on" | "yes" => return true,
            "0" | "false" | "off" | "no" => return false,
            _ => {}
        }
    }

    #[cfg(windows)]
    {
        power_win::initial_ac_state()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

fn install_signal_handlers(state: Arc<NodeRuntimeState>, notify: Arc<Notify>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let state_sigint = state.clone();
        let notify_sigint = notify.clone();
        tokio::spawn(async move {
            let mut sigterm = match signal(SignalKind::terminate()) {
                Ok(s) => s,
                Err(e) => {
                    error!("Failed to install SIGTERM handler: {}", e);
                    return;
                }
            };
            let mut sigint = match signal(SignalKind::interrupt()) {
                Ok(s) => s,
                Err(e) => {
                    error!("Failed to install SIGINT handler: {}", e);
                    return;
                }
            };
            tokio::select! {
                _ = sigterm.recv() => {
                    warn!("SIGTERM received — initiating graceful shutdown");
                }
                _ = sigint.recv() => {
                    warn!("SIGINT received — initiating graceful shutdown");
                }
            }
            state_sigint.shutting_down.store(true, Ordering::SeqCst);
            notify_sigint.notify_waiters();
        });
    }

    #[cfg(windows)]
    {
        // NSSM stops the service by sending a console control event (Ctrl+C
        // with AppStopMethodConsole); handle every console event so the
        // drain below runs. Backend children are spawned in their own process
        // group (inference.rs) so the same Ctrl+C does not kill them first.
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown};
        let state_win = state.clone();
        let notify_win = notify.clone();
        tokio::spawn(async move {
            let handlers = (ctrl_c(), ctrl_break(), ctrl_close(), ctrl_shutdown());
            let (mut c, mut brk, mut close, mut shutdown) = match handlers {
                (Ok(c), Ok(brk), Ok(close), Ok(shutdown)) => (c, brk, close, shutdown),
                _ => {
                    error!("Failed to install console control handlers");
                    return;
                }
            };
            let event = tokio::select! {
                _ = c.recv() => "Ctrl-C",
                _ = brk.recv() => "Ctrl-Break",
                _ = close.recv() => "console close",
                _ = shutdown.recv() => "system shutdown",
            };
            warn!("{event} received — initiating graceful shutdown");
            state_win.shutting_down.store(true, Ordering::SeqCst);
            notify_win.notify_waiters();
        });
    }
}

async fn drain_in_flight(state: &Arc<NodeRuntimeState>, timeout_seconds: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_seconds);
    let mut poll = tokio::time::interval(Duration::from_millis(250));

    loop {
        let queue = state.queue_depth.load(Ordering::Relaxed);
        if queue == 0 {
            info!("No in-flight requests — shutdown complete");
            return;
        }
        if tokio::time::Instant::now() > deadline {
            warn!(
                "Shutdown deadline reached with {} request(s) still in flight — forcing exit",
                queue
            );
            return;
        }
        info!("Draining: {} request(s) in flight", queue);
        poll.tick().await;
    }
}

#[cfg(test)]
mod tests {
    use super::{start_backend, Args, Config, ReconnectBackoff};
    use clap::Parser;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn reconnect_backoff_grows_caps_and_resets() {
        let mut backoff = ReconnectBackoff::new();
        // jitter 0 => lower edge (cap / 2); jitter ~1 => just under cap.
        assert_eq!(backoff.next_delay(None, 0.0), Duration::from_secs(1));
        assert_eq!(backoff.next_delay(None, 0.0), Duration::from_secs(2));
        assert_eq!(backoff.next_delay(None, 0.0), Duration::from_secs(4));
        for _ in 0..10 {
            backoff.next_delay(None, 0.0);
        }
        assert_eq!(backoff.next_delay(None, 0.0), Duration::from_secs(60));
        assert!(backoff.next_delay(None, 0.999) <= Duration::from_secs(120));
        backoff.reset();
        assert_eq!(backoff.next_delay(None, 0.0), Duration::from_secs(1));
    }

    #[test]
    fn reconnect_backoff_honours_retry_after() {
        let mut backoff = ReconnectBackoff::new();
        let wait = Duration::from_secs(300);
        assert_eq!(backoff.next_delay(Some(wait), 0.5), wait);
        let short = Duration::from_millis(10);
        assert!(backoff.next_delay(Some(short), 0.0) >= Duration::from_secs(2));
    }

    /// A backend like vLLM with `--api-key`: `/v1` paths answer 401 unless
    /// the request carries the key, everything else is unguarded.
    async fn keyed_backend(key: &'static str) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = vec![0u8; 8192];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
                let authorized = request.contains(&format!("authorization: bearer {key}\r\n"));
                let (status, body) = if request.starts_with("get /v1/") && !authorized {
                    ("401 Unauthorized", r#"{"error":"Unauthorized"}"#)
                } else if request.starts_with("get /v1/models ") {
                    (
                        "200 OK",
                        r#"{"object":"list","data":[{"id":"served-name"}]}"#,
                    )
                } else {
                    ("404 Not Found", r#"{"detail":"Not Found"}"#)
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        port
    }

    #[tokio::test]
    async fn no_backend_start_sends_the_configured_api_key() {
        let port = keyed_backend("sk-test-key").await;
        let config: Config = toml::from_str(&format!(
            r#"
            [relay]
            url = "ws://127.0.0.1:9/ws"

            [llama]
            binary = "unused"
            model = "unused"
            model_id = "org/model"
            backend_model_id = "served-name"
            port = {port}
            api_key = "sk-test-key"

            [node]
            display_name = "key"
            "#
        ))
        .unwrap();
        let args = Args::parse_from(["teale-node", "--no-backend"]);

        let (backend, model_id, supervisor) = start_backend(&config, &args)
            .await
            .expect("a backend that requires the configured key comes up healthy");

        assert_eq!(model_id, "org/model");
        assert!(supervisor.is_none());
        assert!(backend.is_ready());
    }

    /// A `--no-backend` config for a backend at `port`, serving
    /// `served-name`; `api_key` is an extra `[llama]` line or empty.
    fn no_backend_config(port: u16, api_key: &str) -> Config {
        toml::from_str(&format!(
            r#"
            [relay]
            url = "ws://127.0.0.1:9/ws"

            [llama]
            binary = "unused"
            model = "unused"
            model_id = "org/model"
            backend_model_id = "served-name"
            port = {port}
            {api_key}

            [node]
            display_name = "start"
            "#
        ))
        .unwrap()
    }

    /// The error a `--no-backend` start ends with (it must fail).
    async fn no_backend_start_error(config: &Config) -> String {
        let args = Args::parse_from(["teale-node", "--no-backend"]);
        match start_backend(config, &args).await {
            Ok(_) => panic!("the start must fail"),
            Err(err) => {
                let error = format!("{err:#}");
                println!("start error: {error}");
                error
            }
        }
    }

    #[tokio::test]
    async fn no_backend_start_error_names_an_address_where_nothing_answers() {
        // A port that was free a moment ago: nothing listens there.
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let error = no_backend_start_error(&no_backend_config(port, "")).await;
        assert!(
            error.starts_with("backend health check timed out after 10s"),
            "{error}"
        );
        assert!(
            error.contains(&format!("nothing answered at http://127.0.0.1:{port}")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn no_backend_start_error_says_the_server_asks_for_an_api_key() {
        let port = keyed_backend("sk-test-key").await;
        let error = no_backend_start_error(&no_backend_config(port, "")).await;
        assert!(
            error.starts_with("backend health check timed out after 10s"),
            "{error}"
        );
        assert!(error.contains("HTTP 401"), "{error}");
        assert!(
            error.contains("the server asks for an API key: set [llama] api_key"),
            "{error}"
        );

        // A wrong key is named as refused, and never printed.
        let error =
            no_backend_start_error(&no_backend_config(port, r#"api_key = "sk-wrong-secret""#))
                .await;
        assert!(error.contains("HTTP 401"), "{error}");
        assert!(
            error.contains("refused the configured [llama] api_key"),
            "{error}"
        );
        assert!(!error.contains("sk-wrong-secret"), "{error}");
    }

    #[tokio::test]
    async fn no_backend_start_error_names_another_http_status() {
        let (port, _) = crate::cluster::testing::recording_backend(|head| {
            if head.starts_with("GET /v1/models ") {
                crate::cluster::testing::http_response(
                    "500 Internal Server Error",
                    "application/json",
                    "{}",
                )
            } else {
                crate::cluster::testing::http_response("404 Not Found", "application/json", "{}")
            }
        })
        .await;
        let error = no_backend_start_error(&no_backend_config(port, "")).await;
        assert!(
            error.starts_with("backend health check timed out after 10s"),
            "{error}"
        );
        assert!(
            error.contains("HTTP 500 Internal Server Error from /v1/models"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn no_backend_start_error_lists_the_model_ids_the_server_has() {
        let (port, _) = crate::cluster::testing::recording_backend(|head| {
            if head.starts_with("GET /v1/models ") {
                let data: Vec<_> = (1..=6)
                    .map(|n| serde_json::json!({ "id": format!("other-model-{n}") }))
                    .collect();
                let body = serde_json::json!({ "object": "list", "data": data }).to_string();
                crate::cluster::testing::http_response("200 OK", "application/json", &body)
            } else {
                crate::cluster::testing::http_response("404 Not Found", "application/json", "{}")
            }
        })
        .await;
        let error = no_backend_start_error(&no_backend_config(port, "")).await;
        assert!(
            error.starts_with("backend health check timed out after 10s"),
            "{error}"
        );
        assert!(error.contains("\"served-name\""), "{error}");
        for n in 1..=5 {
            assert!(error.contains(&format!("\"other-model-{n}\"")), "{error}");
        }
        assert!(!error.contains("other-model-6"), "{error}");
    }

    /// A vLLM-like stand-in: the served model, streamed completions, and a
    /// Prometheus page in vLLM's shape whose waiting gauge reads
    /// `waiting_0` and `waiting_1` on two engines. `None` for the page:
    /// `/metrics` is 404.
    async fn shared_backend(
        page: Option<(&'static str, &'static str)>,
    ) -> (u16, crate::cluster::testing::Heads) {
        use crate::cluster::testing::{http_response, served_model_answer};
        crate::cluster::testing::recording_backend(move |head| {
            if !head.starts_with("GET /metrics ") {
                return served_model_answer(head);
            }
            let Some((waiting_0, waiting_1)) = page else {
                return http_response("404 Not Found", "application/json", r#"{"detail":"Not Found"}"#);
            };
            let body = format!(
                concat!(
                    "# HELP vllm:num_requests_running Number of requests in model execution batches.\n",
                    "# TYPE vllm:num_requests_running gauge\n",
                    "vllm:num_requests_running{{engine=\"0\",model_name=\"served-name\"}} 2.0\n",
                    "# HELP vllm:num_requests_waiting Number of requests waiting to be processed.\n",
                    "# TYPE vllm:num_requests_waiting gauge\n",
                    "vllm:num_requests_waiting{{engine=\"0\",model_name=\"served-name\"}} {}\n",
                    "vllm:num_requests_waiting{{engine=\"1\",model_name=\"a \\\"b\\\" }}, c\"}} {} 1766500000000\n",
                    "# HELP vllm:num_requests_waiting_by_reason Number of waiting requests by reason.\n",
                    "# TYPE vllm:num_requests_waiting_by_reason gauge\n",
                    "vllm:num_requests_waiting_by_reason{{engine=\"0\",model_name=\"served-name\",reason=\"capacity\"}} 7.0\n",
                ),
                waiting_0, waiting_1
            );
            http_response("200 OK", "text/plain; version=0.0.4; charset=utf-8", &body)
        })
        .await
    }

    /// Start a `--no-backend` node on `config`, send it one relay
    /// inferenceRequest; the answer and how long it took.
    async fn one_relay_request(
        config: &Config,
        request_id: &str,
    ) -> (String, serde_json::Value, std::time::Duration) {
        let args = Args::parse_from(["teale-node", "--no-backend"]);
        let (backend, _, _) = start_backend(config, &args).await.expect("start");
        let (relay, mut sent, swap, state) = crate::cluster::testing::node_with(
            backend,
            std::sync::Arc::new(crate::cluster::NodeRuntimeState::new(1)),
        );
        let request = crate::cluster::testing::inference_request("peer-1", "s-1", request_id);
        let started = std::time::Instant::now();
        crate::cluster::handle_relay_data(
            &relay,
            &request,
            &swap,
            &state,
            &serde_json::json!({}),
            None,
        )
        .await;
        let (kind, payload) = crate::cluster::testing::final_message(&mut sent).await;
        (kind, payload, started.elapsed())
    }

    fn busy_config(port: u16, metrics_url: &str) -> Config {
        no_backend_config(port, &format!("busy_metrics_url = \"{metrics_url}\""))
    }

    fn requests_to(heads: &crate::cluster::testing::Heads, prefix: &str) -> usize {
        heads
            .lock()
            .unwrap()
            .iter()
            .filter(|head| head.starts_with(prefix))
            .count()
    }

    #[tokio::test]
    async fn busy_check_answers_queue_full_at_once_while_the_backend_has_requests_waiting() {
        let (port, heads) = shared_backend(Some(("0.0", "1.0"))).await;
        let config = busy_config(port, &format!("http://127.0.0.1:{port}/metrics"));
        let (kind, answer, took) = one_relay_request(&config, "req-busy").await;
        assert_eq!(kind, "inferenceError", "{answer}");
        assert_eq!(answer["code"], "queue_full");
        assert_eq!(answer["errorMessage"], "queue full");
        assert!(took < std::time::Duration::from_secs(1), "{took:?}");
        assert_eq!(requests_to(&heads, "GET /metrics "), 1);
        assert_eq!(requests_to(&heads, "POST /v1/chat/completions "), 0);
    }

    #[tokio::test]
    async fn busy_check_serves_while_nothing_waits() {
        let (port, heads) = shared_backend(Some(("0.0", "0"))).await;
        let config = busy_config(port, &format!("http://127.0.0.1:{port}/metrics"));
        let (kind, answer, _) = one_relay_request(&config, "req-free").await;
        assert_eq!(kind, "inferenceComplete", "{answer}");
        assert_eq!(requests_to(&heads, "GET /metrics "), 1);
        assert_eq!(requests_to(&heads, "POST /v1/chat/completions "), 1);
    }

    #[tokio::test]
    async fn busy_check_fails_open_on_a_404_page_with_one_warn() {
        let (port, heads) = shared_backend(None).await;
        let config = busy_config(port, &format!("http://127.0.0.1:{port}/metrics"));
        let (log_guard, logs) = crate::cluster::testing::capture_logs();
        let args = Args::parse_from(["teale-node", "--no-backend"]);
        let (backend, _, _) = start_backend(&config, &args).await.expect("start");
        let (relay, mut sent, swap, state) = crate::cluster::testing::node_with(
            backend,
            std::sync::Arc::new(crate::cluster::NodeRuntimeState::new(1)),
        );
        for session in ["s-1", "s-2"] {
            let request = crate::cluster::testing::inference_request("peer-1", session, "req-404");
            crate::cluster::handle_relay_data(
                &relay,
                &request,
                &swap,
                &state,
                &serde_json::json!({}),
                None,
            )
            .await;
            let (kind, answer) = crate::cluster::testing::final_message(&mut sent).await;
            assert_eq!(kind, "inferenceComplete", "{answer}");
        }
        drop(log_guard);
        assert_eq!(requests_to(&heads, "GET /metrics "), 2);
        assert_eq!(requests_to(&heads, "POST /v1/chat/completions "), 2);
        let warns: Vec<String> = crate::cluster::testing::log_lines(&logs)
            .into_iter()
            .filter(|line| line.contains("WARN") && line.contains("busy check"))
            .collect();
        assert_eq!(warns.len(), 1, "{warns:#?}");
        assert!(warns[0].contains("HTTP 404"), "{warns:#?}");
    }

    #[tokio::test]
    async fn busy_check_fails_open_when_the_page_does_not_answer_in_time() {
        let (port, heads) = shared_backend(Some(("1.0", "1.0"))).await;
        // A listener that takes the connection and never answers.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_port = silent.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = silent.accept().await {
                held.push(stream);
            }
        });
        let config = busy_config(port, &format!("http://127.0.0.1:{silent_port}/metrics"));
        let (kind, answer, took) = one_relay_request(&config, "req-slow").await;
        assert_eq!(kind, "inferenceComplete", "{answer}");
        assert!(took < std::time::Duration::from_secs(5), "{took:?}");
        assert_eq!(requests_to(&heads, "POST /v1/chat/completions "), 1);
    }

    #[tokio::test]
    async fn without_busy_metrics_url_no_page_is_read() {
        let (port, heads) = shared_backend(Some(("1.0", "1.0"))).await;
        let (kind, answer, _) = one_relay_request(&no_backend_config(port, ""), "req-unset").await;
        assert_eq!(kind, "inferenceComplete", "{answer}");
        assert_eq!(requests_to(&heads, "GET /metrics "), 0);
        assert_eq!(requests_to(&heads, "POST /v1/chat/completions "), 1);
    }
}

#[cfg(test)]
mod relay_ids_tests;

#[cfg(test)]
mod relay_senders_tests;

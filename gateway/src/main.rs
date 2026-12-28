//! teale-gateway: OpenAI-compatible HTTP gateway that fronts the TealeNet
//! relay and dispatches inference to Mac/Android/HarmonyOS supply nodes.

use std::sync::Arc;

use axum::{
    middleware,
    routing::{get, patch, post, put},
    Extension, Router,
};
use clap::Parser;
use tokio::sync::broadcast;
use tower_http::trace::TraceLayer;
use tracing::{info, Level};
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

use teale_gateway::auth::TokenTable;
use teale_gateway::config::Config;
use teale_gateway::db;
use teale_gateway::identity::GatewayIdentity;
use teale_gateway::ledger;
use teale_gateway::providers::{ProviderRegistry, ProvidersHandle};
use teale_gateway::registry::Registry;
use teale_gateway::scheduler::Scheduler;
use teale_gateway::state::{AppState, ShareKeyIssuers};
use teale_gateway::{auth, catalog, handlers, metrics, relay_client};

#[derive(Parser)]
#[command(
    name = "teale-gateway",
    about = "OpenAI-compatible gateway for TealeNet"
)]
struct Args {
    #[arg(short, long, default_value = "gateway.toml")]
    config: String,

    #[arg(short, long)]
    models_yaml: Option<String>,

    /// Path to the SQLite ledger DB. May also be overridden via GATEWAY_DB_PATH env var.
    #[arg(long, default_value = "/data/ledger.db")]
    db_path: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(fmt::layer().with_target(false))
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    let args = Args::parse();
    let mut config = Config::load(&args.config)?;
    if let Some(p) = args.models_yaml {
        config.models_yaml = p;
    }
    let db_path = std::env::var("GATEWAY_DB_PATH").unwrap_or(args.db_path);

    metrics::init();

    info!("teale-gateway v{}", env!("CARGO_PKG_VERSION"));
    info!("Config: bind={}, relay={}", config.bind, config.relay.url);
    info!("Ledger DB: {}", db_path);

    let identity = Arc::new(GatewayIdentity::load_or_create(&config.identity_path)?);
    info!("Gateway nodeID: {}", identity.node_id());

    let catalog_models = catalog::load(&config.models_yaml)
        .map_err(|e| anyhow::anyhow!("load catalog {}: {}", config.models_yaml, e))?;
    info!(
        "Loaded {} model(s) from {}",
        catalog_models.len(),
        config.models_yaml
    );
    let catalog_models = Arc::new(catalog_models);

    // Open ledger DB. If the path is unwritable, fall back to a tempfile so
    // we still boot (Fly machines without an attached volume).
    let pool = match db::open(&db_path) {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!(
                "could not open ledger DB at {} ({}); falling back to in-memory",
                db_path,
                e
            );
            db::open_in_memory().ok()
        }
    };

    // Note: pre-refactor share keys (funded=0) keep their legacy semantics
    // (settle_request falls back to debiting the issuer's wallet) until an
    // operator explicitly runs the retroactive-funding migration via
    // `POST /v1/admin/migrate-share-keys`. This lets ops top-up issuer
    // wallets before converting existing keys into pre-funded pools so a
    // thin wallet at deploy time doesn't permanently shrink a key's budget.

    let registry = Registry::new(config.reliability.clone());
    let scheduler = Arc::new(Scheduler::new(config.scheduler.clone()));
    let relay = relay_client::spawn(&config, identity.clone(), registry.clone()).await?;

    let tokens = TokenTable::from_env("GATEWAY_TOKENS");
    let share_key_issuers = ShareKeyIssuers::from_env("GATEWAY_SHARE_KEY_ISSUERS");

    let (group_tx, _group_rx) = broadcast::channel(256);

    // Centralized 3rd-party provider marketplace. We need a DbPool to load
    // the registry; if the ledger DB couldn't open at all we fall back to a
    // bootstrap pool (the same in-memory fallback the ledger uses) so the
    // gateway still boots and can serve fleet-only traffic.
    let providers_pool = pool
        .clone()
        .or_else(|| db::open_in_memory().ok())
        .expect("provider registry needs at least an in-memory DB");
    let provider_registry = ProviderRegistry::load(providers_pool)
        .map_err(|e| anyhow::anyhow!("load provider registry: {}", e))?;
    let providers_handle = ProvidersHandle::new(provider_registry);

    let state = AppState {
        config: config.clone(),
        tokens: tokens.clone(),
        registry: registry.clone(),
        scheduler,
        relay,
        catalog: catalog_models.clone(),
        db: pool.clone(),
        group_tx,
        model_metrics: Arc::new(teale_gateway::model_metrics::ModelMetricsTracker::new()),
        share_key_issuers,
        providers: providers_handle,
        identity: Some(identity.clone()),
        pin_join_limiter: Default::default(),
        challenge_limiter: Default::default(),
        started_at: std::time::Instant::now(),
    };

    // Spawn the Teale Credit availability drip loop.
    if let Some(pool_for_drip) = pool.clone() {
        let registry_for_drip = registry.clone();
        let catalog_for_drip = catalog_models.clone();
        let metrics_for_drip = state.model_metrics.clone();
        ledger::spawn_drip_loop(pool_for_drip, move || {
            // Base rates as before, then reallocated toward real demand
            // (ledger::apply_demand_weighting keeps the per-tick total
            // unchanged - it reallocates, it does not emit more).
            let recipients: Vec<ledger::DripRecipient> = registry_for_drip
                .snapshot_devices()
                .into_iter()
                .filter(|d| !d.is_quarantined() && d.capabilities.is_available)
                .filter_map(|d| {
                    let priced_model = d
                        .capabilities
                        .loaded_models
                        .iter()
                        .filter_map(|loaded_model| {
                            let model = catalog_for_drip
                                .iter()
                                .find(|catalog_model| catalog_model.matches(loaded_model));
                            model.map(|catalog_model| {
                                (
                                    loaded_model.clone(),
                                    ledger::availability_credits_per_tick(
                                        catalog_model.prompt_price_usd(),
                                        catalog_model.completion_price_usd(),
                                    ),
                                )
                            })
                        })
                        .max_by_key(|(_, credits)| *credits);

                    let (model_id, credits) = match priced_model {
                        Some((model_id, credits)) => (Some(model_id), credits),
                        None => {
                            let fallback_model = d.capabilities.loaded_models.first()?.clone();
                            (Some(fallback_model), 1)
                        }
                    };

                    Some(ledger::DripRecipient {
                        device_id: d.node_id,
                        credits,
                        model_id,
                    })
                })
                .collect();
            let demand_counts = metrics_for_drip.request_counts(std::time::Duration::from_secs(
                ledger::DRIP_DEMAND_WINDOW_SECS,
            ));
            ledger::apply_demand_weighting(recipients, &demand_counts, &catalog_for_drip)
        });
        tracing::info!(
            "spawned availability drip loop ({}s)",
            ledger::DRIP_INTERVAL_SECS
        );
    }

    teale_gateway::probe::spawn_synthetic_probe_loop(state.clone());
    teale_gateway::benchmark::spawn_probation_benchmark_loop(state.clone());

    // Protected routes — require any valid bearer (static or device).
    let protected = Router::new()
        .route(
            "/v1/chat/completions",
            post(handlers::chat::chat_completions)
                .route_layer(middleware::from_fn(handlers::audio_http::inference)),
        )
        .route("/v1/responses", post(handlers::responses::responses))
        .route("/v1/messages", post(handlers::messages::messages))
        .route(
            "/v1/messages/count_tokens",
            post(handlers::messages::count_tokens),
        )
        .route("/v1/completions", post(handlers::completions::completions))
        .route("/v1/network", get(handlers::network::network))
        // Leaks fleet node ids + owner hashes: bearer-gated here, and the
        // handler further requires an operator (static) bearer.
        .route(
            "/v1/debug/heavy-holds",
            get(handlers::network::heavy_hold_events),
        )
        .route("/v1/account/link", post(handlers::account::link_account))
        .route(
            "/v1/account/email-code/request",
            post(handlers::account_email::request),
        )
        .route(
            "/v1/account/email-code/verify",
            post(handlers::account_email::verify),
        )
        .route("/v1/account/summary", get(handlers::account::summary))
        .route("/v1/auth/session", get(handlers::account_auth::session))
        .route("/v1/auth/logout", post(handlers::account_auth::logout))
        .route(
            "/v1/account/wallet/onchain",
            get(handlers::account::onchain),
        )
        .route(
            "/v1/account/wallet/deposit-intent",
            post(handlers::account::deposit_intent),
        )
        .route(
            "/v1/account/wallet/deposit-treasury",
            post(handlers::account::deposit_treasury),
        )
        .route(
            "/v1/account/wallet/withdraw",
            post(handlers::account::withdraw),
        )
        .route(
            "/v1/account/wallet/withdrawals",
            get(handlers::account::withdrawals),
        )
        .route("/v1/account/sweep", post(handlers::account::sweep_device))
        .route("/v1/account/send", post(handlers::account::send))
        .route(
            "/v1/account/devices/remove",
            post(handlers::account::remove_device),
        )
        .route(
            "/v1/keys",
            post(handlers::keys::create).get(handlers::keys::list),
        )
        .route(
            "/v1/keys/:key_id",
            get(handlers::keys::get)
                .patch(handlers::keys::update)
                .delete(handlers::keys::delete),
        )
        .route("/v1/key", get(handlers::keys::current))
        .route("/v1/credits", get(handlers::keys::credits))
        .route("/v1/wallet/balance", get(handlers::wallet::balance))
        .route(
            "/v1/wallet/transactions",
            get(handlers::wallet::transactions),
        )
        .route("/v1/wallet/send", post(handlers::wallet::send))
        .route(
            "/v1/pins",
            post(handlers::pins::create_pin).get(handlers::pins::list_pins),
        )
        .route("/v1/pins/join", post(handlers::pins::join))
        .route(
            "/v1/pins/:id",
            get(handlers::pins::get_pin).delete(handlers::pins::delete_pin),
        )
        .route("/v1/pins/:id/members", get(handlers::pins::list_members))
        .route(
            "/v1/pins/:id/members/:dev",
            patch(handlers::pins::patch_member).delete(handlers::pins::remove_member),
        )
        .route(
            "/v1/pins/:id/members/:dev/approve",
            post(handlers::pins::approve_member),
        )
        .route(
            "/v1/pins/:id/members/:dev/deny",
            post(handlers::pins::deny_member),
        )
        .route("/v1/pins/:id/leave", post(handlers::pins::leave))
        .route(
            "/v1/pins/:id/rotate-code",
            post(handlers::pins::rotate_code),
        )
        .route("/v1/pins/:id/join-code", get(handlers::pins::get_join_code))
        .route("/v1/pins/:id/roles/:account", put(handlers::pins::set_role))
        .route("/v1/pins/:id/settings", put(handlers::pins::put_settings))
        .route("/v1/pins/:id/sync", post(handlers::pins::sync))
        .route("/v1/pins/:id/schedule", post(handlers::pins::schedule))
        .route("/v1/pins/:id/models", get(handlers::pins::get_models))
        .route(
            "/v1/pins/:id/models/:dev",
            put(handlers::pins::set_device_models),
        )
        .route(
            "/v1/pins/:id/usage-report",
            post(handlers::pins::usage_report),
        )
        .route("/v1/pins/:id/usage", get(handlers::pins::usage))
        .route("/v1/groups", post(handlers::groups::create_group))
        .route("/v1/groups/mine", get(handlers::groups::list_mine))
        .route("/v1/groups/:id/members", post(handlers::groups::add_member))
        .route(
            "/v1/groups/:id/messages",
            post(handlers::groups::post_message).get(handlers::groups::list_messages),
        )
        .route(
            "/v1/groups/:id/memory",
            post(handlers::groups::remember).get(handlers::groups::recall),
        )
        .route(
            "/v1/auth/device/username",
            axum::routing::patch(handlers::auth::set_username),
        )
        .route(
            "/v1/auth/referrals/code",
            get(handlers::auth::referral_code),
        )
        .route(
            "/v1/auth/keys/share",
            post(handlers::share_keys::mint).get(handlers::share_keys::list),
        )
        .route("/v1/auth/keys/share/fund", post(handlers::share_keys::fund))
        .route(
            "/v1/auth/keys/share/:key_id",
            axum::routing::delete(handlers::share_keys::revoke),
        )
        .route("/v1/ledger/anchors", get(handlers::anchors::list))
        .route("/v1/ledger/proof/:entry_id", get(handlers::anchors::proof))
        .route("/v1/admin/mint", post(handlers::admin::mint))
        .route(
            "/v1/admin/sponsorships",
            post(handlers::admin::set_sponsorship).get(handlers::admin::list_sponsorships),
        )
        .route(
            "/v1/admin/migrate-share-keys",
            post(handlers::admin::migrate_share_keys),
        )
        .route(
            "/v1/admin/pending-withdrawals",
            get(handlers::admin::pending_withdrawals),
        )
        .route(
            "/v1/admin/complete-withdrawal",
            post(handlers::admin::complete_withdrawal),
        )
        .route(
            "/v1/admin/reject-withdrawal",
            post(handlers::admin::reject_withdrawal),
        )
        .route(
            "/v1/admin/refund-expired-share-keys",
            post(handlers::admin::refund_expired_share_keys),
        )
        .route(
            "/v1/admin/ledger/anchors/prepare",
            post(handlers::anchors::prepare),
        )
        .route(
            "/v1/admin/ledger/anchors/finalize",
            post(handlers::anchors::finalize),
        )
        .route(
            "/v1/admin/ledger/anchors/abandon",
            post(handlers::anchors::abandon),
        )
        .route(
            "/v1/admin/providers",
            post(handlers::admin_providers::create_provider),
        )
        .route(
            "/v1/admin/providers/:provider_id/models",
            post(handlers::admin_providers::upsert_models),
        )
        .route(
            "/v1/admin/providers/:provider_id/enable",
            post(handlers::admin_providers::enable_provider),
        )
        .route(
            "/v1/admin/providers/:provider_id/disable",
            post(handlers::admin_providers::disable_provider),
        )
        .route(
            "/v1/admin/providers/:provider_id/payout",
            post(handlers::admin_providers::payout_provider),
        )
        .route(
            "/v1/admin/reset-genesis",
            post(handlers::admin::reset_genesis),
        )
        .route("/v1/admin/node-bench", handlers::node_bench::route())
        .route(
            "/v1/admin/node-bench/records",
            get(handlers::node_bench::records),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_bearer,
        ));
    let (protected, audio) = handlers::audio_relay::attach(protected, &state);

    // Public routes — no auth. SSE stream does bearer check in-handler.
    let public = Router::new()
        .route(
            "/health",
            get(handlers::health::health).layer(Extension(audio)),
        )
        .route("/metrics", get(handlers::metrics::metrics))
        .route("/privacy", get(handlers::privacy::privacy))
        // Public catalog — just metadata + live TTFT/TPS; safe to expose
        // unauthenticated so share links and curl-based tinkering work.
        // Served at both `/` (root landing page) and `/v1/models` (OpenAI
        // API compatibility). Content-negotiated: HTML for browsers, JSON for
        // SDKs.
        .route("/", get(handlers::models::list_models))
        .route("/v1/models", get(handlers::models::list_models))
        .route(
            "/v1/openrouter/models",
            get(handlers::models::openrouter_models),
        )
        .route("/v1/network/stats", get(handlers::network::network_stats))
        // Mint-pool status and proof-of-reserves are aggregate economics,
        // like network/stats - public so the site panel and monitors can
        // read them unauthenticated.
        .route("/v1/pool", get(handlers::network::pool_status))
        .route("/v1/solvency", get(handlers::solvency::solvency))
        .route(
            "/v1/providers",
            get(handlers::providers_public::list_providers),
        )
        .route("/favicon.ico", get(handlers::favicon::favicon_ico))
        .route("/favicon.png", get(handlers::favicon::favicon_png))
        .route("/favicon.svg", get(handlers::favicon::favicon_svg))
        .route("/v1/auth/device/challenge", post(handlers::auth::challenge))
        .route("/v1/auth/device/exchange", post(handlers::auth::exchange))
        .route(
            "/v1/auth/email/request",
            post(handlers::account_auth::request),
        )
        .route(
            "/v1/auth/email/verify",
            post(handlers::account_auth::verify),
        )
        .route("/v1/auth/link/:token", get(handlers::account_auth::link))
        .route(
            "/v1/auth/keys/share/preview/:token",
            get(handlers::share_keys::preview),
        )
        .route(
            "/v1/auth/keys/share/funding/:funding_id",
            get(handlers::share_keys::funding_preview),
        )
        .route("/try/:token", get(handlers::try_page::try_page))
        .route(
            "/v1/groups/:id/stream",
            get(handlers::groups::stream_messages),
        );

    let app = Router::new()
        .merge(protected)
        .merge(public)
        .with_state(state)
        .layer(
            TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<_>| {
                tracing::span!(
                    Level::INFO,
                    "http",
                    method = %req.method(),
                    uri = %req.uri().path(),
                )
            }),
        );

    // #276: TCP keepalive on the listener (accepted conns inherit it on
    // Linux) so half-open clients are detected and their in-flight request
    // futures dropped instead of pinning node slots forever.
    let bind_addr: std::net::SocketAddr = config
        .bind
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid bind address {}: {}", config.bind, e))?;
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(bind_addr),
        socket2::Type::STREAM,
        None,
    )?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.set_tcp_keepalive(
        &socket2::TcpKeepalive::new()
            .with_time(std::time::Duration::from_secs(30))
            .with_interval(std::time::Duration::from_secs(10)),
    )?;
    socket.bind(&bind_addr.into())?;
    socket.listen(1024)?;
    let listener = tokio::net::TcpListener::from_std(socket.into())?;
    info!("listening on {}", config.bind);
    axum::serve(listener, app.into_make_service())
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    info!("in-flight requests drained; exiting");
    Ok(())
}

/// Resolves on SIGINT (fly.toml `kill_signal`) or SIGTERM. axum then stops
/// accepting new connections and waits for in-flight requests, SSE streams
/// included, to finish; fly's `kill_timeout` bounds how long that drain
/// may take before the machine is killed.
async fn shutdown_signal() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = interrupt => {}
        _ = terminate => {}
    }
    info!("shutdown signal received; refusing new connections, draining in-flight requests");
}

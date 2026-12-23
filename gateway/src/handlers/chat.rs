//! POST /v1/chat/completions — OpenAI-compatible chat completion.
//!
//! Flow:
//!   1. Parse request; resolve `model` against our catalog; check per-model floor.
//!   2. Pick a device via scheduler from the registry's eligible set.
//!   3. Open a relay session; register a PendingSession so incoming chunks
//!      flow to our handler's mpsc::Receiver.
//!   4. Send the `inferenceRequest` ClusterMessage.
//!   5. Stream incoming chunks back as SSE (`data: ...\n\n`, terminated by
//!      `data: [DONE]\n\n`). For non-stream requests, buffer and return one
//!      JSON body.
//!   6. On error or session disconnect before completion, retry once on the
//!      next-best device (excluding the failed node).

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::{Duration, Instant};

use axum::{
    extract::State,
    http::{header, HeaderMap},
    response::{sse::Event, IntoResponse, Response, Sse},
    Extension, Json,
};
use futures_util::stream::Stream;
use serde_json::Value;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use uuid::Uuid;

use teale_protocol::{openai::ChatCompletionRequest, ClusterMessage, InferenceRequestPayload};

use crate::auth::{AuthPrincipal, PrincipalKind};
use crate::catalog::{
    is_hidden_model_id, is_large, resolve_auto, synthesize_live_model, AutoRouteProfile,
    CatalogModel, HIDDEN_MODEL_IDS,
};
use crate::config::OutputCount;
use crate::error::GatewayError;
use crate::ledger;
use crate::metrics;
use crate::relay_client::{PendingSession, SessionEvent, SESSION_CHANNEL_CAPACITY};
use crate::state::AppState;
use crate::usage_record;

/// Completion budget assumed when the client omits `max_tokens`, for the
/// context estimate (`required_ctx`, teale/auto resolution) and the auto
/// route profile. Only an estimate: the gateway never forwards it.
pub(crate) const DEFAULT_COMPLETION_BUDGET: u32 = 4096;

/// Body cap for re-reading a buffered chat response when an endpoint
/// translates it into another shape (`/v1/completions`, `/v1/responses`).
pub(crate) const MAX_TRANSLATED_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Metric label for a requested model the gateway could not resolve. The
/// raw client string must never become a Prometheus label (unbounded
/// cardinality from any bearer).
const UNRESOLVED_MODEL_LABEL: &str = "unknown";

fn ttft_deadline_seconds_for_model(
    reliability: &crate::config::ReliabilityConfig,
    catalog_model: &CatalogModel,
) -> u64 {
    if is_large(catalog_model.params_b) {
        reliability.ttft_deadline_seconds
    } else {
        reliability
            .small_ttft_deadline_seconds
            .min(reliability.ttft_deadline_seconds)
    }
}

fn is_transient_warmup_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("loading model")
        || (lower.contains("unavailable_error") && lower.contains("503"))
}

fn single_supplier_large_cold_start_grace(state: &AppState, catalog_model: &CatalogModel) -> bool {
    if !is_large(catalog_model.params_b) {
        return false;
    }
    let loaded = state.registry.loaded_count(&catalog_model.id);
    if loaded > 0 {
        return false;
    }
    let candidate_count = state.registry.eligible_devices(&catalog_model.id).len();
    candidate_count <= 1
}

/// Conservative prefill rate floor (tokens/second) used to scale the
/// pre-first-token deadline with prompt size. Deliberately below observed
/// rates so the estimate errs toward patience. Measured on glm-5.3-flash
/// (a live fleet model, not in models.yaml; the cataloged GLM is
/// `zai/glm-5.1`) Q8_0 (M3 Ultra, build b176): ~350 tok/s at 4k context but only ~160
/// tok/s at 38k, ~55 tok/s at 200k+ with a cold post-reset cache (512g8,
/// Sep 7) - attention cost grows with context, so a flat floor under-covers
/// long prompts. Two regimes until the curve is better sampled.
const PREFILL_TPS_FLOOR_SHORT: u64 = 200;
const PREFILL_TPS_FLOOR_LONG: u64 = 100;
/// Context length above which the long-context floor applies.
const PREFILL_LONG_CTX_THRESHOLD: u32 = 8_192;

fn prefill_floor_tps(required_ctx: u32) -> u64 {
    if required_ctx > PREFILL_LONG_CTX_THRESHOLD {
        PREFILL_TPS_FLOOR_LONG
    } else {
        PREFILL_TPS_FLOOR_SHORT
    }
}

/// Pre-first-token deadline (#243): the flat per-model deadline killed big
/// prompts mid-prefill - a 36-39k ctx request needs >130s of prefill on the
/// observed fleet, and under parallel slots (#229) one slot's prefill also
/// stretches every co-resident request's first token. The deadline should
/// mean "device unresponsive", never "device busy with a big prompt", so it
/// scales with estimated prefill time: base + prompt_tokens /
/// prefill_floor_tps(ctx), capped at request_timeout_seconds. The estimate
/// assumes a cold prefix cache; cache-warm prompts (e.g. CCC runs ~97%
/// cached) finish far earlier, so over-estimation is the safe direction -
/// the deadline exists to cover the non-cache-warm heavy claim.
/// Sole-supplier TTFT ceiling: when a model has exactly one eligible
/// device there is no failover to protect, so the pre-first-token deadline's
/// only job is detecting a wedged device. A genuinely large prompt gets the
/// prefill time it needs instead of dying at the 300s request cap mid-
/// prefill (9hg's 86.6k prompt died this way on 512g8 at 10:52Z Sep 7,
/// cold cache after a box reset). Bounded below the node stream budget
/// (teale_protocol::STREAM_BUDGET_SECONDS) minus a decode reserve.
const SOLE_SUPPLIER_TTFT_CEILING_SECONDS: u64 =
    teale_protocol::STREAM_BUDGET_SECONDS - SOLE_SUPPLIER_DECODE_RESERVE_SECONDS;
/// Decode time kept free inside the node stream budget after a
/// sole-supplier first token.
const SOLE_SUPPLIER_DECODE_RESERVE_SECONDS: u64 = 300;

/// Pause before re-trying the same sole large supplier during cold start.
const DISPATCH_GRACE_BACKOFF: Duration = Duration::from_secs(2);

fn pre_first_token_deadline(
    state: &AppState,
    catalog_model: &CatalogModel,
    prompt_tokens: u32,
) -> Duration {
    let cap = state.config.reliability.request_timeout_seconds;
    if single_supplier_large_cold_start_grace(state, catalog_model) {
        return Duration::from_secs(cap);
    }
    let base = ttft_deadline_seconds_for_model(&state.config.reliability, catalog_model);
    // Scale with PROMPT tokens only (#259): the completion budget
    // (max_tokens) is not prefilled, and letting it inflate the deadline
    // pushed small prompts with large max_tokens straight to the 300s cap.
    let prompt_aware = base + prompt_tokens as u64 / prefill_floor_tps(prompt_tokens);
    if state.registry.eligible_devices(&catalog_model.id).len() <= 1 {
        return Duration::from_secs(prompt_aware.min(SOLE_SUPPLIER_TTFT_CEILING_SECONDS));
    }
    Duration::from_secs(prompt_aware.min(cap))
}

/// Co-resident TTFT allowance: a LIGHT request admitted beside an
/// in-flight heavy waits on the heavy's decode for its prefill slot, so
/// a slow first token there is contention on a live device, not device
/// failure. Extend the deadline past the request_timeout cap (Citadel's
/// samples show co-resident first tokens of 123-216s on 512g8) - and the
/// caller skips quarantine for the attempt, since quarantining a band's
/// only heavy-occupied supplier turns one busy device into a fleet-wide
/// outage (the 05:07-05:15Z GLM flap, #270).
pub(crate) fn co_resident_ttft_adjust(
    deadline: Duration,
    beside_heavy: bool,
    reliability: &crate::config::ReliabilityConfig,
) -> Duration {
    if beside_heavy {
        deadline + Duration::from_secs(reliability.heavy_co_resident_ttft_bonus_seconds)
    } else {
        deadline
    }
}

/// Error for an unresolvable model. During the post-restart warmup window
/// (registry_warmup_seconds), nodes are still re-announcing on their own
/// refresh cadence (up to ~40s), so an unresolved model may just be a
/// supplier the fresh registry has not learned yet - return a retriable
/// 503 instead of a hard 404 so clients back off rather than fail.
fn unresolved_model_error(state: &AppState, requested_model: &str) -> GatewayError {
    let warmup = Duration::from_secs(state.config.reliability.registry_warmup_seconds);
    if state.started_at.elapsed() < warmup {
        metrics::REQUESTS_TOTAL
            .with_label_values(&[UNRESOLVED_MODEL_LABEL, "registry_warmup"])
            .inc();
        metrics::ELIGIBILITY_DENIED_TOTAL
            .with_label_values(&[UNRESOLVED_MODEL_LABEL, "registry_warmup"])
            .inc();
        return GatewayError::NoEligibleDevice(requested_model.to_string());
    }
    metrics::REQUESTS_TOTAL
        .with_label_values(&[UNRESOLVED_MODEL_LABEL, "model_not_found"])
        .inc();
    GatewayError::ModelNotFound(requested_model.to_string())
}

fn resolve_requested_model(state: &AppState, requested_model: &str) -> Option<CatalogModel> {
    if let Some(model) = state
        .catalog
        .iter()
        .find(|m| m.matches(requested_model))
        .cloned()
    {
        if is_hidden_model_id(&model.id) {
            return None;
        }
        return Some(model);
    }

    if is_hidden_model_id(requested_model) {
        return None;
    }

    let live_devices: Vec<_> = state
        .registry
        .snapshot_devices()
        .into_iter()
        .filter(|device| {
            device.catalog_visible(state.config.reliability.heartbeat_stale_seconds)
                && crate::registry::model_matches_any(
                    requested_model,
                    &device.capabilities.loaded_models,
                )
        })
        .collect();
    if live_devices.is_empty() {
        return None;
    }
    let effective_context = live_devices
        .iter()
        .filter_map(|device| device.capabilities.effective_context)
        .max();
    Some(synthesize_live_model(requested_model, effective_context))
}

pub async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(principal): Extension<AuthPrincipal>,
    Json(mut req): Json<Value>,
) -> Result<Response, GatewayError> {
    reject_account_session(&principal)?;

    // Try the centralized 3rd-party provider path first. Returns None when
    // the request isn't centralized-routable (no provider serves the model,
    // or user preferences point at the local fleet); in that case we fall
    // through to the existing relay/scheduler cascade with `req` left
    // untouched except for the consumed `provider` field and any
    // `:nitro`/`:floor` slug suffix being stripped.
    if let Some(outcome) = crate::handlers::centralized::try_centralized_dispatch(
        &state, &headers, &principal, &mut req,
    )
    .await
    {
        return outcome;
    }

    let mut excluded: Vec<String> = Vec::new();
    loop {
        let prepared =
            prepare_chat_request_excluding(&state, &headers, &principal, req.clone(), &excluded)?;
        let was_virtual = prepared.was_virtual_resolution;
        let tools_lane_fallback = prepared.tools_lane_fallback;
        let attempted_model = prepared.catalog_model.id.clone();

        // Both paths return Err for a first-dispatch failure (no supply,
        // saturation, every upstream failing to open), so the teale/auto
        // cascade below and the 429/503 status codes apply to streaming
        // requests too: an SSE response is only committed once a relay
        // session is open.
        let result: Result<Response, GatewayError> = if prepared.streaming {
            run_streaming(state.clone(), prepared)
                .await
                .map(IntoResponse::into_response)
        } else {
            run_buffered(state.clone(), prepared)
                .await
                .map(IntoResponse::into_response)
        };

        match result {
            Ok(mut response) => {
                if tools_lane_fallback {
                    response.headers_mut().insert(
                        header::HeaderName::from_static("x-teale-degraded"),
                        axum::http::HeaderValue::from_static("tools-lane-exhausted"),
                    );
                }
                return Ok(response);
            }
            Err(err) if should_cascade(&err, was_virtual, &excluded) => {
                warn!(
                    failed_model = %attempted_model,
                    attempt = excluded.len() + 1,
                    "teale/auto cascade: re-resolving with failed model excluded"
                );
                excluded.push(attempted_model);
                continue;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Whether a dispatch failure should trigger a fresh `resolve_auto` pass with
/// the just-failed model excluded. Only fires for virtual-model requests
/// (`teale/auto` etc.) — concrete-model requests bubble the original error to
/// the caller so they can decide what to do.
pub(crate) fn should_cascade(err: &GatewayError, was_virtual: bool, excluded: &[String]) -> bool {
    if !was_virtual || excluded.len() >= MAX_AUTO_CASCADE_RETRIES {
        return false;
    }
    matches!(
        err,
        GatewayError::NoEligibleDevice(_)
            | GatewayError::AtCapacity(_)
            | GatewayError::AllUpstreamsFailed(_)
    )
}

pub(crate) struct PreparedChatRequest {
    pub catalog_model: CatalogModel,
    pub req_body: Value,
    pub consumer: Option<ledger::ConsumerPrincipal>,
    pub required_ctx: u32,
    pub prompt_tokens: u32,
    /// Conservative prompt-token estimate (`bytes/4 + 16`, the figure the
    /// budget clamp reserved). Billing falls back to it when the supplier
    /// reports no prompt usage and caps supplier-reported prompt counts at
    /// it.
    pub prompt_tokens_estimate: u64,
    /// The client's `max_tokens` after the catalog/budget clamp, or None
    /// when the client omitted it. Drives heavy-hold classification: an
    /// omitted max_tokens is not a large requested output.
    pub requested_max_tokens: Option<u32>,
    pub preferred_node_ids: Vec<String>,
    pub streaming: bool,
    /// True when a virtual resolution required parameters (tools/tool_choice)
    /// but no tools-advertising model had healthy supply, so resolution fell
    /// back to the generic pool. Surfaced to the caller as a response header
    /// so agent harnesses can tell their tool loop may degrade.
    pub tools_lane_fallback: bool,
    /// True when the requested model was a virtual one (e.g. `teale/auto`) and
    /// the gateway resolved it to a concrete model. The caller can use this to
    /// decide whether a dispatch failure is recoverable by re-resolving with
    /// the failed model excluded.
    pub was_virtual_resolution: bool,
    /// True when the caller is authorized for the apmhelp employee-supply
    /// lane (#272): staff (account role) or active device member of the
    /// configured PIN. Lane requests may draw on confirmed-employee
    /// supply, strictly preferred over fleet.
    pub apmhelp_lane: bool,
}

/// Maximum number of times a virtual `teale/auto` request may cascade to a
/// different concrete model after dispatch failures. Bounded so a fully
/// degraded fleet still surfaces an error to the caller within one wall-clock
/// "request" instead of marching through every model in the catalog.
pub(crate) const MAX_AUTO_CASCADE_RETRIES: usize = 3;

#[cfg(test)]
pub(crate) fn prepare_chat_request(
    state: &AppState,
    headers: &HeaderMap,
    principal: &AuthPrincipal,
    req: Value,
) -> Result<PreparedChatRequest, GatewayError> {
    prepare_chat_request_excluding(state, headers, principal, req, &[])
}

pub(crate) fn prepare_chat_request_excluding(
    state: &AppState,
    headers: &HeaderMap,
    principal: &AuthPrincipal,
    mut req: Value,
    excluded_models: &[String],
) -> Result<PreparedChatRequest, GatewayError> {
    // Parse the inbound request loosely so we can copy pass-through fields.
    let mut parsed: ChatCompletionRequest = serde_json::from_value(req.clone())
        .map_err(|e| GatewayError::BadRequest(format!("invalid request body: {}", e)))?;
    let Some(requested_model) = parsed.model.clone() else {
        return Err(GatewayError::BadRequest("`model` is required".into()));
    };

    // Catalog lookup.
    let mut catalog_model = resolve_requested_model(state, &requested_model)
        .ok_or_else(|| unresolved_model_error(state, &requested_model))?;
    let was_virtual_resolution = catalog_model.is_virtual;

    let floor = &state.config.scheduler.per_model_floor;

    // One completion budget for every context estimate: the client's
    // max_tokens, else DEFAULT_COMPLETION_BUDGET. Computed once here; the
    // budget clamp below can only lower it.
    let client_max_tokens = parsed.max_tokens;
    let mut completion_budget = completion_budget_for(client_max_tokens);

    // Virtual model resolution (e.g. `teale/auto`). Estimate required context
    // from the inbound messages + completion budget, then ask the catalog for
    // the smallest concrete model that fits and has healthy supply.
    // Resolution is strict per project policy — no silent downgrade; on miss
    // we 503.
    let mut tools_lane_fallback = false;
    if catalog_model.is_virtual {
        let required_ctx = estimate_required_context(&parsed, completion_budget);
        let auto_profile = infer_auto_route_profile(headers, &parsed);
        let required_supported_parameters = required_auto_supported_parameters(&parsed);
        let registry = state.registry.clone();
        let mut excluded_with_hidden =
            Vec::with_capacity(excluded_models.len() + HIDDEN_MODEL_IDS.len());
        excluded_with_hidden.extend(excluded_models.iter().cloned());
        excluded_with_hidden.extend(HIDDEN_MODEL_IDS.iter().map(|id| (*id).to_string()));
        // Match the post-resolution floor check (`loaded_count` below):
        // count only devices that have the model loaded right now, not
        // ones whose only claim is `Swappable`. Otherwise resolve_auto
        // can pick a model with theoretical-only supply (weights on
        // disk, RAM available) and the floor check then 503s the
        // request even though a different model with actual loaded
        // supply would have served it.
        let eligible_supply = |id: &str, need_ctx: u32| -> u32 {
            registry
                .eligible_devices(id)
                .into_iter()
                .filter(|device| {
                    crate::registry::model_matches_any(id, &device.capabilities.loaded_models)
                })
                .filter(|device| {
                    device
                        .capabilities
                        .effective_context
                        .map(|have| have >= need_ctx)
                        .unwrap_or(true)
                })
                .count() as u32
        };
        let mut resolved = resolve_auto(
            &state.catalog,
            required_ctx,
            auto_profile,
            &required_supported_parameters,
            eligible_supply,
            (floor.small, floor.large),
            &excluded_with_hidden,
        )
        .cloned();
        if resolved.is_none() && !required_supported_parameters.is_empty() {
            // Tools-lane failover: no model advertising the required
            // parameters (tools/tool_choice) has healthy loaded supply (e.g.
            // the sole tools-capable supplier wedged). teale/auto's contract
            // is best-available routing — re-resolve against the full pool
            // instead of 503ing the request.
            resolved = resolve_auto(
                &state.catalog,
                required_ctx,
                auto_profile,
                &[],
                eligible_supply,
                (floor.small, floor.large),
                &excluded_with_hidden,
            )
            .cloned();
            if resolved.is_some() {
                tools_lane_fallback = true;
                warn!(
                    virtual_id = %catalog_model.id,
                    required_params = ?required_supported_parameters,
                    "teale/auto: no tools-capable supply; failing over to the generic pool"
                );
                metrics::REQUESTS_TOTAL
                    .with_label_values(&[&catalog_model.id, "tools_lane_fallback"])
                    .inc();
            }
        }
        let resolved = resolved.ok_or_else(|| {
            metrics::REQUESTS_TOTAL
                .with_label_values(&[&catalog_model.id, "no_supply"])
                .inc();
            metrics::ELIGIBILITY_DENIED_TOTAL
                .with_label_values(&[&catalog_model.id, "resolve_empty"])
                .inc();
            GatewayError::NoEligibleDevice(format!(
                "{} (required_ctx={})",
                catalog_model.id, required_ctx
            ))
        })?;
        info!(
            virtual_id = %catalog_model.id,
            resolved_id = %resolved.id,
            required_ctx,
            auto_profile = auto_profile.as_str(),
            "teale/auto resolved"
        );
        metrics::REQUESTS_TOTAL
            .with_label_values(&[&catalog_model.id, "resolved"])
            .inc();
        catalog_model = resolved;
    }

    // Per-model fleet floor: if we don't have enough healthy devices, 503.
    let required = if is_large(catalog_model.params_b) {
        floor.large
    } else {
        floor.small
    };
    if state.registry.loaded_count(&catalog_model.id) < required {
        metrics::REQUESTS_TOTAL
            .with_label_values(&[&catalog_model.id, "no_supply"])
            .inc();
        metrics::ELIGIBILITY_DENIED_TOTAL
            .with_label_values(&[
                &catalog_model.id,
                state.registry.deny_reason(&catalog_model.id),
            ])
            .inc();
        return Err(GatewayError::NoEligibleDevice(catalog_model.id));
    }

    let streaming = parsed.stream.unwrap_or(false);
    let consumer = consumer_principal(principal);

    // Pre-flight budget clamp — ledger must never go negative. Instead of
    // rejecting when the paying device (or share-key) can't cover a full
    // catalog-max reservation, we clamp `max_tokens` down to what the
    // effective budget can afford and forward that clamp to the upstream
    // request. Only reject when the budget can't cover the prompt itself
    // plus at least one completion token. The catalog max_output_tokens is
    // a ceiling, never a default: a request that omitted max_tokens keeps
    // omitting it unless the budget cannot cover the ceiling.
    let mut requested_max_tokens = client_max_tokens;
    if let (Some(consumer_p), Some(pool)) = (consumer.as_ref(), state.db.as_ref()) {
        // Compute the spending ceiling for this principal:
        //   Device → wallet balance.
        //   Share-key (funded=1) → pre-funded pool remainder.
        //   Share-key (funded=0, legacy) → min(pool remainder, issuer wallet).
        //     (Old semantics where the pool was just a cap on issuer spend.)
        let effective_budget = match consumer_p {
            ledger::ConsumerPrincipal::Share {
                key_id,
                issuer_device_id,
            } => {
                let pool_remaining = share_key_remaining(pool, key_id).unwrap_or(0);
                if share_key_is_funded(pool, key_id) {
                    pool_remaining
                } else {
                    let issuer_balance =
                        ledger::get_balance(pool, issuer_device_id).balance_credits;
                    pool_remaining.min(issuer_balance)
                }
            }
            ledger::ConsumerPrincipal::Device(d) => ledger::get_balance(pool, d).balance_credits,
            ledger::ConsumerPrincipal::Account {
                account_user_id,
                api_key_id,
            } => {
                let account_balance = ledger::account_balance_credits(pool, account_user_id);
                let key_remaining = api_key_id
                    .as_deref()
                    .and_then(|k| ledger::api_key_remaining_limit(pool, k))
                    .unwrap_or(i64::MAX);
                account_balance.min(key_remaining)
            }
        };

        match compute_clamp(&catalog_model, &parsed, effective_budget) {
            Ok(decision) => {
                let effective_max = u32::try_from(decision.effective_max).unwrap_or(u32::MAX);
                if should_forward_clamped_max_tokens(client_max_tokens, &decision) {
                    // Rewrite `max_tokens` on the outbound JSON so the
                    // supplier honors the clamp.
                    if let Some(obj) = req.as_object_mut() {
                        obj.insert(
                            "max_tokens".into(),
                            Value::Number(serde_json::Number::from(effective_max)),
                        );
                    }
                    parsed.max_tokens = Some(effective_max);
                }
                if client_max_tokens.is_some() {
                    requested_max_tokens = Some(effective_max);
                }
                completion_budget = completion_budget.min(effective_max);
                if decision.clamped {
                    debug!(
                        model = %catalog_model.id,
                        client_max = decision.client_max,
                        effective_max = decision.effective_max,
                        effective_budget = effective_budget,
                        "clamped max_tokens to fit budget"
                    );
                }
            }
            Err(required) => {
                return Err(GatewayError::InsufficientCredits {
                    balance: effective_budget,
                    required,
                });
            }
        }
    }

    // Context budget for the scheduler's effective_context filter: the same
    // completion budget teale/auto resolved with (only ever lowered by the
    // budget clamp), never the catalog ceiling.
    let required_ctx = estimate_required_context(&parsed, completion_budget);
    let prompt_tokens = estimate_prompt_tokens(&parsed);
    let billing_prompt_estimate = prompt_tokens_estimate(&parsed);
    let preferred_node_ids = preferred_linked_node_ids(state, headers, principal);

    let apmhelp_lane = apmhelp_lane_request(state, principal);

    Ok(PreparedChatRequest {
        catalog_model,
        req_body: req,
        consumer,
        required_ctx,
        prompt_tokens,
        prompt_tokens_estimate: billing_prompt_estimate,
        requested_max_tokens,
        preferred_node_ids,
        streaming,
        was_virtual_resolution,
        tools_lane_fallback,
        apmhelp_lane,
    })
}

/// Outcome of the pre-flight budget clamp. Public so unit tests can pin the
/// arithmetic down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClampDecision {
    /// The value we'll force onto the outbound `max_tokens`. Always ≥1.
    pub effective_max: u64,
    /// What the client asked for (or implied via the catalog's hard ceiling).
    pub client_max: u64,
    /// True iff `effective_max < client_max` — i.e. budget bit us.
    pub clamped: bool,
}

/// Whether the clamped `max_tokens` goes onto the outbound request. A
/// client-supplied value is always rewritten (it may have been lowered to
/// the catalog ceiling or the budget). An omitted one stays omitted unless
/// the budget cannot cover the catalog ceiling: then the cap is what keeps
/// the reservation honest.
pub(crate) fn should_forward_clamped_max_tokens(
    client_max_tokens: Option<u32>,
    decision: &ClampDecision,
) -> bool {
    client_max_tokens.is_some() || decision.clamped
}

/// Completion budget used for every context estimate of one request.
pub(crate) fn completion_budget_for(client_max_tokens: Option<u32>) -> u32 {
    client_max_tokens.unwrap_or(DEFAULT_COMPLETION_BUDGET)
}

/// Compute the clamp. Returns `Err(min_required_credits)` when the budget
/// can't cover the prompt plus at least one completion token; otherwise an
/// accepted decision.
pub(crate) fn compute_clamp(
    model: &CatalogModel,
    req: &ChatCompletionRequest,
    effective_budget: i64,
) -> Result<ClampDecision, i64> {
    let prompt_tokens_est = prompt_tokens_estimate(req);
    let prompt_cost = ledger::cost_credits(
        prompt_tokens_est,
        0,
        model.prompt_price_usd(),
        model.completion_price_usd(),
    );
    let one_out_cost =
        ledger::cost_credits(0, 1, model.prompt_price_usd(), model.completion_price_usd());
    let min_required = prompt_cost.saturating_add(one_out_cost);
    if effective_budget < min_required {
        return Err(min_required);
    }

    let catalog_max = model.max_output_tokens as u64;
    let client_max = req
        .max_tokens
        .map(|v| v as u64)
        .unwrap_or(catalog_max)
        .min(catalog_max)
        .max(1);
    let affordable_out = affordable_out_tokens(model, effective_budget - prompt_cost);
    let effective_max = client_max.min(affordable_out).max(1);
    Ok(ClampDecision {
        effective_max,
        client_max,
        clamped: effective_max < client_max,
    })
}

/// Rough prompt-tokens estimate: `bytes/4 + 16` (fixed padding for role /
/// control tokens upstream will add). Conservative over-estimate for English —
/// keeps our reservation on the safe side of actual tokenizer output.
fn prompt_tokens_estimate(req: &ChatCompletionRequest) -> u64 {
    let prompt_bytes: usize = req
        .messages
        .iter()
        .map(|m| match &m.content {
            Value::String(s) => s.len(),
            other => other.to_string().len(),
        })
        .sum();
    size_tokens_estimate(prompt_bytes as u64)
}

/// Token estimate from a text size: `bytes/4` rounded up, `+ 16`. The
/// ceiling for billed input (`prompt_tokens_estimate`) and, under
/// `[billing] output_count = "size_floor"`, the floor for billed output.
pub(crate) fn size_tokens_estimate(bytes: u64) -> u64 {
    bytes.div_ceil(4) + 16
}

/// Given a remaining credit budget after the prompt has been accounted for,
/// return the largest completion-token count that still fits. Floored at 1
/// so the caller can always allow at least one token of response; the caller
/// is responsible for catching the "budget can't cover prompt + 1 token" case
/// up front.
fn affordable_out_tokens(model: &CatalogModel, remaining_after_prompt: i64) -> u64 {
    if remaining_after_prompt <= 0 {
        return 1;
    }
    let completion_price_credits = model.completion_price_usd() * 1_000_000.0;
    if completion_price_credits <= 0.0 {
        // Free completion: the catalog ceiling is the only bound — let the
        // rest of the clamp handle that via min(catalog_max, ...).
        return u64::MAX;
    }
    let affordable = (remaining_after_prompt as f64 / completion_price_credits).floor();
    (affordable as i64).max(1) as u64
}

/// Rough estimate of the context window a request will consume. Used only
/// for `teale/auto` resolution and scheduler `min_context` filter — NOT for
/// hard request validation (the gateway still trusts nodes to honor their
/// advertised n_ctx).
///
/// char_count/4 is a widely-used "fair-enough" heuristic; it over-estimates
/// for CJK and under-estimates for code. We don't pad with a safety margin
/// because that pushes otherwise-legal requests (e.g. exactly 16k prompt
/// + completion on a 16k-catalog model) past the ceiling and forces a 503.
pub(crate) fn estimate_prompt_tokens(req: &ChatCompletionRequest) -> u32 {
    let prompt_chars: usize = req
        .messages
        .iter()
        .map(|m| match &m.content {
            Value::String(s) => s.len(),
            other => other.to_string().len(),
        })
        .sum();
    (prompt_chars / 4) as u32
}

/// Heavy-hold classification (#247). A request is heavy when its
/// estimated prompt OR its requested output is large: both halves
/// matter, because the observed cap deaths were modest-cache-warm
/// prompts asking for 6k+ token answers beside 25-66k residents.
/// Prompt estimate assumes a cold cache; CCC runs ~97% warm, but the
/// decode side is what starves, so counting warm prompts as heavy is
/// the safe direction.
pub(crate) fn is_heavy_request(
    prompt_tokens: u32,
    max_tokens: Option<u32>,
    reliability: &crate::config::ReliabilityConfig,
) -> bool {
    if !reliability.heavy_hold {
        return false;
    }
    prompt_tokens >= reliability.heavy_hold_prompt_tokens
        || max_tokens.unwrap_or(0) >= reliability.heavy_hold_max_tokens
}

/// Backend 4xx classification. llama-server client errors arrive as
/// InternalError-coded InferenceError messages whose text carries the
/// backend status line ("backend returned 400 Bad Request: {...}"). A 4xx
/// is a request-shape problem - never device failure - so it must not
/// quarantine the device, and it is never retriable: the same prompt
/// refuses identically on every attempt.
pub(crate) fn is_backend_client_error(message: &str) -> bool {
    message.contains("exceed_context_size") || message.contains("backend returned 4")
}

/// Prompt estimate plus the request's completion budget (see
/// [`completion_budget_for`]).
pub(crate) fn estimate_required_context(
    req: &ChatCompletionRequest,
    completion_budget: u32,
) -> u32 {
    estimate_prompt_tokens(req).saturating_add(completion_budget)
}

fn infer_auto_route_profile(headers: &HeaderMap, req: &ChatCompletionRequest) -> AutoRouteProfile {
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let has_agent_user_agent = [
        "openclaw",
        "hermes",
        "codex",
        "claude-code",
        "cline",
        "roo",
        "aider",
    ]
    .iter()
    .any(|needle| user_agent.contains(needle));

    let prompt_chars: usize = req
        .messages
        .iter()
        .map(|m| match &m.content {
            Value::String(s) => s.len(),
            other => other.to_string().len(),
        })
        .sum();

    let has_agent_bootstrap_marker = req.messages.iter().any(|m| {
        let content = match &m.content {
            Value::String(s) => s.as_str(),
            _ => return false,
        };
        [
            "AGENTS.md",
            "TOOLS.md",
            "SOUL.md",
            "HEARTBEAT.md",
            "workspace",
            "repo-level reasoning",
        ]
        .iter()
        .any(|needle| content.contains(needle))
    });

    if has_agent_bootstrap_marker
        || req.tools.is_some()
        || req.tool_choice.is_some()
        || (prompt_chars >= 12_000 && completion_budget_for(req.max_tokens) >= 4096)
        || (has_agent_user_agent && prompt_chars >= 4_000)
    {
        AutoRouteProfile::AgentHarness
    } else {
        AutoRouteProfile::Generic
    }
}

fn required_auto_supported_parameters(req: &ChatCompletionRequest) -> Vec<&'static str> {
    let mut required = Vec::new();
    if req
        .tools
        .as_ref()
        .map(|tools| match tools {
            Value::Array(items) => !items.is_empty(),
            Value::Null => false,
            _ => true,
        })
        .unwrap_or(false)
    {
        required.push("tools");
    }
    if req.tool_choice.is_some() {
        required.push("tool_choice");
    }
    required
}

fn preferred_linked_node_ids(
    state: &AppState,
    headers: &HeaderMap,
    principal: &AuthPrincipal,
) -> Vec<String> {
    let enabled = headers
        .get("x-teale-prefer-linked-device")
        .and_then(|v| v.to_str().ok())
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    if !enabled {
        return Vec::new();
    }
    let PrincipalKind::ApiKey {
        account_user_id, ..
    } = &principal.kind
    else {
        return Vec::new();
    };
    let Some(pool) = state.db.as_ref() else {
        return Vec::new();
    };
    ledger::account_device_ids(pool, account_user_id).unwrap_or_default()
}

/// Remaining credits on a share-key (budget - consumed), or None if the key
/// can't be looked up — in that case we fall through and let the auth layer
/// handle rejection.
fn share_key_remaining(pool: &crate::db::DbPool, key_id: &str) -> Option<i64> {
    let conn = pool.lock();
    conn.query_row(
        "SELECT budget_credits - consumed_credits FROM share_keys WHERE key_id = ?",
        [key_id],
        |r| r.get::<_, i64>(0),
    )
    .ok()
}

/// Whether a share-key has been migrated to the pre-funded-pool model.
/// Returns true for `funded=1`; false for `funded=0` or lookup failure (the
/// safer default — legacy semantics fall back to debiting the issuer wallet).
fn share_key_is_funded(pool: &crate::db::DbPool, key_id: &str) -> bool {
    let conn = pool.lock();
    conn.query_row(
        "SELECT funded FROM share_keys WHERE key_id = ?",
        [key_id],
        |r| r.get::<_, i64>(0),
    )
    .map(|f| f == 1)
    .unwrap_or(false)
}

/// Account sessions are for account management only — they never run
/// inference. Inference spend requires a device token or a programmatic API
/// key (which is where per-key budgets and usage rollups live).
pub(crate) fn reject_account_session(principal: &AuthPrincipal) -> Result<(), GatewayError> {
    if principal.account_session().is_some() {
        return Err(GatewayError::Forbidden(
            "account sessions cannot run inference; create an API key with /v1/keys".into(),
        ));
    }
    Ok(())
}

/// apmhelp lane authorization (#272): the caller is staff (an account
/// role on the configured PIN, via API key or account session) or an
/// active device member of it. One sqlite read per prepare; the lane is
/// disabled outright when no pin_id is configured.
pub(crate) fn apmhelp_lane_request(state: &AppState, principal: &AuthPrincipal) -> bool {
    let cfg = &state.config.apmhelp;
    if !cfg.lane_enabled() {
        return false;
    }
    let Some(pool) = state.db.as_ref() else {
        return false;
    };
    let account: Option<String> =
        if let Some((account_user_id, _session_id)) = principal.account_session() {
            Some(account_user_id.to_string())
        } else {
            principal
                .api_key()
                .map(|(_key_id, account_user_id, _role)| account_user_id.to_string())
        };
    if let Some(account) = account {
        if let Ok(Some(_role)) = crate::pins::role_of(pool, &cfg.pin_id, &account) {
            return true;
        }
    }
    if let Some(device_id) = principal.device_id() {
        if let Ok(Some(status)) = crate::pins::member_status(pool, &cfg.pin_id, device_id) {
            return status == "active";
        }
    }
    false
}

/// Build the ledger-facing consumer from an authenticated principal.
/// Static tokens don't settle (they pre-date the credit system), so we
/// return `None` for them.
pub(crate) fn consumer_principal(principal: &AuthPrincipal) -> Option<ledger::ConsumerPrincipal> {
    if let Some((issuer, key_id)) = principal.share_key() {
        return Some(ledger::ConsumerPrincipal::Share {
            issuer_device_id: issuer.to_string(),
            key_id: key_id.to_string(),
        });
    }
    if let Some((key_id, account_user_id, _role)) = principal.api_key() {
        return Some(ledger::ConsumerPrincipal::Account {
            account_user_id: account_user_id.to_string(),
            api_key_id: Some(key_id.to_string()),
        });
    }
    principal
        .device_id()
        .map(|d| ledger::ConsumerPrincipal::Device(d.to_string()))
}

/// Test helper: dispatch with heavy-hold classification read from the
/// request body's own `max_tokens` (absent = not a large requested output).
/// Request handlers use [`pick_and_dispatch_classified`] with the prepared
/// client value instead, so a budget-injected cap never makes a request
/// heavy.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn pick_and_dispatch(
    state: &AppState,
    catalog_model: &CatalogModel,
    req_body: &Value,
    exclude: &[String],
    min_context: Option<u32>,
    preferred_node_ids: &[String],
    apmhelp_lane: bool,
    prompt_tokens: u32,
    consumer_id: Option<&str>,
) -> Result<(mpsc::Receiver<SessionEvent>, String, String, bool), GatewayError> {
    let requested_max_tokens = req_body
        .get("max_tokens")
        .and_then(Value::as_u64)
        .map(|v| u32::try_from(v).unwrap_or(u32::MAX));
    pick_and_dispatch_classified(
        state,
        catalog_model,
        req_body,
        exclude,
        min_context,
        preferred_node_ids,
        apmhelp_lane,
        prompt_tokens,
        requested_max_tokens,
        consumer_id,
    )
    .await
    .map(|(rx, target_node, session_id, heavy, _relay_request_id)| {
        (rx, target_node, session_id, heavy)
    })
}

/// An open dispatch: the session's event stream, the serving node, the
/// relay session id, whether the request is heavy, and the relay request id
/// of this attempt (the `requestID` the node logs).
pub(crate) type DispatchedSession = (mpsc::Receiver<SessionEvent>, String, String, bool, String);

/// Times the pick+admit+session-open phase and records it as
/// `gateway_dispatch_seconds` on success, so Auto-vs-local latency work can
/// decompose TTFT into gateway overhead vs upstream connect+prefill.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn pick_and_dispatch_classified(
    state: &AppState,
    catalog_model: &CatalogModel,
    req_body: &Value,
    exclude: &[String],
    min_context: Option<u32>,
    preferred_node_ids: &[String],
    apmhelp_lane: bool,
    prompt_tokens: u32,
    requested_max_tokens: Option<u32>,
    consumer_id: Option<&str>,
) -> Result<DispatchedSession, GatewayError> {
    let dispatch_started = Instant::now();
    let out = pick_and_dispatch_inner(
        state,
        catalog_model,
        req_body,
        exclude,
        min_context,
        preferred_node_ids,
        apmhelp_lane,
        prompt_tokens,
        requested_max_tokens,
        consumer_id,
    )
    .await;
    if out.is_ok() {
        metrics::DISPATCH_SECONDS
            .with_label_values(&[&catalog_model.id, "traffic"])
            .observe(dispatch_started.elapsed().as_secs_f64());
    }
    out
}

#[allow(clippy::too_many_arguments)]
/// Conversation stickiness key: model + the conversation's first user
/// message. Turn N of a conversation carries turns 1..N-1 verbatim, so
/// the first user message is a stable per-conversation identity - cheap
/// to compute and never crosses conversations that merely share a system
/// prompt. None when there is no user turn (one-shot requests stick to
/// nothing, which is fine: there is no follow-up to accelerate).
pub(crate) fn convo_stickiness_key(model_id: &str, req_body: &Value) -> Option<String> {
    let messages = req_body.get("messages")?.as_array()?;
    for m in messages {
        if m.get("role")?.as_str()? != "user" {
            continue;
        }
        let text = match m.get("content")? {
            Value::String(s) => s.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join(""),
            _ => return None,
        };
        if text.is_empty() {
            return None;
        }
        let mut h = sha2::Sha256::new();
        use sha2::Digest;
        h.update(model_id.as_bytes());
        h.update(
            b"
",
        );
        h.update(text.as_bytes());
        return Some(hex::encode(h.finalize()));
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn pick_and_dispatch_inner(
    state: &AppState,
    catalog_model: &CatalogModel,
    req_body: &Value,
    exclude: &[String],
    min_context: Option<u32>,
    preferred_node_ids: &[String],
    apmhelp_lane: bool,
    prompt_tokens: u32,
    requested_max_tokens: Option<u32>,
    consumer_id: Option<&str>,
) -> Result<DispatchedSession, GatewayError> {
    // Rewrite the `model` field in the outbound payload to the canonical
    // OpenRouter id we advertise, in case the client used an alias.
    let mut outbound: ChatCompletionRequest = serde_json::from_value(req_body.clone())
        .map_err(|e| GatewayError::BadRequest(format!("{}", e)))?;
    outbound.model = Some(catalog_model.id.clone());
    if let Some(effort) = &catalog_model.default_reasoning_effort {
        outbound
            .extra
            .entry("reasoning_effort".to_string())
            .or_insert_with(|| Value::String(effort.clone()));
    }
    // OpenRouter explicitly requires the `usage` block on every response,
    // including streamed ones. Force `stream_options.include_usage=true` on
    // the outbound request so upstream emits a final usage chunk we can
    // forward — overriding any value the caller sent (we don't want clients
    // opting out of the thing OR needs).
    outbound.stream_options = Some(serde_json::json!({ "include_usage": true }));

    let request_heavy = is_heavy_request(
        estimate_prompt_tokens(&outbound),
        requested_max_tokens,
        &state.config.reliability,
    );
    let mut excluded: Vec<String> = exclude.to_vec();
    // Conversation supplier stickiness: follow-up turns prefer the node
    // that served this conversation before, reusing its slot KV instead
    // of re-prefilling the growing context (the bimodal 0.4s-vs-0.9s
    // follow-up split measured 2026-09-08).
    let convo_key = convo_stickiness_key(&catalog_model.id, req_body);
    let mut last_dispatch_error: Option<String> = None;
    let mut heavy_refused = false;
    let cold_start_grace = single_supplier_large_cold_start_grace(state, catalog_model);
    let mut dispatch_grace_failures = 0u32;
    // Relay open should succeed almost immediately for a connected peer.
    // Keep this much tighter than the TTFT budget so a dead/stuck node
    // doesn't consume the entire request before we even hand off inference.
    let ttft_deadline_seconds =
        ttft_deadline_seconds_for_model(&state.config.reliability, catalog_model);
    let open_timeout = Duration::from_secs(ttft_deadline_seconds.min(4));
    // The cold-start grace loop is bounded by wall clock, not by a retry
    // count: another open attempt plus its backoff must still finish inside
    // request_timeout_seconds.
    let grace_started = Instant::now();
    let grace_budget = Duration::from_secs(state.config.reliability.request_timeout_seconds);
    let grace_allows_retry = || {
        cold_start_grace
            && grace_started.elapsed() + open_timeout + DISPATCH_GRACE_BACKOFF <= grace_budget
    };

    loop {
        // Supply pool by lane (#272): the default lane draws fleet supply
        // only; the apmhelp lane adds confirmed-employee supply and
        // STRICTLY prefers it - when any employee device can serve the
        // model, fleet devices are not candidates this attempt.
        let candidates = if apmhelp_lane {
            let pool = state.registry.eligible_supply(&catalog_model.id, true);
            let employees: Vec<_> = pool.iter().filter(|d| d.employee).cloned().collect();
            if employees.is_empty() {
                pool
            } else {
                employees
            }
        } else {
            state.registry.eligible_devices(&catalog_model.id)
        };
        // Context-ceiling refusal: when every eligible supplier advertises
        // an effective_context below the request's full claim, the backend
        // refuses with a pre-first-token 400 on EVERY attempt - dispatching
        // buys a guaranteed failure cycle. Refuse non-retriably instead.
        // The claim is prompt + completion budget (required_ctx, passed as
        // min_context) - the same quantity the scheduler filters on - not
        // the prompt alone: a prompt that fits but whose prompt+max_tokens
        // does not is just as undispatchable, and must fail loud and
        // terminal here rather than fall through to a retriable-looking
        // "no eligible device" (hz4g's 02:29-02:57Z ghost hunt).
        // Nodes that omit effective_context are trusted (absent == unknown).
        let claim = min_context.unwrap_or(prompt_tokens) as u64;
        let mut fits: Vec<crate::registry::DeviceState> = Vec::new();
        let mut max_ceiling = 0u32;
        let mut saw_ceiling = false;
        for d in candidates.into_iter() {
            match d.capabilities.effective_context {
                Some(ctx) if (ctx as u64) < claim => {
                    saw_ceiling = true;
                    max_ceiling = max_ceiling.max(ctx);
                }
                _ => fits.push(d),
            }
        }
        if fits.is_empty() && saw_ceiling {
            return Err(GatewayError::PromptExceedsContext {
                model: catalog_model.id.clone(),
                estimated: claim as u32,
                ceiling: max_ceiling,
            });
        }
        let candidates = fits;
        let preferred_candidates: Vec<_> = if preferred_node_ids.is_empty() {
            Vec::new()
        } else {
            candidates
                .iter()
                .filter(|candidate| {
                    preferred_node_ids
                        .iter()
                        .any(|node_id| node_id == &candidate.node_id)
                })
                .cloned()
                .collect()
        };
        // Heavy-hold preference (#247): decode is a shared resource, so a
        // request landing beside an in-flight heavy starves. Every request
        // prefers a heavy-free device; for heavy requests the preference
        // becomes a hard gate at admit time below (refusal -> retriable
        // 503) because a co-scheduled heavy pair starves BOTH into the
        // stream cap, while a serialized retry finishes.
        let heavy_free =
            |list: &[crate::registry::DeviceState]| -> Vec<crate::registry::DeviceState> {
                let free: Vec<_> = list
                    .iter()
                    .filter(|c| state.registry.heavy_in_flight(&c.node_id) == 0)
                    .cloned()
                    .collect();
                if free.is_empty() {
                    list.to_vec()
                } else {
                    free
                }
            };
        let candidates = if state.config.reliability.heavy_hold {
            heavy_free(&candidates)
        } else {
            candidates
        };
        let preferred_candidates = if state.config.reliability.heavy_hold {
            heavy_free(&preferred_candidates)
        } else {
            preferred_candidates
        };
        // Slot-occupancy preference (#273): nodes self-report backend slot
        // busy/total in heartbeats (#288), which covers PIN-path and direct
        // sessions the gateway's own in-flight counters cannot see. Prefer
        // devices with a free self-reported slot so a light request does
        // not queue behind occupancy that is invisible from this side. A
        // device that does not report is never filtered out, and when
        // every candidate is full the full list stands - the signal lags
        // by one heartbeat, so it ranks, it never refuses.
        let slot_free =
            |list: &[crate::registry::DeviceState]| -> Vec<crate::registry::DeviceState> {
                let free: Vec<_> = list
                    .iter()
                    .filter(|c| {
                        match (
                            c.capabilities.backend_slots_busy,
                            c.capabilities.backend_slots_total,
                        ) {
                            (Some(busy), Some(total)) => busy < total,
                            _ => true,
                        }
                    })
                    .cloned()
                    .collect();
                if free.is_empty() {
                    list.to_vec()
                } else {
                    free
                }
            };
        let candidates = slot_free(&candidates);
        let preferred_candidates = slot_free(&preferred_candidates);
        // Stickiness composes last so it can only pick among nodes that
        // already passed every hard gate and every other preference; it
        // never forces a request onto a heavy-carrying or slot-full node,
        // and a sticky node excluded by an earlier failed attempt this
        // request is skipped rather than retried.
        let sticky: Option<String> = convo_key
            .as_deref()
            .and_then(|key| state.registry.convo_node(key))
            .filter(|node| !excluded.contains(node));
        let sticky_of =
            |list: &[crate::registry::DeviceState]| -> Vec<crate::registry::DeviceState> {
                match &sticky {
                    Some(node) => {
                        let hit: Vec<crate::registry::DeviceState> = list
                            .iter()
                            .filter(|c| &c.node_id == node)
                            .cloned()
                            .collect();
                        if hit.is_empty() {
                            list.to_vec()
                        } else {
                            hit
                        }
                    }
                    None => list.to_vec(),
                }
            };
        let candidates = sticky_of(&candidates);
        let preferred_candidates = sticky_of(&preferred_candidates);
        let target_node = match state
            .scheduler
            .pick(
                &preferred_candidates,
                &catalog_model.id,
                &excluded,
                &state.registry,
                min_context,
            )
            .or_else(|| {
                state.scheduler.pick(
                    &candidates,
                    &catalog_model.id,
                    &excluded,
                    &state.registry,
                    min_context,
                )
            }) {
            Some(selected) => selected.node_id.clone(),
            None => {
                return Err(match last_dispatch_error {
                    Some(message) => GatewayError::AllUpstreamsFailed(message),
                    None if heavy_refused => {
                        GatewayError::HeavyContention(catalog_model.id.clone())
                    }
                    None if state.config.reliability.saturation_429
                        && state.scheduler.saturated(
                            &candidates,
                            &catalog_model.id,
                            &excluded,
                            &state.registry,
                            min_context,
                        ) =>
                    {
                        metrics::ELIGIBILITY_DENIED_TOTAL
                            .with_label_values(&[&catalog_model.id, "at_capacity"])
                            .inc();
                        GatewayError::AtCapacity(catalog_model.id.clone())
                    }
                    None => {
                        metrics::ELIGIBILITY_DENIED_TOTAL
                            .with_label_values(&[&catalog_model.id, "dispatch_exhausted"])
                            .inc();
                        GatewayError::NoEligibleDevice(catalog_model.id.clone())
                    }
                });
            }
        };

        // Bump live in-flight counters so the next pick_and_dispatch sees
        // this node as busier. Heavy-hold gate (#247): a heavy request is
        // refused when the device already carries a heavy - the refusal is
        // atomic with the increment, so racing heavy dispatches cannot both
        // pass. Use a scope guard so the counters roll back if any of the
        // dispatch steps below fail before we successfully hand off a
        // Receiver to the caller (otherwise an open/send failure would
        // leave the counters permanently elevated).
        // Hold ownership (#247 follow-up): the consumer's stable identity,
        // else the conversation key. A consumer's own parallel heavies
        // share the hold (slot-capped) instead of self-refusing - the
        // 2026-09-08 qqqs groundings, where one opencode session's parallel
        // build requests contended as if they were different consumers.
        let owner_key = consumer_id.or(convo_key.as_deref());
        if !state.registry.admit(&target_node, request_heavy, owner_key) {
            metrics::HEAVY_HOLD_REFUSED.inc();
            info!(
                device = %target_node,
                model = %catalog_model.id,
                req_owner = %crate::registry::owner_tag(owner_key),
                "heavy-hold: refusing to co-schedule a heavy beside the in-flight heavy"
            );
            heavy_refused = true;
            excluded.push(target_node);
            continue;
        }
        state
            .registry
            .note_model_in_flight(&target_node, &catalog_model.id);
        let inc_guard = InFlightGuard::new(
            state.registry.clone(),
            target_node.clone(),
            request_heavy,
            catalog_model.id.clone(),
        );

        // Open a relay session.
        let session_id = match state.relay.open_session(&target_node, open_timeout).await {
            Ok(session_id) => session_id,
            Err(e) => {
                let message = format!("relay open: {}", e);
                warn!(
                    device = %target_node,
                    "dispatch failed before session hand-off: {}",
                    message
                );
                if grace_allows_retry() {
                    dispatch_grace_failures += 1;
                    last_dispatch_error = Some(message);
                    info!(
                        device = %target_node,
                        attempt = dispatch_grace_failures,
                        "retrying same device after large-model cold-start dispatch failure"
                    );
                    tokio::time::sleep(DISPATCH_GRACE_BACKOFF).await;
                    metrics::RETRIES_TOTAL
                        .with_label_values(&["single_supplier_dispatch_grace_retry"])
                        .inc();
                    continue;
                }
                state.registry.quarantine_for(
                    &target_node,
                    state.config.reliability.quarantine_seconds,
                    "stream_dispatch_relay_open_failed",
                );
                excluded.push(target_node);
                last_dispatch_error = Some(message);
                continue;
            }
        };

        // Register a PendingSession and start pumping.
        let (tx, rx) = mpsc::channel::<SessionEvent>(SESSION_CHANNEL_CAPACITY);
        let request_id = Uuid::new_v4().to_string();
        state.relay.register_session(PendingSession {
            request_id: request_id.clone(),
            device_node_id: target_node.clone(),
            session_id: session_id.clone(),
            chunks_tx: tx,
        });

        // Send the inferenceRequest.
        let ir = ClusterMessage::InferenceRequest(Box::new(InferenceRequestPayload {
            request_id: request_id.clone(),
            request: outbound.clone(),
            streaming: true,
        }));
        if let Err(e) = state.relay.send_cluster(&target_node, &session_id, &ir) {
            let message = format!("relay send: {}", e);
            warn!(
                device = %target_node,
                "dispatch failed before session hand-off: {}",
                message
            );
            state.relay.close_session(&target_node, &session_id);
            if grace_allows_retry() {
                dispatch_grace_failures += 1;
                last_dispatch_error = Some(message);
                info!(
                    device = %target_node,
                    attempt = dispatch_grace_failures,
                    "retrying same device after large-model cold-start dispatch failure"
                );
                tokio::time::sleep(DISPATCH_GRACE_BACKOFF).await;
                metrics::RETRIES_TOTAL
                    .with_label_values(&["single_supplier_dispatch_grace_retry"])
                    .inc();
                continue;
            }
            state.registry.quarantine_for(
                &target_node,
                state.config.reliability.quarantine_seconds,
                "stream_dispatch_relay_send_failed",
            );
            excluded.push(target_node);
            last_dispatch_error = Some(message);
            continue;
        }

        // Successful hand-off; caller is responsible for dec_in_flight when
        // the session closes. Defuse the guard so we don't decrement here.
        inc_guard.defuse();
        if let Some(key) = &convo_key {
            crate::metrics::CONVO_STICKINESS
                .with_label_values(&[if sticky.as_deref() == Some(target_node.as_str()) {
                    "hit"
                } else {
                    "miss"
                }])
                .inc();
            state.registry.note_convo(key, &target_node);
        }
        return Ok((rx, target_node, session_id, request_heavy, request_id));
    }
}

/// Decrements the in-flight counter on drop. Defuse() opts out if the
/// caller will handle the decrement itself.
struct InFlightGuard {
    registry: Option<std::sync::Arc<crate::registry::Registry>>,
    node_id: String,
    heavy: bool,
    model: String,
}

impl InFlightGuard {
    fn new(
        registry: std::sync::Arc<crate::registry::Registry>,
        node_id: String,
        heavy: bool,
        model: String,
    ) -> Self {
        Self {
            registry: Some(registry),
            node_id,
            heavy,
            model,
        }
    }
    fn defuse(mut self) {
        self.registry = None;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Some(r) = self.registry.take() {
            r.release_model_in_flight(&self.node_id, &self.model);
            r.dec_in_flight(&self.node_id, self.heavy);
        }
    }
}

/// Closes the relay session and releases the in-flight counters on ANY exit
/// path from a streaming/buffered response - including the generator being
/// dropped mid-await when the client disconnects during a long prefill.
/// Without this, a client kill never becomes a relayClose toward the node:
/// the backend keeps prefilling an orphaned request and holds its slot
/// until it finishes (#276).
pub(crate) struct SessionCleanup {
    relay: crate::relay_client::RelayHandle,
    registry: std::sync::Arc<crate::registry::Registry>,
    node_id: String,
    session_id: String,
    heavy: bool,
    model: String,
    armed: bool,
}

impl SessionCleanup {
    pub(crate) fn new(
        state: &AppState,
        node_id: &str,
        session_id: &str,
        heavy: bool,
        model: &str,
    ) -> Self {
        Self {
            relay: state.relay.clone(),
            registry: state.registry.clone(),
            node_id: node_id.to_string(),
            session_id: session_id.to_string(),
            heavy,
            model: model.to_string(),
            armed: true,
        }
    }

    /// Run the cleanup now (normal exit path) and disarm the Drop impl.
    pub(crate) fn run_now(mut self) {
        self.relay.close_session(&self.node_id, &self.session_id);
        self.registry
            .release_model_in_flight(&self.node_id, &self.model);
        self.registry.dec_in_flight(&self.node_id, self.heavy);
        self.armed = false;
    }
}

impl Drop for SessionCleanup {
    fn drop(&mut self) {
        if self.armed {
            self.relay.close_session(&self.node_id, &self.session_id);
            self.registry
                .release_model_in_flight(&self.node_id, &self.model);
            self.registry.dec_in_flight(&self.node_id, self.heavy);
        }
    }
}

#[cfg(test)]
mod session_cleanup_tests {
    use super::SessionCleanup;
    use crate::registry::Registry;

    fn armed_cleanup(heavy: bool) -> (SessionCleanup, std::sync::Arc<Registry>) {
        let registry = Registry::new(crate::config::ReliabilityConfig::default());
        assert!(registry.admit("node1", heavy, None));
        assert_eq!(registry.in_flight("node1"), 1);
        let cleanup = SessionCleanup {
            relay: crate::relay_client::RelayHandle::dummy_for_tests(),
            registry: registry.clone(),
            node_id: "node1".to_string(),
            session_id: "sess-1".to_string(),
            heavy,
            model: "test/model".to_string(),
            armed: true,
        };
        (cleanup, registry)
    }

    /// #276 regression: a dropped response future (client kill mid-prefill)
    /// must still close the session and release the in-flight counters.
    #[test]
    fn drop_without_run_now_releases_in_flight() {
        let (cleanup, registry) = armed_cleanup(true);
        assert_eq!(registry.heavy_in_flight("node1"), 1);
        drop(cleanup);
        assert_eq!(registry.in_flight("node1"), 0);
        assert_eq!(registry.heavy_in_flight("node1"), 0);
        // The released heavy must immediately re-admit (heavy-hold cleared).
        assert!(registry.admit("node1", true, None));
    }

    /// Normal exit runs cleanup once; the later Drop must not double-dec.
    #[test]
    fn run_now_disarms_drop() {
        let (cleanup, registry) = armed_cleanup(false);
        cleanup.run_now();
        assert_eq!(registry.in_flight("node1"), 0);
        // run_now consumed the guard; dec happened exactly once. Re-admit and
        // confirm no phantom decrement from a lingering guard exists.
        assert!(registry.admit("node1", false, None));
        assert_eq!(registry.in_flight("node1"), 1);
    }
}

/// Billing basis for a completed request, shared by every request path so
/// streaming, buffered and Anthropic requests bill identically.
///
/// Completion tokens are the gateway's own count of output-carrying chunks
/// (`chunk_carries_output`); a supplier-reported count (upstream `usage` or
/// the node's `tokens_out`) can only lower it, never raise it. Prompt
/// tokens are the supplier's `usage.prompt_tokens` capped at the gateway's
/// conservative estimate, or that estimate when the supplier reported none
/// (never 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BillableUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

impl BillableUsage {
    pub(crate) fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }

    /// The `usage` object reported to the client: exactly what is billed.
    /// Extra upstream fields (e.g. `prompt_tokens_details`) are kept.
    pub(crate) fn to_usage_json(self, upstream: Option<&Value>) -> Value {
        let mut usage = upstream
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        usage.insert("prompt_tokens".into(), self.prompt_tokens.into());
        usage.insert("completion_tokens".into(), self.completion_tokens.into());
        usage.insert("total_tokens".into(), self.total_tokens().into());
        Value::Object(usage)
    }
}

pub(crate) fn billable_usage(
    upstream_usage: Option<&Value>,
    reported_completion_tokens: Option<u32>,
    observed_completion_tokens: u64,
    prompt_tokens_estimate: u64,
) -> BillableUsage {
    let usage_field = |key: &str| {
        upstream_usage
            .and_then(|usage| usage.get(key))
            .and_then(Value::as_u64)
    };
    let mut completion_tokens = observed_completion_tokens;
    if let Some(reported) = usage_field("completion_tokens") {
        completion_tokens = completion_tokens.min(reported);
    }
    if let Some(reported) = reported_completion_tokens {
        completion_tokens = completion_tokens.min(u64::from(reported));
    }
    let prompt_tokens = match usage_field("prompt_tokens") {
        Some(reported) => reported.min(prompt_tokens_estimate),
        None => prompt_tokens_estimate,
    };
    BillableUsage {
        prompt_tokens,
        completion_tokens: completion_tokens.max(1),
    }
}

/// [`billable_usage`] under the configured `[billing] output_count`.
///
/// `Chunks` (the default) is exactly `billable_usage`. `SizeFloor`, when the
/// backend reported `usage.completion_tokens`: the lower of that number and
/// the higher of the chunk-based count and the output's size estimate
/// ([`size_tokens_estimate`] of `output_bytes`). A backend that packs several
/// tokens into one chunk is then no longer cut down to its chunk count, and
/// one that over-reports is still held to what the size of its answer can
/// explain. With no backend count it is the `Chunks` rule. Never 0.
pub(crate) fn billable_usage_for(
    output_count: OutputCount,
    upstream_usage: Option<&Value>,
    reported_completion_tokens: Option<u32>,
    observed_completion_tokens: u64,
    output_bytes: u64,
    prompt_tokens_estimate: u64,
) -> BillableUsage {
    let chunks = billable_usage(
        upstream_usage,
        reported_completion_tokens,
        observed_completion_tokens,
        prompt_tokens_estimate,
    );
    let backend_completion_tokens = upstream_usage
        .and_then(|usage| usage.get("completion_tokens"))
        .and_then(Value::as_u64);
    match (output_count, backend_completion_tokens) {
        (OutputCount::SizeFloor, Some(backend)) => BillableUsage {
            completion_tokens: backend
                .min(
                    chunks
                        .completion_tokens
                        .max(size_tokens_estimate(output_bytes)),
                )
                .max(1),
            ..chunks
        },
        _ => chunks,
    }
}

/// Whether a streamed chunk carries generated output (content, reasoning
/// or a tool-call delta), as opposed to a role preamble, a bare
/// finish_reason or a usage-only chunk. This is the gateway's own
/// completion-token count for billing.
pub(crate) fn chunk_carries_output(chunk: &Value) -> bool {
    let delta = chunk.pointer("/choices/0/delta");
    let non_empty_text = |key: &str| {
        delta
            .and_then(|d| d.get(key))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    };
    let has_tool_calls = delta
        .and_then(|d| d.get("tool_calls"))
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty());
    non_empty_text("content")
        || non_empty_text("reasoning_content")
        || non_empty_text("reasoning")
        || has_tool_calls
}

/// Bytes of generated output in a streamed chunk: content, reasoning,
/// reasoning_content and tool-call argument text (the fields
/// `chunk_carries_output` looks at, without tool-call names).
pub(crate) fn chunk_output_bytes(chunk: &Value) -> u64 {
    let Some(delta) = chunk.pointer("/choices/0/delta") else {
        return 0;
    };
    let text_len = |v: Option<&Value>| v.and_then(Value::as_str).map_or(0, str::len) as u64;
    let tool_args: u64 = delta
        .get("tool_calls")
        .and_then(Value::as_array)
        .map_or(0, |calls| {
            calls
                .iter()
                .map(|call| text_len(call.pointer("/function/arguments")))
                .sum()
        });
    text_len(delta.get("content"))
        + text_len(delta.get("reasoning"))
        + text_len(delta.get("reasoning_content"))
        + tool_args
}

/// A request the ledger settled: its `ref_request_id` and the credits
/// priced for the billed tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Settlement {
    pub id: String,
    pub cost: i64,
}

/// Debit the consumer for a completed request (Teale Credits). Returns the
/// settlement when the ledger took it.
pub(crate) fn settle_completed(
    state: &AppState,
    consumer: &ledger::ConsumerPrincipal,
    provider: &str,
    catalog_model: &CatalogModel,
    billed: BillableUsage,
    relay_request_id: &str,
) -> Option<Settlement> {
    let pool = state.db.as_ref()?;
    let cost = ledger::cost_credits(
        billed.prompt_tokens,
        billed.completion_tokens,
        catalog_model.prompt_price_usd(),
        catalog_model.completion_price_usd(),
    );
    let online: Vec<String> = state
        .registry
        .snapshot_devices()
        .into_iter()
        .map(|d| d.node_id)
        .collect();
    let request_id = Uuid::new_v4().to_string();
    match ledger::settle_request(
        pool,
        consumer,
        Some(provider),
        &online,
        cost,
        &request_id,
        &catalog_model.id,
    ) {
        Ok(()) => {
            info!(
                consumer = %consumer.ledger_actor_id(),
                provider = %provider,
                settlement_id = %request_id,
                relay_request_id = %relay_request_id,
                tokens_in = billed.prompt_tokens,
                tokens_out = billed.completion_tokens,
                cost = cost,
                "settled chat (Teale Credits)"
            );
            Some(Settlement {
                id: request_id,
                cost,
            })
        }
        Err(e) => {
            warn!("settle_request failed: {}", e);
            None
        }
    }
}

/// One chat request a relay device served to its end: what the gateway saw
/// of it, as the usage record keeps it.
pub(crate) struct ServedRequest<'a> {
    /// The relay request id of the attempt that completed.
    pub relay_request_id: &'a str,
    pub device_id: &'a str,
    pub upstream_usage: Option<&'a Value>,
    pub reported_completion_tokens: Option<u32>,
    pub output_chunks: u64,
    pub output_bytes: u64,
    pub prompt_tokens_estimate: u64,
}

/// Settle a served request when it has a paying consumer (static tokens
/// don't settle), then write its usage record off the request's path:
/// every relay-served request gets one row, settled or not.
pub(crate) fn settle_and_record(
    state: &AppState,
    consumer: Option<&ledger::ConsumerPrincipal>,
    catalog_model: &CatalogModel,
    served: &ServedRequest<'_>,
    billed: BillableUsage,
) {
    let settlement = consumer.and_then(|consumer| {
        settle_completed(
            state,
            consumer,
            served.device_id,
            catalog_model,
            billed,
            served.relay_request_id,
        )
    });
    let Some(pool) = state.db.as_ref() else {
        return;
    };
    let usage_field = |key: &str| {
        served
            .upstream_usage
            .and_then(|usage| usage.get(key))
            .and_then(Value::as_u64)
            .map(usage_record::to_i64)
    };
    let record = usage_record::UsageRecord {
        id: 0,
        ts: crate::db::unix_now(),
        settlement_id: settlement.as_ref().map(|s| s.id.clone()),
        relay_request_id: served.relay_request_id.to_string(),
        device_id: served.device_id.to_string(),
        model_id: catalog_model.id.clone(),
        backend_prompt_tokens: usage_field("prompt_tokens"),
        backend_completion_tokens: usage_field("completion_tokens"),
        output_chunks: usage_record::to_i64(served.output_chunks),
        node_reported_tokens: served.reported_completion_tokens.map(i64::from),
        output_bytes: usage_record::to_i64(served.output_bytes),
        prompt_estimate: usage_record::to_i64(served.prompt_tokens_estimate),
        billed_prompt_tokens: usage_record::to_i64(billed.prompt_tokens),
        billed_completion_tokens: usage_record::to_i64(billed.completion_tokens),
        cost_credits: settlement.as_ref().map(|s| s.cost),
        settled: settlement.is_some(),
    };
    usage_record::spawn_insert(pool.clone(), record);
}

/// Whether a retriable pre-first-token failure quarantines the device
/// before the retry moves on to the next-best one. One predicate for every
/// request path: QueueFull is backpressure from a live device (#229, #250);
/// quarantining a sole supplier turns one slow prefill into a model-wide
/// outage (#239); a light request beside an in-flight heavy saw contention,
/// not failure (#270); cold-start grace retries the same device instead.
pub(crate) fn retry_should_quarantine(
    queue_full_failure: bool,
    sole_supplier: bool,
    beside_heavy: bool,
    cold_start_grace: bool,
) -> bool {
    !queue_full_failure && !sole_supplier && !beside_heavy && !cold_start_grace
}

/// Records `gateway_requests_total` and the total-latency histogram exactly
/// once per dispatched request. A response dropped before it finished (the
/// client disconnected mid-stream, so nothing after the generator's last
/// yield runs) is recorded on drop as `client_closed`.
pub(crate) struct RequestOutcome {
    model_id: String,
    started: Instant,
    recorded: bool,
}

impl RequestOutcome {
    pub(crate) fn new(model_id: &str, started: Instant) -> Self {
        Self {
            model_id: model_id.to_string(),
            started,
            recorded: false,
        }
    }

    pub(crate) fn record(&mut self, status: &str) {
        if self.recorded {
            return;
        }
        self.recorded = true;
        metrics::REQUESTS_TOTAL
            .with_label_values(&[&self.model_id, status])
            .inc();
        metrics::TOTAL_LATENCY_SECONDS
            .with_label_values(&[&self.model_id, status])
            .observe(self.started.elapsed().as_secs_f64());
    }
}

impl Drop for RequestOutcome {
    fn drop(&mut self) {
        self.record("client_closed");
    }
}

/// A dispatched attempt: the open session, its cleanup guard, and the
/// per-attempt values computed before its dispatch.
struct DispatchedAttempt {
    rx: mpsc::Receiver<SessionEvent>,
    target_node: String,
    request_heavy: bool,
    relay_request_id: String,
    cleanup: SessionCleanup,
    cold_start_grace: bool,
    ttft_deadline: Duration,
}

async fn run_streaming(
    state: AppState,
    prepared: PreparedChatRequest,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, GatewayError> {
    let started = Instant::now();
    let PreparedChatRequest {
        catalog_model,
        req_body,
        consumer,
        required_ctx,
        prompt_tokens,
        prompt_tokens_estimate,
        requested_max_tokens,
        preferred_node_ids,
        apmhelp_lane,
        ..
    } = prepared;
    let model_id = catalog_model.id.clone();
    let mut outcome = RequestOutcome::new(&model_id, started);

    let max_retries = state.config.reliability.max_retries;
    let request_timeout = Duration::from_secs(state.config.reliability.request_timeout_seconds);

    // First attempt BEFORE the response is committed (Q1): no supply,
    // saturation (429 + Retry-After), heavy contention, a context-ceiling
    // refusal or every upstream failing to open return a real HTTP status
    // and drive the teale/auto cascade, instead of an SSE error after a 200.
    let first_cold_start_grace = single_supplier_large_cold_start_grace(&state, &catalog_model);
    let first_ttft_deadline = pre_first_token_deadline(&state, &catalog_model, prompt_tokens);
    let first = pick_and_dispatch_classified(
        &state,
        &catalog_model,
        &req_body,
        &[],
        Some(required_ctx),
        &preferred_node_ids,
        apmhelp_lane,
        prompt_tokens,
        requested_max_tokens,
        consumer.as_ref().map(|c| c.ledger_actor_id()),
    )
    .await;
    let (rx, target_node, session_id, request_heavy, relay_request_id) = match first {
        Ok(dispatched) => dispatched,
        Err(e) => {
            outcome.record(error_to_status_label(&e));
            return Err(e);
        }
    };
    // #276: armed now, so the session is released even if the response is
    // dropped before its stream is ever polled.
    let first_cleanup =
        SessionCleanup::new(&state, &target_node, &session_id, request_heavy, &model_id);
    let first_attempt = DispatchedAttempt {
        rx,
        target_node,
        request_heavy,
        relay_request_id,
        cleanup: first_cleanup,
        cold_start_grace: first_cold_start_grace,
        ttft_deadline: first_ttft_deadline,
    };

    let stream = async_stream::stream! {
        let mut pending_attempt = Some(first_attempt);
        let mut excluded: Vec<String> = Vec::new();
        let mut first_token_at: Option<Instant> = None;
        let mut last_failure: Option<String> = None;
        // Every chunk (TPS samples) vs output-carrying chunks (billing).
        let mut tokens_out: u64 = 0;
        let mut output_chunks: u64 = 0;
        let mut output_bytes: u64 = 0;
        // If upstream includes a `usage` object in any chunk (stream_options
        // .include_usage=true was set on the outbound request), keep the
        // most recent one so its extra fields reach our final usage event.
        let mut captured_usage: Option<Value> = None;
        let mut request_id: Option<String> = None;
        let mut final_status = "error";
        let mut tried = 0u32;
        let mut served_by: Option<String> = None;
        let mut served_relay_id: Option<String> = None;
        let mut reported_tokens: Option<u32> = None;

        loop {
            tried += 1;
            let attempt = match pending_attempt.take() {
                Some(attempt) => attempt,
                None => {
                    let cold_start_grace =
                        single_supplier_large_cold_start_grace(&state, &catalog_model);
                    let ttft_deadline =
                        pre_first_token_deadline(&state, &catalog_model, prompt_tokens);
                    let dispatch = pick_and_dispatch_classified(
                        &state,
                        &catalog_model,
                        &req_body,
                        &excluded,
                        Some(required_ctx),
                        &preferred_node_ids,
                        apmhelp_lane,
                        prompt_tokens,
                        requested_max_tokens,
                        consumer.as_ref().map(|c| c.ledger_actor_id()),
                    )
                    .await;
                    match dispatch {
                        Ok((rx, target_node, session_id, request_heavy, relay_request_id)) => {
                            // #276: armed for every exit path, including
                            // stream-drop on client disconnect mid-prefill.
                            let cleanup = SessionCleanup::new(
                                &state,
                                &target_node,
                                &session_id,
                                request_heavy,
                                &model_id,
                            );
                            DispatchedAttempt {
                                rx,
                                target_node,
                                request_heavy,
                                relay_request_id,
                                cleanup,
                                cold_start_grace,
                                ttft_deadline,
                            }
                        }
                        Err(e) => {
                            // A retry after the 200 was committed can only
                            // fail as an SSE error event.
                            outcome.record(error_to_status_label(&e));
                            yield Ok(error_event(&e));
                            yield Ok(done_event());
                            return;
                        }
                    }
                }
            };
            let DispatchedAttempt {
                mut rx,
                target_node,
                request_heavy,
                relay_request_id,
                cleanup,
                cold_start_grace,
                ttft_deadline,
            } = attempt;
            // Co-resident-beside-heavy: record occupancy at dispatch - a
            // heavy that finishes during our wait must not expose this
            // request to quarantine for the contention it actually saw.
            let beside_heavy =
                !request_heavy && state.registry.heavy_in_flight(&target_node) > 0;
            // Sole supplier: quarantining the only eligible device turns a
            // slow cold prefill into a fleet-wide outage for the model.
            let sole_supplier = state.registry.eligible_devices(&model_id).len() <= 1;
            let ttft_deadline =
                co_resident_ttft_adjust(ttft_deadline, beside_heavy, &state.config.reliability);

            info!(
                model = %model_id,
                device = %target_node,
                attempt = tried,
                "streaming inference dispatched"
            );

            let mut got_first_token = false;
            let mut retriable_failure = false;
            let mut client_error_failure = false;
            let mut completed = false;
            let mut queue_full_failure = false;

            loop {
                let deadline = if got_first_token {
                    request_timeout
                } else {
                    ttft_deadline
                };
                let next = tokio::time::timeout(deadline, rx.recv()).await;
                match next {
                    Ok(Some(SessionEvent::Chunk(mut chunk))) => {
                        if !got_first_token {
                            got_first_token = true;
                            first_token_at = Some(Instant::now());
                            let ttft = started.elapsed().as_secs_f64();
                            metrics::TTFT_SECONDS
                                .with_label_values(&[&model_id, "traffic"])
                                .observe(ttft);
                            metrics::observe_ttft_context(
                                &model_id,
                                prompt_tokens,
                                state.registry.in_flight(&target_node),
                                ttft,
                            );

                            let (gateway_same, gateway_other, reported_busy) = state
                                .registry
                                .occupancy_at_first_token(&target_node, &model_id);

                            metrics::observe_ttft_occupancy_source(
                                &model_id,
                                prompt_tokens,
                                gateway_same,
                                gateway_other,
                                reported_busy,
                                ttft,
                            );
                        }
                        // Normalize the chunk so downstream clients see:
                        //  - canonical OpenRouter id in `model` (upstream
                        //    llama-server sometimes leaks the local GGUF
                        //    filename here),
                        //  - a stable chunk `id` across the whole stream
                        //    (capture the first id upstream assigns and
                        //    reuse it for the trailing usage event).
                        if let Some(obj) = chunk.as_object_mut() {
                            obj.insert("model".into(), Value::String(model_id.clone()));
                            if request_id.is_none() {
                                if let Some(id) = obj.get("id").and_then(|v| v.as_str()) {
                                    request_id = Some(id.to_string());
                                }
                            }
                            if let Some(u) = obj.get("usage").cloned() {
                                if !u.is_null() {
                                    captured_usage = Some(u);
                                }
                            }
                        }
                        tokens_out += 1;
                        if chunk_carries_output(&chunk) {
                            output_chunks += 1;
                        }
                        output_bytes += chunk_output_bytes(&chunk);
                        let data = serde_json::to_string(&chunk).unwrap_or_default();
                        yield Ok(Event::default().data(data));
                    }
                    Ok(Some(SessionEvent::Complete { tokens_out: t })) => {
                        completed = true;
                        reported_tokens = t;
                        final_status = "ok";
                        break;
                    }
                    Ok(Some(SessionEvent::Error { message, code })) => {
                        warn!(device=%target_node, code=?code, "upstream error: {}", message);
                        queue_full_failure = code.as_deref() == Some("queuefull");
                        if is_backend_client_error(&message) {
                            // Backend 4xx: the request shape is the problem,
                            // not the device. No retry, no quarantine; the
                            // caller gets a non-retriable 400.
                            client_error_failure = true;
                            last_failure = Some(message.clone());
                            yield Ok(error_event(&GatewayError::BadRequest(message)));
                            final_status = "client_error";
                            break;
                        }
                        last_failure = Some(message.clone());
                        if !got_first_token && tried <= max_retries {
                            retriable_failure = true;
                            metrics::RETRIES_TOTAL
                                .with_label_values(&["upstream_error"])
                                .inc();
                        } else {
                            let err = GatewayError::Upstream(message);
                            yield Ok(error_event(&err));
                            final_status = "error";
                        }
                        break;
                    }
                    Ok(Some(SessionEvent::Disconnect(reason))) => {
                        warn!(device=%target_node, "upstream disconnect: {}", reason);
                        last_failure = Some(reason.clone());
                        if !got_first_token && tried <= max_retries {
                            retriable_failure = true;
                            metrics::RETRIES_TOTAL
                                .with_label_values(&["disconnect"])
                                .inc();
                        } else {
                            let err = GatewayError::Upstream(reason);
                            yield Ok(error_event(&err));
                            final_status = "error";
                        }
                        break;
                    }
                    Ok(None) => {
                        // Channel closed without completion — treat like disconnect.
                        last_failure = Some("channel closed".into());
                        if !got_first_token && tried <= max_retries {
                            retriable_failure = true;
                            metrics::RETRIES_TOTAL
                                .with_label_values(&["channel_closed"])
                                .inc();
                        } else {
                            let err = GatewayError::Upstream("channel closed before completion".into());
                            yield Ok(error_event(&err));
                            final_status = "error";
                        }
                        break;
                    }
                    Err(_) => {
                        let reason = if got_first_token { "mid_stream" } else { "ttft" };
                        warn!(device=%target_node, "timeout ({})", reason);
                        last_failure = Some(format!("{} timeout", reason));
                        if !got_first_token && tried <= max_retries {
                            retriable_failure = true;
                            metrics::RETRIES_TOTAL
                                .with_label_values(&["timeout"])
                                .inc();
                        } else {
                            yield Ok(error_event(&GatewayError::UpstreamTimeout));
                            final_status = "timeout";
                        }
                        break;
                    }
                }
            }

            cleanup.run_now();

            // QueueFull is backpressure from a live, busy device - never
            // a reason to quarantine (the fast-fail IS the design, #229).
            if !completed
                && !got_first_token
                && !cold_start_grace
                && !queue_full_failure
                && !client_error_failure
                && !beside_heavy
                && !sole_supplier
                && state.registry.in_flight(&target_node) == 0
            {
                state.registry.quarantine_for(
                    &target_node,
                    state.config.reliability.quarantine_seconds,
                    "stream_failed_before_first_token",
                );
            }

            if completed {
                served_by = Some(target_node);
                served_relay_id = Some(relay_request_id);
                break;
            }
            if !retriable_failure {
                break;
            }

            if cold_start_grace {
                info!(
                    device = %target_node,
                    "retrying same device after large-model cold-start grace"
                );
                tokio::time::sleep(DISPATCH_GRACE_BACKOFF).await;
                metrics::RETRIES_TOTAL
                    .with_label_values(&["single_supplier_cold_start_retry"])
                    .inc();
                continue;
            }

            info!(
                device = %target_node,
                "retrying on next-best device after streaming failure before first token"
            );
            if retry_should_quarantine(queue_full_failure, sole_supplier, beside_heavy, cold_start_grace) {
                state.registry.quarantine_for(
                    &target_node,
                    state.config.reliability.quarantine_seconds,
                    "stream_retry_next_device",
                );
            }
            excluded.push(target_node);
        }

        // Settle and record BEFORE the final usage chunk and [DONE] are
        // yielded (Q6): a client that closes on [DONE] drops this generator
        // at that yield, and nothing after it would run.
        let billed = billable_usage_for(
            state.config.billing.output_count,
            captured_usage.as_ref(),
            reported_tokens,
            output_chunks,
            output_bytes,
            prompt_tokens_estimate,
        );
        if final_status == "ok" {
            metrics::TOKENS_OUT_TOTAL
                .with_label_values(&[&model_id])
                .inc_by(billed.completion_tokens as f64);
            if let (Some(device_id), Some(relay_request_id)) =
                (served_by.as_deref(), served_relay_id.as_deref())
            {
                let served = ServedRequest {
                    relay_request_id,
                    device_id,
                    upstream_usage: captured_usage.as_ref(),
                    reported_completion_tokens: reported_tokens,
                    output_chunks,
                    output_bytes,
                    prompt_tokens_estimate,
                };
                settle_and_record(&state, consumer.as_ref(), &catalog_model, &served, billed);
            }
            // Stranger-supply shadow (config-gated, no-op unless probation
            // supply exists): replay this prompt to probation + fresh trusted
            // devices out of band and diff the outputs. Never on the client
            // latency path.
            crate::shadow::maybe_spawn(&state, &catalog_model, &req_body);
        } else {
            info!(
                "request complete: model={} status={} total_ms={} last_error={}",
                model_id,
                final_status,
                started.elapsed().as_millis(),
                last_failure.as_deref().unwrap_or("-")
            );
        }
        outcome.record(final_status);

        if let Some(ft) = first_token_at {
            let ttft_ms = ft.duration_since(started).as_millis();
            let total_ms = started.elapsed().as_millis();
            debug!(
                "request complete: model={} ttft_ms={} total_ms={} tokens_out={}",
                model_id, ttft_ms, total_ms, tokens_out
            );
            // Record a rolling sample for /v1/models percentile reporting.
            // Only record successful streams so bad attempts don't poison the
            // advertised serving speed. Use gateway-observed output chunks so a
            // bad supplier usage report cannot inflate catalog TPS.
            if final_status == "ok" {
                state.model_metrics.record(
                    &model_id,
                    ttft_ms as u32,
                    Some(tokens_out.max(1)),
                    total_ms as u64,
                );
            }
        }

        // OpenRouter requires `usage` in every response — including streams.
        // The final chunk carries exactly what was billed.
        if final_status == "ok" {
            let created = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let id = request_id.clone().unwrap_or_else(|| format!("chatcmpl-{}", Uuid::new_v4()));
            let final_chunk = serde_json::json!({
                "id": id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": model_id,
                "choices": [],
                "usage": billed.to_usage_json(captured_usage.as_ref()),
            });
            yield Ok(Event::default().data(serde_json::to_string(&final_chunk).unwrap_or_default()));
        }

        yield Ok(done_event());
    };

    Ok(Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15))))
}

async fn run_buffered(
    state: AppState,
    prepared: PreparedChatRequest,
) -> Result<Json<Value>, GatewayError> {
    let started = Instant::now();
    let PreparedChatRequest {
        catalog_model,
        req_body,
        consumer,
        required_ctx,
        prompt_tokens,
        prompt_tokens_estimate,
        requested_max_tokens,
        preferred_node_ids,
        apmhelp_lane,
        ..
    } = prepared;
    let model_id = catalog_model.id.clone();
    let mut outcome = RequestOutcome::new(&model_id, started);

    let max_retries = state.config.reliability.max_retries;
    let request_timeout = Duration::from_secs(state.config.reliability.request_timeout_seconds);
    let mut excluded: Vec<String> = Vec::new();
    let mut tried = 0u32;
    let mut accumulated_text = String::new();
    let mut last_chunk_obj: Option<serde_json::Map<String, Value>> = None;
    let mut tool_calls = BufferedToolCalls::default();
    let mut finish_reason = "stop".to_string();
    let mut captured_usage: Option<Value> = None;
    let mut reported_tokens: Option<u32> = None;
    let mut tokens_out: u64 = 0;
    let mut output_chunks: u64 = 0;
    let mut output_bytes: u64 = 0;
    let mut first_token_at: Option<Instant> = None;

    loop {
        tried += 1;
        let cold_start_grace = single_supplier_large_cold_start_grace(&state, &catalog_model);
        let ttft_deadline = pre_first_token_deadline(&state, &catalog_model, prompt_tokens);
        let dispatch = pick_and_dispatch_classified(
            &state,
            &catalog_model,
            &req_body,
            &excluded,
            Some(required_ctx),
            &preferred_node_ids,
            apmhelp_lane,
            prompt_tokens,
            requested_max_tokens,
            consumer.as_ref().map(|c| c.ledger_actor_id()),
        )
        .await;
        let (mut rx, target_node, session_id, request_heavy, relay_request_id) = match dispatch {
            Ok(dispatched) => dispatched,
            Err(e) => {
                outcome.record(error_to_status_label(&e));
                return Err(e);
            }
        };
        // #276: armed for every exit path, including future-drop on client
        // disconnect mid-prefill.
        let cleanup =
            SessionCleanup::new(&state, &target_node, &session_id, request_heavy, &model_id);
        // Co-resident-beside-heavy: occupancy at dispatch (see run_streaming).
        let beside_heavy = !request_heavy && state.registry.heavy_in_flight(&target_node) > 0;
        let sole_supplier = state.registry.eligible_devices(&model_id).len() <= 1;
        let ttft_deadline =
            co_resident_ttft_adjust(ttft_deadline, beside_heavy, &state.config.reliability);

        let mut got_first = false;
        let mut retriable = false;
        let mut client_error_failure = false;
        let mut completed = false;
        let mut err_message: Option<String> = None;
        let mut err_code: Option<String> = None;

        loop {
            let deadline = if got_first {
                request_timeout
            } else {
                ttft_deadline
            };
            let next = tokio::time::timeout(deadline, rx.recv()).await;
            match next {
                Ok(Some(SessionEvent::Chunk(chunk))) => {
                    if !got_first {
                        got_first = true;
                        first_token_at = Some(Instant::now());
                        let ttft = started.elapsed().as_secs_f64();
                        metrics::TTFT_SECONDS
                            .with_label_values(&[&model_id, "traffic"])
                            .observe(ttft);
                        metrics::observe_ttft_context(
                            &model_id,
                            prompt_tokens,
                            state.registry.in_flight(&target_node),
                            ttft,
                        );

                        let (gateway_same, gateway_other, reported_busy) = state
                            .registry
                            .occupancy_at_first_token(&target_node, &model_id);

                        metrics::observe_ttft_occupancy_source(
                            &model_id,
                            prompt_tokens,
                            gateway_same,
                            gateway_other,
                            reported_busy,
                            ttft,
                        );
                    }
                    tokens_out += 1;
                    if chunk_carries_output(&chunk) {
                        output_chunks += 1;
                    }
                    output_bytes += chunk_output_bytes(&chunk);
                    if let Some(text) = extract_delta_content(&chunk) {
                        accumulated_text.push_str(&text);
                    }
                    if let Some(reason) = extract_finish_reason(&chunk) {
                        finish_reason = reason;
                    }
                    tool_calls.merge_chunk(&chunk);
                    if let Some(obj) = chunk.as_object() {
                        if let Some(u) = obj.get("usage").cloned() {
                            if !u.is_null() {
                                captured_usage = Some(u);
                            }
                        }
                        last_chunk_obj = Some(obj.clone());
                    }
                }
                Ok(Some(SessionEvent::Complete { tokens_out: t })) => {
                    reported_tokens = t;
                    completed = true;
                    break;
                }
                Ok(Some(SessionEvent::Error { message, code })) => {
                    if is_backend_client_error(&message) {
                        // Backend 4xx: request-shape problem, not device
                        // failure - no retry, no quarantine, surfaced as a
                        // non-retriable 400 below.
                        client_error_failure = true;
                        err_message = Some(message);
                        err_code = code;
                        break;
                    }
                    err_message = Some(message);
                    err_code = code;
                    if !got_first && tried <= max_retries {
                        retriable = true;
                    }
                    break;
                }
                Ok(Some(SessionEvent::Disconnect(reason))) => {
                    err_message = Some(reason);
                    if !got_first && tried <= max_retries {
                        retriable = true;
                    }
                    break;
                }
                Ok(None) => {
                    err_message = Some("channel closed".into());
                    if !got_first && tried <= max_retries {
                        retriable = true;
                    }
                    break;
                }
                Err(_) => {
                    err_message = Some(if got_first {
                        "timeout mid-stream".into()
                    } else {
                        "ttft timeout".into()
                    });
                    if !got_first && tried <= max_retries {
                        retriable = true;
                    }
                    break;
                }
            }
        }

        cleanup.run_now();

        let single_supplier = single_supplier_large_cold_start_grace(&state, &catalog_model)
            || state.registry.eligible_devices(&model_id).len() <= 1;
        let warmup_retry = !got_first
            && single_supplier
            && err_message
                .as_deref()
                .is_some_and(is_transient_warmup_error);

        // Quarantine only when the device had no other work in flight: a
        // pre-first-token death while the node is busy is queueing delay on
        // a serial node, not device failure - quarantining sole supply for
        // it turns load into a fleet-wide outage (#239). QueueFull is
        // backpressure from a live, busy device, never a failure (#250).
        let queue_full_failure = err_code.as_deref() == Some("queuefull");
        if !completed
            && !got_first
            && !warmup_retry
            && !cold_start_grace
            && !queue_full_failure
            && !client_error_failure
            && !beside_heavy
            && !sole_supplier
            && state.registry.in_flight(&target_node) == 0
        {
            state.registry.quarantine_for(
                &target_node,
                state.config.reliability.quarantine_seconds,
                "buffered_failed_before_first_token",
            );
        }

        if completed {
            let billed = billable_usage_for(
                state.config.billing.output_count,
                captured_usage.as_ref(),
                reported_tokens,
                output_chunks,
                output_bytes,
                prompt_tokens_estimate,
            );
            outcome.record("ok");
            metrics::TOKENS_OUT_TOTAL
                .with_label_values(&[&model_id])
                .inc_by(billed.completion_tokens as f64);
            if let Some(ft) = first_token_at {
                let ttft_ms = ft.duration_since(started).as_millis() as u32;
                let total_ms = started.elapsed().as_millis() as u64;
                state
                    .model_metrics
                    .record(&model_id, ttft_ms, Some(tokens_out.max(1)), total_ms);
            }

            let served = ServedRequest {
                relay_request_id: &relay_request_id,
                device_id: &target_node,
                upstream_usage: captured_usage.as_ref(),
                reported_completion_tokens: reported_tokens,
                output_chunks,
                output_bytes,
                prompt_tokens_estimate,
            };
            settle_and_record(&state, consumer.as_ref(), &catalog_model, &served, billed);

            // Stranger-supply shadow (config-gated, no-op unless probation
            // supply exists): replay this prompt to probation + fresh trusted
            // devices out of band and diff the outputs. Never on the client
            // latency path. Buffered requests get the same coverage as
            // streaming - API/CLI consumers are the stranger-demand shape.
            crate::shadow::maybe_spawn(&state, &catalog_model, &req_body);

            let reply = build_non_stream_response(
                &model_id,
                &accumulated_text,
                &last_chunk_obj,
                tool_calls.materialize(),
                &finish_reason,
                billed.to_usage_json(captured_usage.as_ref()),
            );
            return Ok(Json(reply));
        }

        if let Some(message) = err_message.as_ref() {
            warn!(
                device = %target_node,
                retriable,
                got_first,
                "buffered upstream ended: {}",
                message
            );
        }

        if retriable {
            if warmup_retry || cold_start_grace {
                info!(
                    device = %target_node,
                    "retrying same device after {}",
                    if warmup_retry {
                        "transient warmup failure"
                    } else {
                        "large-model cold-start grace"
                    }
                );
                tokio::time::sleep(DISPATCH_GRACE_BACKOFF).await;
                metrics::RETRIES_TOTAL
                    .with_label_values(&[if warmup_retry {
                        "buffered_warmup_retry"
                    } else {
                        "single_supplier_cold_start_retry"
                    }])
                    .inc();
                continue;
            }
            info!(device = %target_node, "retrying (buffered) on next-best device");
            if retry_should_quarantine(
                queue_full_failure,
                sole_supplier,
                beside_heavy,
                cold_start_grace,
            ) {
                state.registry.quarantine_for(
                    &target_node,
                    state.config.reliability.quarantine_seconds,
                    "buffered_retry_next_device",
                );
            }
            excluded.push(target_node);
            metrics::RETRIES_TOTAL
                .with_label_values(&["buffered_failure"])
                .inc();
            continue;
        }

        let terminal_status = if client_error_failure {
            "client_error"
        } else {
            "error"
        };
        info!(
            "request complete: model={} status={} total_ms={} last_error={}",
            model_id,
            terminal_status,
            started.elapsed().as_millis(),
            err_message.as_deref().unwrap_or("-")
        );
        outcome.record(terminal_status);
        if client_error_failure {
            return Err(GatewayError::BadRequest(
                err_message.unwrap_or_else(|| "backend client error".into()),
            ));
        }
        return Err(GatewayError::AllUpstreamsFailed(
            err_message.unwrap_or_else(|| "unknown".into()),
        ));
    }
}

fn extract_delta_content(chunk: &Value) -> Option<String> {
    chunk
        .get("choices")?
        .get(0)?
        .get("delta")?
        .get("content")?
        .as_str()
        .map(str::to_owned)
}

fn extract_finish_reason(chunk: &Value) -> Option<String> {
    chunk
        .get("choices")?
        .get(0)?
        .get("finish_reason")?
        .as_str()
        .map(str::to_owned)
}

#[derive(Default)]
struct BufferedToolCalls {
    calls: BTreeMap<usize, BufferedToolCall>,
}

#[derive(Default)]
struct BufferedToolCall {
    id: Option<String>,
    kind: Option<String>,
    name: Option<String>,
    arguments: String,
}

impl BufferedToolCalls {
    fn merge_chunk(&mut self, chunk: &Value) {
        let Some(tool_calls) = chunk
            .get("choices")
            .and_then(|choices| choices.get(0))
            .and_then(|choice| choice.get("delta"))
            .and_then(|delta| delta.get("tool_calls"))
            .and_then(Value::as_array)
        else {
            return;
        };

        for (fallback_index, call) in tool_calls.iter().enumerate() {
            let index = call
                .get("index")
                .and_then(Value::as_u64)
                .map(|value| value as usize)
                .unwrap_or(fallback_index);
            let state = self.calls.entry(index).or_default();
            if let Some(id) = call.get("id").and_then(Value::as_str) {
                state.id = Some(id.to_string());
            }
            if let Some(kind) = call.get("type").and_then(Value::as_str) {
                state.kind = Some(kind.to_string());
            }
            if let Some(function) = call.get("function") {
                if let Some(name) = function.get("name").and_then(Value::as_str) {
                    state.name = Some(name.to_string());
                }
                if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                    state.arguments.push_str(arguments);
                }
            }
        }
    }

    fn materialize(&self) -> Vec<Value> {
        self.calls
            .values()
            .map(|call| {
                serde_json::json!({
                    "id": call.id.clone().unwrap_or_else(|| format!("call_{}", Uuid::new_v4().simple())),
                    "type": call.kind.clone().unwrap_or_else(|| "function".to_string()),
                    "function": {
                        "name": call.name.clone().unwrap_or_default(),
                        "arguments": call.arguments,
                    },
                })
            })
            .collect()
    }
}

fn build_non_stream_response(
    model_id: &str,
    text: &str,
    last_chunk: &Option<serde_json::Map<String, Value>>,
    tool_calls: Vec<Value>,
    finish_reason: &str,
    usage: Value,
) -> Value {
    let id = last_chunk
        .as_ref()
        .and_then(|o| o.get("id"))
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("chatcmpl-{}", Uuid::new_v4()));
    let created = last_chunk
        .as_ref()
        .and_then(|o| o.get("created"))
        .and_then(|v| v.as_u64())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        });
    let mut message = serde_json::json!({
        "role": "assistant",
        "content": text,
    });
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
    }

    serde_json::json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": model_id,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason,
        }],
        "usage": usage,
    })
}

fn error_event(err: &GatewayError) -> Event {
    let body = serde_json::json!({
        "error": {
            "message": err.to_string(),
            "type": err.code(),
            "code": err.code(),
        }
    });
    Event::default().data(body.to_string())
}

fn done_event() -> Event {
    Event::default().data("[DONE]")
}

pub(crate) fn error_to_status_label(err: &GatewayError) -> &'static str {
    match err {
        GatewayError::NoEligibleDevice(_) => "no_supply",
        GatewayError::HeavyContention(_) => "heavy_contention",
        GatewayError::AtCapacity(_) => "at_capacity",
        GatewayError::ModelNotFound(_) => "model_not_found",
        GatewayError::NotFound(_) => "not_found",
        GatewayError::Forbidden(_) => "forbidden",
        GatewayError::Conflict(_) => "conflict",
        GatewayError::BudgetExhausted => "budget_exhausted",
        GatewayError::InsufficientCredits { .. } => "insufficient_credits",
        GatewayError::RateLimited(_) => "rate_limited",
        GatewayError::BadRequest(_) => "bad_request",
        GatewayError::PromptExceedsContext { .. } => "prompt_exceeds_context",
        GatewayError::Unauthorized(_) => "unauthorized",
        GatewayError::UpstreamTimeout => "timeout",
        GatewayError::Upstream(_) | GatewayError::AllUpstreamsFailed(_) => "error",
        GatewayError::RelayUnavailable(_) => "relay_unavailable",
        GatewayError::Other(_) => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::http::HeaderValue;
    use teale_protocol::openai::ApiMessage;
    use teale_protocol::{HardwareCapability, NodeCapabilities};
    use tokio::sync::broadcast;
    use tokio::time::{sleep, Instant};

    use crate::auth::TokenTable;
    use crate::config::{Config, PerModelFloor, RelayConfig, ReliabilityConfig, SchedulerConfig};
    use crate::model_metrics::ModelMetricsTracker;
    use crate::registry::Registry;
    use crate::scheduler::Scheduler;
    use crate::state::{AppState, ShareKeyIssuers};

    fn kimi_like() -> CatalogModel {
        // Mirrors the catalog entry for moonshotai/kimi-k2.6: $0.50/M prompt,
        // $1.00/M completion, 16384 max output.
        serde_yaml::from_str(
            r#"
id: moonshotai/kimi-k2.6
display_name: Kimi K2.6 (test)
owned_by: moonshotai
context_length: 32000
max_output_tokens: 16384
params_b: 1000.0
pricing_prompt: "0.00000050"
pricing_completion: "0.00000100"
quantization: null
"#,
        )
        .unwrap()
    }

    fn free_like() -> CatalogModel {
        serde_yaml::from_str(
            r#"
id: free/tiny
display_name: Free Tiny
owned_by: test
context_length: 4096
max_output_tokens: 2048
params_b: 1.0
pricing_prompt: "0"
pricing_completion: "0"
quantization: null
"#,
        )
        .unwrap()
    }

    fn req_with(user: &str, max_tokens: Option<u32>) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: Some("moonshotai/kimi-k2.6".into()),
            messages: vec![ApiMessage {
                role: "user".into(),
                content: Value::String(user.into()),
                name: None,
                tool_calls: None,
                tool_call_id: None,
            }],
            temperature: None,
            top_p: None,
            max_tokens,
            stream: None,
            stream_options: None,
            stop: None,
            presence_penalty: None,
            frequency_penalty: None,
            tools: None,
            tool_choice: None,
            response_format: None,
            seed: None,
            user: None,
            extra: Default::default(),
        }
    }

    fn req_with_system(system: &str, max_tokens: Option<u32>) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: Some("teale/auto".into()),
            messages: vec![
                ApiMessage {
                    role: "system".into(),
                    content: Value::String(system.into()),
                    name: None,
                    tool_calls: None,
                    tool_call_id: None,
                },
                ApiMessage {
                    role: "user".into(),
                    content: Value::String("hi".into()),
                    name: None,
                    tool_calls: None,
                    tool_call_id: None,
                },
            ],
            temperature: None,
            top_p: None,
            max_tokens,
            stream: None,
            stream_options: None,
            stop: None,
            presence_penalty: None,
            frequency_penalty: None,
            tools: None,
            tool_choice: None,
            response_format: None,
            seed: None,
            user: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn buffered_response_preserves_tool_call_deltas() {
        let first = serde_json::json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "lookup_work_order",
                            "arguments": "{\"property_id\":\"APM-"
                        }
                    }]
                },
                "finish_reason": null
            }]
        });
        let second = serde_json::json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {
                            "arguments": "104\",\"issue\":\"leaking faucet\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let mut tool_calls = BufferedToolCalls::default();
        tool_calls.merge_chunk(&first);
        tool_calls.merge_chunk(&second);

        let reply = build_non_stream_response(
            "qwen/qwen3.6-27b",
            "",
            &None,
            tool_calls.materialize(),
            extract_finish_reason(&second).as_deref().unwrap_or("stop"),
            billable_usage(None, None, 2, 40).to_usage_json(None),
        );

        let choice = &reply["choices"][0];
        assert_eq!(reply["usage"]["prompt_tokens"], 40);
        assert_eq!(reply["usage"]["completion_tokens"], 2);
        assert_eq!(reply["usage"]["total_tokens"], 42);
        assert_eq!(choice["finish_reason"], "tool_calls");
        assert_eq!(
            choice["message"]["tool_calls"][0]["function"]["name"],
            "lookup_work_order"
        );
        assert_eq!(
            choice["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"property_id\":\"APM-104\",\"issue\":\"leaking faucet\"}"
        );
    }

    fn dispatch_test_config(ttft_deadline_seconds: u64) -> Config {
        Config {
            bind: "127.0.0.1:0".into(),
            display_name: "test-gateway".into(),
            relay: RelayConfig {
                url: "ws://127.0.0.1:0/ws".into(),
            },
            identity_path: "/tmp/test-gateway-identity.key".into(),
            models_yaml: "models.yaml".into(),
            scheduler: SchedulerConfig {
                max_queue_depth: 8,
                swap_penalty: 0.3,
                tps_weight: 1.0,
                per_model_floor: PerModelFloor { large: 1, small: 1 },
            },
            reliability: ReliabilityConfig {
                request_timeout_seconds: 60,
                ttft_deadline_seconds,
                small_ttft_deadline_seconds: ttft_deadline_seconds,
                max_retries: 1,
                heartbeat_stale_seconds: 3600,
                quarantine_seconds: 30,
                heavy_hold: true,
                heavy_hold_prompt_tokens: 30_000,
                heavy_hold_max_tokens: 4096,
                saturation_429: false,
                heavy_co_resident_ttft_bonus_seconds: 180,
                convo_stickiness_ttl_seconds: 1800,
                heavy_hold_ttl_seconds: 1900,
                discover_interval_seconds: 10,
                departed_grace_seconds: 180,
                registry_warmup_seconds: 0,
                busy_excess_grace_seconds: 120,
            },
            synthetic_probes: Default::default(),
            solana: Default::default(),
            stranger_supply: Default::default(),
            fleet: Default::default(),
            apmhelp: Default::default(),
            billing: Default::default(),
        }
    }

    fn dispatch_caps(loaded: &[&str], swappable: &[&str]) -> NodeCapabilities {
        NodeCapabilities {
            hardware: HardwareCapability {
                chip_family: "m4Max".into(),
                chip_name: "m4Max".into(),
                total_ram_gb: 64.0,
                gpu_core_count: 40,
                memory_bandwidth_gbs: 546.0,
                tier: 1,
                gpu_backend: Some("metal".into()),
                platform: Some("macOS".into()),
                gpu_vram_gb: None,
            },
            loaded_models: loaded.iter().map(|s| s.to_string()).collect(),
            max_model_size_gb: 48.0,
            is_available: true,
            ptn_ids: None,
            swappable_models: swappable.iter().map(|s| s.to_string()).collect(),
            max_concurrent_requests: Some(4),
            effective_context: Some(32768),
            on_ac_power: Some(true),
            backend_slots_busy: None,
            backend_slots_total: None,
        }
    }

    fn dispatch_test_state_with_catalog(config: Config, catalog: Vec<CatalogModel>) -> AppState {
        let registry = Registry::new(config.reliability.clone());
        let scheduler = Arc::new(Scheduler::new(config.scheduler.clone()));
        let relay = crate::relay_client::RelayHandle::test_handle();
        let (group_tx, _group_rx) = broadcast::channel(16);
        AppState {
            config,
            tokens: TokenTable::default(),
            registry,
            scheduler,
            relay,
            catalog: Arc::new(catalog),
            db: None,
            group_tx,
            model_metrics: Arc::new(ModelMetricsTracker::new()),
            share_key_issuers: ShareKeyIssuers::default(),
            providers: crate::providers::ProvidersHandle::empty_for_test(),
            identity: None,
            pin_join_limiter: Default::default(),
            challenge_limiter: Default::default(),
            started_at: std::time::Instant::now(),
        }
    }

    fn dispatch_test_state(config: Config, catalog_model: &CatalogModel) -> AppState {
        dispatch_test_state_with_catalog(config, vec![catalog_model.clone()])
    }

    fn virtual_auto() -> CatalogModel {
        serde_yaml::from_str(
            r#"
id: teale/auto
display_name: Teale Auto
owned_by: teale
context_length: 262144
max_output_tokens: 32768
params_b: 0
pricing_prompt: "0.00000010"
pricing_completion: "0.00000020"
virtual: true
aliases: [teale-auto]
"#,
        )
        .unwrap()
    }

    fn concrete(id: &str, params_b: f64, ctx: u32) -> CatalogModel {
        serde_yaml::from_str(&format!(
            r#"
id: {id}
display_name: {id}
owned_by: test
context_length: {ctx}
max_output_tokens: 8192
params_b: {params_b}
pricing_prompt: "0.00000010"
pricing_completion: "0.00000020"
"#
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn teale_auto_skips_models_only_swappable_no_loaded_supply() {
        // Regression: when a smaller-params_b model has no loaded supply but
        // some device claims it as `swappable`, resolve_auto used to count
        // that device — picking the smaller model and then 503ing because
        // the post-resolution `loaded_count` floor check rejects swappable.
        // After the fix, resolve_auto's supply closure mirrors `loaded_count`
        // and falls through to the next-larger model that actually has
        // loaded supply.
        use crate::auth::{AuthPrincipal, PrincipalKind};
        use axum::http::HeaderMap;

        let config = dispatch_test_config(15);
        let small = concrete("test/small", 8.0, 32768);
        let big = concrete("test/big", 35.0, 262144);
        let state = dispatch_test_state_with_catalog(
            config,
            vec![virtual_auto(), small.clone(), big.clone()],
        );

        // One device has `big` actually loaded, and claims `small` as swappable.
        // Pre-fix: resolve_auto picks `small` (smaller params_b) since the
        // closure counts swappable. Post-fix: skips `small` (zero loaded) and
        // picks `big`.
        state.registry.upsert_device(
            "node-A".into(),
            "Tailor 64".into(),
            dispatch_caps(&[&big.id], &[&small.id]),
        );

        let req = serde_json::to_value(req_with_system("system", Some(64))).unwrap();
        let principal = AuthPrincipal {
            kind: PrincipalKind::Static {
                scope: "internal".into(),
            },
        };
        let prepared = prepare_chat_request(&state, &HeaderMap::new(), &principal, req)
            .expect("should resolve to the actually-loaded model");
        assert_eq!(prepared.catalog_model.id, big.id);
    }

    #[tokio::test]
    async fn teale_auto_tools_falls_back_to_generic_pool_when_tools_lane_empty() {
        // Regression: teale/auto + tools array deterministically resolved to
        // the smallest tools-advertising model; when its sole supplier wedged,
        // the dispatch-failure cascade found no other tools-capable supply and
        // the request 503d with model_unavailable even though healthy supply
        // for other models existed. Resolution now fails over to the generic
        // pool and flags the degradation instead of erroring.
        use crate::auth::{AuthPrincipal, PrincipalKind};
        use axum::http::HeaderMap;

        let config = dispatch_test_config(15);
        let mut tools_model = concrete("test/tools-only", 30.0, 262144);
        tools_model.supported_parameters = vec!["tools".into(), "tool_choice".into()];
        let plain = concrete("test/plain", 8.0, 32768);
        let state = dispatch_test_state_with_catalog(
            config,
            vec![virtual_auto(), tools_model.clone(), plain.clone()],
        );
        // Only the plain (non-tools) model has loaded supply.
        state.registry.upsert_device(
            "node-A".into(),
            "Tailor 16".into(),
            dispatch_caps(&[&plain.id], &[]),
        );

        let mut req = req_with_system("system", Some(64));
        req.tools = Some(serde_json::json!([{
            "type": "function",
            "function": {"name": "lookup", "parameters": {"type": "object"}}
        }]));
        let principal = AuthPrincipal {
            kind: PrincipalKind::Static {
                scope: "internal".into(),
            },
        };
        let prepared = prepare_chat_request(
            &state,
            &HeaderMap::new(),
            &principal,
            serde_json::to_value(req).unwrap(),
        )
        .expect("should fail over to the generic pool instead of 503ing");
        assert_eq!(prepared.catalog_model.id, plain.id);
        assert!(prepared.tools_lane_fallback);
    }

    #[tokio::test]
    async fn teale_auto_tools_prefers_tools_capable_supply_when_present() {
        // Control: when a tools-advertising model has healthy loaded supply,
        // resolution must NOT fall back to the generic pool.
        use crate::auth::{AuthPrincipal, PrincipalKind};
        use axum::http::HeaderMap;

        let config = dispatch_test_config(15);
        let mut tools_model = concrete("test/tools-only", 30.0, 262144);
        tools_model.supported_parameters = vec!["tools".into(), "tool_choice".into()];
        let plain = concrete("test/plain", 8.0, 32768);
        let state = dispatch_test_state_with_catalog(
            config,
            vec![virtual_auto(), tools_model.clone(), plain.clone()],
        );
        state.registry.upsert_device(
            "node-A".into(),
            "Tailor 16".into(),
            dispatch_caps(&[&plain.id], &[]),
        );
        state.registry.upsert_device(
            "node-B".into(),
            "Tailor 64".into(),
            dispatch_caps(&[&tools_model.id], &[]),
        );

        let mut req = req_with_system("system", Some(64));
        req.tools = Some(serde_json::json!([{
            "type": "function",
            "function": {"name": "lookup", "parameters": {"type": "object"}}
        }]));
        let principal = AuthPrincipal {
            kind: PrincipalKind::Static {
                scope: "internal".into(),
            },
        };
        let prepared = prepare_chat_request(
            &state,
            &HeaderMap::new(),
            &principal,
            serde_json::to_value(req).unwrap(),
        )
        .expect("should resolve to the tools-capable model");
        assert_eq!(prepared.catalog_model.id, tools_model.id);
        assert!(!prepared.tools_lane_fallback);
    }

    #[tokio::test]
    async fn resolves_live_uncataloged_model_by_exact_id() {
        let config = dispatch_test_config(15);
        let state = dispatch_test_state_with_catalog(config, vec![]);
        state.registry.upsert_device(
            "node-live".into(),
            "Tailor 512g1".into(),
            dispatch_caps(&["acme/live-model"], &[]),
        );

        let resolved =
            resolve_requested_model(&state, "acme/live-model").expect("live model should resolve");
        assert_eq!(resolved.id, "acme/live-model");
        assert_eq!(resolved.context_length, 32768);
        assert_eq!(resolved.max_output_tokens, 8192);
        assert_eq!(
            resolved.pricing_prompt,
            crate::catalog::LIVE_MODEL_DEFAULT_PROMPT_PRICE
        );
        assert_eq!(
            resolved.pricing_completion,
            crate::catalog::LIVE_MODEL_DEFAULT_COMPLETION_PRICE
        );
    }

    #[tokio::test]
    async fn departed_in_grace_device_keeps_live_model_resolvable_despite_quarantine() {
        // #220 follow-up: dispatch failures during a relay flap quarantine
        // the node. Quarantine gates dispatch, not the catalog - a
        // departed-in-grace device must keep its live models resolvable or
        // the flap still vanishes the model for every consumer.
        let config = dispatch_test_config(15);
        let state = dispatch_test_state_with_catalog(config, vec![]);
        state.registry.upsert_device(
            "node-live".into(),
            "Tailor 512g1".into(),
            dispatch_caps(&["acme/live-model"], &[]),
        );
        state.registry.mark_departed("node-live");
        state.registry.quarantine("node-live", 30);

        let resolved = resolve_requested_model(&state, "acme/live-model")
            .expect("departed-in-grace device keeps its live model resolvable");
        assert_eq!(resolved.id, "acme/live-model");
    }

    #[tokio::test]
    async fn quarantined_device_keeps_live_model_resolvable() {
        // #239: quarantine gates DISPATCH, never catalog presence. A
        // quarantined sole supplier must keep its live model resolvable so
        // dispatch surfaces a retriable 503 (no eligible device) instead of
        // a fatal-looking 404 "model not found" for every consumer.
        let config = dispatch_test_config(15);
        let state = dispatch_test_state_with_catalog(config, vec![]);
        state.registry.upsert_device(
            "node-live".into(),
            "Tailor 512g1".into(),
            dispatch_caps(&["acme/live-model"], &[]),
        );
        state.registry.quarantine("node-live", 30);

        let resolved = resolve_requested_model(&state, "acme/live-model")
            .expect("quarantined device keeps its live model resolvable");
        assert_eq!(resolved.id, "acme/live-model");
    }

    #[tokio::test]
    async fn hidden_kimi_model_does_not_resolve_from_catalog_or_live_registry() {
        let config = dispatch_test_config(15);
        let hidden = concrete("moonshotai/kimi-k2.6", 1000.0, 262144);
        let catalog_state = dispatch_test_state_with_catalog(config.clone(), vec![hidden]);
        catalog_state.registry.upsert_device(
            "node-kimi".into(),
            "Tailor 512g1".into(),
            dispatch_caps(&["moonshotai/kimi-k2.6"], &[]),
        );
        assert!(resolve_requested_model(&catalog_state, "moonshotai/kimi-k2.6").is_none());
        assert!(resolve_requested_model(&catalog_state, "kimi-k2.6").is_none());

        let live_state = dispatch_test_state_with_catalog(config, vec![]);
        live_state.registry.upsert_device(
            "node-kimi".into(),
            "Tailor 512g1".into(),
            dispatch_caps(&["moonshotai/kimi-k2.6"], &[]),
        );
        assert!(resolve_requested_model(&live_state, "moonshotai/kimi-k2.6").is_none());
    }

    #[test]
    fn tight_budget_no_max_tokens_accepts_with_clamp() {
        // Reproduces the production bug: "hi" to kimi-k2.6 with a 4535-credit
        // effective budget. Before: rejected (need 16393). After: accepted,
        // clamped to what fits.
        let model = kimi_like();
        let req = req_with("hi", None);
        let decision = compute_clamp(&model, &req, 4535).expect("should accept, not reject");
        // client_max defaults to the catalog ceiling.
        assert_eq!(decision.client_max, 16384);
        // prompt_tokens_est = (2/4).ceil() + 16 = 17 → 17*0.5e-6*1e6 = 8.5 → 9 credits.
        // remaining = 4535 - 9 = 4526 → affordable = floor(4526 / 1.0) = 4526.
        assert_eq!(decision.effective_max, 4526);
        assert!(decision.clamped);
        // Post-clamp reservation must be within budget.
        let reserved = ledger::cost_credits(
            prompt_tokens_estimate(&req),
            decision.effective_max,
            model.prompt_price_usd(),
            model.completion_price_usd(),
        );
        assert!(reserved <= 4535, "reserved={} should fit in 4535", reserved);
    }

    #[test]
    fn budget_below_prompt_plus_one_rejects() {
        // Effective budget smaller than prompt_cost + 1 completion credit must
        // still reject. For kimi with "hi" the floor is 9 + 1 = 10 credits.
        let model = kimi_like();
        let req = req_with("hi", None);
        let err = compute_clamp(&model, &req, 5).expect_err("should reject");
        assert_eq!(err, 10);
    }

    #[test]
    fn client_max_tokens_smaller_than_affordable_is_preserved() {
        // Well-funded caller with max_tokens=500 should NOT be scaled up.
        let model = kimi_like();
        let req = req_with("hi", Some(500));
        let decision = compute_clamp(&model, &req, 10_000_000).expect("should accept");
        assert_eq!(decision.client_max, 500);
        assert_eq!(decision.effective_max, 500);
        assert!(!decision.clamped);
    }

    #[test]
    fn well_funded_no_max_tokens_uses_catalog_ceiling() {
        // A paying user who omits max_tokens still gets the full catalog
        // ceiling as before — no regression.
        let model = kimi_like();
        let req = req_with("hi", None);
        let decision = compute_clamp(&model, &req, 10_000_000).expect("should accept");
        assert_eq!(decision.effective_max, 16384);
        assert_eq!(decision.client_max, 16384);
        assert!(!decision.clamped);
    }

    #[test]
    fn client_max_above_catalog_clamped_down_to_ceiling() {
        // Client asked for more than the catalog allows; we never reserve
        // past the ceiling regardless of budget.
        let model = kimi_like();
        let req = req_with("hi", Some(50_000));
        let decision = compute_clamp(&model, &req, 10_000_000).expect("should accept");
        assert_eq!(decision.effective_max, 16384);
        // client_max is already capped to catalog_max before the clamp, so
        // the decision reports "not clamped by budget" — the ceiling applied
        // at parse time, not the budget path.
        assert_eq!(decision.client_max, 16384);
    }

    #[test]
    fn free_model_skips_affordability_and_takes_ceiling() {
        // For a free model, the completion-price inverse is undefined; we
        // should clamp to the catalog ceiling without dividing by zero.
        let model = free_like();
        let req = req_with("hello world", None);
        // 2 credits covers prompt_cost(=1) + one_out_cost(=1) since free.
        let decision = compute_clamp(&model, &req, 2).expect("should accept");
        assert_eq!(decision.effective_max, 2048);
    }

    #[test]
    fn tiny_budget_one_token_floor() {
        // Budget equal to prompt_cost + 1 completion token: accepts with a
        // 1-token ceiling.
        let model = kimi_like();
        let req = req_with("hi", None);
        // 10 = 9 prompt + 1 completion.
        let decision = compute_clamp(&model, &req, 10).expect("should accept at floor");
        assert_eq!(decision.effective_max, 1);
        assert!(decision.clamped);
    }

    #[test]
    fn auto_profile_keeps_tiny_openclaw_run_generic() {
        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, HeaderValue::from_static("OpenClaw/1.0"));
        let req = req_with("hi", Some(128));
        assert_eq!(
            infer_auto_route_profile(&headers, &req),
            AutoRouteProfile::Generic
        );
    }

    #[test]
    fn auto_profile_detects_large_openclaw_prompt() {
        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, HeaderValue::from_static("OpenClaw/1.0"));
        let req = req_with(&"x".repeat(4_500), Some(4096));
        assert_eq!(
            infer_auto_route_profile(&headers, &req),
            AutoRouteProfile::AgentHarness
        );
    }

    #[test]
    fn auto_profile_detects_agent_bootstrap_prompt() {
        let headers = HeaderMap::new();
        let req = req_with_system(
            "Load AGENTS.md and TOOLS.md from the workspace.",
            Some(8192),
        );
        assert_eq!(
            infer_auto_route_profile(&headers, &req),
            AutoRouteProfile::AgentHarness
        );
    }

    #[test]
    fn transient_warmup_error_detects_loading_model() {
        assert!(is_transient_warmup_error(
            "backend returned 503 Service Unavailable: {\"error\":{\"message\":\"Loading model\",\"type\":\"unavailable_error\",\"code\":503}}"
        ));
        assert!(!is_transient_warmup_error("ttft timeout"));
    }

    #[tokio::test]
    async fn loaded_large_single_supplier_uses_normal_first_token_deadline() {
        let model = kimi_like();
        let state = dispatch_test_state(dispatch_test_config(18), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );

        assert!(!single_supplier_large_cold_start_grace(&state, &model));
        assert_eq!(
            pre_first_token_deadline(&state, &model, 0),
            Duration::from_secs(18)
        );
    }

    #[tokio::test]
    async fn loaded_large_sole_supplier_big_prompt_exceeds_request_cap() {
        let model = kimi_like();
        let state = dispatch_test_state(dispatch_test_config(18), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        // 86.6k prompt: 18 + 86600/100 = 884s - the 300s request cap must
        // NOT clamp a sole supplier's cold prefill (9hg's 10:52Z death).
        assert_eq!(
            pre_first_token_deadline(&state, &model, 86_600),
            Duration::from_secs(884)
        );
        // And it clamps at the sole-supplier ceiling, never the 300s cap.
        assert_eq!(
            pre_first_token_deadline(&state, &model, 262_144),
            Duration::from_secs(SOLE_SUPPLIER_TTFT_CEILING_SECONDS)
        );
    }

    #[tokio::test]
    async fn multi_supplier_big_prompt_keeps_request_cap() {
        let model = kimi_like();
        let state = dispatch_test_state(dispatch_test_config(18), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        state.registry.upsert_device(
            "node-b".into(),
            "Node B".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        let cap = state.config.reliability.request_timeout_seconds;
        assert_eq!(
            pre_first_token_deadline(&state, &model, 86_600),
            Duration::from_secs(cap)
        );
    }

    #[tokio::test]
    async fn small_single_supplier_keeps_normal_first_token_deadline() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(18), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );

        assert!(!single_supplier_large_cold_start_grace(&state, &model));
        assert_eq!(
            pre_first_token_deadline(&state, &model, 0),
            Duration::from_secs(18)
        );
    }

    #[tokio::test]
    async fn big_prompt_scales_first_token_deadline() {
        // #243: a 39k ctx prompt needs >130s of prefill at observed fleet
        // rates; the deadline must cover it instead of killing the request
        // mid-prefill.
        let model = free_like();
        let mut config = dispatch_test_config(18);
        config.reliability.request_timeout_seconds = 300;
        let state = dispatch_test_state(config, &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );

        // 18s base + 39000/100 (long-context floor) = 408s; one registered
        // device is a sole supplier, so the 300s request cap does not clamp.
        assert_eq!(
            pre_first_token_deadline(&state, &model, 39_000),
            Duration::from_secs(408)
        );
        // Short prompts keep the 200 floor: 18 + 4000/200 = 38s
        assert_eq!(
            pre_first_token_deadline(&state, &model, 4_000),
            Duration::from_secs(38)
        );
    }

    #[tokio::test]
    async fn unresolved_model_is_retriable_during_registry_warmup() {
        let model = free_like();

        // Inside the warmup window an unresolved model returns a retriable
        // 503 (the supplier may simply not have re-announced yet).
        let mut config = dispatch_test_config(18);
        config.reliability.registry_warmup_seconds = 60;
        let state = dispatch_test_state(config, &model);
        assert!(matches!(
            unresolved_model_error(&state, "acme/missing-model"),
            GatewayError::NoEligibleDevice(_)
        ));

        // After the warmup window the same miss is a hard 404 again.
        let mut state = dispatch_test_state(dispatch_test_config(18), &model);
        state.config.reliability.registry_warmup_seconds = 60;
        state.started_at = std::time::Instant::now() - Duration::from_secs(120);
        assert!(matches!(
            unresolved_model_error(&state, "acme/missing-model"),
            GatewayError::ModelNotFound(_)
        ));
    }

    #[tokio::test]
    async fn large_loaded_supplier_uses_normal_deadline_even_with_extra_swappable_node() {
        let model = kimi_like();
        let state = dispatch_test_state(dispatch_test_config(18), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        state.registry.upsert_device(
            "node-b".into(),
            "Node B".into(),
            dispatch_caps(&[], &[&model.id]),
        );

        assert!(!single_supplier_large_cold_start_grace(&state, &model));
        assert_eq!(
            pre_first_token_deadline(&state, &model, 0),
            Duration::from_secs(18)
        );
    }

    #[tokio::test]
    async fn pick_and_dispatch_quarantines_failed_open_and_tries_next_device() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(1), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        state.registry.upsert_device(
            "node-b".into(),
            "Node B".into(),
            dispatch_caps(&[], &[&model.id]),
        );

        let relay = state.relay.clone();
        let signal_second_ready = tokio::spawn(async move {
            let mut seen = std::collections::HashSet::new();
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                for session_id in relay.test_ready_waiter_ids() {
                    if seen.insert(session_id.clone()) && seen.len() == 2 {
                        assert!(relay.test_signal_ready(&session_id));
                        return;
                    }
                }
                if Instant::now() >= deadline {
                    panic!("timed out waiting for second relay-open attempt");
                }
                sleep(Duration::from_millis(20)).await;
            }
        });

        let (rx, target_node, _session_id, _heavy) = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(16))).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect("dispatch should retry on relay-open failure");
        drop(rx);

        signal_second_ready
            .await
            .expect("ready waiter task should finish");

        assert_eq!(target_node, "node-b");
        let eligible = state.registry.eligible_devices(&model.id);
        let eligible_ids: Vec<_> = eligible.iter().map(|d| d.node_id.as_str()).collect();
        assert_eq!(eligible_ids, vec!["node-b"]);
        assert_eq!(state.registry.in_flight("node-a"), 0);
        assert_eq!(state.registry.in_flight("node-b"), 1);
    }

    #[tokio::test]
    async fn heavy_hold_refuses_second_heavy_on_same_device() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(1), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        // An incumbent heavy holds the only eligible device.
        assert!(state.registry.admit("node-a", true, None));

        let err = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(8192))).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect_err("second heavy must be refused");

        assert!(matches!(err, GatewayError::HeavyContention(_)));
        assert_eq!(state.registry.in_flight("node-a"), 1);
        assert_eq!(state.registry.heavy_in_flight("node-a"), 1);
    }

    #[tokio::test]
    async fn heavy_hold_prefers_heavy_free_device() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(2), &model);
        for node in ["node-a", "node-b"] {
            state.registry.upsert_device(
                node.into(),
                node.into(),
                dispatch_caps(&[&model.id], &[]),
            );
        }
        assert!(state.registry.admit("node-a", true, None));

        let relay = state.relay.clone();
        let signal_ready = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(session_id) = relay.test_ready_waiter_ids().into_iter().next() {
                    assert!(relay.test_signal_ready(&session_id));
                    return;
                }
                if Instant::now() >= deadline {
                    panic!("timed out waiting for relay-open attempt");
                }
                sleep(Duration::from_millis(20)).await;
            }
        });

        let (rx, target_node, _session_id, heavy) = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(8192))).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect("heavy should land on the heavy-free device");
        drop(rx);
        signal_ready.await.expect("ready waiter task should finish");

        assert_eq!(target_node, "node-b");
        assert!(heavy);
        assert_eq!(state.registry.in_flight("node-b"), 1);
        assert_eq!(state.registry.heavy_in_flight("node-b"), 1);
    }

    #[tokio::test]
    async fn slot_occupancy_prefers_device_with_free_slot() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(2), &model);
        let mut full_caps = dispatch_caps(&[&model.id], &[]);
        full_caps.backend_slots_busy = Some(2);
        full_caps.backend_slots_total = Some(2);
        state
            .registry
            .upsert_device("node-a".into(), "node-a".into(), full_caps);
        let mut free_caps = dispatch_caps(&[&model.id], &[]);
        free_caps.backend_slots_busy = Some(0);
        free_caps.backend_slots_total = Some(2);
        state
            .registry
            .upsert_device("node-b".into(), "node-b".into(), free_caps);

        let relay = state.relay.clone();
        let signal_ready = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(session_id) = relay.test_ready_waiter_ids().into_iter().next() {
                    assert!(relay.test_signal_ready(&session_id));
                    return;
                }
                if Instant::now() >= deadline {
                    panic!("timed out waiting for relay-open attempt");
                }
                sleep(Duration::from_millis(20)).await;
            }
        });

        let (rx, target_node, _session_id, _heavy) = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", None)).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect("light request should land on the slot-free device");
        drop(rx);
        signal_ready.await.expect("ready waiter task should finish");

        assert_eq!(target_node, "node-b");
        assert_eq!(state.registry.in_flight("node-b"), 1);
    }

    #[tokio::test]
    async fn slot_occupancy_falls_back_when_every_device_is_full() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(2), &model);
        for node in ["node-a", "node-b"] {
            let mut caps = dispatch_caps(&[&model.id], &[]);
            caps.backend_slots_busy = Some(2);
            caps.backend_slots_total = Some(2);
            state.registry.upsert_device(node.into(), node.into(), caps);
        }

        let relay = state.relay.clone();
        let signal_ready = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(session_id) = relay.test_ready_waiter_ids().into_iter().next() {
                    assert!(relay.test_signal_ready(&session_id));
                    return;
                }
                if Instant::now() >= deadline {
                    panic!("timed out waiting for relay-open attempt");
                }
                sleep(Duration::from_millis(20)).await;
            }
        });

        let (rx, target_node, _session_id, _heavy) = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", None)).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect("fully occupied fleet must still dispatch, never refuse");
        drop(rx);
        signal_ready.await.expect("ready waiter task should finish");

        assert!(target_node == "node-a" || target_node == "node-b");
        assert_eq!(state.registry.in_flight(&target_node), 1);
    }

    #[test]
    fn co_resident_ttft_adjust_extends_deadline_only_beside_heavy() {
        let reliability = crate::config::ReliabilityConfig {
            heavy_co_resident_ttft_bonus_seconds: 180,
            ..crate::config::ReliabilityConfig::default()
        };
        let base = Duration::from_secs(120);
        assert_eq!(co_resident_ttft_adjust(base, false, &reliability), base);
        assert_eq!(
            co_resident_ttft_adjust(base, true, &reliability),
            Duration::from_secs(300)
        );
    }

    #[tokio::test]
    async fn heavy_hold_admits_light_beside_heavy() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(1), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        assert!(state.registry.admit("node-a", true, None));

        let relay = state.relay.clone();
        let signal_ready = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(session_id) = relay.test_ready_waiter_ids().into_iter().next() {
                    assert!(relay.test_signal_ready(&session_id));
                    return;
                }
                if Instant::now() >= deadline {
                    panic!("timed out waiting for relay-open attempt");
                }
                sleep(Duration::from_millis(20)).await;
            }
        });

        let (rx, target_node, _session_id, heavy) = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(16))).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect("light request must admit beside an in-flight heavy");
        drop(rx);
        signal_ready.await.expect("ready waiter task should finish");

        assert_eq!(target_node, "node-a");
        assert!(!heavy);
        assert_eq!(state.registry.in_flight("node-a"), 2);
        assert_eq!(state.registry.heavy_in_flight("node-a"), 1);
    }

    #[tokio::test]
    async fn apmhelp_lane_strictly_prefers_employee_supply() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(1), &model);
        state.registry.upsert_device(
            "fleet-a".into(),
            "Fleet A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        state.registry.upsert_device_with_class(
            "emp-b".into(),
            "Emp B".into(),
            dispatch_caps(&[&model.id], &[]),
            true,
        );

        let relay = state.relay.clone();
        let signal_ready = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(session_id) = relay.test_ready_waiter_ids().into_iter().next() {
                    assert!(relay.test_signal_ready(&session_id));
                    return;
                }
                if Instant::now() >= deadline {
                    panic!("timed out waiting for relay-open attempt");
                }
                sleep(Duration::from_millis(20)).await;
            }
        });

        let (rx, target_node, _session_id, _heavy) = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(16))).unwrap(),
            &[],
            None,
            &[],
            true,
            0,
            None,
        )
        .await
        .expect("lane request should land on the employee device");
        drop(rx);
        signal_ready.await.expect("ready waiter task should finish");

        assert_eq!(target_node, "emp-b");
    }

    #[tokio::test]
    async fn default_lane_never_sees_employee_supply() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(1), &model);
        state.registry.upsert_device_with_class(
            "emp-b".into(),
            "Emp B".into(),
            dispatch_caps(&[&model.id], &[]),
            true,
        );

        let err = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(16))).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect_err("default-lane request must not reach employee supply");

        assert!(matches!(err, GatewayError::NoEligibleDevice(_)));
    }

    async fn saturated_dispatch_err(saturation_429: bool, with_device: bool) -> GatewayError {
        let model = free_like();
        let mut config = dispatch_test_config(18);
        config.scheduler.max_queue_depth = 1;
        config.reliability.saturation_429 = saturation_429;
        let state = dispatch_test_state(config, &model);
        if with_device {
            state.registry.upsert_device(
                "sat-a".into(),
                "Sat A".into(),
                dispatch_caps(&[&model.id], &[]),
            );
            assert!(state.registry.admit("sat-a", false, None));
            assert_eq!(state.registry.in_flight("sat-a"), 1);
        }
        pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(16))).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect_err("saturated or empty fleet must not dispatch")
    }

    #[tokio::test]
    async fn saturation_flag_off_keeps_503_no_eligible_device() {
        let err = saturated_dispatch_err(false, true).await;
        assert!(matches!(err, GatewayError::NoEligibleDevice(_)));
        assert_eq!(err.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn saturation_flag_on_returns_429_with_retry_after() {
        let err = saturated_dispatch_err(true, true).await;
        assert!(matches!(err, GatewayError::AtCapacity(_)));
        assert_eq!(err.code(), "at_capacity");
        let response = axum::response::IntoResponse::into_response(err);
        assert_eq!(response.status(), axum::http::StatusCode::TOO_MANY_REQUESTS);
        assert!(response
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .is_some());
    }

    #[tokio::test]
    async fn saturation_flag_on_without_supply_stays_503() {
        let err = saturated_dispatch_err(true, false).await;
        assert!(matches!(err, GatewayError::NoEligibleDevice(_)));
    }

    #[test]
    fn at_capacity_still_cascades_for_virtual_models_only() {
        let err = GatewayError::AtCapacity("m".into());
        assert!(should_cascade(&err, true, &[]));
        assert!(!should_cascade(&err, false, &[]));
        assert_eq!(error_to_status_label(&err), "at_capacity");
    }

    async fn heartbeat_dispatch_err(
        queue_depth: u32,
        throttle_level: u32,
        thermal: teale_protocol::ThermalLevel,
        admit: bool,
    ) -> GatewayError {
        let model = free_like();
        let mut config = dispatch_test_config(18);
        config.scheduler.max_queue_depth = 2;
        config.reliability.saturation_429 = true;
        let state = dispatch_test_state(config, &model);
        state.registry.upsert_device(
            "hb-a".into(),
            "Hb A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        state.registry.apply_heartbeat(
            "hb-a",
            &teale_protocol::HeartbeatPayload {
                device_id: "hb-a".into(),
                timestamp: 0.0,
                thermal_level: thermal,
                throttle_level,
                loaded_models: vec![model.id.clone()],
                is_generating: false,
                queue_depth,
                ewma_tokens_per_second: Some(50.0),
            },
        );
        if admit {
            assert!(state.registry.admit("hb-a", false, None));
            assert!(state.registry.admit("hb-a", false, None));
        }
        pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(16))).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect_err("must not dispatch")
    }

    #[tokio::test]
    async fn saturation_from_heartbeat_queue_depth_is_429() {
        use teale_protocol::ThermalLevel;
        let err = heartbeat_dispatch_err(2, 100, ThermalLevel::Nominal, false).await;
        assert!(matches!(err, GatewayError::AtCapacity(_)), "{err:?}");
    }

    #[tokio::test]
    async fn zero_throttle_is_not_saturation() {
        use teale_protocol::ThermalLevel;
        // At the in-flight cap but throttle 0: undispatchable regardless of
        // queue, so it must stay a 503, not a retry-later 429.
        let err = heartbeat_dispatch_err(0, 0, ThermalLevel::Nominal, true).await;
        assert!(matches!(err, GatewayError::NoEligibleDevice(_)), "{err:?}");
        let err = heartbeat_dispatch_err(2, 0, ThermalLevel::Nominal, false).await;
        assert!(matches!(err, GatewayError::NoEligibleDevice(_)), "{err:?}");
    }

    #[tokio::test]
    async fn critical_thermal_with_full_queue_is_not_saturation() {
        use teale_protocol::ThermalLevel;
        let err = heartbeat_dispatch_err(2, 100, ThermalLevel::Critical, false).await;
        assert!(matches!(err, GatewayError::NoEligibleDevice(_)), "{err:?}");
    }

    #[test]
    fn backend_client_error_classification() {
        assert!(is_backend_client_error(
            "backend returned 400 Bad Request: {\"error\":{\"code\":400,\"type\":\"exceed_context_size_error\"}}"
        ));
        assert!(is_backend_client_error(
            "backend returned 422 Unprocessable Entity: bad"
        ));
        assert!(!is_backend_client_error(
            "backend returned 500 Internal Server Error: boom"
        ));
        assert!(!is_backend_client_error("relay closed"));
    }

    #[tokio::test]
    async fn dispatch_refuses_prompt_beyond_every_supplier_ceiling() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(1), &model);
        let mut caps = dispatch_caps(&[&model.id], &[]);
        caps.effective_context = Some(1024);
        state
            .registry
            .upsert_device("node-a".into(), "A".into(), caps);

        let err = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(16))).unwrap(),
            &[],
            None,
            &[],
            false,
            5000,
            None,
        )
        .await
        .expect_err("over-ceiling prompt must refuse at dispatch");

        assert!(matches!(err, GatewayError::PromptExceedsContext { .. }));
    }

    #[tokio::test]
    async fn dispatch_refuses_claim_when_prompt_fits_but_completion_budget_tips_it_over() {
        // hz4g's ghost: prompt 260k fits a 262,144 ceiling, but
        // prompt + max_tokens does not - this must refuse terminal and
        // named, never surface as a retriable "no eligible device".
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(1), &model);
        let mut caps = dispatch_caps(&[&model.id], &[]);
        caps.effective_context = Some(262_144);
        state
            .registry
            .upsert_device("node-a".into(), "A".into(), caps);

        let err = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(16))).unwrap(),
            &[],
            Some(268_000), // required_ctx: prompt + completion budget
            &[],
            false,
            260_000, // prompt estimate alone fits
            None,
        )
        .await
        .expect_err("claim over the ceiling must refuse at dispatch");

        match err {
            GatewayError::PromptExceedsContext {
                estimated, ceiling, ..
            } => {
                assert_eq!(estimated, 268_000);
                assert_eq!(ceiling, 262_144);
            }
            other => panic!("expected PromptExceedsContext, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn dispatch_falls_through_to_supplier_without_advertised_ceiling() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(1), &model);
        let mut capped = dispatch_caps(&[&model.id], &[]);
        capped.effective_context = Some(1024);
        state
            .registry
            .upsert_device("node-capped".into(), "C".into(), capped);
        // Legacy node: no effective_context advertised - trusted.
        state.registry.upsert_device(
            "node-legacy".into(),
            "L".into(),
            dispatch_caps(&[&model.id], &[]),
        );

        let relay = state.relay.clone();
        let signal_ready = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(session_id) = relay.test_ready_waiter_ids().into_iter().next() {
                    assert!(relay.test_signal_ready(&session_id));
                    return;
                }
                if Instant::now() >= deadline {
                    panic!("timed out waiting for relay-open attempt");
                }
                sleep(Duration::from_millis(20)).await;
            }
        });

        let (rx, target_node, _session_id, _heavy) = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(16))).unwrap(),
            &[],
            None,
            &[],
            false,
            5000,
            None,
        )
        .await
        .expect("legacy supplier without a ceiling stays dispatchable");
        drop(rx);
        signal_ready.await.expect("ready waiter task should finish");

        assert_eq!(target_node, "node-legacy");
    }

    #[tokio::test]
    async fn pick_and_dispatch_prefers_requested_linked_node() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(2), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        state.registry.upsert_device(
            "node-b".into(),
            "Node B".into(),
            dispatch_caps(&[&model.id], &[]),
        );

        let relay = state.relay.clone();
        let signal_ready = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(session_id) = relay.test_ready_waiter_ids().into_iter().next() {
                    assert!(relay.test_signal_ready(&session_id));
                    return;
                }
                if Instant::now() >= deadline {
                    panic!("timed out waiting for relay-open attempt");
                }
                sleep(Duration::from_millis(20)).await;
            }
        });

        let (rx, target_node, _session_id, _heavy) = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(16))).unwrap(),
            &[],
            None,
            &["node-b".to_string()],
            false,
            0,
            None,
        )
        .await
        .expect("dispatch should choose preferred node");
        drop(rx);

        signal_ready.await.expect("ready waiter task should finish");
        assert_eq!(target_node, "node-b");
        assert_eq!(state.registry.in_flight("node-b"), 1);
    }

    #[tokio::test]
    async fn pick_and_dispatch_records_dispatch_metric_on_success() {
        // DISPATCH_SECONDS is a process-global histogram: use a model id no
        // other test dispatches on, so concurrent successful dispatches on
        // free/tiny cannot add samples between `before` and `after`.
        let mut model = free_like();
        model.id = "free/dispatch-metric-isolated".into();
        let state = dispatch_test_state(dispatch_test_config(2), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );

        let before = metrics::DISPATCH_SECONDS
            .with_label_values(&[&model.id, "traffic"])
            .get_sample_count();

        let relay = state.relay.clone();
        let signal_ready = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(session_id) = relay.test_ready_waiter_ids().into_iter().next() {
                    assert!(relay.test_signal_ready(&session_id));
                    return;
                }
                if Instant::now() >= deadline {
                    panic!("timed out waiting for relay-open attempt");
                }
                sleep(Duration::from_millis(20)).await;
            }
        });

        let (rx, _target, _session_id, _heavy) = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(16))).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect("dispatch should succeed");
        drop(rx);
        signal_ready.await.expect("ready waiter task should finish");

        let after = metrics::DISPATCH_SECONDS
            .with_label_values(&[&model.id, "traffic"])
            .get_sample_count();
        assert_eq!(after, before + 1, "successful dispatch records one sample");
    }

    #[tokio::test]
    async fn pick_and_dispatch_loaded_single_large_supplier_quarantines_failed_open() {
        let model = kimi_like();
        let state = dispatch_test_state(dispatch_test_config(10), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );

        let err = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("hi", Some(16))).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect_err("loaded single large supplier should not get cold-start grace");

        assert!(matches!(err, GatewayError::AllUpstreamsFailed(_)));
        let eligible = state.registry.eligible_devices(&model.id);
        assert!(eligible.is_empty());
        assert_eq!(state.registry.in_flight("node-a"), 0);
    }

    #[tokio::test]
    async fn pick_and_dispatch_sticks_follow_up_to_same_node() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(2), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        state.registry.upsert_device(
            "node-b".into(),
            "Node B".into(),
            dispatch_caps(&[&model.id], &[]),
        );

        // Signal ready for every relay-open attempt, both turns.
        let relay = state.relay.clone();
        let signal_all = tokio::spawn(async move {
            let mut seen = std::collections::HashSet::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            while seen.len() < 2 {
                for session_id in relay.test_ready_waiter_ids() {
                    if seen.insert(session_id.clone()) {
                        assert!(relay.test_signal_ready(&session_id));
                    }
                }
                if Instant::now() >= deadline {
                    panic!("timed out waiting for two relay-open attempts");
                }
                sleep(Duration::from_millis(20)).await;
            }
        });

        // Turn 1 lands on either node; keep the receiver alive so that
        // node stays in-flight and least-loaded scheduling would move
        // turn 2 to the other node absent stickiness.
        let (rx1, first_node, _s1, _h1) = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("sticky convo", Some(16))).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect("turn 1 should dispatch");

        let (_rx2, second_node, _s2, _h2) = pick_and_dispatch(
            &state,
            &model,
            &serde_json::to_value(req_with("sticky convo", Some(16))).unwrap(),
            &[],
            None,
            &[],
            false,
            0,
            None,
        )
        .await
        .expect("turn 2 should dispatch");
        drop(rx1);

        signal_all.await.expect("ready waiter task should finish");
        assert_eq!(
            first_node, second_node,
            "follow-up turn should stick to the node that served turn 1"
        );
        assert_eq!(state.registry.in_flight(&first_node), 2);
    }

    #[tokio::test]
    async fn pick_and_dispatch_stickiness_skips_excluded_node() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(1), &model);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        state.registry.upsert_device(
            "node-b".into(),
            "Node B".into(),
            dispatch_caps(&[], &[&model.id]),
        );

        // Pin the conversation to node-a, then make its relay-open fail:
        // the retry must fall through to node-b, not error out chasing
        // the excluded sticky node.
        let body = serde_json::to_value(req_with("doomed convo", Some(16))).unwrap();
        let key = convo_stickiness_key(&model.id, &body).expect("user turn gives a key");
        state.registry.note_convo(&key, "node-a");

        let relay = state.relay.clone();
        let signal_second_ready = tokio::spawn(async move {
            let mut seen = std::collections::HashSet::new();
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                for session_id in relay.test_ready_waiter_ids() {
                    if seen.insert(session_id.clone()) && seen.len() == 2 {
                        assert!(relay.test_signal_ready(&session_id));
                        return;
                    }
                }
                if Instant::now() >= deadline {
                    panic!("timed out waiting for second relay-open attempt");
                }
                sleep(Duration::from_millis(20)).await;
            }
        });

        let (rx, target_node, _session_id, _heavy) =
            pick_and_dispatch(&state, &model, &body, &[], None, &[], false, 0, None)
                .await
                .expect("dispatch should retry on relay-open failure");
        drop(rx);

        signal_second_ready
            .await
            .expect("ready waiter task should finish");
        assert_eq!(target_node, "node-b");
    }

    fn static_principal() -> AuthPrincipal {
        AuthPrincipal {
            kind: PrincipalKind::Static {
                scope: "internal".into(),
            },
        }
    }

    fn device_principal(device_id: &str) -> AuthPrincipal {
        AuthPrincipal {
            kind: PrincipalKind::Device {
                device_id: device_id.to_string(),
            },
        }
    }

    /// Q1: a streaming request against a saturated fleet gets a real 429 +
    /// Retry-After from the HTTP handler, not a 200 followed by an SSE
    /// error event.
    #[tokio::test]
    async fn streaming_request_on_saturated_fleet_returns_429_not_sse() {
        let model = free_like();
        let mut config = dispatch_test_config(18);
        config.scheduler.max_queue_depth = 1;
        config.reliability.saturation_429 = true;
        let state = dispatch_test_state(config, &model);
        state.registry.upsert_device(
            "sat-a".into(),
            "Sat A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        assert!(state.registry.admit("sat-a", false, None));
        let body = serde_json::json!({
            "model": model.id,
            "stream": true,
            "max_tokens": 16,
            "messages": [{ "role": "user", "content": "hi" }],
        });

        let result = chat_completions(
            State(state.clone()),
            HeaderMap::new(),
            Extension(static_principal()),
            Json(body),
        )
        .await;
        let err = match result {
            Ok(_) => panic!("a saturated fleet must not commit a 200 SSE stream"),
            Err(err) => err,
        };
        assert!(matches!(err, GatewayError::AtCapacity(_)), "{err:?}");
        let response = err.into_response();
        let status = response.status();
        assert_eq!(status, axum::http::StatusCode::TOO_MANY_REQUESTS);
        assert!(response
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .is_some());
        // Only the pre-existing admission is in flight: nothing leaked.
        assert_eq!(state.registry.in_flight("sat-a"), 1);
    }

    /// Q1: when every relay open fails on the first attempt, a streaming
    /// request gets the upstream-failure status code (and the in-flight
    /// counters are released), not a 200 SSE stream.
    #[tokio::test]
    async fn streaming_request_with_unreachable_supply_returns_error_status() {
        let model = free_like();
        let state = dispatch_test_state(dispatch_test_config(1), &model);
        state.registry.upsert_device(
            "dead-a".into(),
            "Dead A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        let body = serde_json::json!({
            "model": model.id,
            "stream": true,
            "messages": [{ "role": "user", "content": "hi" }],
        });

        let result = chat_completions(
            State(state.clone()),
            HeaderMap::new(),
            Extension(static_principal()),
            Json(body),
        )
        .await;
        let err = match result {
            Ok(_) => panic!("an unreachable fleet must not commit a 200 SSE stream"),
            Err(err) => err,
        };
        let all_failed = matches!(err, GatewayError::AllUpstreamsFailed(_));
        assert!(all_failed, "{err:?}");
        assert!(err.status().is_server_error());
        assert_eq!(state.registry.in_flight("dead-a"), 0);
    }

    fn huge_ceiling_model() -> CatalogModel {
        serde_yaml::from_str(
            r#"
id: test/ds4-like
display_name: DS4-like
owned_by: test
context_length: 1000000
max_output_tokens: 384000
params_b: 284
pricing_prompt: "0.00000025"
pricing_completion: "0.00000050"
"#,
        )
        .unwrap()
    }

    fn funded_state(model: &CatalogModel, device_id: &str, credits: i64) -> AppState {
        let mut state = dispatch_test_state(dispatch_test_config(15), model);
        let pool = crate::db::open_in_memory().expect("in-memory ledger");
        ledger::admin_mint(&pool, device_id, credits, "test").expect("mint");
        state.db = Some(pool);
        state.registry.upsert_device(
            "node-a".into(),
            "Node A".into(),
            dispatch_caps(&[&model.id], &[]),
        );
        state
    }

    fn prepared_is_heavy(state: &AppState, prepared: &PreparedChatRequest) -> bool {
        let (prompt, max) = (prepared.prompt_tokens, prepared.requested_max_tokens);
        is_heavy_request(prompt, max, &state.config.reliability)
    }

    fn body_for(model: &CatalogModel, max_tokens: Option<u32>) -> Value {
        let mut req = req_with("hi", max_tokens);
        req.model = Some(model.id.clone());
        serde_json::to_value(req).unwrap()
    }

    /// Q2: a well-funded request that omits max_tokens is NOT rewritten to
    /// the 384k catalog ceiling: nothing is injected, it is not heavy, and
    /// its context claim is prompt + the 4096 default, not prompt + 384k.
    #[tokio::test]
    async fn omitted_max_tokens_is_not_injected_on_large_ceiling_model() {
        let model = huge_ceiling_model();
        let state = funded_state(&model, "dev-rich", 1_000_000_000);
        let principal = device_principal("dev-rich");

        let prepared = prepare_chat_request(
            &state,
            &HeaderMap::new(),
            &principal,
            body_for(&model, None),
        )
        .expect("prepares");

        assert!(prepared.req_body.get("max_tokens").is_none());
        assert_eq!(prepared.requested_max_tokens, None);
        assert_eq!(
            prepared.required_ctx,
            prepared.prompt_tokens + DEFAULT_COMPLETION_BUDGET
        );
        assert!(!prepared_is_heavy(&state, &prepared));
    }

    /// Q2: when the budget cannot cover the ceiling, the affordable cap IS
    /// forwarded (the ledger guard), but it neither makes the request heavy
    /// nor inflates the context claim past the default budget.
    #[tokio::test]
    async fn omitted_max_tokens_budget_cap_is_forwarded_but_not_heavy() {
        let model = huge_ceiling_model();
        let state = funded_state(&model, "dev-thin", 10_000);
        let principal = device_principal("dev-thin");

        let prepared = prepare_chat_request(
            &state,
            &HeaderMap::new(),
            &principal,
            body_for(&model, None),
        )
        .expect("prepares");

        let forwarded = prepared.req_body["max_tokens"]
            .as_u64()
            .expect("budget cap forwarded");
        assert!(forwarded > 4096 && forwarded < 384_000, "{forwarded}");
        assert_eq!(prepared.requested_max_tokens, None);
        assert_eq!(
            prepared.required_ctx,
            prepared.prompt_tokens + DEFAULT_COMPLETION_BUDGET
        );
        assert!(!prepared_is_heavy(&state, &prepared));
    }

    /// Q2: an explicit client max_tokens is still clamped to the catalog
    /// ceiling, forwarded, and drives both heavy classification and the
    /// context claim.
    #[tokio::test]
    async fn explicit_max_tokens_is_clamped_forwarded_and_classified() {
        let model = huge_ceiling_model();
        let state = funded_state(&model, "dev-rich", 1_000_000_000);
        let principal = device_principal("dev-rich");

        let prepared = prepare_chat_request(
            &state,
            &HeaderMap::new(),
            &principal,
            body_for(&model, Some(500_000)),
        )
        .expect("prepares");

        assert_eq!(prepared.req_body["max_tokens"], 384_000);
        assert_eq!(prepared.requested_max_tokens, Some(384_000));
        assert_eq!(prepared.required_ctx, prepared.prompt_tokens + 384_000);
        assert!(prepared_is_heavy(&state, &prepared));
    }

    #[test]
    fn forward_clamped_max_tokens_only_when_supplied_or_budget_bound() {
        let unclamped = ClampDecision {
            effective_max: 384_000,
            client_max: 384_000,
            clamped: false,
        };
        let budget_bound = ClampDecision {
            effective_max: 9_000,
            client_max: 384_000,
            clamped: true,
        };
        assert!(!should_forward_clamped_max_tokens(None, &unclamped));
        assert!(should_forward_clamped_max_tokens(None, &budget_bound));
        assert!(should_forward_clamped_max_tokens(Some(100), &unclamped));
        assert_eq!(completion_budget_for(None), DEFAULT_COMPLETION_BUDGET);
        assert_eq!(completion_budget_for(Some(77)), 77);
    }

    /// Q5: supplier-inflated counts never raise the bill above what the
    /// gateway observed / estimated.
    #[test]
    fn billing_caps_supplier_reported_counts() {
        let usage = serde_json::json!({
            "prompt_tokens": 1_000_000,
            "completion_tokens": 999_999,
        });
        let billed = billable_usage(Some(&usage), Some(999_999), 120, 500);
        assert_eq!(billed.prompt_tokens, 500);
        assert_eq!(billed.completion_tokens, 120);
    }

    /// Q5: missing upstream usage bills the gateway prompt estimate, never 0.
    #[test]
    fn billing_falls_back_to_gateway_prompt_estimate() {
        let billed = billable_usage(None, None, 37, 210);
        assert_eq!(billed.prompt_tokens, 210);
        assert_eq!(billed.completion_tokens, 37);
        assert_eq!(billed.total_tokens(), 247);
    }

    /// Q5: lower supplier counts are honored (the gateway count includes no
    /// tokenizer, so it is the ceiling, not the truth).
    #[test]
    fn billing_honors_lower_supplier_counts_and_floors_at_one() {
        let usage = serde_json::json!({ "prompt_tokens": 150, "completion_tokens": 30 });
        let billed = billable_usage(Some(&usage), Some(35), 40, 210);
        assert_eq!(billed.prompt_tokens, 150);
        assert_eq!(billed.completion_tokens, 30);
        assert_eq!(billable_usage(None, None, 0, 20).completion_tokens, 1);
    }

    /// Q5/Q8: the usage reported to clients is exactly the billed usage,
    /// keeping extra upstream fields.
    #[test]
    fn reported_usage_matches_billed_usage() {
        let upstream = serde_json::json!({
            "prompt_tokens": 9_999,
            "completion_tokens": 9_999,
            "total_tokens": 19_998,
            "prompt_tokens_details": { "cached_tokens": 12 },
        });
        let billed = billable_usage(Some(&upstream), None, 5, 100);
        let usage = billed.to_usage_json(Some(&upstream));
        assert_eq!(usage["prompt_tokens"], 100);
        assert_eq!(usage["completion_tokens"], 5);
        assert_eq!(usage["total_tokens"], 105);
        assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 12);
    }

    fn delta_chunk(delta: Value) -> Value {
        serde_json::json!({ "choices": [{ "delta": delta }] })
    }

    #[test]
    fn only_output_chunks_count_toward_billing() {
        let role = delta_chunk(serde_json::json!({ "role": "assistant" }));
        let empty = delta_chunk(serde_json::json!({ "content": "" }));
        let text = delta_chunk(serde_json::json!({ "content": "hi" }));
        let reasoning = delta_chunk(serde_json::json!({ "reasoning_content": "hm" }));
        let tool = delta_chunk(serde_json::json!({ "tool_calls": [{ "index": 0 }] }));
        let usage_only = serde_json::json!({ "choices": [], "usage": { "prompt_tokens": 1 } });
        assert!(!chunk_carries_output(&role));
        assert!(!chunk_carries_output(&empty));
        assert!(chunk_carries_output(&text));
        assert!(chunk_carries_output(&reasoning));
        assert!(chunk_carries_output(&tool));
        assert!(!chunk_carries_output(&usage_only));
    }

    /// Q4: one quarantine predicate for every retry path.
    #[test]
    fn retry_quarantine_predicate_skips_protected_cases() {
        assert!(retry_should_quarantine(false, false, false, false));
        assert!(!retry_should_quarantine(true, false, false, false));
        assert!(!retry_should_quarantine(false, true, false, false));
        assert!(!retry_should_quarantine(false, false, true, false));
        assert!(!retry_should_quarantine(false, false, false, true));
    }

    fn requests_total(model: &str, status: &str) -> u64 {
        metrics::REQUESTS_TOTAL
            .with_label_values(&[model, status])
            .get()
    }

    /// Q6: a request dropped before it finished is still counted.
    #[test]
    fn request_outcome_records_client_closed_on_drop() {
        let model = "test/outcome-drop";
        let closed_before = requests_total(model, "client_closed");
        drop(RequestOutcome::new(model, std::time::Instant::now()));
        assert_eq!(requests_total(model, "client_closed"), closed_before + 1);

        let ok_before = requests_total(model, "ok");
        let mut outcome = RequestOutcome::new(model, std::time::Instant::now());
        outcome.record("ok");
        drop(outcome);
        assert_eq!(requests_total(model, "ok"), ok_before + 1);
        // A recorded outcome does not also count as client_closed.
        assert_eq!(requests_total(model, "client_closed"), closed_before + 1);
    }

    /// Q7: an unresolvable client model string never becomes a metric label.
    #[tokio::test]
    async fn unresolved_model_uses_fixed_metric_label() {
        // The fixed-label series is process-global and other tests raise it
        // on parallel threads, so its growth is only bounded below. The
        // client's string is unique to this test: no series may carry it.
        let client_model = "attacker/unique-model-string-123";
        let state = dispatch_test_state_with_catalog(dispatch_test_config(15), vec![]);
        let before = requests_total("unknown", "model_not_found");
        let err = unresolved_model_error(&state, client_model);
        assert!(matches!(err, GatewayError::ModelNotFound(_)));
        assert!(requests_total("unknown", "model_not_found") > before);
        let leaked: Vec<String> = prometheus::gather()
            .iter()
            .filter(|family| {
                family.get_metric().iter().any(|metric| {
                    metric
                        .get_label()
                        .iter()
                        .any(|label| label.get_value() == client_model)
                })
            })
            .map(|family| family.get_name().to_string())
            .collect();
        assert!(
            leaked.is_empty(),
            "client model became a label of {leaked:?}"
        );
    }

    #[test]
    fn convo_stickiness_key_derives_from_first_user_message() {
        let model = free_like();
        let body = serde_json::to_value(req_with("hello there", Some(16))).unwrap();
        let k1 = convo_stickiness_key(&model.id, &body).unwrap();
        let k2 = convo_stickiness_key(&model.id, &body).unwrap();
        assert_eq!(k1, k2, "same conversation gives a stable key");
        let other = serde_json::to_value(req_with("different", Some(16))).unwrap();
        assert_ne!(k1, convo_stickiness_key(&model.id, &other).unwrap());
        let no_user = serde_json::json!({"messages": [{"role": "assistant", "content": "hi"}]});
        assert_eq!(convo_stickiness_key(&model.id, &no_user), None);
    }

    /// Usage record: one row per relay-served request, written by the real
    /// handlers against a scripted node.
    mod usage_records {
        use super::*;
        use crate::db::DbPool;
        use crate::relay_client::RelayHandle;
        use crate::usage_record::UsageRecord;

        /// One relay open played by the scripted node: the relay request id
        /// it saw and the node it was sent to.
        #[derive(Debug, Clone)]
        pub(crate) struct Attempt {
            pub relay_request_id: String,
            pub node: String,
        }

        /// Plays the node's side of the relay: for the n-th relay open it
        /// signals ready, waits for the session to be registered, then sends
        /// `scripts[n]`.
        pub(crate) fn scripted_node(
            relay: RelayHandle,
            scripts: Vec<Vec<SessionEvent>>,
        ) -> tokio::task::JoinHandle<Vec<Attempt>> {
            tokio::spawn(async move {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut seen = std::collections::HashSet::new();
                let mut attempts = Vec::new();
                for script in scripts {
                    let session_id = loop {
                        let fresh = relay
                            .test_ready_waiter_ids()
                            .into_iter()
                            .find(|id| !seen.contains(id));
                        if let Some(id) = fresh {
                            break id;
                        }
                        assert!(Instant::now() < deadline, "no relay open arrived");
                        sleep(Duration::from_millis(5)).await;
                    };
                    seen.insert(session_id.clone());
                    assert!(relay.test_signal_ready(&session_id));
                    let (relay_request_id, node, tx) = loop {
                        if let Some(session) = relay.test_pending_session(&session_id) {
                            break session;
                        }
                        assert!(Instant::now() < deadline, "session never registered");
                        sleep(Duration::from_millis(5)).await;
                    };
                    attempts.push(Attempt {
                        relay_request_id,
                        node,
                    });
                    for event in script {
                        tx.send(event).await.expect("handler is listening");
                    }
                }
                attempts
            })
        }

        pub(crate) fn chunk(v: Value) -> SessionEvent {
            SessionEvent::Chunk(v)
        }

        /// A served answer: a role preamble, content, reasoning and a
        /// tool-call delta (3 output chunks, 9 + 2 + 7 = 18 output bytes), a
        /// usage chunk (backend 7 in / 9 out) and the node's count of 5.
        pub(crate) fn served_script() -> Vec<SessionEvent> {
            vec![
                chunk(serde_json::json!({
                    "id": "chatcmpl-upstream",
                    "choices": [{ "delta": { "role": "assistant" } }]
                })),
                chunk(serde_json::json!({
                    "choices": [{ "delta": { "content": "Hello wor" } }]
                })),
                chunk(serde_json::json!({
                    "choices": [{ "delta": { "reasoning_content": "hm" } }]
                })),
                chunk(serde_json::json!({
                    "choices": [{ "delta": { "tool_calls": [{
                        "index": 0,
                        "function": { "name": "f", "arguments": "{\"a\":1}" }
                    }] } }]
                })),
                chunk(serde_json::json!({
                    "choices": [],
                    "usage": { "prompt_tokens": 7, "completion_tokens": 9 }
                })),
                SessionEvent::Complete {
                    tokens_out: Some(5),
                },
            ]
        }

        pub(crate) fn failed_before_first_token() -> Vec<SessionEvent> {
            vec![SessionEvent::Error {
                message: "backend crashed".into(),
                code: None,
            }]
        }

        /// Priced so the supplier's 70% share of a tiny answer is not 0
        /// (a DIRECT_EARN row is written only when it is above 0).
        pub(crate) fn priced_model() -> CatalogModel {
            serde_yaml::from_str(
                r#"
id: test/priced
display_name: test/priced
owned_by: test
context_length: 32768
max_output_tokens: 8192
params_b: 8.0
pricing_prompt: "0.00001"
pricing_completion: "0.00002"
"#,
            )
            .unwrap()
        }

        pub(crate) fn row_count(pool: &DbPool) -> i64 {
            pool.lock()
                .query_row("SELECT COUNT(*) FROM usage_records", [], |r| r.get(0))
                .unwrap()
        }

        /// Every row once the off-path insert has landed, plus a grace
        /// period in which a second (wrong) row would show.
        pub(crate) async fn rows_after_request(pool: &DbPool) -> Vec<UsageRecord> {
            let deadline = Instant::now() + Duration::from_secs(5);
            while row_count(pool) == 0 && Instant::now() < deadline {
                sleep(Duration::from_millis(10)).await;
            }
            sleep(Duration::from_millis(200)).await;
            let mut rows = Vec::new();
            for device in ["node-a", "node-b"] {
                rows.extend(crate::usage_record::list(pool, device, 0, None, 100).unwrap());
            }
            assert_eq!(
                rows.len() as i64,
                row_count(pool),
                "rows of an unknown device"
            );
            rows
        }

        pub(crate) fn direct_earn_ids(pool: &DbPool, device: &str) -> Vec<String> {
            let conn = pool.lock();
            let mut stmt = conn
                .prepare(
                    "SELECT ref_request_id FROM ledger
                      WHERE device_id = ? AND type = 'DIRECT_EARN'",
                )
                .unwrap();
            let ids = stmt
                .query_map([device], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            ids
        }

        /// The row of `served_script()` served by `attempt`, settled.
        pub(crate) fn assert_settled_row(
            pool: &DbPool,
            row: &UsageRecord,
            attempt: &Attempt,
            model: &CatalogModel,
            prompt_estimate: i64,
        ) {
            assert_eq!(row.relay_request_id, attempt.relay_request_id);
            assert_eq!(row.device_id, attempt.node);
            assert_eq!(row.model_id, model.id);
            assert_eq!(row.backend_prompt_tokens, Some(7));
            assert_eq!(row.backend_completion_tokens, Some(9));
            assert_eq!(row.output_chunks, 3);
            assert_eq!(row.node_reported_tokens, Some(5));
            assert_eq!(row.output_bytes, 18);
            assert_eq!(row.prompt_estimate, prompt_estimate);
            assert_eq!(row.billed_prompt_tokens, 7.min(prompt_estimate));
            assert_eq!(row.billed_completion_tokens, 3);
            assert!(row.settled);
            let settlement_id = row.settlement_id.clone().expect("settled row has an id");
            assert_eq!(direct_earn_ids(pool, &attempt.node), vec![settlement_id]);
            let cost = ledger::cost_credits(
                row.billed_prompt_tokens as u64,
                row.billed_completion_tokens as u64,
                model.prompt_price_usd(),
                model.completion_price_usd(),
            );
            assert_eq!(row.cost_credits, Some(cost));
            assert!(row.ts > 0);
        }

        fn chat_body(model: &CatalogModel, stream: bool) -> Value {
            serde_json::json!({
                "model": model.id,
                "stream": stream,
                "max_tokens": 16,
                "messages": [{ "role": "user", "content": "hi" }],
            })
        }

        /// "hi": 2 bytes -> div_ceil(4) + 16.
        const HI_PROMPT_ESTIMATE: i64 = 17;

        /// The `usage` of the gateway's own last chunk of an SSE answer
        /// (the billed numbers), as opposed to a backend usage chunk it
        /// forwarded.
        pub(crate) fn final_usage(sse: &str) -> Value {
            let last = sse
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .rfind(|data| *data != "[DONE]")
                .expect("a data line");
            let chunk: Value = serde_json::from_str(last).unwrap();
            assert_eq!(chunk["choices"], serde_json::json!([]), "{last}");
            chunk["usage"].clone()
        }

        pub(crate) async fn body_text(response: Response) -> String {
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            String::from_utf8(bytes.to_vec()).unwrap()
        }

        async fn chat(state: &AppState, principal: AuthPrincipal, body: Value) -> String {
            let response = chat_completions(
                State(state.clone()),
                HeaderMap::new(),
                Extension(principal),
                Json(body),
            )
            .await
            .expect("served");
            body_text(response).await
        }

        #[tokio::test]
        async fn streaming_chat_writes_one_settled_row_with_both_ids_and_all_counts() {
            let model = priced_model();
            let state = funded_state(&model, "buyer", 1_000_000);
            let pool = state.db.clone().unwrap();
            let node = scripted_node(state.relay.clone(), vec![served_script()]);

            let text = chat(&state, device_principal("buyer"), chat_body(&model, true)).await;
            let attempts = node.await.unwrap();

            assert_eq!(final_usage(&text)["completion_tokens"], 3, "{text}");
            let rows = rows_after_request(&pool).await;
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_settled_row(&pool, &rows[0], &attempts[0], &model, HI_PROMPT_ESTIMATE);
        }

        #[tokio::test]
        async fn buffered_chat_writes_one_settled_row_with_both_ids_and_all_counts() {
            let model = priced_model();
            let state = funded_state(&model, "buyer", 1_000_000);
            let pool = state.db.clone().unwrap();
            let node = scripted_node(state.relay.clone(), vec![served_script()]);

            let text = chat(&state, device_principal("buyer"), chat_body(&model, false)).await;
            let attempts = node.await.unwrap();

            let reply: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(reply["usage"]["completion_tokens"], 3);
            let rows = rows_after_request(&pool).await;
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_settled_row(&pool, &rows[0], &attempts[0], &model, HI_PROMPT_ESTIMATE);
        }

        async fn messages_request(state: &AppState, stream: bool) -> String {
            let model = priced_model();
            let body = serde_json::json!({
                "model": model.id,
                "max_tokens": 16,
                "stream": stream,
                "messages": [{ "role": "user", "content": "hi" }],
            });
            let response = crate::handlers::messages::messages(
                State(state.clone()),
                HeaderMap::new(),
                Extension(device_principal("buyer")),
                Json(body),
            )
            .await
            .expect("served");
            body_text(response).await
        }

        #[tokio::test]
        async fn buffered_messages_writes_one_settled_row_with_both_ids_and_all_counts() {
            let model = priced_model();
            let state = funded_state(&model, "buyer", 1_000_000);
            let pool = state.db.clone().unwrap();
            let node = scripted_node(state.relay.clone(), vec![served_script()]);

            let text = messages_request(&state, false).await;
            let attempts = node.await.unwrap();

            let reply: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(reply["usage"]["output_tokens"], 3);
            let rows = rows_after_request(&pool).await;
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_settled_row(&pool, &rows[0], &attempts[0], &model, HI_PROMPT_ESTIMATE);
        }

        #[tokio::test]
        async fn streaming_messages_writes_one_settled_row_with_both_ids_and_all_counts() {
            let model = priced_model();
            let state = funded_state(&model, "buyer", 1_000_000);
            let pool = state.db.clone().unwrap();
            let node = scripted_node(state.relay.clone(), vec![served_script()]);

            let text = messages_request(&state, true).await;
            let attempts = node.await.unwrap();

            assert!(text.contains("message_stop"), "{text}");
            let rows = rows_after_request(&pool).await;
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_settled_row(&pool, &rows[0], &attempts[0], &model, HI_PROMPT_ESTIMATE);
        }

        /// Static tokens don't settle, but the served request still gets
        /// its row: not settled, no settlement id, no credits.
        #[tokio::test]
        async fn static_token_request_writes_one_unsettled_row() {
            let model = priced_model();
            let state = funded_state(&model, "buyer", 1_000_000);
            let pool = state.db.clone().unwrap();
            let node = scripted_node(state.relay.clone(), vec![served_script()]);

            chat(&state, static_principal(), chat_body(&model, true)).await;
            let attempts = node.await.unwrap();

            let rows = rows_after_request(&pool).await;
            assert_eq!(rows.len(), 1, "{rows:?}");
            let row = &rows[0];
            assert!(!row.settled);
            assert_eq!(row.settlement_id, None);
            assert_eq!(row.cost_credits, None);
            assert_eq!(row.relay_request_id, attempts[0].relay_request_id);
            assert_eq!(row.device_id, attempts[0].node);
            assert_eq!(row.billed_completion_tokens, 3);
            assert_eq!(row.output_bytes, 18);
            assert!(direct_earn_ids(&pool, &attempts[0].node).is_empty());
        }

        async fn retried_request_writes_one_row_with_the_second_attempt_id(stream: bool) {
            let model = priced_model();
            let state = funded_state(&model, "buyer", 1_000_000);
            state.registry.upsert_device(
                "node-b".into(),
                "Node B".into(),
                dispatch_caps(&[&model.id], &[]),
            );
            let pool = state.db.clone().unwrap();
            let node = scripted_node(
                state.relay.clone(),
                vec![failed_before_first_token(), served_script()],
            );

            chat(&state, device_principal("buyer"), chat_body(&model, stream)).await;
            let attempts = node.await.unwrap();

            assert_eq!(attempts.len(), 2);
            assert_ne!(attempts[0].relay_request_id, attempts[1].relay_request_id);
            assert_ne!(attempts[0].node, attempts[1].node);
            let rows = rows_after_request(&pool).await;
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_settled_row(&pool, &rows[0], &attempts[1], &model, HI_PROMPT_ESTIMATE);
            assert!(direct_earn_ids(&pool, &attempts[0].node).is_empty());
        }

        #[tokio::test]
        async fn retried_streaming_request_writes_one_row_with_the_second_attempt_id() {
            retried_request_writes_one_row_with_the_second_attempt_id(true).await;
        }

        #[tokio::test]
        async fn retried_buffered_request_writes_one_row_with_the_second_attempt_id() {
            retried_request_writes_one_row_with_the_second_attempt_id(false).await;
        }

        /// A failed usage insert (here: the table is gone) never reaches
        /// the request: it is served, billed and settled as before.
        #[tokio::test]
        async fn failed_usage_insert_does_not_fail_the_request() {
            let model = priced_model();
            let state = funded_state(&model, "buyer", 1_000_000);
            let pool = state.db.clone().unwrap();
            pool.lock()
                .execute_batch("DROP TABLE usage_records")
                .unwrap();
            let node = scripted_node(state.relay.clone(), vec![served_script()]);

            let text = chat(&state, device_principal("buyer"), chat_body(&model, true)).await;
            let attempts = node.await.unwrap();

            assert_eq!(final_usage(&text)["completion_tokens"], 3, "{text}");
            assert!(text.contains("[DONE]"), "{text}");
            sleep(Duration::from_millis(200)).await;
            assert_eq!(direct_earn_ids(&pool, &attempts[0].node).len(), 1);
        }

        /// A request that never completed is not a served request: no row.
        #[tokio::test]
        async fn failed_request_writes_no_row() {
            let model = priced_model();
            let state = funded_state(&model, "buyer", 1_000_000);
            let pool = state.db.clone().unwrap();
            let node = scripted_node(state.relay.clone(), vec![failed_before_first_token()]);

            let text = chat(&state, device_principal("buyer"), chat_body(&model, true)).await;
            assert!(text.contains("error"), "{text}");
            node.await.unwrap();

            sleep(Duration::from_millis(300)).await;
            assert_eq!(row_count(&pool), 0);
        }

        #[test]
        fn output_bytes_count_text_reasoning_and_tool_arguments() {
            let delta = |d: Value| serde_json::json!({ "choices": [{ "delta": d }] });
            assert_eq!(
                chunk_output_bytes(&delta(serde_json::json!({ "role": "assistant" }))),
                0
            );
            assert_eq!(
                chunk_output_bytes(&delta(serde_json::json!({ "content": "héllo" }))),
                6
            );
            assert_eq!(
                chunk_output_bytes(&delta(serde_json::json!({
                    "reasoning": "ab",
                    "reasoning_content": "cde",
                    "tool_calls": [
                        { "function": { "name": "lookup", "arguments": "{}" } },
                        { "function": { "arguments": "xyz" } }
                    ]
                }))),
                2 + 3 + 2 + 3
            );
            assert_eq!(
                chunk_output_bytes(&serde_json::json!({ "choices": [], "usage": {} })),
                0
            );
        }
    }

    /// `[billing] output_count`: "chunks" (default, today's rule) and the
    /// opt-in "size_floor".
    mod output_count {
        use super::usage_records::*;
        use super::*;

        fn usage(completion_tokens: u64) -> Value {
            serde_json::json!({ "prompt_tokens": 7, "completion_tokens": completion_tokens })
        }

        /// The trial: a backend sent 12 tokens as 4 chunks and reported
        /// usage 12; the node counted its 4 chunks.
        #[test]
        fn packed_chunks_bill_chunk_count_by_default_and_backend_count_with_size_floor() {
            let usage = usage(12);
            let output_bytes = 44; // "The cat sat on the mat and then it ran away."
            let bill = |mode| {
                billable_usage_for(mode, Some(&usage), Some(4), 4, output_bytes, 40)
                    .completion_tokens
            };
            assert_eq!(bill(OutputCount::Chunks), 4);
            assert_eq!(bill(OutputCount::SizeFloor), 12);
        }

        /// An over-reporting backend (usage 5,000 for 40 bytes) is held to
        /// the size estimate, 40/4 + 16 = 26.
        #[test]
        fn size_floor_holds_an_over_reporting_backend_to_the_size_estimate() {
            let usage = usage(5_000);
            let billed =
                billable_usage_for(OutputCount::SizeFloor, Some(&usage), Some(10), 10, 40, 40);
            assert_eq!(billed.completion_tokens, 26);
            let chunks =
                billable_usage_for(OutputCount::Chunks, Some(&usage), Some(10), 10, 40, 40);
            assert_eq!(chunks.completion_tokens, 10);
        }

        /// With no backend usage, both modes bill alike (the chunk rule),
        /// whatever the size; and size_floor never bills 0.
        #[test]
        fn without_backend_usage_both_modes_bill_alike_and_never_zero() {
            for (reported, observed, bytes) in [
                (None, 0, 0),
                (None, 4, 400),
                (Some(3), 9, 4_000),
                (Some(0), 0, 12),
            ] {
                let chunks =
                    billable_usage_for(OutputCount::Chunks, None, reported, observed, bytes, 30);
                let floor =
                    billable_usage_for(OutputCount::SizeFloor, None, reported, observed, bytes, 30);
                assert_eq!(chunks, floor, "{reported:?} {observed} {bytes}");
                assert!(floor.completion_tokens >= 1);
            }
            let prompt_only = serde_json::json!({ "prompt_tokens": 7 });
            assert_eq!(
                billable_usage_for(
                    OutputCount::SizeFloor,
                    Some(&prompt_only),
                    Some(2),
                    2,
                    400,
                    30
                ),
                billable_usage_for(OutputCount::Chunks, Some(&prompt_only), Some(2), 2, 400, 30),
            );
            let zero = usage(0);
            assert_eq!(
                billable_usage_for(OutputCount::SizeFloor, Some(&zero), None, 5, 100, 30)
                    .completion_tokens,
                1
            );
        }

        /// "chunks" is today's rule exactly: equal to `billable_usage` for
        /// every input, whatever the output size.
        #[test]
        fn chunks_mode_is_billable_usage_exactly() {
            let usages = [
                None,
                Some(serde_json::json!({})),
                Some(serde_json::json!({ "prompt_tokens": 3 })),
                Some(serde_json::json!({ "completion_tokens": 0 })),
                Some(usage(2)),
                Some(usage(12)),
                Some(usage(5_000)),
                Some(serde_json::json!({ "prompt_tokens": 900, "completion_tokens": 40 })),
            ];
            for upstream in &usages {
                for reported in [None, Some(0), Some(3), Some(50)] {
                    for observed in [0, 1, 4, 37] {
                        for bytes in [0, 40, 4_000] {
                            for estimate in [17, 500] {
                                assert_eq!(
                                    billable_usage_for(
                                        OutputCount::Chunks,
                                        upstream.as_ref(),
                                        reported,
                                        observed,
                                        bytes,
                                        estimate
                                    ),
                                    billable_usage(upstream.as_ref(), reported, observed, estimate),
                                );
                            }
                        }
                    }
                }
            }
        }

        /// The output floor is the input ceiling's estimate.
        #[test]
        fn size_estimate_is_the_input_ceiling_estimate() {
            let req = req_with("The cat sat on the mat and then it ran away.", None);
            assert_eq!(prompt_tokens_estimate(&req), size_tokens_estimate(44));
            assert_eq!(size_tokens_estimate(44), 27);
            assert_eq!(size_tokens_estimate(41), 27);
            assert_eq!(size_tokens_estimate(0), 16);
        }

        #[test]
        fn output_count_defaults_to_chunks_and_parses_size_floor() {
            assert_eq!(Config::defaults().billing.output_count, OutputCount::Chunks);
            let base = "[relay]\nurl = \"ws://127.0.0.1:0/ws\"\n";
            let unset: Config = toml::from_str(base).unwrap();
            assert_eq!(unset.billing.output_count, OutputCount::Chunks);
            let parse = |value: &str| {
                toml::from_str::<Config>(&format!("{base}[billing]\noutput_count = \"{value}\"\n"))
            };
            assert_eq!(
                parse("chunks").unwrap().billing.output_count,
                OutputCount::Chunks
            );
            assert_eq!(
                parse("size_floor").unwrap().billing.output_count,
                OutputCount::SizeFloor
            );
            assert!(parse("tokens").is_err());
        }

        /// A backend that packs three tokens a chunk: 4 content chunks, 44
        /// bytes, usage 12; the node counts every chunk it forwarded (6).
        fn packed_script() -> Vec<SessionEvent> {
            let content = |text: &str| {
                chunk(serde_json::json!({ "choices": [{ "delta": { "content": text } }] }))
            };
            vec![
                chunk(serde_json::json!({ "choices": [{ "delta": { "role": "assistant" } }] })),
                content("The cat sat"),
                content(" on the mat"),
                content(" and then it"),
                content(" ran away."),
                chunk(serde_json::json!({ "choices": [], "usage": usage(12) })),
                SessionEvent::Complete {
                    tokens_out: Some(6),
                },
            ]
        }

        async fn packed_streaming_request(mode: OutputCount) -> (UsageRecordRow, String) {
            let model = priced_model();
            let mut state = funded_state(&model, "buyer", 1_000_000);
            state.config.billing.output_count = mode;
            let pool = state.db.clone().unwrap();
            let node = scripted_node(state.relay.clone(), vec![packed_script()]);

            let response = chat_completions(
                State(state.clone()),
                HeaderMap::new(),
                Extension(device_principal("buyer")),
                Json(serde_json::json!({
                    "model": model.id,
                    "stream": true,
                    "max_tokens": 16,
                    "messages": [{ "role": "user", "content": "hi" }],
                })),
            )
            .await
            .expect("served");
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            node.await.unwrap();
            let rows = rows_after_request(&pool).await;
            assert_eq!(rows.len(), 1, "{rows:?}");
            let row = rows[0].clone();
            assert_eq!(row.output_chunks, 4);
            assert_eq!(row.output_bytes, 44);
            assert_eq!(row.backend_completion_tokens, Some(12));
            assert_eq!(row.node_reported_tokens, Some(6));
            let cost = ledger::cost_credits(
                row.billed_prompt_tokens as u64,
                row.billed_completion_tokens as u64,
                model.prompt_price_usd(),
                model.completion_price_usd(),
            );
            assert_eq!(row.cost_credits, Some(cost));
            (row, String::from_utf8(bytes.to_vec()).unwrap())
        }

        type UsageRecordRow = crate::usage_record::UsageRecord;

        #[tokio::test]
        async fn streaming_packed_backend_bills_chunks_by_default() {
            let (row, text) = packed_streaming_request(OutputCount::Chunks).await;
            // Today's number for these inputs.
            let today = billable_usage(Some(&usage(12)), Some(6), 4, 17);
            assert_eq!(today.completion_tokens, 4);
            assert_eq!(row.billed_completion_tokens, 4);
            assert_eq!(row.billed_prompt_tokens, today.prompt_tokens as i64);
            assert_eq!(final_usage(&text)["completion_tokens"], 4, "{text}");
        }

        #[tokio::test]
        async fn streaming_packed_backend_bills_backend_count_with_size_floor() {
            let (row, text) = packed_streaming_request(OutputCount::SizeFloor).await;
            assert_eq!(row.billed_completion_tokens, 12);
            assert_eq!(row.billed_prompt_tokens, 7);
            assert_eq!(final_usage(&text)["completion_tokens"], 12, "{text}");
        }
    }
}

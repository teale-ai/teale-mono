//! Admin-only endpoints.
//!
//! Operator endpoints for credit top-ups, sponsored accounts and share-key
//! maintenance. Gated by a **static** bearer (from `GATEWAY_TOKENS` env).
//! Device and share-key bearers are rejected so user-scoped tokens can never
//! mint.

use axum::{extract::State, Extension, Json};
use serde::{Deserialize, Serialize};

use crate::auth::{AuthPrincipal, PrincipalKind};
use crate::db::DbPool;
use crate::error::GatewayError;
use crate::ledger;
use crate::solana;
use crate::sponsorships::{self, AccountName, Sponsorship, SponsorshipError};
use crate::state::AppState;

pub(crate) fn require_static(principal: &AuthPrincipal) -> Result<(), GatewayError> {
    match &principal.kind {
        PrincipalKind::Static { .. } => Ok(()),
        _ => Err(GatewayError::Forbidden(
            "admin endpoints require a static bearer".into(),
        )),
    }
}

fn require_pool(state: &AppState) -> Result<&DbPool, GatewayError> {
    state
        .db
        .as_ref()
        .ok_or_else(|| GatewayError::Other(anyhow::anyhow!("db not initialized")))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MintReq {
    /// Target device id (64-char hex, as issued by /v1/auth/device/exchange).
    pub device_id: String,
    /// Credits to mint (1 credit = $0.000001).
    pub amount: i64,
    /// Free-form note persisted on the ledger row for audit.
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MintRes {
    pub device_id: String,
    pub minted_credits: i64,
    pub balance_credits: i64,
}

/// POST /v1/admin/mint — credit a device wallet from the mint pool.
pub async fn mint(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<MintReq>,
) -> Result<Json<MintRes>, GatewayError> {
    require_static(&principal)?;
    if req.amount <= 0 {
        return Err(GatewayError::BadRequest("amount must be > 0".into()));
    }
    let pool = require_pool(&state)?;
    let note = req.note.as_deref().unwrap_or("admin top-up");
    let balance = ledger::admin_mint(pool, &req.device_id, req.amount, note)
        .map_err(|e| GatewayError::Other(anyhow::anyhow!("admin_mint: {}", e)))?;
    tracing::info!(
        device_id = %req.device_id,
        amount = req.amount,
        new_balance = balance,
        "admin minted credits"
    );
    Ok(Json(MintRes {
        device_id: req.device_id,
        minted_credits: req.amount,
        balance_credits: balance,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetSponsorshipReq {
    /// The account, by its id or by its email: exactly one of the two.
    #[serde(default)]
    pub account_user_id: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    /// Credits the account may spend in any 24 hours (1 credit = $0.000001).
    /// `null` lifts the sponsorship; the field cannot be left out, so that a
    /// forgotten ceiling is refused and not taken for a lift.
    #[serde(deserialize_with = "Option::deserialize")]
    pub daily_ceiling_credits: Option<i64>,
    /// Why, and for whom. Kept with the change; must not be empty.
    #[serde(default)]
    pub note: String,
}

/// POST /v1/admin/sponsorships — sponsor an existing account up to a daily
/// ceiling, or lift its sponsorship. Every call that is not refused leaves a
/// row (see `sponsorships`).
pub async fn set_sponsorship(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<SetSponsorshipReq>,
) -> Result<Json<Sponsorship>, GatewayError> {
    require_static(&principal)?;
    let account = match (&req.account_user_id, &req.email) {
        (Some(id), None) => AccountName::Id(id),
        (None, Some(email)) => AccountName::Email(email),
        _ => {
            return Err(GatewayError::BadRequest(
                "name the account by accountUserId or by email, not both".into(),
            ))
        }
    };
    let pool = require_pool(&state)?;
    let sponsorship = sponsorships::set(pool, account, req.daily_ceiling_credits, &req.note)
        .map_err(map_sponsorship_error)?;
    tracing::info!(
        account_user_id = %sponsorship.account_user_id,
        daily_ceiling_credits = ?sponsorship.daily_ceiling_credits,
        note = %sponsorship.note,
        "admin changed account sponsorship"
    );
    Ok(Json(sponsorship))
}

fn map_sponsorship_error(err: SponsorshipError) -> GatewayError {
    match err {
        SponsorshipError::InvalidCeiling | SponsorshipError::EmptyNote => {
            GatewayError::BadRequest(err.to_string())
        }
        SponsorshipError::AccountNotFound => GatewayError::NotFound(err.to_string()),
        SponsorshipError::AmbiguousEmail => GatewayError::Conflict(err.to_string()),
        SponsorshipError::Db(e) => GatewayError::Other(anyhow::anyhow!("sponsorships: {}", e)),
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SponsorshipsRes {
    pub sponsorships: Vec<Sponsorship>,
}

/// GET /v1/admin/sponsorships — the accounts sponsored now, each with its
/// ceiling, note, set time and the last 24 hours' spend.
pub async fn list_sponsorships(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> Result<Json<SponsorshipsRes>, GatewayError> {
    require_static(&principal)?;
    let pool = require_pool(&state)?;
    let sponsorships = sponsorships::list(pool)
        .map_err(|e| GatewayError::Other(anyhow::anyhow!("sponsorships: {}", e)))?;
    Ok(Json(SponsorshipsRes { sponsorships }))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrateShareKeysRes {
    pub funded_fully: usize,
    pub funded_partially: usize,
    pub skipped_revoked: usize,
    pub total_debited_credits: i64,
    pub total_shrunk_credits: i64,
}

/// POST /v1/admin/migrate-share-keys — retroactively pre-fund any
/// `funded=0` share keys out of their issuers' wallets. Run this AFTER
/// topping up issuer wallets so existing keys keep their original budgets
/// instead of getting shrunk by the migration.
pub async fn migrate_share_keys(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> Result<Json<MigrateShareKeysRes>, GatewayError> {
    require_static(&principal)?;
    let pool = require_pool(&state)?;
    let report = ledger::migrate_unfunded_share_keys(pool)
        .map_err(|e| GatewayError::Other(anyhow::anyhow!("migrate: {}", e)))?;
    tracing::info!(
        funded_fully = report.funded_fully,
        funded_partially = report.funded_partially,
        skipped_revoked = report.skipped_revoked,
        total_debited = report.total_debited_credits,
        total_shrunk = report.total_shrunk_credits,
        "admin ran share-key funding migration"
    );
    Ok(Json(MigrateShareKeysRes {
        funded_fully: report.funded_fully,
        funded_partially: report.funded_partially,
        skipped_revoked: report.skipped_revoked,
        total_debited_credits: report.total_debited_credits,
        total_shrunk_credits: report.total_shrunk_credits,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompleteWithdrawalReq {
    pub request_id: String,
    pub tx_signature: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingWithdrawalsRes {
    pub withdrawals: Vec<ledger::AccountWithdrawalRecord>,
}

/// GET /v1/admin/pending-withdrawals - ops queue of withdrawal requests
/// waiting for a manual treasury payout.
pub async fn pending_withdrawals(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> Result<Json<PendingWithdrawalsRes>, GatewayError> {
    require_static(&principal)?;
    let pool = require_pool(&state)?;
    let withdrawals = ledger::list_pending_withdrawals(pool, 100)
        .map_err(|e| GatewayError::Other(anyhow::anyhow!("pending-withdrawals: {}", e)))?;
    Ok(Json(PendingWithdrawalsRes { withdrawals }))
}

/// POST /v1/admin/complete-withdrawal - mark a pending withdrawal paid after
/// ops manually sends the USDC from the treasury. The tx is verified on-chain
/// (treasury debited exactly gross-minus-fee, destination credited the same,
/// no other recipients) before the ledger burns the credits.
pub async fn complete_withdrawal(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CompleteWithdrawalReq>,
) -> Result<Json<ledger::AccountWithdrawalRecord>, GatewayError> {
    require_static(&principal)?;
    let pool = require_pool(&state)?;
    let pending = ledger::get_withdrawal_by_request(pool, &req.request_id)
        .map_err(|e| GatewayError::Other(anyhow::anyhow!("complete-withdrawal: {}", e)))?
        .filter(|w| w.status == "pending")
        .ok_or_else(|| GatewayError::BadRequest("no pending withdrawal for request id".into()))?;
    let verified = solana::verify_treasury_payout(
        &state.config.solana,
        &req.tx_signature,
        &pending.destination_address,
        pending.amount_usdc_cents,
    )
    .await
    .map_err(|e| GatewayError::BadRequest(format!("payout verification failed: {e}")))?;
    let record = ledger::complete_account_withdrawal_from_treasury(
        pool,
        &req.request_id,
        &verified.tx_signature,
    )
    .map_err(|e| GatewayError::Other(anyhow::anyhow!("complete-withdrawal: {}", e)))?;
    tracing::info!(
        request_id = %req.request_id,
        tx = %verified.tx_signature,
        gross_cents = verified.gross_amount_usdc_cents,
        "admin completed treasury payout"
    );
    Ok(Json(record))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RejectWithdrawalReq {
    pub request_id: String,
    pub reason: Option<String>,
}

/// POST /v1/admin/reject-withdrawal - reject a pending withdrawal and refund
/// the reserved credits in full (e.g. destination failed review).
pub async fn reject_withdrawal(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<RejectWithdrawalReq>,
) -> Result<Json<ledger::AccountWithdrawalRecord>, GatewayError> {
    require_static(&principal)?;
    let pool = require_pool(&state)?;
    let record = ledger::reject_account_withdrawal(pool, &req.request_id, req.reason.as_deref())
        .map_err(|e| GatewayError::Other(anyhow::anyhow!("reject-withdrawal: {}", e)))?;
    tracing::info!(request_id = %req.request_id, "admin rejected withdrawal, reserve refunded");
    Ok(Json(record))
}

/// POST /v1/admin/refund-expired-share-keys — refund any expired, still-open
/// funded share keys back to their original funders.
pub async fn refund_expired_share_keys(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> Result<Json<ledger::ExpiredShareKeyRefundReport>, GatewayError> {
    require_static(&principal)?;
    let pool = require_pool(&state)?;
    let report = ledger::refund_expired_share_keys(pool)
        .map_err(|e| GatewayError::Other(anyhow::anyhow!("refund-expired-share-keys: {}", e)))?;
    tracing::info!(
        keys_closed = report.keys_closed,
        contributions_refunded = report.contributions_refunded,
        credits_refunded = report.credits_refunded,
        "admin refunded expired share keys"
    );
    Ok(Json(report))
}

/// POST /v1/admin/reset-genesis — clear wallet, auth, referral, and on-chain
/// accounting state so the network starts from a clean slate.
pub async fn reset_genesis(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> Result<Json<ledger::GenesisResetReport>, GatewayError> {
    require_static(&principal)?;
    let pool = require_pool(&state)?;
    let report = ledger::reset_genesis(pool)
        .map_err(|e| GatewayError::Other(anyhow::anyhow!("reset-genesis: {}", e)))?;
    tracing::warn!(
        devices_cleared = report.devices_cleared,
        account_wallets_cleared = report.account_wallets_cleared,
        "admin reset gateway state to genesis"
    );
    Ok(Json(report))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::Extension;
    use serde_json::json;
    use tokio::sync::broadcast;

    use crate::auth::TokenTable;
    use crate::config::Config;
    use crate::db::open_in_memory;
    use crate::ledger;
    use crate::model_metrics::ModelMetricsTracker;
    use crate::registry::Registry;
    use crate::relay_client::RelayHandle;
    use crate::scheduler::Scheduler;
    use crate::state::ShareKeyIssuers;

    use super::*;

    fn test_state() -> AppState {
        let cfg = Config::defaults();
        AppState {
            config: cfg.clone(),
            tokens: TokenTable::default(),
            registry: Registry::new(cfg.reliability.clone()),
            scheduler: Arc::new(Scheduler::new(cfg.scheduler.clone())),
            relay: RelayHandle::test_handle(),
            catalog: Arc::new(vec![]),
            db: Some(open_in_memory().unwrap()),
            group_tx: broadcast::channel(8).0,
            model_metrics: Arc::new(ModelMetricsTracker::new()),
            share_key_issuers: ShareKeyIssuers::from_env("TEALE_ADMIN_TEST_ISSUERS"),
            providers: crate::providers::ProvidersHandle::empty_for_test(),
            identity: None,
            pin_join_limiter: Default::default(),
            challenge_limiter: Default::default(),
            started_at: std::time::Instant::now(),
        }
    }

    #[tokio::test]
    async fn refund_expired_share_keys_requires_static_bearer() {
        let state = test_state();
        let err = refund_expired_share_keys(
            State(state),
            Extension(AuthPrincipal {
                kind: PrincipalKind::Device {
                    device_id: "dev".into(),
                },
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, GatewayError::Forbidden(_)));
    }

    #[tokio::test]
    async fn refund_expired_share_keys_returns_report_for_static_bearer() {
        let state = test_state();
        let pool = state.db.as_ref().unwrap().clone();
        ledger::upsert_device(&pool, "issuer").unwrap();
        ledger::record_bonus(&pool, "issuer", 50).unwrap();
        let minted = ledger::mint_share_key(&pool, "issuer", None, 3600, 50).unwrap();
        {
            let conn = pool.lock();
            conn.execute(
                "UPDATE share_keys SET expires_at = ? WHERE key_id = ?",
                rusqlite::params![crate::db::unix_now() - 1, minted.key_id],
            )
            .unwrap();
        }

        let Json(report) = refund_expired_share_keys(
            State(state),
            Extension(AuthPrincipal {
                kind: PrincipalKind::Static {
                    scope: "admin".into(),
                },
            }),
        )
        .await
        .unwrap();
        assert_eq!(report.keys_closed, 1);
        assert_eq!(report.credits_refunded, 50);
    }

    fn as_principal(kind: PrincipalKind) -> Extension<AuthPrincipal> {
        Extension(AuthPrincipal { kind })
    }

    fn operator() -> Extension<AuthPrincipal> {
        as_principal(PrincipalKind::Static {
            scope: "admin".into(),
        })
    }

    /// A state with one account: id "acc", email site@example.com, no credit.
    fn state_with_account() -> AppState {
        let state = test_state();
        state
            .db
            .as_ref()
            .unwrap()
            .lock()
            .execute(
                "INSERT INTO account_wallets (account_user_id, email, created_at, updated_at)
                 VALUES ('acc', 'site@example.com', 1, 1)",
                [],
            )
            .unwrap();
        state
    }

    fn count(state: &AppState, table: &str) -> i64 {
        let conn = state.db.as_ref().unwrap().lock();
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    /// `body` read as the route reads it, then the call.
    async fn post_sponsorship(
        state: &AppState,
        principal: Extension<AuthPrincipal>,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, GatewayError> {
        let req = serde_json::from_value(body).expect("a body the route accepts");
        let Json(res) = set_sponsorship(State(state.clone()), principal, Json(req)).await?;
        Ok(serde_json::to_value(res).unwrap())
    }

    async fn listed(state: &AppState) -> serde_json::Value {
        let Json(res) = list_sponsorships(State(state.clone()), operator())
            .await
            .unwrap();
        serde_json::to_value(res).unwrap()
    }

    #[tokio::test]
    async fn sponsorship_is_set_listed_and_lifted_by_the_same_call() {
        let state = state_with_account();
        let by_email = json!({
            "email": "Site@Example.com", "dailyCeilingCredits": 10_000_000, "note": "public page",
        });
        let set = post_sponsorship(&state, operator(), by_email)
            .await
            .unwrap();
        let set_at = set["setAt"].as_i64().unwrap();
        assert!(set_at > 0);
        let expected = json!({
            "accountUserId": "acc",
            "email": "site@example.com",
            "dailyCeilingCredits": 10_000_000,
            "note": "public page",
            "setAt": set_at,
            "spentLast24hCredits": 0,
        });
        assert_eq!(set, expected);
        assert_eq!(listed(&state).await, json!({ "sponsorships": [expected] }));

        let by_id = json!({
            "accountUserId": "acc", "dailyCeilingCredits": null, "note": "page is gone",
        });
        let lifted = post_sponsorship(&state, operator(), by_id).await.unwrap();
        assert_eq!(lifted["dailyCeilingCredits"], serde_json::Value::Null);
        assert_eq!(listed(&state).await, json!({ "sponsorships": [] }));
        assert_eq!(count(&state, "account_sponsorships"), 2);
    }

    #[tokio::test]
    async fn sponsorship_calls_refuse_every_user_token() {
        let state = state_with_account();
        for kind in [
            PrincipalKind::Device {
                device_id: "dev".into(),
            },
            PrincipalKind::Share {
                issuer_device_id: "dev".into(),
                key_id: "share".into(),
                budget_remaining: 1,
            },
            PrincipalKind::ApiKey {
                key_id: "key".into(),
                account_user_id: "acc".into(),
                role: crate::api_keys::ApiKeyRole::Provisioning,
                credit_limit: None,
                usage_credits: 0,
            },
            PrincipalKind::AccountSession {
                account_user_id: "acc".into(),
                session_id: "session".into(),
            },
        ] {
            let body = json!({ "accountUserId": "acc", "dailyCeilingCredits": 5, "note": "me" });
            let err = post_sponsorship(&state, as_principal(kind.clone()), body)
                .await
                .unwrap_err();
            assert!(matches!(err, GatewayError::Forbidden(_)), "{kind:?}");
            let err = list_sponsorships(State(state.clone()), as_principal(kind.clone()))
                .await
                .unwrap_err();
            assert!(matches!(err, GatewayError::Forbidden(_)), "{kind:?}");
        }
        assert_eq!(count(&state, "account_sponsorships"), 0);
    }

    #[tokio::test]
    async fn sponsor_unknown_unicode_account_is_not_found() {
        let state = state_with_account();
        let body = json!({ "accountUserId": "Frédéric", "dailyCeilingCredits": 5, "note": "n" });
        let err = post_sponsorship(&state, operator(), body)
            .await
            .unwrap_err();
        assert_eq!(err.status().as_u16(), 404);
        assert_eq!(count(&state, "account_sponsorships"), 0);
        assert_eq!(count(&state, "account_wallets"), 1);
    }

    #[tokio::test]
    async fn sponsorship_refusals_carry_their_status_and_write_nothing() {
        let state = state_with_account();
        for (status, body) in [
            // An account nobody has, by id and by email, set or lifted.
            (
                404,
                json!({ "accountUserId": "acd", "dailyCeilingCredits": 5, "note": "n" }),
            ),
            (
                404,
                json!({ "email": "sit@example.com", "dailyCeilingCredits": 5, "note": "n" }),
            ),
            (
                404,
                json!({ "accountUserId": "acd", "dailyCeilingCredits": null, "note": "n" }),
            ),
            // No note, or a blank one.
            (
                400,
                json!({ "accountUserId": "acc", "dailyCeilingCredits": 5 }),
            ),
            (
                400,
                json!({ "accountUserId": "acc", "dailyCeilingCredits": 5, "note": " " }),
            ),
            (
                400,
                json!({ "accountUserId": "acc", "dailyCeilingCredits": null, "note": "" }),
            ),
            // A ceiling that is not above zero.
            (
                400,
                json!({ "accountUserId": "acc", "dailyCeilingCredits": 0, "note": "n" }),
            ),
            (
                400,
                json!({ "accountUserId": "acc", "dailyCeilingCredits": -5, "note": "n" }),
            ),
            // No account, or two names for one.
            (400, json!({ "dailyCeilingCredits": 5, "note": "n" })),
            (
                400,
                json!({
                    "accountUserId": "acc", "email": "site@example.com",
                    "dailyCeilingCredits": 5, "note": "n",
                }),
            ),
        ] {
            let err = post_sponsorship(&state, operator(), body.clone())
                .await
                .unwrap_err();
            assert_eq!(err.status().as_u16(), status, "{body}: {err}");
        }
        // Left out or misspelt, a ceiling is refused before the call.
        for body in [
            json!({ "accountUserId": "acc", "note": "n" }),
            json!({ "accountUserId": "acc", "dailyCeiling": 5, "note": "n" }),
            json!({ "accountUserId": "acc", "dailyCeilingCredits": 1.5, "note": "n" }),
        ] {
            assert!(serde_json::from_value::<SetSponsorshipReq>(body).is_err());
        }
        assert_eq!(count(&state, "account_sponsorships"), 0);
        assert_eq!(count(&state, "account_wallets"), 1);
    }

    #[tokio::test]
    async fn reset_genesis_requires_static_bearer() {
        let state = test_state();
        let err = reset_genesis(
            State(state),
            Extension(AuthPrincipal {
                kind: PrincipalKind::Device {
                    device_id: "dev".into(),
                },
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, GatewayError::Forbidden(_)));
    }
}

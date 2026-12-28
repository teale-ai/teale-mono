//! Teale Credit ledger operations.
//!
//! The gateway is the source of truth for balances. All credit flows
//! (bonus, direct earn, availability earn, availability session, spent, ops fee)
//! are recorded as append-only rows in the `ledger` table, with a denormalized
//! `balances` table kept in sync for fast reads.
//!
//! Pricing peg: 1 Teale Credit = $0.000001 USD. Consumer cost per chat turn is
//! derived from the catalog's per-token USD prices: `credits = round((tokens_in
//! * prompt_price + tokens_out * completion_price) * 1_000_000)`.
//!
//! Settlement split: 70% direct provider / 25% availability pool (pro-rata to
//! other eligible online devices) / 5% teale network operator. Every balance
//! is non-negative; if the consumer's balance at settlement time is less than
//! the computed cost (concurrent-request edge case), all earners' shares are
//! reduced proportionally to what the consumer can actually pay and the
//! shortfall is noted on the SPENT row.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::db::{unix_now, DbPool};
use crate::sponsorships;

pub const WELCOME_BONUS_CREDITS: i64 = 100_000;
pub const CHALLENGE_TTL_SECONDS: i64 = 300;
pub const TOKEN_TTL_SECONDS: i64 = 86_400;
pub const CREDITS_PER_USDC: i64 = 1_000_000;
pub const CREDITS_PER_USDC_CENT: i64 = CREDITS_PER_USDC / 100;
pub const REFERRAL_BONUS_CREDITS: i64 = 1_000_000;
pub const EMAIL_CODE_TTL_SECONDS: i64 = 10 * 60;
pub const EMAIL_CODE_RESEND_WINDOW_SECONDS: i64 = 60;
pub const EMAIL_CODE_MAX_ATTEMPTS: i64 = 5;

/// Share-key bounds. Enforced by `mint_share_key`.
pub const SHARE_KEY_MIN_EXPIRES_IN: i64 = 60; // 1 minute
pub const SHARE_KEY_MAX_EXPIRES_IN: i64 = 30 * 86_400; // 30 days
pub const SHARE_KEY_MIN_BUDGET: i64 = 1;
pub const SHARE_KEY_MAX_BUDGET: i64 = 50_000_000; // $50
pub const SHARE_KEY_MAX_ACTIVE_PER_ISSUER: i64 = 50;
pub const SHARE_KEY_MAX_LABEL_LEN: usize = 64;

// Availability drip is priced off model cost. Hermes 3 / Llama 3.1 8B is the
// calibration point: 1 credit every 10 seconds while the model is available.
pub const DRIP_INTERVAL_SECS: u64 = 1;
pub const HERMES_REFERENCE_PROMPT_PRICE_USD: f64 = 0.00000010;
pub const HERMES_REFERENCE_COMPLETION_PRICE_USD: f64 = 0.00000020;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DripRecipient {
    pub device_id: String,
    pub credits: i64,
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LedgerType {
    Bonus,
    DirectEarn,
    AvailabilityEarn,
    AvailabilityDrip,
    AvailabilitySession,
    Spent,
    OpsFee,
    /// Issuer → share-key pool transfer at mint time (pre-funds the key).
    /// Not counted toward total_spent: the funds may be refunded on revoke.
    ShareKeyFund,
    /// Share-key pool → issuer transfer at revoke time (unused remainder).
    /// Not counted toward total_earned.
    ShareKeyRefund,
    /// Admin-initiated mint into a device wallet. Tracked separately from
    /// BONUS so audit trails distinguish operator top-ups from welcome bonuses.
    AdminMint,
    /// Credits created for one request of a sponsored account and spent by the
    /// SPENT row of the same settlement (see `sponsorships`). Lives in
    /// `account_ledger`; the note carries the request id.
    SponsorMint,
    /// Centralized 3rd-party provider's 95% share of a settled request.
    /// Lives in `provider_ledger` (not the device `ledger`) since providers
    /// have their own wallet table. The OPS_FEE row that pairs with this
    /// (the 5% Teale take) still goes to the device ledger under `__ops__`.
    ProviderEarn,
    /// Off-ramp marker for provider payouts. Internal-only in v1 (no real
    /// USDC settlement), parity with `account_wallets.usdc_cents`.
    ProviderPayout,
}

impl LedgerType {
    pub fn as_str(&self) -> &'static str {
        match self {
            LedgerType::Bonus => "BONUS",
            LedgerType::DirectEarn => "DIRECT_EARN",
            LedgerType::AvailabilityEarn => "AVAILABILITY_EARN",
            LedgerType::AvailabilityDrip => "AVAILABILITY_DRIP",
            LedgerType::AvailabilitySession => "AVAILABILITY_SESSION",
            LedgerType::Spent => "SPENT",
            LedgerType::OpsFee => "OPS_FEE",
            LedgerType::ShareKeyFund => "SHARE_KEY_FUND",
            LedgerType::ShareKeyRefund => "SHARE_KEY_REFUND",
            LedgerType::AdminMint => "ADMIN_MINT",
            LedgerType::SponsorMint => "SPONSOR_MINT",
            LedgerType::ProviderEarn => "PROVIDER_EARN",
            LedgerType::ProviderPayout => "PROVIDER_PAYOUT",
        }
    }
}

/// Who served the request and gets paid. Devices are members of the
/// distributed fleet; Providers are centralized 3rd-party vendors registered
/// via the marketplace onboarding flow.
#[derive(Debug, Clone)]
pub enum EarnerPrincipal {
    /// A registered Teale device served the request. Pays the existing
    /// 70/25/5 split (direct earner / availability pool / ops).
    Device { device_id: String },
    /// A centralized 3rd-party provider served the request. Pays 95/5
    /// (provider / ops). No availability pool — there is no idle co-serving
    /// fleet to share with on this path.
    Provider { provider_id: String },
}

#[derive(Debug, Clone, Serialize)]
pub struct LedgerEntry {
    pub id: i64,
    pub device_id: String,
    #[serde(rename = "type")]
    pub type_: String,
    pub amount: i64,
    pub timestamp: i64,
    #[serde(rename = "refRequestID")]
    pub ref_request_id: Option<String>,
    pub note: Option<String>,
}

/// Who is being charged for an inference request. Device spenders are
/// ordinary device-bound tokens; Share spenders are holders of a temporary
/// share key minted by a device — in that case the ledger attributes spend to
/// the issuer while debiting the share key's funded pool. Account spenders
/// arrive via a programmatic API key — spend debits the account_wallet's
/// credit balance and is attributed back to the key for usage rollups.
#[derive(Debug, Clone)]
pub enum ConsumerPrincipal {
    Device(String),
    Share {
        issuer_device_id: String,
        key_id: String,
    },
    Account {
        account_user_id: String,
        api_key_id: Option<String>,
    },
}

impl ConsumerPrincipal {
    /// Stable ledger-side identifier for logs and receipts.
    pub fn ledger_actor_id(&self) -> &str {
        match self {
            Self::Device(d) => d,
            Self::Share {
                issuer_device_id, ..
            } => issuer_device_id,
            Self::Account {
                account_user_id, ..
            } => account_user_id,
        }
    }

    /// Device ID whose balance is debited for this spend, when the spend is
    /// device-rooted. Account-rooted spend (API keys) returns `None`.
    pub fn paying_device_id(&self) -> Option<&str> {
        match self {
            Self::Device(d) => Some(d),
            Self::Share {
                issuer_device_id, ..
            } => Some(issuer_device_id),
            Self::Account { .. } => None,
        }
    }

    /// Stable string label for tracing/logs across all variants.
    pub fn debug_label(&self) -> String {
        match self {
            Self::Device(d) => format!("device:{d}"),
            Self::Share {
                issuer_device_id,
                key_id,
            } => format!("share:{key_id}@{issuer_device_id}"),
            Self::Account {
                account_user_id,
                api_key_id,
            } => match api_key_id {
                Some(k) => format!("account:{account_user_id} via key:{k}"),
                None => format!("account:{account_user_id}"),
            },
        }
    }
}

/// Why a share-key bearer was rejected by the auth layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareKeyRejection {
    Expired,
    Revoked,
    Exhausted,
}

/// Share-key row resolved from a bearer at auth time.
#[derive(Debug, Clone)]
pub struct ResolvedShareKey {
    pub key_id: String,
    pub issuer_device_id: String,
    pub budget_credits: i64,
    pub consumed_credits: i64,
    pub expires_at: i64,
}

impl ResolvedShareKey {
    pub fn remaining(&self) -> i64 {
        (self.budget_credits - self.consumed_credits).max(0)
    }
}

/// Returned at mint time — the only moment the raw token is exposed.
#[derive(Debug, Clone, Serialize)]
pub struct ShareKeyMinted {
    #[serde(rename = "keyID")]
    pub key_id: String,
    #[serde(rename = "fundingID")]
    pub funding_id: String,
    pub token: String,
    pub label: Option<String>,
    #[serde(rename = "budgetCredits")]
    pub budget_credits: i64,
    #[serde(rename = "expiresAt")]
    pub expires_at: i64,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
}

/// Issuer-visible view of a key; never includes the raw token.
#[derive(Debug, Clone, Serialize)]
pub struct ShareKeyPublic {
    #[serde(rename = "keyID")]
    pub key_id: String,
    #[serde(rename = "fundingID")]
    pub funding_id: String,
    pub label: Option<String>,
    #[serde(rename = "budgetCredits")]
    pub budget_credits: i64,
    #[serde(rename = "consumedCredits")]
    pub consumed_credits: i64,
    #[serde(rename = "remainingCredits")]
    pub remaining_credits: i64,
    #[serde(rename = "expiresAt")]
    pub expires_at: i64,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
    #[serde(rename = "revokedAt", skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
}

/// Payload served by the public preview endpoint; no auth required.
#[derive(Debug, Clone, Serialize)]
pub struct ShareKeyPreview {
    pub label: Option<String>,
    #[serde(rename = "budgetCredits")]
    pub budget_credits: i64,
    #[serde(rename = "consumedCredits")]
    pub consumed_credits: i64,
    #[serde(rename = "expiresAt")]
    pub expires_at: i64,
    #[serde(rename = "issuerDisplayName")]
    pub issuer_display_name: Option<String>,
}

/// Public discovery payload for a share key's non-secret funding identifier.
#[derive(Debug, Clone, Serialize)]
pub struct ShareKeyFundingPreview {
    #[serde(rename = "fundingID")]
    pub funding_id: String,
    pub label: Option<String>,
    #[serde(rename = "issuerDisplayName")]
    pub issuer_display_name: Option<String>,
    #[serde(rename = "budgetCredits")]
    pub budget_credits: i64,
    #[serde(rename = "consumedCredits")]
    pub consumed_credits: i64,
    #[serde(rename = "remainingCredits")]
    pub remaining_credits: i64,
    #[serde(rename = "expiresAt")]
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShareKeyFundingReceipt {
    #[serde(rename = "fundingID")]
    pub funding_id: String,
    #[serde(rename = "keyID")]
    pub key_id: String,
    #[serde(rename = "fundedCredits")]
    pub funded_credits: i64,
    #[serde(rename = "budgetCredits")]
    pub budget_credits: i64,
    #[serde(rename = "consumedCredits")]
    pub consumed_credits: i64,
    #[serde(rename = "remainingCredits")]
    pub remaining_credits: i64,
    #[serde(rename = "senderBalanceCredits")]
    pub sender_balance_credits: i64,
    #[serde(rename = "expiresAt")]
    pub expires_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FundShareKeyError {
    NotFound,
    Revoked,
    Expired,
    NotMigrated,
    InsufficientBalance { balance: i64, required: i64 },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ExpiredShareKeyRefundReport {
    #[serde(rename = "keysClosed")]
    pub keys_closed: usize,
    #[serde(rename = "contributionsRefunded")]
    pub contributions_refunded: usize,
    #[serde(rename = "creditsRefunded")]
    pub credits_refunded: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShareKeyContributionBackfillReport {
    pub keys_backfilled: usize,
    pub funding_ids_backfilled: usize,
    pub contributions_backfilled: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct BalanceSnapshot {
    #[serde(rename = "deviceID")]
    pub device_id: String,
    pub balance_credits: i64,
    pub total_earned_credits: i64,
    pub total_spent_credits: i64,
    pub usdc_cents: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AccountLinkMetadata {
    pub device_name: Option<String>,
    pub platform: Option<String>,
    pub display_name: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub github_username: Option<String>,
}

#[derive(Debug, Clone)]
struct ActiveAvailabilitySession {
    device_id: String,
    model_id: Option<String>,
    started_at: i64,
    _last_accrued_at: i64,
    accrued_credits: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AvailabilityReconcileReport {
    pub credited_devices: usize,
    pub finalized_sessions: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountDeviceSnapshot {
    pub device_id: String,
    pub device_name: Option<String>,
    pub platform: Option<String>,
    pub linked_at: i64,
    pub last_seen: i64,
    pub wallet_balance_credits: i64,
    pub wallet_usdc_cents: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountLedgerEntry {
    pub id: i64,
    pub account_user_id: String,
    pub asset: String,
    pub amount: i64,
    #[serde(rename = "type")]
    pub type_: String,
    pub timestamp: i64,
    pub device_id: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountWalletSnapshot {
    pub account_user_id: String,
    pub balance_credits: i64,
    pub usdc_cents: i64,
    #[serde(rename = "solanaAddress")]
    pub solana_address: Option<String>,
    #[serde(rename = "solanaEnabled")]
    pub solana_enabled: bool,
    #[serde(rename = "depositedUsdcCentsTotal")]
    pub deposited_usdc_cents_total: i64,
    #[serde(rename = "withdrawnUsdcCentsTotal")]
    pub withdrawn_usdc_cents_total: i64,
    #[serde(rename = "redeemableUsdcCents")]
    pub redeemable_usdc_cents: i64,
    #[serde(rename = "withdrawableCredits")]
    pub withdrawable_credits: i64,
    pub display_name: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub github_username: Option<String>,
    pub devices: Vec<AccountDeviceSnapshot>,
    pub transactions: Vec<AccountLedgerEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountSweepResult {
    pub swept_credits: i64,
    pub swept_usdc_cents: i64,
    pub account: AccountWalletSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountOnchainSnapshot {
    pub account_user_id: String,
    pub balance_credits: i64,
    pub usdc_cents: i64,
    #[serde(rename = "solanaAddress")]
    pub solana_address: Option<String>,
    #[serde(rename = "solanaEnabled")]
    pub solana_enabled: bool,
    #[serde(rename = "depositedUsdcCentsTotal")]
    pub deposited_usdc_cents_total: i64,
    #[serde(rename = "withdrawnUsdcCentsTotal")]
    pub withdrawn_usdc_cents_total: i64,
    #[serde(rename = "redeemableUsdcCents")]
    pub redeemable_usdc_cents: i64,
    #[serde(rename = "withdrawableCredits")]
    pub withdrawable_credits: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReferralCodeSnapshot {
    pub code: String,
    #[serde(rename = "ownerKind")]
    pub owner_kind: String,
    #[serde(rename = "ownerID")]
    pub owner_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeviceJoinRewards {
    #[serde(rename = "welcomeBonusCredits")]
    pub welcome_bonus_credits: i64,
    #[serde(rename = "referralBonusCredits")]
    pub referral_bonus_credits: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountJoinRewards {
    #[serde(rename = "welcomeBonusCredits")]
    pub welcome_bonus_credits: i64,
    #[serde(rename = "referralBonusCredits")]
    pub referral_bonus_credits: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountOnchainDepositIntent {
    #[serde(rename = "solanaAddress")]
    pub solana_address: Option<String>,
    #[serde(rename = "txSignature")]
    pub tx_signature: Option<String>,
    #[serde(rename = "sourceAddress")]
    pub source_address: Option<String>,
    #[serde(rename = "amountUsdcCents")]
    pub amount_usdc_cents: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountWithdrawalRequest {
    #[serde(rename = "requestID")]
    pub request_id: String,
    #[serde(rename = "destinationAddress")]
    pub destination_address: String,
    #[serde(rename = "amountUsdcCents")]
    pub amount_usdc_cents: i64,
    #[serde(rename = "txSignature")]
    pub tx_signature: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountWithdrawalRecord {
    #[serde(rename = "withdrawalID")]
    pub withdrawal_id: String,
    #[serde(rename = "requestID")]
    pub request_id: String,
    pub account_user_id: String,
    #[serde(rename = "destinationAddress")]
    pub destination_address: String,
    #[serde(rename = "amountUsdcCents")]
    pub amount_usdc_cents: i64,
    #[serde(rename = "amountCredits")]
    pub amount_credits: i64,
    pub status: String,
    #[serde(rename = "txSignature")]
    pub tx_signature: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
    #[serde(rename = "completedAt")]
    pub completed_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferRecipientSummary {
    pub kind: String,
    pub id: String,
    pub display_name: Option<String>,
    pub device_id: Option<String>,
    pub account_user_id: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub github_username: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferReceipt {
    pub asset: String,
    pub amount: i64,
    pub memo: Option<String>,
    pub sender_kind: String,
    pub sender_id: String,
    pub sender_balance_credits: i64,
    pub recipient: TransferRecipientSummary,
}

#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("asset must be 'credits'")]
    UnsupportedAsset,
    #[error("amount must be greater than zero")]
    InvalidAmount,
    #[error("recipient is required")]
    MissingRecipient,
    #[error("recipient account not found")]
    RecipientAccountNotFound,
    #[error("recipient device not found")]
    RecipientDeviceNotFound,
    #[error("recipient matched multiple accounts")]
    AmbiguousRecipient,
    #[error("cannot transfer to the same wallet")]
    SameWallet,
    #[error("requesting device is not linked to an account")]
    AccountNotLinked,
    #[error("insufficient credits: balance {balance}, need {required}")]
    InsufficientBalance { balance: i64, required: i64 },
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum AccountOnchainError {
    #[error("requesting device is not linked to an account")]
    AccountNotLinked,
    #[error("solanaAddress is required when enabling on-chain wallet support")]
    SolanaAddressRequired,
    #[error("solanaAddress does not match the existing account wallet address")]
    SolanaAddressMismatch,
    #[error("solana wallet is not enabled for this account")]
    SolanaWalletNotEnabled,
    #[error("amountUsdcCents must be greater than zero")]
    InvalidUsdcAmount,
    #[error("amountUsdcCents is required when txSignature is provided")]
    DepositAmountRequired,
    #[error("requestID is required")]
    MissingRequestId,
    #[error("destinationAddress is required")]
    MissingDestinationAddress,
    #[error("deposit txSignature is already recorded for a different deposit")]
    DepositConflict,
    #[error("withdrawal requestID is already recorded with different details")]
    WithdrawalConflict,
    #[error("withdrawal txSignature is already recorded for a different request")]
    WithdrawalSignatureConflict,
    #[error("no pending withdrawal for request id")]
    WithdrawalNotPending,
    #[error(
        "insufficient withdrawable credits: balance {balance}, redeemable {redeemable_credits}, need {required}"
    )]
    InsufficientWithdrawable {
        balance: i64,
        redeemable_credits: i64,
        required: i64,
    },
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum ReferralError {
    #[error("requesting device is not linked to an account")]
    AccountNotLinked,
    #[error("invalid referral code")]
    InvalidCode,
    #[error("cannot refer yourself")]
    SelfReferral,
    #[error("device already claimed a referral bonus")]
    DeviceAlreadyClaimed,
    #[error("account already claimed a referral bonus")]
    AccountAlreadyClaimed,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReferralOwner {
    Device(String),
    Account(String),
}

impl From<rusqlite::Error> for TransferError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Other(err.into())
    }
}

impl From<rusqlite::Error> for AccountOnchainError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Other(err.into())
    }
}

impl From<rusqlite::Error> for ReferralError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Other(err.into())
    }
}

fn credits_from_usdc_cents(usdc_cents: i64) -> anyhow::Result<i64> {
    usdc_cents
        .checked_mul(CREDITS_PER_USDC_CENT)
        .ok_or_else(|| anyhow::anyhow!("usdc cents overflow while converting to credits"))
}

fn redeemable_usdc_cents(deposited_usdc_cents_total: i64, withdrawn_usdc_cents_total: i64) -> i64 {
    (deposited_usdc_cents_total - withdrawn_usdc_cents_total).max(0)
}

fn withdrawable_credits(
    balance_credits: i64,
    deposited_usdc_cents_total: i64,
    withdrawn_usdc_cents_total: i64,
) -> i64 {
    let redeemable_credits = credits_from_usdc_cents(redeemable_usdc_cents(
        deposited_usdc_cents_total,
        withdrawn_usdc_cents_total,
    ))
    .unwrap_or(i64::MAX);
    balance_credits.min(redeemable_credits).max(0)
}

fn normalized_optional_string(value: Option<&str>) -> Option<String> {
    value.and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then_some(trimmed.to_string())
    })
}

fn referral_code_for_owner_locked(
    conn: &rusqlite::Connection,
    owner: &ReferralOwner,
) -> anyhow::Result<Option<ReferralCodeSnapshot>> {
    let result = match owner {
        ReferralOwner::Device(device_id) => conn
            .query_row(
                "SELECT code, owner_kind, owner_device_id FROM referral_codes
                 WHERE owner_device_id = ?",
                [device_id.as_str()],
                |r| {
                    Ok(ReferralCodeSnapshot {
                        code: r.get(0)?,
                        owner_kind: r.get(1)?,
                        owner_id: r.get(2)?,
                    })
                },
            )
            .ok(),
        ReferralOwner::Account(account_user_id) => conn
            .query_row(
                "SELECT code, owner_kind, owner_account_user_id FROM referral_codes
                 WHERE owner_account_user_id = ?",
                [account_user_id.as_str()],
                |r| {
                    Ok(ReferralCodeSnapshot {
                        code: r.get(0)?,
                        owner_kind: r.get(1)?,
                        owner_id: r.get(2)?,
                    })
                },
            )
            .ok(),
    };
    Ok(result)
}

fn ensure_referral_code_tx(
    tx: &rusqlite::Transaction<'_>,
    owner: &ReferralOwner,
    now: i64,
) -> anyhow::Result<ReferralCodeSnapshot> {
    if let Some(existing) = referral_code_for_owner_locked(tx, owner)? {
        return Ok(existing);
    }

    let code = new_referral_code();
    match owner {
        ReferralOwner::Device(device_id) => {
            tx.execute(
                "INSERT INTO referral_codes
                    (code, owner_kind, owner_device_id, owner_account_user_id, created_at)
                 VALUES (?, 'device', ?, NULL, ?)",
                params![code, device_id.as_str(), now],
            )?;
            Ok(ReferralCodeSnapshot {
                code,
                owner_kind: "device".to_string(),
                owner_id: device_id.clone(),
            })
        }
        ReferralOwner::Account(account_user_id) => {
            tx.execute(
                "INSERT INTO referral_codes
                    (code, owner_kind, owner_device_id, owner_account_user_id, created_at)
                 VALUES (?, 'account', NULL, ?, ?)",
                params![code, account_user_id.as_str(), now],
            )?;
            Ok(ReferralCodeSnapshot {
                code,
                owner_kind: "account".to_string(),
                owner_id: account_user_id.clone(),
            })
        }
    }
}

pub fn referral_code_for_device(
    pool: &DbPool,
    requester_device_id: &str,
) -> anyhow::Result<ReferralCodeSnapshot> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT OR IGNORE INTO devices (device_id, first_seen, last_seen) VALUES (?, ?, ?)",
        params![requester_device_id, now, now],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
        [requester_device_id],
    )?;
    let owner = match account_user_id_for_device_locked(&tx, requester_device_id) {
        Some(account_user_id) => ReferralOwner::Account(account_user_id),
        None => ReferralOwner::Device(requester_device_id.to_string()),
    };
    let snapshot = ensure_referral_code_tx(&tx, &owner, now)?;
    tx.commit()?;
    Ok(snapshot)
}

fn referral_claim_exists_for_device_locked(
    conn: &rusqlite::Connection,
    device_id: &str,
) -> anyhow::Result<bool> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM referral_claims WHERE referred_device_id = ? LIMIT 1",
            [device_id],
            |r| r.get(0),
        )
        .ok();
    Ok(exists.is_some())
}

fn referral_claim_exists_for_account_locked(
    conn: &rusqlite::Connection,
    account_user_id: &str,
) -> anyhow::Result<bool> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM referral_claims WHERE referred_account_user_id = ? LIMIT 1",
            [account_user_id],
            |r| r.get(0),
        )
        .ok();
    Ok(exists.is_some())
}

fn apply_referral_for_device_tx(
    tx: &rusqlite::Transaction<'_>,
    device_id: &str,
    referral_code: &str,
    now: i64,
) -> Result<i64, ReferralError> {
    if referral_claim_exists_for_device_locked(tx, device_id)? {
        return Err(ReferralError::DeviceAlreadyClaimed);
    }

    let owner: Option<(String, Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT owner_kind, owner_device_id, owner_account_user_id
             FROM referral_codes WHERE code = ?",
            [referral_code],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    let Some((owner_kind, owner_device_id, owner_account_user_id)) = owner else {
        return Err(ReferralError::InvalidCode);
    };
    let referrer_id = owner_account_user_id
        .as_deref()
        .or(owner_device_id.as_deref())
        .ok_or(ReferralError::InvalidCode)?
        .to_string();

    if owner_device_id.as_deref() == Some(device_id) {
        return Err(ReferralError::SelfReferral);
    }

    let claim_id = new_referral_claim_id();
    match owner_kind.as_str() {
        "device" => {
            let referrer_device_id = owner_device_id
                .as_deref()
                .ok_or(ReferralError::InvalidCode)?
                .to_string();
            credit_device_wallet_tx(
                tx,
                referrer_device_id.as_str(),
                REFERRAL_BONUS_CREDITS,
                "REFERRAL_BONUS",
                &format!("referral bonus for device {device_id}"),
                now,
            )?;
        }
        "account" => {
            let referrer_account_user_id = owner_account_user_id
                .as_deref()
                .ok_or(ReferralError::InvalidCode)?
                .to_string();
            let linked_account = account_user_id_for_device_locked(tx, device_id);
            if linked_account.as_deref() == Some(referrer_account_user_id.as_str()) {
                return Err(ReferralError::SelfReferral);
            }
            credit_account_wallet_tx(
                tx,
                &referrer_account_user_id,
                REFERRAL_BONUS_CREDITS,
                "REFERRAL_BONUS",
                Some(device_id),
                &format!("referral bonus for device {device_id}"),
                now,
            )?;
        }
        _ => return Err(ReferralError::InvalidCode),
    }

    credit_device_wallet_tx(
        tx,
        device_id,
        REFERRAL_BONUS_CREDITS,
        "REFERRAL_BONUS",
        &format!("joined with referral code {referral_code}"),
        now,
    )?;
    tx.execute(
        "INSERT INTO referral_claims
            (claim_id, code, referrer_kind, referrer_id, referred_kind,
             referred_device_id, referred_account_user_id, referrer_bonus_credits,
             referred_bonus_credits, created_at)
         VALUES (?, ?, ?, ?, 'device', ?, NULL, ?, ?, ?)",
        params![
            claim_id,
            referral_code,
            owner_kind,
            referrer_id,
            device_id,
            REFERRAL_BONUS_CREDITS,
            REFERRAL_BONUS_CREDITS,
            now,
        ],
    )?;

    Ok(REFERRAL_BONUS_CREDITS)
}

fn apply_referral_for_account_tx(
    tx: &rusqlite::Transaction<'_>,
    requester_device_id: &str,
    account_user_id: &str,
    referral_code: &str,
    now: i64,
) -> Result<i64, ReferralError> {
    if referral_claim_exists_for_account_locked(tx, account_user_id)? {
        return Err(ReferralError::AccountAlreadyClaimed);
    }

    let owner: Option<(String, Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT owner_kind, owner_device_id, owner_account_user_id
             FROM referral_codes WHERE code = ?",
            [referral_code],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    let Some((owner_kind, owner_device_id, owner_account_user_id)) = owner else {
        return Err(ReferralError::InvalidCode);
    };
    let referrer_id = owner_account_user_id
        .as_deref()
        .or(owner_device_id.as_deref())
        .ok_or(ReferralError::InvalidCode)?
        .to_string();

    if owner_account_user_id.as_deref() == Some(account_user_id)
        || owner_device_id.as_deref() == Some(requester_device_id)
    {
        return Err(ReferralError::SelfReferral);
    }

    match owner_kind.as_str() {
        "device" => {
            let referrer_device_id = owner_device_id
                .as_deref()
                .ok_or(ReferralError::InvalidCode)?
                .to_string();
            credit_device_wallet_tx(
                tx,
                referrer_device_id.as_str(),
                REFERRAL_BONUS_CREDITS,
                "REFERRAL_BONUS",
                &format!("referral bonus for account {account_user_id}"),
                now,
            )?;
        }
        "account" => {
            let referrer_account_user_id = owner_account_user_id
                .as_deref()
                .ok_or(ReferralError::InvalidCode)?
                .to_string();
            credit_account_wallet_tx(
                tx,
                &referrer_account_user_id,
                REFERRAL_BONUS_CREDITS,
                "REFERRAL_BONUS",
                Some(requester_device_id),
                &format!("referral bonus for account {account_user_id}"),
                now,
            )?;
        }
        _ => return Err(ReferralError::InvalidCode),
    }

    credit_account_wallet_tx(
        tx,
        account_user_id,
        REFERRAL_BONUS_CREDITS,
        "REFERRAL_BONUS",
        Some(requester_device_id),
        &format!("joined with referral code {referral_code}"),
        now,
    )?;
    tx.execute(
        "INSERT INTO referral_claims
            (claim_id, code, referrer_kind, referrer_id, referred_kind,
             referred_device_id, referred_account_user_id, referrer_bonus_credits,
             referred_bonus_credits, created_at)
         VALUES (?, ?, ?, ?, 'account', NULL, ?, ?, ?, ?)",
        params![
            new_referral_claim_id(),
            referral_code,
            owner_kind,
            referrer_id,
            account_user_id,
            REFERRAL_BONUS_CREDITS,
            REFERRAL_BONUS_CREDITS,
            now,
        ],
    )?;

    Ok(REFERRAL_BONUS_CREDITS)
}

pub fn apply_device_join_rewards(
    pool: &DbPool,
    device_id: &str,
    referral_code: Option<&str>,
) -> Result<DeviceJoinRewards, ReferralError> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT OR IGNORE INTO devices (device_id, first_seen, last_seen) VALUES (?, ?, ?)",
        params![device_id, now, now],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
        [device_id],
    )?;

    let has_bonus: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM ledger WHERE device_id = ? AND type = 'BONUS' LIMIT 1",
            [device_id],
            |r| r.get(0),
        )
        .ok();

    let mut rewards = DeviceJoinRewards::default();
    if has_bonus.is_none() {
        tx.execute(
            "UPDATE mint_pool SET remaining = MAX(0, remaining - ?) WHERE id = 1",
            params![WELCOME_BONUS_CREDITS],
        )?;
        tx.execute(
            "INSERT INTO ledger (device_id, type, amount, timestamp, note)
             VALUES (?, 'BONUS', ?, ?, 'Welcome to Teale')",
            params![device_id, WELCOME_BONUS_CREDITS, now],
        )?;
        tx.execute(
            "UPDATE balances SET balance = balance + ?, total_earned = total_earned + ?
             WHERE device_id = ?",
            params![WELCOME_BONUS_CREDITS, WELCOME_BONUS_CREDITS, device_id],
        )?;
        rewards.welcome_bonus_credits = WELCOME_BONUS_CREDITS;
    }

    if let Some(referral_code) = normalized_optional_string(referral_code) {
        rewards.referral_bonus_credits =
            apply_referral_for_device_tx(&tx, device_id, &referral_code, now)?;
    }

    tx.commit()?;
    Ok(rewards)
}

pub fn apply_account_join_rewards(
    pool: &DbPool,
    requester_device_id: &str,
    account_user_id: &str,
    referral_code: Option<&str>,
) -> Result<AccountJoinRewards, ReferralError> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    let has_bonus: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM account_ledger
             WHERE account_user_id = ? AND type = 'BONUS' LIMIT 1",
            [account_user_id],
            |r| r.get(0),
        )
        .ok();

    let mut rewards = AccountJoinRewards::default();
    if has_bonus.is_none() {
        credit_account_wallet_tx(
            &tx,
            account_user_id,
            WELCOME_BONUS_CREDITS,
            "BONUS",
            Some(requester_device_id),
            "Welcome to Teale",
            now,
        )?;
        rewards.welcome_bonus_credits = WELCOME_BONUS_CREDITS;
    }

    if let Some(referral_code) = normalized_optional_string(referral_code) {
        rewards.referral_bonus_credits = apply_referral_for_account_tx(
            &tx,
            requester_device_id,
            account_user_id,
            &referral_code,
            now,
        )?;
    }

    tx.commit()?;
    Ok(rewards)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkLedgerTotals {
    pub total_credits_earned: i64,
    pub total_credits_spent: i64,
    pub total_usdc_distributed_cents: i64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct GenesisResetReport {
    #[serde(rename = "devicesCleared")]
    pub devices_cleared: usize,
    #[serde(rename = "accountWalletsCleared")]
    pub account_wallets_cleared: usize,
    #[serde(rename = "deviceLedgerRowsCleared")]
    pub device_ledger_rows_cleared: usize,
    #[serde(rename = "accountLedgerRowsCleared")]
    pub account_ledger_rows_cleared: usize,
    #[serde(rename = "shareKeysCleared")]
    pub share_keys_cleared: usize,
    #[serde(rename = "withdrawalsCleared")]
    pub withdrawals_cleared: usize,
    #[serde(rename = "depositsCleared")]
    pub deposits_cleared: usize,
    #[serde(rename = "referralCodesCleared")]
    pub referral_codes_cleared: usize,
    #[serde(rename = "referralClaimsCleared")]
    pub referral_claims_cleared: usize,
    #[serde(rename = "mintPoolResetTo")]
    pub mint_pool_reset_to: i64,
}

pub fn availability_credits_per_tick(prompt_price_usd: f64, completion_price_usd: f64) -> i64 {
    let combined_price = prompt_price_usd.max(0.0) + completion_price_usd.max(0.0);
    let hermes_reference =
        HERMES_REFERENCE_PROMPT_PRICE_USD + HERMES_REFERENCE_COMPLETION_PRICE_USD;

    if combined_price <= 0.0 {
        return 1;
    }

    ((combined_price / hermes_reference).round() as i64).max(1)
}

/// Demand weighting window for the availability drip: recent real client
/// completions per model, looked at over the trailing hour.
pub const DRIP_DEMAND_WINDOW_SECS: u64 = 3600;

/// Weight applied to a device's base tick rate for a model with zero recent
/// demand (bootstrap floor). The other 95% of the weight follows real demand.
pub const DRIP_DEAD_MODEL_FLOOR: f64 = 0.05;

/// Reallocate the availability drip toward models with real recent demand.
///
/// The per-tick TOTAL payout is unchanged (sum of base rates in, same total
/// out, modulo rounding) - this reallocates, it does not emit more. Devices
/// available for in-demand models earn more; devices on models nobody
/// requests fall to the 5% floor. When the network has seen zero requests in
/// the window (cold start), recipients pass through at flat base rates so
/// bootstrap supply is still rewarded.
///
/// `demand_counts` maps raw request model ids to trailing-window request
/// counts; a device's demand is the sum of counts whose id matches its
/// catalog entry (id or aliases), or its own raw model id when uncatalogued.
pub fn apply_demand_weighting(
    recipients: Vec<DripRecipient>,
    demand_counts: &[(String, usize)],
    catalog: &[crate::catalog::CatalogModel],
) -> Vec<DripRecipient> {
    let total_demand: usize = demand_counts.iter().map(|(_, n)| n).sum();
    if total_demand == 0 {
        return recipients;
    }
    let base_total: i64 = recipients.iter().map(|r| r.credits.max(0)).sum();
    if base_total <= 0 {
        return recipients;
    }

    let weights: Vec<f64> = recipients
        .iter()
        .map(|r| {
            let catalog_model = r
                .model_id
                .as_deref()
                .and_then(|mid| catalog.iter().find(|m| m.matches(mid)));
            let model_demand: usize = demand_counts
                .iter()
                .filter(|(key, _)| match catalog_model {
                    Some(m) => m.matches(key),
                    None => r.model_id.as_deref() == Some(key.as_str()),
                })
                .map(|(_, n)| *n)
                .sum();
            let share = model_demand as f64 / total_demand as f64;
            r.credits.max(0) as f64
                * (DRIP_DEAD_MODEL_FLOOR + (1.0 - DRIP_DEAD_MODEL_FLOOR) * share)
        })
        .collect();
    let weight_total: f64 = weights.iter().sum();
    if weight_total <= 0.0 {
        return recipients;
    }

    recipients
        .into_iter()
        .zip(weights)
        .map(|(mut r, w)| {
            r.credits = ((base_total as f64 * w / weight_total).round() as i64).max(0);
            r
        })
        .collect()
}

/// Credit cost in Teale credits for a completed chat turn, driven by the
/// per-token USD prices in `models.yaml`. Returned as an integer ≥1.
///
/// `prompt_price_usd` and `completion_price_usd` are USD *per single token*
/// (e.g. "0.00000010" from the catalog = $0.10/M tokens). Converting to
/// credits: 1 credit = $0.000001, so credits_per_token = usd_per_token * 1e6.
pub fn cost_credits(
    tokens_in: u64,
    tokens_out: u64,
    prompt_price_usd: f64,
    completion_price_usd: f64,
) -> i64 {
    let usd = tokens_in as f64 * prompt_price_usd.max(0.0)
        + tokens_out as f64 * completion_price_usd.max(0.0);
    let credits = (usd * 1_000_000.0).round() as i64;
    credits.max(1)
}

pub fn upsert_device(pool: &DbPool, device_id: &str) -> anyhow::Result<bool> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;
    let is_new: bool = {
        let existing: Option<i64> = tx
            .query_row(
                "SELECT first_seen FROM devices WHERE device_id = ?",
                [device_id],
                |r| r.get(0),
            )
            .ok();
        if existing.is_none() {
            tx.execute(
                "INSERT INTO devices (device_id, first_seen, last_seen) VALUES (?, ?, ?)",
                params![device_id, now, now],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
                [device_id],
            )?;
            true
        } else {
            tx.execute(
                "UPDATE devices SET last_seen = ? WHERE device_id = ?",
                params![now, device_id],
            )?;
            false
        }
    };
    tx.commit()?;
    Ok(is_new)
}

pub fn set_username(pool: &DbPool, device_id: &str, username: &str) -> anyhow::Result<()> {
    let conn = pool.lock();
    conn.execute(
        "UPDATE devices SET username = ? WHERE device_id = ?",
        params![username, device_id],
    )?;
    Ok(())
}

/// Issue a challenge nonce for device auth.
pub fn create_challenge(pool: &DbPool, device_id: &str, nonce: &str) -> anyhow::Result<i64> {
    let conn = pool.lock();
    let now = unix_now();
    let expires = now + CHALLENGE_TTL_SECONDS;
    conn.execute(
        "INSERT OR REPLACE INTO challenges (device_id, nonce, expires_at) VALUES (?, ?, ?)",
        params![device_id, nonce, expires],
    )?;
    Ok(expires)
}

/// Returns true + deletes the row if nonce matches and not expired.
pub fn consume_challenge(pool: &DbPool, device_id: &str, nonce: &str) -> anyhow::Result<bool> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;
    let expires: Option<i64> = tx
        .query_row(
            "SELECT expires_at FROM challenges WHERE device_id = ? AND nonce = ?",
            params![device_id, nonce],
            |r| r.get(0),
        )
        .ok();
    let ok = expires.map(|t| t > now).unwrap_or(false);
    if ok {
        tx.execute(
            "DELETE FROM challenges WHERE device_id = ? AND nonce = ?",
            params![device_id, nonce],
        )?;
    }
    tx.commit()?;
    Ok(ok)
}

pub fn issue_token(pool: &DbPool, device_id: &str, token: &str) -> anyhow::Result<i64> {
    let conn = pool.lock();
    let now = unix_now();
    let expires = now + TOKEN_TTL_SECONDS;
    conn.execute(
        "INSERT INTO tokens (token, device_id, expires_at) VALUES (?, ?, ?)",
        params![token, device_id, expires],
    )?;
    Ok(expires)
}

pub fn resolve_token(pool: &DbPool, token: &str) -> Option<String> {
    let conn = pool.lock();
    let now = unix_now();
    conn.query_row(
        "SELECT device_id FROM tokens WHERE token = ? AND expires_at > ?",
        params![token, now],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

/// Record a bonus and mint-pool debit atomically. Returns the balance after.
pub fn record_bonus(pool: &DbPool, device_id: &str, amount: i64) -> anyhow::Result<i64> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    // Debit mint pool (skip if would go negative — bonus still granted out of "reserves")
    tx.execute(
        "UPDATE mint_pool SET remaining = MAX(0, remaining - ?) WHERE id = 1",
        params![amount],
    )?;

    tx.execute(
        "INSERT INTO ledger (device_id, type, amount, timestamp, note)
         VALUES (?, 'BONUS', ?, ?, 'Welcome to Teale')",
        params![device_id, amount, now],
    )?;

    tx.execute(
        "UPDATE balances SET balance = balance + ?, total_earned = total_earned + ?
         WHERE device_id = ?",
        params![amount, amount, device_id],
    )?;

    let balance: i64 = tx.query_row(
        "SELECT balance FROM balances WHERE device_id = ?",
        [device_id],
        |r| r.get(0),
    )?;
    tx.commit()?;
    Ok(balance)
}

fn credit_device_wallet_tx(
    tx: &rusqlite::Transaction<'_>,
    device_id: &str,
    amount_credits: i64,
    ledger_type: &str,
    note: &str,
    now: i64,
) -> anyhow::Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO devices (device_id, first_seen, last_seen) VALUES (?, ?, ?)",
        params![device_id, now, now],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
        [device_id],
    )?;
    tx.execute(
        "UPDATE mint_pool SET remaining = MAX(0, remaining - ?) WHERE id = 1",
        params![amount_credits],
    )?;
    tx.execute(
        "INSERT INTO ledger (device_id, type, amount, timestamp, note)
         VALUES (?, ?, ?, ?, ?)",
        params![device_id, ledger_type, amount_credits, now, note],
    )?;
    tx.execute(
        "UPDATE balances SET balance = balance + ?, total_earned = total_earned + ?
         WHERE device_id = ?",
        params![amount_credits, amount_credits, device_id],
    )?;
    Ok(())
}

fn credit_account_wallet_tx(
    tx: &rusqlite::Transaction<'_>,
    account_user_id: &str,
    amount_credits: i64,
    ledger_type: &str,
    device_id: Option<&str>,
    note: &str,
    now: i64,
) -> anyhow::Result<()> {
    tx.execute(
        "UPDATE mint_pool SET remaining = MAX(0, remaining - ?) WHERE id = 1",
        params![amount_credits],
    )?;
    tx.execute(
        "UPDATE account_wallets
         SET balance_credits = balance_credits + ?, updated_at = ?
         WHERE account_user_id = ?",
        params![amount_credits, now, account_user_id],
    )?;
    tx.execute(
        "INSERT INTO account_ledger
            (account_user_id, asset, amount, type, timestamp, device_id, note)
         VALUES (?, 'credits', ?, ?, ?, ?, ?)",
        params![
            account_user_id,
            amount_credits,
            ledger_type,
            now,
            device_id,
            note
        ],
    )?;
    Ok(())
}

pub fn record_account_bonus(
    pool: &DbPool,
    account_user_id: &str,
    amount_credits: i64,
    device_id: Option<&str>,
    note: &str,
) -> anyhow::Result<i64> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;
    credit_account_wallet_tx(
        &tx,
        account_user_id,
        amount_credits,
        "BONUS",
        device_id,
        note,
        now,
    )?;
    let balance: i64 = tx.query_row(
        "SELECT balance_credits FROM account_wallets WHERE account_user_id = ?",
        [account_user_id],
        |r| r.get(0),
    )?;
    tx.commit()?;
    Ok(balance)
}

fn new_referral_code() -> String {
    format!("ref_{}", uuid::Uuid::new_v4().simple())
}

fn new_referral_claim_id() -> String {
    format!("rcl_{}", uuid::Uuid::new_v4().simple())
}

#[derive(Debug, Clone)]
struct ShareKeyContributionState {
    contribution_id: String,
    remaining_credits: i64,
    created_at: i64,
}

#[derive(Debug, Clone)]
struct ShareKeyFundingTarget {
    key_id: String,
    budget_credits: i64,
    consumed_credits: i64,
    expires_at: i64,
    revoked_at: Option<i64>,
    funded: i64,
}

fn new_share_key_funding_id() -> String {
    format!("skf_{}", uuid::Uuid::new_v4().simple())
}

fn new_share_key_contribution_id() -> String {
    format!("skc_{}", uuid::Uuid::new_v4().simple())
}

#[allow(clippy::too_many_arguments)]
fn insert_share_key_contribution_tx(
    tx: &rusqlite::Transaction<'_>,
    key_id: &str,
    funder_device_id: &str,
    funded_credits: i64,
    remaining_credits: i64,
    created_at: i64,
    refunded_at: Option<i64>,
    refund_reason: Option<&str>,
) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO share_key_contributions
         (contribution_id, key_id, funder_device_id, funded_credits, remaining_credits,
          created_at, refunded_at, refund_reason)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            new_share_key_contribution_id(),
            key_id,
            funder_device_id,
            funded_credits,
            remaining_credits.max(0),
            created_at,
            refunded_at,
            refund_reason,
        ],
    )?;
    Ok(())
}

type ShareKeyBackfillRow = (
    String,
    String,
    i64,
    i64,
    i64,
    Option<i64>,
    Option<String>,
    Option<i64>,
    i64,
);

type ShareKeyMigrationRow = (String, String, i64, i64, i64, Option<i64>, Option<String>);

type ShareKeyFundingPreviewRow = (Option<String>, i64, i64, i64, String, Option<i64>, i64);

fn sum_share_key_contributions_tx(
    tx: &rusqlite::Transaction<'_>,
    key_id: &str,
) -> anyhow::Result<i64> {
    Ok(tx.query_row(
        "SELECT COALESCE(SUM(remaining_credits), 0)
         FROM share_key_contributions WHERE key_id = ?",
        [key_id],
        |r| r.get(0),
    )?)
}

fn ensure_share_key_funding_id_tx(
    tx: &rusqlite::Transaction<'_>,
    key_id: &str,
    existing: Option<String>,
) -> anyhow::Result<String> {
    if let Some(id) = existing {
        return Ok(id);
    }
    let funding_id = new_share_key_funding_id();
    tx.execute(
        "UPDATE share_keys SET funding_id = ? WHERE key_id = ?",
        params![funding_id, key_id],
    )?;
    Ok(funding_id)
}

fn refund_share_key_contributions_tx(
    tx: &rusqlite::Transaction<'_>,
    key_id: &str,
    settled_at: i64,
    reason: &str,
) -> anyhow::Result<(usize, i64)> {
    let rows: Vec<(String, String, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT contribution_id, funder_device_id, remaining_credits
             FROM share_key_contributions
             WHERE key_id = ? AND refunded_at IS NULL
             ORDER BY created_at ASC, contribution_id ASC",
        )?;
        let rows = stmt
            .query_map([key_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    let mut refunded_rows = 0usize;
    let mut refunded_credits = 0i64;
    for (contribution_id, funder_device_id, remaining_credits) in rows {
        tx.execute(
            "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
            [&funder_device_id],
        )?;
        if remaining_credits > 0 {
            tx.execute(
                "UPDATE balances SET balance = balance + ? WHERE device_id = ?",
                params![remaining_credits, &funder_device_id],
            )?;
            tx.execute(
                "INSERT INTO ledger (device_id, type, amount, timestamp, note)
                 VALUES (?, ?, ?, ?, ?)",
                params![
                    &funder_device_id,
                    LedgerType::ShareKeyRefund.as_str(),
                    remaining_credits,
                    settled_at,
                    format!("share_key:{} refunded ({})", key_id, reason),
                ],
            )?;
            refunded_rows += 1;
            refunded_credits += remaining_credits;
        }
        tx.execute(
            "UPDATE share_key_contributions
             SET remaining_credits = 0, refunded_at = ?, refund_reason = ?
             WHERE contribution_id = ?",
            params![settled_at, reason, contribution_id],
        )?;
    }

    Ok((refunded_rows, refunded_credits))
}

fn apply_pro_rata_share_key_spend_tx(
    tx: &rusqlite::Transaction<'_>,
    key_id: &str,
    spend: i64,
) -> anyhow::Result<()> {
    if spend <= 0 {
        return Ok(());
    }

    let contributions: Vec<ShareKeyContributionState> = {
        let mut stmt = tx.prepare(
            "SELECT contribution_id, funder_device_id, remaining_credits, created_at
             FROM share_key_contributions
             WHERE key_id = ? AND remaining_credits > 0
             ORDER BY created_at ASC, contribution_id ASC",
        )?;
        let rows = stmt
            .query_map([key_id], |r| {
                Ok(ShareKeyContributionState {
                    contribution_id: r.get(0)?,
                    remaining_credits: r.get(2)?,
                    created_at: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    if contributions.is_empty() {
        return Ok(());
    }

    let total_remaining: i64 = contributions.iter().map(|c| c.remaining_credits).sum();
    if total_remaining <= 0 {
        return Ok(());
    }
    let spend = spend.min(total_remaining);

    let mut reductions: Vec<(String, i64, i64, i64)> = Vec::with_capacity(contributions.len());
    let mut floored_total = 0i64;
    for c in &contributions {
        let numerator = (spend as i128) * (c.remaining_credits as i128);
        let base = (numerator / total_remaining as i128) as i64;
        let remainder = (numerator % total_remaining as i128) as i64;
        floored_total += base;
        reductions.push((c.contribution_id.clone(), base, remainder, c.created_at));
    }

    let mut leftover = spend - floored_total;
    if leftover > 0 {
        let mut order: Vec<(usize, i64, i64, String)> = reductions
            .iter()
            .enumerate()
            .map(|(idx, (id, _, remainder, created_at))| (idx, *remainder, *created_at, id.clone()))
            .collect();
        order.sort_by(|a, b| match b.1.cmp(&a.1) {
            Ordering::Equal => match a.2.cmp(&b.2) {
                Ordering::Equal => a.3.cmp(&b.3),
                other => other,
            },
            other => other,
        });
        for (idx, _, _, _) in order {
            if leftover == 0 {
                break;
            }
            reductions[idx].1 += 1;
            leftover -= 1;
        }
    }

    for (c, (_, reduction, _, _)) in contributions.iter().zip(reductions.iter()) {
        let new_remaining = (c.remaining_credits - *reduction).max(0);
        tx.execute(
            "UPDATE share_key_contributions SET remaining_credits = ? WHERE contribution_id = ?",
            params![new_remaining, &c.contribution_id],
        )?;
    }

    Ok(())
}

pub fn backfill_funded_share_key_contributions(
    pool: &DbPool,
) -> anyhow::Result<ShareKeyContributionBackfillReport> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    let rows: Vec<ShareKeyBackfillRow> = {
        let mut stmt = tx.prepare(
            "SELECT sk.key_id, sk.issuer_device_id, sk.budget_credits, sk.consumed_credits,
                    sk.expires_at, sk.revoked_at, sk.funding_id, sk.refunds_settled_at,
                    (SELECT COUNT(*) FROM share_key_contributions skc WHERE skc.key_id = sk.key_id)
             FROM share_keys sk
             WHERE sk.funded = 1",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    let mut report = ShareKeyContributionBackfillReport::default();
    for (
        key_id,
        issuer,
        budget,
        consumed,
        expires_at,
        revoked_at,
        funding_id,
        refunds_settled_at,
        contribution_count,
    ) in rows
    {
        if funding_id.is_none() {
            ensure_share_key_funding_id_tx(&tx, &key_id, None)?;
            report.funding_ids_backfilled += 1;
        }
        if contribution_count > 0 {
            continue;
        }

        let remaining = (budget - consumed).max(0);
        if let Some(revoked_at) = revoked_at {
            insert_share_key_contribution_tx(
                &tx,
                &key_id,
                &issuer,
                budget.max(1),
                0,
                revoked_at,
                Some(refunds_settled_at.unwrap_or(revoked_at)),
                Some("legacy_revoked"),
            )?;
        } else if expires_at <= now && refunds_settled_at.is_some() {
            insert_share_key_contribution_tx(
                &tx,
                &key_id,
                &issuer,
                budget.max(1),
                0,
                expires_at,
                refunds_settled_at,
                Some("legacy_expired_refunded"),
            )?;
        } else {
            insert_share_key_contribution_tx(
                &tx,
                &key_id,
                &issuer,
                budget.max(1),
                remaining,
                now,
                None,
                None,
            )?;
        }
        report.keys_backfilled += 1;
        report.contributions_backfilled += 1;
    }

    tx.commit()?;
    Ok(report)
}

pub fn transfer_to_share_key(
    pool: &DbPool,
    sender_device_id: &str,
    funding_id: &str,
    amount_credits: i64,
) -> Result<ShareKeyFundingReceipt, FundShareKeyError> {
    if amount_credits <= 0 {
        return Err(FundShareKeyError::InsufficientBalance {
            balance: 0,
            required: amount_credits.max(1),
        });
    }

    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn
        .transaction()
        .map_err(|_| FundShareKeyError::NotFound)?;

    let target: Option<ShareKeyFundingTarget> = tx
        .query_row(
            "SELECT key_id, issuer_device_id, budget_credits, consumed_credits, expires_at,
                    revoked_at, funded
             FROM share_keys WHERE funding_id = ?",
            [funding_id],
            |r| {
                Ok(ShareKeyFundingTarget {
                    key_id: r.get(0)?,
                    budget_credits: r.get(2)?,
                    consumed_credits: r.get(3)?,
                    expires_at: r.get(4)?,
                    revoked_at: r.get(5)?,
                    funded: r.get(6)?,
                })
            },
        )
        .ok();
    let target = target.ok_or(FundShareKeyError::NotFound)?;
    if target.revoked_at.is_some() {
        return Err(FundShareKeyError::Revoked);
    }
    if target.expires_at <= now {
        return Err(FundShareKeyError::Expired);
    }
    if target.funded != 1 {
        return Err(FundShareKeyError::NotMigrated);
    }

    tx.execute(
        "INSERT OR IGNORE INTO devices (device_id, first_seen, last_seen) VALUES (?, ?, ?)",
        params![sender_device_id, now, now],
    )
    .map_err(|_| FundShareKeyError::NotFound)?;
    tx.execute(
        "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
        [sender_device_id],
    )
    .map_err(|_| FundShareKeyError::NotFound)?;
    let sender_balance: i64 = tx
        .query_row(
            "SELECT balance FROM balances WHERE device_id = ?",
            [sender_device_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if sender_balance < amount_credits {
        return Err(FundShareKeyError::InsufficientBalance {
            balance: sender_balance,
            required: amount_credits,
        });
    }

    tx.execute(
        "UPDATE balances SET balance = balance - ? WHERE device_id = ?",
        params![amount_credits, sender_device_id],
    )
    .map_err(|_| FundShareKeyError::NotFound)?;
    tx.execute(
        "UPDATE share_keys SET budget_credits = budget_credits + ? WHERE key_id = ?",
        params![amount_credits, &target.key_id],
    )
    .map_err(|_| FundShareKeyError::NotFound)?;
    insert_share_key_contribution_tx(
        &tx,
        &target.key_id,
        sender_device_id,
        amount_credits,
        amount_credits,
        now,
        None,
        None,
    )
    .map_err(|_| FundShareKeyError::NotFound)?;
    tx.execute(
        "INSERT INTO ledger (device_id, type, amount, timestamp, note)
         VALUES (?, ?, ?, ?, ?)",
        params![
            sender_device_id,
            LedgerType::ShareKeyFund.as_str(),
            -amount_credits,
            now,
            format!("share_key:{} funded", &target.key_id),
        ],
    )
    .map_err(|_| FundShareKeyError::NotFound)?;

    let new_sender_balance = sender_balance - amount_credits;
    let new_budget = target.budget_credits + amount_credits;
    let remaining = sum_share_key_contributions_tx(&tx, &target.key_id)
        .map_err(|_| FundShareKeyError::NotFound)?;
    tx.commit().map_err(|_| FundShareKeyError::NotFound)?;

    Ok(ShareKeyFundingReceipt {
        funding_id: funding_id.to_string(),
        key_id: target.key_id,
        funded_credits: amount_credits,
        budget_credits: new_budget,
        consumed_credits: target.consumed_credits,
        remaining_credits: remaining,
        sender_balance_credits: new_sender_balance,
        expires_at: target.expires_at,
    })
}

pub fn refund_expired_share_keys(pool: &DbPool) -> anyhow::Result<ExpiredShareKeyRefundReport> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    let keys: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT key_id FROM share_keys
             WHERE funded = 1
               AND revoked_at IS NULL
               AND expires_at <= ?
               AND refunds_settled_at IS NULL",
        )?;
        let keys = stmt
            .query_map([now], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        keys
    };

    let mut report = ExpiredShareKeyRefundReport::default();
    for key_id in keys {
        let (rows, credits) = refund_share_key_contributions_tx(&tx, &key_id, now, "expired")?;
        tx.execute(
            "UPDATE share_keys SET refunds_settled_at = ? WHERE key_id = ?",
            params![now, &key_id],
        )?;
        report.keys_closed += 1;
        report.contributions_refunded += rows;
        report.credits_refunded += credits;
    }

    tx.commit()?;
    Ok(report)
}

/// Admin-initiated mint: credit a device wallet with `amount` credits, debit
/// the mint pool (clamping at zero so we never go negative), and record an
/// ADMIN_MINT ledger entry. Used by the admin top-up endpoint.
///
/// Like `record_bonus`, counts toward the recipient's `total_earned` so the
/// wallet history shows the top-up as an earn (distinguishable by ledger type
/// from a welcome bonus).
pub fn admin_mint(pool: &DbPool, device_id: &str, amount: i64, note: &str) -> anyhow::Result<i64> {
    if amount <= 0 {
        anyhow::bail!("amount must be > 0");
    }
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    // Ensure device exists so the FK on any downstream ledger rows is valid.
    tx.execute(
        "INSERT OR IGNORE INTO devices (device_id, first_seen, last_seen) VALUES (?, ?, ?)",
        params![device_id, now, now],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
        [device_id],
    )?;

    tx.execute(
        "UPDATE mint_pool SET remaining = MAX(0, remaining - ?) WHERE id = 1",
        params![amount],
    )?;
    tx.execute(
        "INSERT INTO ledger (device_id, type, amount, timestamp, note)
         VALUES (?, ?, ?, ?, ?)",
        params![device_id, LedgerType::AdminMint.as_str(), amount, now, note,],
    )?;
    tx.execute(
        "UPDATE balances SET balance = balance + ?, total_earned = total_earned + ?
         WHERE device_id = ?",
        params![amount, amount, device_id],
    )?;
    let balance: i64 = tx.query_row(
        "SELECT balance FROM balances WHERE device_id = ?",
        [device_id],
        |r| r.get(0),
    )?;
    tx.commit()?;
    Ok(balance)
}

pub fn reset_genesis(pool: &DbPool) -> anyhow::Result<GenesisResetReport> {
    let mut conn = pool.lock();
    let tx = conn.transaction()?;

    let count = |tx: &rusqlite::Transaction<'_>, table: &str| -> anyhow::Result<usize> {
        Ok(
            tx.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
                r.get::<_, i64>(0)
            })? as usize,
        )
    };

    let report = GenesisResetReport {
        devices_cleared: count(&tx, "devices")?,
        account_wallets_cleared: count(&tx, "account_wallets")?,
        device_ledger_rows_cleared: count(&tx, "ledger")?,
        account_ledger_rows_cleared: count(&tx, "account_ledger")?,
        share_keys_cleared: count(&tx, "share_keys")?,
        withdrawals_cleared: count(&tx, "account_withdrawals")?,
        deposits_cleared: count(&tx, "account_onchain_deposits")?,
        referral_codes_cleared: count(&tx, "referral_codes")?,
        referral_claims_cleared: count(&tx, "referral_claims")?,
        mint_pool_reset_to: crate::db::INITIAL_MINT_POOL,
    };

    tx.execute("DELETE FROM tokens", [])?;
    tx.execute("DELETE FROM challenges", [])?;
    tx.execute("DELETE FROM referral_claims", [])?;
    tx.execute("DELETE FROM referral_codes", [])?;
    tx.execute("DELETE FROM account_withdrawals", [])?;
    tx.execute("DELETE FROM account_onchain_deposits", [])?;
    tx.execute("DELETE FROM account_ledger", [])?;
    tx.execute("DELETE FROM account_devices", [])?;
    tx.execute("DELETE FROM account_wallets", [])?;
    tx.execute("DELETE FROM share_key_contributions", [])?;
    tx.execute("DELETE FROM share_keys", [])?;
    tx.execute("DELETE FROM availability_sessions", [])?;
    tx.execute("DELETE FROM ledger", [])?;
    tx.execute("DELETE FROM balances", [])?;
    tx.execute("DELETE FROM devices", [])?;
    tx.execute(
        "UPDATE mint_pool SET total_minted = ?, remaining = ? WHERE id = 1",
        params![crate::db::INITIAL_MINT_POOL, crate::db::INITIAL_MINT_POOL],
    )?;
    tx.execute(
        "DELETE FROM sqlite_sequence WHERE name IN ('ledger', 'account_ledger')",
        [],
    )?;
    tx.commit()?;
    Ok(report)
}

pub fn get_balance(pool: &DbPool, device_id: &str) -> BalanceSnapshot {
    let conn = pool.lock();
    let (balance, earned, spent): (i64, i64, i64) = conn
        .query_row(
            "SELECT balance, total_earned, total_spent FROM balances WHERE device_id = ?",
            [device_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap_or((0, 0, 0));
    BalanceSnapshot {
        device_id: device_id.to_string(),
        balance_credits: balance,
        total_earned_credits: earned,
        total_spent_credits: spent,
        usdc_cents: 0,
    }
}

pub fn list_transactions(pool: &DbPool, device_id: &str, limit: i64) -> Vec<LedgerEntry> {
    list_transactions_with_options(pool, device_id, limit, true)
}

pub fn list_transactions_without_availability(
    pool: &DbPool,
    device_id: &str,
    limit: i64,
) -> Vec<LedgerEntry> {
    list_transactions_with_options(pool, device_id, limit, false)
}

fn list_transactions_with_options(
    pool: &DbPool,
    device_id: &str,
    limit: i64,
    include_availability: bool,
) -> Vec<LedgerEntry> {
    let conn = pool.lock();
    let sql = if include_availability {
        "SELECT id, device_id, type, amount, timestamp, ref_request_id, note
         FROM ledger WHERE device_id = ? ORDER BY timestamp DESC LIMIT ?"
    } else {
        "SELECT id, device_id, type, amount, timestamp, ref_request_id, note
         FROM ledger WHERE device_id = ? AND type != 'AVAILABILITY_DRIP'
         ORDER BY timestamp DESC LIMIT ?"
    };
    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map(params![device_id, limit], |r| {
        Ok(LedgerEntry {
            id: r.get(0)?,
            device_id: r.get(1)?,
            type_: r.get(2)?,
            amount: r.get(3)?,
            timestamp: r.get(4)?,
            ref_request_id: r.get(5)?,
            note: r.get(6)?,
        })
    })
    .ok()
    .map(|iter| iter.filter_map(|r| r.ok()).collect())
    .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MintPoolSnapshot {
    pub total_minted: i64,
    pub remaining: i64,
}

pub fn mint_pool_snapshot(pool: &DbPool) -> anyhow::Result<MintPoolSnapshot> {
    let conn = pool.lock();
    let (total_minted, remaining): (i64, i64) = conn.query_row(
        "SELECT total_minted, remaining FROM mint_pool WHERE id = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(MintPoolSnapshot {
        total_minted,
        remaining,
    })
}

pub struct SolvencyLiabilities {
    /// Credits held by devices (supplier earnings not yet swept to accounts),
    /// excluding the internal `__ops__` sentinel.
    pub device_credits: i64,
    /// Credits held in account wallets.
    pub account_credits: i64,
    /// USDC cents reserved by pending withdrawal requests (already debited
    /// from account balances, not yet paid out).
    pub pending_withdrawal_usdc_cents: i64,
}

pub fn solvency_liabilities(pool: &DbPool) -> anyhow::Result<SolvencyLiabilities> {
    let conn = pool.lock();
    let device_credits: i64 = conn.query_row(
        "SELECT COALESCE(SUM(balance), 0) FROM balances WHERE device_id != '__ops__'",
        [],
        |r| r.get(0),
    )?;
    let account_credits: i64 = conn.query_row(
        "SELECT COALESCE(SUM(balance_credits), 0) FROM account_wallets",
        [],
        |r| r.get(0),
    )?;
    let pending_withdrawal_usdc_cents: i64 = conn.query_row(
        "SELECT COALESCE(SUM(amount_usdc_cents), 0) FROM account_withdrawals WHERE status = 'pending'",
        [],
        |r| r.get(0),
    )?;
    Ok(SolvencyLiabilities {
        device_credits,
        account_credits,
        pending_withdrawal_usdc_cents,
    })
}

pub fn network_ledger_totals(pool: &DbPool) -> anyhow::Result<NetworkLedgerTotals> {
    let conn = pool.lock();
    let (total_credits_earned, total_credits_spent): (i64, i64) = conn.query_row(
        "SELECT COALESCE(SUM(total_earned), 0), COALESCE(SUM(total_spent), 0) FROM balances",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let total_usdc_distributed_cents: i64 = conn.query_row(
        "SELECT COALESCE(SUM(usdc_cents), 0) FROM account_wallets",
        [],
        |r| r.get(0),
    )?;

    Ok(NetworkLedgerTotals {
        total_credits_earned,
        total_credits_spent,
        total_usdc_distributed_cents,
    })
}

#[derive(Debug, Clone)]
enum ResolvedTransferTarget {
    Device {
        device_id: String,
    },
    Account {
        account_user_id: String,
        display_name: Option<String>,
        phone: Option<String>,
        email: Option<String>,
        github_username: Option<String>,
    },
}

impl ResolvedTransferTarget {
    fn summary(&self) -> TransferRecipientSummary {
        match self {
            Self::Device { device_id } => TransferRecipientSummary {
                kind: "device".to_string(),
                id: device_id.clone(),
                display_name: None,
                device_id: Some(device_id.clone()),
                account_user_id: None,
                phone: None,
                email: None,
                github_username: None,
            },
            Self::Account {
                account_user_id,
                display_name,
                phone,
                email,
                github_username,
            } => TransferRecipientSummary {
                kind: "account".to_string(),
                id: account_user_id.clone(),
                display_name: display_name.clone(),
                device_id: None,
                account_user_id: Some(account_user_id.clone()),
                phone: phone.clone(),
                email: email.clone(),
                github_username: github_username.clone(),
            },
        }
    }
}

#[derive(Debug, Clone)]
enum TransferLookup {
    Device(String),
    Account(String),
    Email(String),
    PhoneDigits(String),
    Github(String),
}

fn looks_like_device_id(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn normalize_email(value: &str) -> Option<String> {
    let trimmed = value.trim().to_lowercase();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn normalize_github_username(value: &str) -> Option<String> {
    let trimmed = value.trim().trim_start_matches('@').to_lowercase();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn normalize_phone_value(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let digits: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    if trimmed.starts_with('+') {
        Some(format!("+{digits}"))
    } else {
        Some(digits)
    }
}

fn normalize_phone_digits(value: &str) -> Option<String> {
    let digits: String = value.chars().filter(|c| c.is_ascii_digit()).collect();
    (!digits.is_empty()).then_some(digits)
}

fn parse_transfer_lookup(raw: &str) -> Result<TransferLookup, TransferError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(TransferError::MissingRecipient);
    }

    if let Some(rest) = trimmed.strip_prefix("device:") {
        return Ok(TransferLookup::Device(rest.trim().to_string()));
    }
    if let Some(rest) = trimmed.strip_prefix("account:") {
        return Ok(TransferLookup::Account(rest.trim().to_string()));
    }
    if let Some(rest) = trimmed.strip_prefix("email:") {
        let email = normalize_email(rest).ok_or(TransferError::MissingRecipient)?;
        return Ok(TransferLookup::Email(email));
    }
    if let Some(rest) = trimmed.strip_prefix("phone:") {
        let digits = normalize_phone_digits(rest).ok_or(TransferError::MissingRecipient)?;
        return Ok(TransferLookup::PhoneDigits(digits));
    }
    if let Some(rest) = trimmed.strip_prefix("github:") {
        let github = normalize_github_username(rest).ok_or(TransferError::MissingRecipient)?;
        return Ok(TransferLookup::Github(github));
    }

    if looks_like_device_id(trimmed) {
        return Ok(TransferLookup::Device(trimmed.to_string()));
    }
    if trimmed.contains('@') {
        let email = normalize_email(trimmed).ok_or(TransferError::MissingRecipient)?;
        return Ok(TransferLookup::Email(email));
    }
    if let Some(digits) = normalize_phone_digits(trimmed) {
        if trimmed.starts_with('+')
            || trimmed
                .chars()
                .any(|c| matches!(c, '(' | ')' | ' ' | '-' | '.'))
        {
            return Ok(TransferLookup::PhoneDigits(digits));
        }
    }

    let github = normalize_github_username(trimmed).ok_or(TransferError::MissingRecipient)?;
    Ok(TransferLookup::Github(github))
}

fn load_account_target_from_query<P: rusqlite::Params>(
    tx: &rusqlite::Transaction<'_>,
    sql: &str,
    params: P,
) -> Result<ResolvedTransferTarget, TransferError> {
    let mut stmt = tx.prepare(sql)?;
    let rows = stmt.query_map(params, |r| {
        Ok(ResolvedTransferTarget::Account {
            account_user_id: r.get(0)?,
            display_name: r.get(1)?,
            phone: r.get(2)?,
            email: r.get(3)?,
            github_username: r.get(4)?,
        })
    })?;
    let results: Vec<ResolvedTransferTarget> = rows.filter_map(|row| row.ok()).take(2).collect();
    match results.len() {
        0 => Err(TransferError::RecipientAccountNotFound),
        1 => Ok(results.into_iter().next().expect("one result")),
        _ => Err(TransferError::AmbiguousRecipient),
    }
}

fn resolve_transfer_target_tx(
    tx: &rusqlite::Transaction<'_>,
    raw_recipient: &str,
) -> Result<ResolvedTransferTarget, TransferError> {
    let trimmed = raw_recipient.trim();
    if !trimmed.is_empty()
        && !trimmed.contains('@')
        && !trimmed.starts_with('+')
        && !trimmed.contains(':')
    {
        if let Ok(device_id) = tx.query_row(
            "SELECT device_id FROM devices WHERE device_id = ?",
            [trimmed],
            |r| r.get::<_, String>(0),
        ) {
            return Ok(ResolvedTransferTarget::Device { device_id });
        }
        if let Ok(account_user_id) = tx.query_row(
            "SELECT account_user_id FROM account_wallets WHERE account_user_id = ?",
            [trimmed],
            |r| r.get::<_, String>(0),
        ) {
            return tx
                .query_row(
                    "SELECT account_user_id, display_name, phone, email, github_username
                     FROM account_wallets
                     WHERE account_user_id = ?",
                    [account_user_id],
                    |r| {
                        Ok(ResolvedTransferTarget::Account {
                            account_user_id: r.get(0)?,
                            display_name: r.get(1)?,
                            phone: r.get(2)?,
                            email: r.get(3)?,
                            github_username: r.get(4)?,
                        })
                    },
                )
                .map_err(|_| TransferError::RecipientAccountNotFound);
        }
    }

    match parse_transfer_lookup(raw_recipient)? {
        TransferLookup::Device(device_id) => tx
            .query_row(
                "SELECT device_id FROM devices WHERE device_id = ?",
                [device_id.clone()],
                |r| r.get::<_, String>(0),
            )
            .map(|device_id| ResolvedTransferTarget::Device { device_id })
            .map_err(|_| TransferError::RecipientDeviceNotFound),
        TransferLookup::Account(account_user_id) => tx
            .query_row(
                "SELECT account_user_id, display_name, phone, email, github_username
                 FROM account_wallets
                 WHERE account_user_id = ?",
                [account_user_id],
                |r| {
                    Ok(ResolvedTransferTarget::Account {
                        account_user_id: r.get(0)?,
                        display_name: r.get(1)?,
                        phone: r.get(2)?,
                        email: r.get(3)?,
                        github_username: r.get(4)?,
                    })
                },
            )
            .map_err(|_| TransferError::RecipientAccountNotFound),
        TransferLookup::Email(email) => load_account_target_from_query(
            tx,
            "SELECT account_user_id, display_name, phone, email, github_username
             FROM account_wallets
             WHERE LOWER(email) = ?",
            [email],
        ),
        TransferLookup::PhoneDigits(phone_digits) => load_account_target_from_query(
            tx,
            "SELECT account_user_id, display_name, phone, email, github_username
             FROM account_wallets
             WHERE REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(COALESCE(phone, ''), '+', ''), ' ', ''), '-', ''), '(', ''), ')', ''), '.', '') = ?",
            [phone_digits],
        ),
        TransferLookup::Github(username) => load_account_target_from_query(
            tx,
            "SELECT account_user_id, display_name, phone, email, github_username
             FROM account_wallets
             WHERE LOWER(github_username) = ?",
            [username],
        ),
    }
}

fn format_sender_note(recipient: &ResolvedTransferTarget, memo: Option<&str>) -> String {
    let target = match recipient {
        ResolvedTransferTarget::Device { device_id } => format!("device {device_id}"),
        ResolvedTransferTarget::Account {
            account_user_id,
            phone,
            email,
            github_username,
            ..
        } => phone
            .clone()
            .or_else(|| email.clone())
            .or_else(|| github_username.clone())
            .unwrap_or_else(|| format!("account {account_user_id}")),
    };
    match memo.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }) {
        Some(memo) => format!("transfer to {target}: {memo}"),
        None => format!("transfer to {target}"),
    }
}

fn format_recipient_note(sender_label: &str, memo: Option<&str>) -> String {
    match memo.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }) {
        Some(memo) => format!("transfer from {sender_label}: {memo}"),
        None => format!("transfer from {sender_label}"),
    }
}

/// Canonical form for account ids. UUID-shaped ids are uppercased so the
/// same account can never split across case variants - SQLite TEXT PRIMARY
/// KEYs compare case-sensitively, and Apple Foundation's uuidString emits
/// uppercase while other clients may not. Non-UUID ids (`email:{addr}`,
/// provider ids) pass through unchanged.
pub fn normalize_account_user_id(value: &str) -> String {
    let v = value.trim();
    let is_uuid = v.len() == 36
        && v.chars().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        });
    if is_uuid {
        return v.to_ascii_uppercase();
    }
    // email-derived ids: the address is case-insensitive per RFC 5321 and
    // our normalize_account_email already lowercases it - keep the id form
    // canonical too so "EMAIL:Taylor@Hou.vc" can never fork an account.
    if v.get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("email:"))
    {
        return format!("email:{}", v[6..].to_lowercase());
    }
    v.to_string()
}

/// True when a wallet row already exists for the (normalized) account id.
pub fn account_wallet_exists(pool: &DbPool, account_user_id: &str) -> anyhow::Result<bool> {
    let account_user_id = normalize_account_user_id(account_user_id);
    let conn = pool.lock();
    let row: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM account_wallets WHERE account_user_id = ?",
            [&account_user_id],
            |r| r.get(0),
        )
        .ok();
    Ok(row.is_some())
}

pub fn link_device_to_account(
    pool: &DbPool,
    device_id: &str,
    account_user_id: &str,
    metadata: &AccountLinkMetadata,
) -> anyhow::Result<()> {
    let account_user_id = &normalize_account_user_id(account_user_id);
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;
    let normalized_phone = metadata.phone.as_deref().and_then(normalize_phone_value);
    let normalized_email = metadata.email.as_deref().and_then(normalize_email);
    let normalized_github = metadata
        .github_username
        .as_deref()
        .and_then(normalize_github_username);
    tx.execute(
        "INSERT OR IGNORE INTO devices (device_id, first_seen, last_seen) VALUES (?, ?, ?)",
        params![device_id, now, now],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
        [device_id],
    )?;
    tx.execute(
        "INSERT INTO account_wallets
            (account_user_id, display_name, phone, email, github_username,
             balance_credits, usdc_cents, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, 0, 0, ?, ?)
         ON CONFLICT(account_user_id) DO UPDATE SET
            display_name = COALESCE(excluded.display_name, account_wallets.display_name),
            phone = COALESCE(excluded.phone, account_wallets.phone),
            email = COALESCE(excluded.email, account_wallets.email),
            github_username = COALESCE(excluded.github_username, account_wallets.github_username),
            updated_at = excluded.updated_at",
        params![
            account_user_id,
            metadata.display_name.as_deref(),
            normalized_phone.as_deref(),
            normalized_email.as_deref(),
            normalized_github.as_deref(),
            now,
            now,
        ],
    )?;
    tx.execute(
        "UPDATE devices SET last_seen = ? WHERE device_id = ?",
        params![now, device_id],
    )?;
    tx.execute(
        "INSERT INTO account_devices
            (device_id, account_user_id, device_name, platform, linked_at, last_seen)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT(device_id) DO UPDATE SET
            account_user_id = excluded.account_user_id,
            device_name = COALESCE(excluded.device_name, account_devices.device_name),
            platform = COALESCE(excluded.platform, account_devices.platform),
            linked_at = excluded.linked_at,
            last_seen = excluded.last_seen",
        params![
            device_id,
            account_user_id,
            metadata.device_name.as_deref(),
            metadata.platform.as_deref(),
            now,
            now,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

pub fn transfer_from_device_wallet(
    pool: &DbPool,
    sender_device_id: &str,
    raw_recipient: &str,
    amount_credits: i64,
    memo: Option<&str>,
) -> Result<TransferReceipt, TransferError> {
    if amount_credits <= 0 {
        return Err(TransferError::InvalidAmount);
    }

    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    tx.execute(
        "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
        [sender_device_id],
    )?;
    let sender_balance: i64 = tx
        .query_row(
            "SELECT balance FROM balances WHERE device_id = ?",
            [sender_device_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if sender_balance < amount_credits {
        return Err(TransferError::InsufficientBalance {
            balance: sender_balance,
            required: amount_credits,
        });
    }

    let recipient = resolve_transfer_target_tx(&tx, raw_recipient)?;
    if matches!(
        &recipient,
        ResolvedTransferTarget::Device { device_id } if device_id == sender_device_id
    ) {
        return Err(TransferError::SameWallet);
    }

    tx.execute(
        "UPDATE balances SET balance = balance - ? WHERE device_id = ?",
        params![amount_credits, sender_device_id],
    )?;
    tx.execute(
        "INSERT INTO ledger (device_id, type, amount, timestamp, note)
         VALUES (?, 'TRANSFER_OUT', ?, ?, ?)",
        params![
            sender_device_id,
            -amount_credits,
            now,
            format_sender_note(&recipient, memo),
        ],
    )?;

    match &recipient {
        ResolvedTransferTarget::Device { device_id } => {
            tx.execute(
                "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
                [device_id],
            )?;
            tx.execute(
                "UPDATE balances SET balance = balance + ? WHERE device_id = ?",
                params![amount_credits, device_id],
            )?;
            tx.execute(
                "INSERT INTO ledger (device_id, type, amount, timestamp, note)
                 VALUES (?, 'TRANSFER_IN', ?, ?, ?)",
                params![
                    device_id,
                    amount_credits,
                    now,
                    format_recipient_note(sender_device_id, memo),
                ],
            )?;
        }
        ResolvedTransferTarget::Account {
            account_user_id, ..
        } => {
            tx.execute(
                "UPDATE account_wallets
                 SET balance_credits = balance_credits + ?, updated_at = ?
                 WHERE account_user_id = ?",
                params![amount_credits, now, account_user_id],
            )?;
            tx.execute(
                "INSERT INTO account_ledger
                    (account_user_id, asset, amount, type, timestamp, device_id, note)
                 VALUES (?, 'credits', ?, 'TRANSFER_IN', ?, ?, ?)",
                params![
                    account_user_id,
                    amount_credits,
                    now,
                    sender_device_id,
                    format_recipient_note(sender_device_id, memo),
                ],
            )?;
        }
    }

    tx.commit()?;

    Ok(TransferReceipt {
        asset: "credits".to_string(),
        amount: amount_credits,
        memo: memo.and_then(|value| {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then_some(trimmed.to_string())
        }),
        sender_kind: "device".to_string(),
        sender_id: sender_device_id.to_string(),
        sender_balance_credits: sender_balance - amount_credits,
        recipient: recipient.summary(),
    })
}

pub fn transfer_from_account_wallet(
    pool: &DbPool,
    requester_device_id: &str,
    raw_recipient: &str,
    amount_credits: i64,
    memo: Option<&str>,
) -> Result<TransferReceipt, TransferError> {
    let account_user_id = account_user_id_for_device(pool, requester_device_id)
        .ok_or(TransferError::AccountNotLinked)?;
    transfer_from_account_wallet_for_account(
        pool,
        &account_user_id,
        raw_recipient,
        amount_credits,
        memo,
        Some(requester_device_id),
    )
}

pub fn account_user_id_for_device(pool: &DbPool, device_id: &str) -> Option<String> {
    let conn = pool.lock();
    conn.query_row(
        "SELECT account_user_id FROM account_devices WHERE device_id = ?",
        [device_id],
        |r| r.get(0),
    )
    .ok()
}

pub fn account_balance_credits(pool: &DbPool, account_user_id: &str) -> i64 {
    account_balance_credits_locked(&pool.lock(), account_user_id)
}

fn account_balance_credits_locked(conn: &rusqlite::Connection, account_user_id: &str) -> i64 {
    conn.query_row(
        "SELECT balance_credits FROM account_wallets WHERE account_user_id = ?",
        [account_user_id],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

pub fn transfer_from_account_wallet_for_account(
    pool: &DbPool,
    account_user_id: &str,
    raw_recipient: &str,
    amount_credits: i64,
    memo: Option<&str>,
    actor_device_id: Option<&str>,
) -> Result<TransferReceipt, TransferError> {
    if amount_credits <= 0 {
        return Err(TransferError::InvalidAmount);
    }

    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    tx.query_row(
        "SELECT account_user_id FROM account_wallets WHERE account_user_id = ?",
        [account_user_id],
        |_r| Ok(()),
    )
    .map_err(|_| TransferError::AccountNotLinked)?;

    let sender_balance: i64 = tx
        .query_row(
            "SELECT balance_credits FROM account_wallets WHERE account_user_id = ?",
            [account_user_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if sender_balance < amount_credits {
        return Err(TransferError::InsufficientBalance {
            balance: sender_balance,
            required: amount_credits,
        });
    }

    let recipient = resolve_transfer_target_tx(&tx, raw_recipient)?;
    if matches!(
        &recipient,
        ResolvedTransferTarget::Account {
            account_user_id: recipient_account_id,
            ..
        } if recipient_account_id == account_user_id
    ) {
        return Err(TransferError::SameWallet);
    }

    tx.execute(
        "UPDATE account_wallets
         SET balance_credits = balance_credits - ?, updated_at = ?
         WHERE account_user_id = ?",
        params![amount_credits, now, account_user_id],
    )?;
    tx.execute(
        "INSERT INTO account_ledger
            (account_user_id, asset, amount, type, timestamp, device_id, note)
         VALUES (?, 'credits', ?, 'TRANSFER_OUT', ?, ?, ?)",
        params![
            account_user_id,
            -amount_credits,
            now,
            actor_device_id,
            format_sender_note(&recipient, memo),
        ],
    )?;

    let sender_label = format!("account {account_user_id}");
    match &recipient {
        ResolvedTransferTarget::Device { device_id } => {
            tx.execute(
                "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
                [device_id],
            )?;
            tx.execute(
                "UPDATE balances SET balance = balance + ? WHERE device_id = ?",
                params![amount_credits, device_id],
            )?;
            tx.execute(
                "INSERT INTO ledger (device_id, type, amount, timestamp, note)
                 VALUES (?, 'TRANSFER_IN', ?, ?, ?)",
                params![
                    device_id,
                    amount_credits,
                    now,
                    format_recipient_note(&sender_label, memo),
                ],
            )?;
        }
        ResolvedTransferTarget::Account {
            account_user_id: recipient_account_id,
            ..
        } => {
            tx.execute(
                "UPDATE account_wallets
                 SET balance_credits = balance_credits + ?, updated_at = ?
                 WHERE account_user_id = ?",
                params![amount_credits, now, recipient_account_id],
            )?;
            tx.execute(
                "INSERT INTO account_ledger
                    (account_user_id, asset, amount, type, timestamp, device_id, note)
                 VALUES (?, 'credits', ?, 'TRANSFER_IN', ?, ?, ?)",
                params![
                    recipient_account_id,
                    amount_credits,
                    now,
                    actor_device_id,
                    format_recipient_note(&sender_label, memo),
                ],
            )?;
        }
    }

    tx.commit()?;

    Ok(TransferReceipt {
        asset: "credits".to_string(),
        amount: amount_credits,
        memo: memo.and_then(|value| {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then_some(trimmed.to_string())
        }),
        sender_kind: "account".to_string(),
        sender_id: account_user_id.to_string(),
        sender_balance_credits: sender_balance - amount_credits,
        recipient: recipient.summary(),
    })
}

/// Remaining credit limit for an API key (`limit - usage_credits`). Returns
/// `None` if the key has no limit set or doesn't exist.
pub fn api_key_remaining_limit(pool: &DbPool, key_id: &str) -> Option<i64> {
    api_key_remaining_limit_locked(&pool.lock(), key_id)
        .ok()
        .flatten()
}

fn api_key_remaining_limit_locked(
    conn: &rusqlite::Connection,
    key_id: &str,
) -> rusqlite::Result<Option<i64>> {
    let (limit, usage) = conn.query_row(
        "SELECT credit_limit, usage_credits FROM api_keys WHERE key_id = ?",
        [key_id],
        |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, i64>(1)?)),
    )?;
    Ok(limit.map(|limit| (limit - usage).max(0)))
}

pub(crate) struct AccountBudget {
    pub(crate) available: i64,
    sponsored: bool,
}

/// Use the same calculation at admission and settlement. A sponsorship or
/// sponsored key lookup failure leaves the budget unknown.
pub(crate) fn account_budget_locked(
    conn: &rusqlite::Connection,
    account_user_id: &str,
    key_id: Option<&str>,
    now: i64,
) -> rusqlite::Result<AccountBudget> {
    let ceiling = sponsorships::remaining_locked(conn, account_user_id, now)?;
    let mut available =
        ceiling.unwrap_or_else(|| account_balance_credits_locked(conn, account_user_id));
    if let Some(id) = key_id {
        match api_key_remaining_limit_locked(conn, id) {
            Ok(Some(limit)) => available = available.min(limit),
            Err(e) if ceiling.is_some() => return Err(e),
            // Keep the existing ordinary-account fallback on a key read error.
            Ok(None) | Err(_) => {}
        }
    }
    Ok(AccountBudget {
        available,
        sponsored: ceiling.is_some(),
    })
}

/// Snapshot of an account's spendable credits for the OpenRouter-style
/// `GET /v1/credits` endpoint. `total_usage_credits` is summed from completed
/// SPENT account_ledger rows.
#[derive(Debug, Clone, Serialize)]
pub struct CreditsSnapshot {
    #[serde(rename = "accountUserID")]
    pub account_user_id: String,
    #[serde(rename = "balanceCredits")]
    pub balance_credits: i64,
    #[serde(rename = "totalUsageCredits")]
    pub total_usage_credits: i64,
    #[serde(rename = "depositedUsdcCentsTotal")]
    pub deposited_usdc_cents_total: i64,
    #[serde(rename = "withdrawnUsdcCentsTotal")]
    pub withdrawn_usdc_cents_total: i64,
}

pub fn credits_snapshot(pool: &DbPool, account_user_id: &str) -> anyhow::Result<CreditsSnapshot> {
    let conn = pool.lock();
    let (balance_credits, deposited, withdrawn): (i64, i64, i64) = conn
        .query_row(
            "SELECT balance_credits, deposited_usdc_cents_total, withdrawn_usdc_cents_total
             FROM account_wallets WHERE account_user_id = ?",
            [account_user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|_| anyhow::anyhow!("account not found"))?;
    let total_usage: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(-amount), 0) FROM account_ledger
             WHERE account_user_id = ? AND type = 'SPENT' AND asset = 'credits'",
            [account_user_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    Ok(CreditsSnapshot {
        account_user_id: account_user_id.to_string(),
        balance_credits,
        total_usage_credits: total_usage,
        deposited_usdc_cents_total: deposited,
        withdrawn_usdc_cents_total: withdrawn,
    })
}

fn account_user_id_for_device_locked(
    conn: &rusqlite::Connection,
    device_id: &str,
) -> Option<String> {
    conn.query_row(
        "SELECT account_user_id FROM account_devices WHERE device_id = ?",
        [device_id],
        |r| r.get(0),
    )
    .ok()
}

#[derive(Debug, Clone)]
struct AccountWalletState {
    display_name: Option<String>,
    phone: Option<String>,
    email: Option<String>,
    github_username: Option<String>,
    balance_credits: i64,
    usdc_cents: i64,
    solana_address: Option<String>,
    solana_enabled: bool,
    deposited_usdc_cents_total: i64,
    withdrawn_usdc_cents_total: i64,
}

#[allow(clippy::type_complexity)]
fn load_account_wallet_state_locked(
    conn: &rusqlite::Connection,
    account_user_id: &str,
) -> anyhow::Result<AccountWalletState> {
    let (
        display_name,
        phone,
        email,
        github_username,
        balance_credits,
        usdc_cents,
        solana_address,
        solana_enabled,
        deposited_usdc_cents_total,
        withdrawn_usdc_cents_total,
    ): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
        Option<String>,
        i64,
        i64,
        i64,
    ) = conn.query_row(
        "SELECT display_name, phone, email, github_username, balance_credits, usdc_cents,
                solana_address, solana_enabled, deposited_usdc_cents_total,
                withdrawn_usdc_cents_total
         FROM account_wallets WHERE account_user_id = ?",
        [account_user_id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
            ))
        },
    )?;

    Ok(AccountWalletState {
        display_name,
        phone,
        email,
        github_username,
        balance_credits,
        usdc_cents,
        solana_address,
        solana_enabled: solana_enabled != 0,
        deposited_usdc_cents_total,
        withdrawn_usdc_cents_total,
    })
}

fn onchain_snapshot_from_state(
    account_user_id: &str,
    state: &AccountWalletState,
) -> AccountOnchainSnapshot {
    AccountOnchainSnapshot {
        account_user_id: account_user_id.to_string(),
        balance_credits: state.balance_credits,
        usdc_cents: state.usdc_cents,
        solana_address: state.solana_address.clone(),
        solana_enabled: state.solana_enabled,
        deposited_usdc_cents_total: state.deposited_usdc_cents_total,
        withdrawn_usdc_cents_total: state.withdrawn_usdc_cents_total,
        redeemable_usdc_cents: redeemable_usdc_cents(
            state.deposited_usdc_cents_total,
            state.withdrawn_usdc_cents_total,
        ),
        withdrawable_credits: withdrawable_credits(
            state.balance_credits,
            state.deposited_usdc_cents_total,
            state.withdrawn_usdc_cents_total,
        ),
    }
}

pub fn account_summary_for_device(
    pool: &DbPool,
    device_id: &str,
) -> anyhow::Result<AccountWalletSnapshot> {
    let Some(account_user_id) = account_user_id_for_device(pool, device_id) else {
        anyhow::bail!("device is not linked to an account");
    };
    account_summary(pool, &account_user_id)
}

pub fn account_device_ids(pool: &DbPool, account_user_id: &str) -> anyhow::Result<Vec<String>> {
    let conn = pool.lock();
    let mut stmt = conn.prepare(
        "SELECT device_id
         FROM account_devices
         WHERE account_user_id = ?
         ORDER BY last_seen DESC, device_id ASC",
    )?;
    let rows = stmt.query_map([account_user_id], |r| r.get::<_, String>(0))?;
    Ok(rows.filter_map(|row| row.ok()).collect())
}

pub fn account_summary(
    pool: &DbPool,
    account_user_id: &str,
) -> anyhow::Result<AccountWalletSnapshot> {
    let conn = pool.lock();
    let state = load_account_wallet_state_locked(&conn, account_user_id)?;

    let devices = {
        let mut stmt = conn.prepare(
            "SELECT ad.device_id, ad.device_name, ad.platform, ad.linked_at, ad.last_seen,
                    COALESCE(b.balance, 0) AS wallet_balance_credits
             FROM account_devices ad
             LEFT JOIN balances b ON b.device_id = ad.device_id
             WHERE ad.account_user_id = ?
             ORDER BY ad.last_seen DESC, ad.device_id ASC",
        )?;
        let rows = stmt.query_map([account_user_id], |r| {
            Ok(AccountDeviceSnapshot {
                device_id: r.get(0)?,
                device_name: r.get(1)?,
                platform: r.get(2)?,
                linked_at: r.get(3)?,
                last_seen: r.get(4)?,
                wallet_balance_credits: r.get(5)?,
                wallet_usdc_cents: 0,
            })
        })?;
        rows.filter_map(|row| row.ok()).collect()
    };

    let transactions = list_account_transactions_locked(&conn, account_user_id, 100)?;
    let onchain = onchain_snapshot_from_state(account_user_id, &state);

    Ok(AccountWalletSnapshot {
        account_user_id: account_user_id.to_string(),
        balance_credits: state.balance_credits,
        usdc_cents: state.usdc_cents,
        solana_address: state.solana_address,
        solana_enabled: state.solana_enabled,
        deposited_usdc_cents_total: state.deposited_usdc_cents_total,
        withdrawn_usdc_cents_total: state.withdrawn_usdc_cents_total,
        redeemable_usdc_cents: onchain.redeemable_usdc_cents,
        withdrawable_credits: onchain.withdrawable_credits,
        display_name: state.display_name,
        phone: state.phone,
        email: state.email,
        github_username: state.github_username,
        devices,
        transactions,
    })
}

pub fn account_onchain_summary_for_device(
    pool: &DbPool,
    device_id: &str,
) -> Result<AccountOnchainSnapshot, AccountOnchainError> {
    let Some(account_user_id) = account_user_id_for_device(pool, device_id) else {
        return Err(AccountOnchainError::AccountNotLinked);
    };
    account_onchain_summary(pool, &account_user_id)
}

pub fn account_onchain_summary(
    pool: &DbPool,
    account_user_id: &str,
) -> Result<AccountOnchainSnapshot, AccountOnchainError> {
    let conn = pool.lock();
    let state = load_account_wallet_state_locked(&conn, account_user_id)?;
    Ok(onchain_snapshot_from_state(account_user_id, &state))
}

pub fn sweep_device_to_account(
    pool: &DbPool,
    requester_device_id: &str,
    target_device_id: &str,
) -> anyhow::Result<AccountSweepResult> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    let requester_account: Option<String> = tx
        .query_row(
            "SELECT account_user_id FROM account_devices WHERE device_id = ?",
            [requester_device_id],
            |r| r.get(0),
        )
        .ok();
    let Some(account_user_id) = requester_account else {
        anyhow::bail!("requesting device is not linked to an account");
    };

    let target_account: Option<String> = tx
        .query_row(
            "SELECT account_user_id FROM account_devices WHERE device_id = ?",
            [target_device_id],
            |r| r.get(0),
        )
        .ok();
    if target_account.as_deref() != Some(account_user_id.as_str()) {
        anyhow::bail!("target device is not linked to this account");
    }

    tx.execute(
        "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
        [target_device_id],
    )?;
    let (balance_credits, usdc_cents): (i64, i64) = tx.query_row(
        "SELECT balance, 0 FROM balances WHERE device_id = ?",
        [target_device_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    if balance_credits > 0 {
        tx.execute(
            "INSERT INTO ledger (device_id, type, amount, timestamp, note)
             VALUES (?, 'ACCOUNT_SWEEP_OUT', ?, ?, ?)",
            params![
                target_device_id,
                -balance_credits,
                now,
                format!("swept to account {account_user_id}")
            ],
        )?;
        tx.execute(
            "UPDATE balances SET balance = balance - ?, total_spent = total_spent + ?
             WHERE device_id = ?",
            params![balance_credits, balance_credits, target_device_id],
        )?;
        tx.execute(
            "UPDATE account_wallets
             SET balance_credits = balance_credits + ?, updated_at = ?
             WHERE account_user_id = ?",
            params![balance_credits, now, account_user_id],
        )?;
        tx.execute(
            "INSERT INTO account_ledger
                (account_user_id, asset, amount, type, timestamp, device_id, note)
             VALUES (?, 'credits', ?, 'SWEEP_IN', ?, ?, ?)",
            params![
                account_user_id,
                balance_credits,
                now,
                target_device_id,
                format!("swept from device {target_device_id}")
            ],
        )?;
    }

    if usdc_cents > 0 {
        tx.execute(
            "UPDATE account_wallets
             SET usdc_cents = usdc_cents + ?, updated_at = ?
             WHERE account_user_id = ?",
            params![usdc_cents, now, account_user_id],
        )?;
        tx.execute(
            "INSERT INTO account_ledger
                (account_user_id, asset, amount, type, timestamp, device_id, note)
             VALUES (?, 'usdc', ?, 'SWEEP_IN', ?, ?, ?)",
            params![
                account_user_id,
                usdc_cents,
                now,
                target_device_id,
                format!("swept from device {target_device_id}")
            ],
        )?;
    }

    tx.commit()?;
    drop(conn);

    Ok(AccountSweepResult {
        swept_credits: balance_credits,
        swept_usdc_cents: usdc_cents,
        account: account_summary(pool, &account_user_id)?,
    })
}

pub fn remove_device_from_account(
    pool: &DbPool,
    requester_device_id: &str,
    target_device_id: &str,
) -> anyhow::Result<AccountWalletSnapshot> {
    if requester_device_id == target_device_id {
        anyhow::bail!("current device cannot remove itself from this account");
    }

    let mut conn = pool.lock();
    let tx = conn.transaction()?;
    let requester_account: Option<String> = tx
        .query_row(
            "SELECT account_user_id FROM account_devices WHERE device_id = ?",
            [requester_device_id],
            |r| r.get(0),
        )
        .ok();
    let Some(account_user_id) = requester_account else {
        anyhow::bail!("requesting device is not linked to an account");
    };

    let target_account: Option<String> = tx
        .query_row(
            "SELECT account_user_id FROM account_devices WHERE device_id = ?",
            [target_device_id],
            |r| r.get(0),
        )
        .ok();
    if target_account.as_deref() != Some(account_user_id.as_str()) {
        anyhow::bail!("target device is not linked to this account");
    }

    tx.execute(
        "DELETE FROM account_devices WHERE device_id = ?",
        [target_device_id],
    )?;
    tx.commit()?;
    drop(conn);
    account_summary(pool, &account_user_id)
}

fn list_account_withdrawals_locked(
    conn: &rusqlite::Connection,
    account_user_id: &str,
    limit: i64,
) -> anyhow::Result<Vec<AccountWithdrawalRecord>> {
    let mut stmt = conn.prepare(
        "SELECT withdrawal_id, request_id, account_user_id, destination_address,
                amount_usdc_cents, amount_credits, status, tx_signature, created_at,
                completed_at
         FROM account_withdrawals
         WHERE account_user_id = ?
         ORDER BY created_at DESC, withdrawal_id DESC
         LIMIT ?",
    )?;
    let rows = stmt.query_map(params![account_user_id, limit], |r| {
        Ok(AccountWithdrawalRecord {
            withdrawal_id: r.get(0)?,
            request_id: r.get(1)?,
            account_user_id: r.get(2)?,
            destination_address: r.get(3)?,
            amount_usdc_cents: r.get(4)?,
            amount_credits: r.get(5)?,
            status: r.get(6)?,
            tx_signature: r.get(7)?,
            created_at: r.get(8)?,
            completed_at: r.get(9)?,
        })
    })?;
    Ok(rows.filter_map(|row| row.ok()).collect())
}

pub fn list_account_withdrawals_for_device(
    pool: &DbPool,
    device_id: &str,
    limit: i64,
) -> Result<Vec<AccountWithdrawalRecord>, AccountOnchainError> {
    let Some(account_user_id) = account_user_id_for_device(pool, device_id) else {
        return Err(AccountOnchainError::AccountNotLinked);
    };
    let conn = pool.lock();
    list_account_withdrawals_locked(&conn, &account_user_id, limit.clamp(1, 200))
        .map_err(AccountOnchainError::Other)
}

fn resolve_account_onchain_address_from_state(
    wallet_state: &AccountWalletState,
    requested_address: Option<&str>,
) -> Result<String, AccountOnchainError> {
    let requested_address = normalized_optional_string(requested_address);
    match (
        wallet_state.solana_address.as_deref(),
        requested_address.as_deref(),
    ) {
        (Some(existing), Some(requested)) if existing != requested => {
            Err(AccountOnchainError::SolanaAddressMismatch)
        }
        (Some(existing), _) => Ok(existing.to_string()),
        (None, Some(requested)) => Ok(requested.to_string()),
        (None, None) => Err(AccountOnchainError::SolanaAddressRequired),
    }
}

pub fn resolve_account_onchain_address_for_device(
    pool: &DbPool,
    requester_device_id: &str,
    requested_address: Option<&str>,
) -> Result<String, AccountOnchainError> {
    let conn = pool.lock();
    let Some(account_user_id) = account_user_id_for_device_locked(&conn, requester_device_id)
    else {
        return Err(AccountOnchainError::AccountNotLinked);
    };
    let wallet_state = load_account_wallet_state_locked(&conn, &account_user_id)?;
    resolve_account_onchain_address_from_state(&wallet_state, requested_address)
}

pub fn record_account_onchain_deposit(
    pool: &DbPool,
    requester_device_id: &str,
    req: &AccountOnchainDepositIntent,
) -> Result<AccountOnchainSnapshot, AccountOnchainError> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;
    let Some(account_user_id) = account_user_id_for_device_locked(&tx, requester_device_id) else {
        return Err(AccountOnchainError::AccountNotLinked);
    };

    let wallet_state = load_account_wallet_state_locked(&tx, &account_user_id)?;
    let effective_address =
        resolve_account_onchain_address_from_state(&wallet_state, req.solana_address.as_deref())?;

    tx.execute(
        "UPDATE account_wallets
         SET solana_address = ?, solana_enabled = 1, updated_at = ?
         WHERE account_user_id = ?",
        params![effective_address.as_str(), now, account_user_id.as_str()],
    )?;

    if let Some(tx_signature) = normalized_optional_string(req.tx_signature.as_deref()) {
        let amount_usdc_cents = req
            .amount_usdc_cents
            .ok_or(AccountOnchainError::DepositAmountRequired)?;
        if amount_usdc_cents <= 0 {
            return Err(AccountOnchainError::InvalidUsdcAmount);
        }
        let amount_credits = credits_from_usdc_cents(amount_usdc_cents)?;
        let source_address = normalized_optional_string(req.source_address.as_deref());

        let existing: Option<(String, String, i64, Option<String>)> = tx
            .query_row(
                "SELECT account_user_id, solana_address, amount_usdc_cents, source_address
                 FROM account_onchain_deposits
                 WHERE tx_signature = ?",
                [tx_signature.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .ok();

        match existing {
            Some((existing_account, existing_address, existing_amount, existing_source)) => {
                if existing_account != account_user_id
                    || existing_address != effective_address
                    || existing_amount != amount_usdc_cents
                    || existing_source.as_deref() != source_address.as_deref()
                {
                    return Err(AccountOnchainError::DepositConflict);
                }
            }
            None => {
                let deposit_id = format!("dep_{}", uuid::Uuid::new_v4().simple());
                tx.execute(
                    "INSERT INTO account_onchain_deposits
                        (deposit_id, account_user_id, tx_signature, solana_address,
                         source_address, amount_usdc_cents, amount_credits, created_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                    params![
                        deposit_id,
                        account_user_id.as_str(),
                        tx_signature.as_str(),
                        effective_address.as_str(),
                        source_address.as_deref(),
                        amount_usdc_cents,
                        amount_credits,
                        now,
                    ],
                )?;
                tx.execute(
                    "UPDATE account_wallets
                     SET balance_credits = balance_credits + ?,
                         usdc_cents = usdc_cents + ?,
                         deposited_usdc_cents_total = deposited_usdc_cents_total + ?,
                         updated_at = ?
                     WHERE account_user_id = ?",
                    params![
                        amount_credits,
                        amount_usdc_cents,
                        amount_usdc_cents,
                        now,
                        account_user_id.as_str(),
                    ],
                )?;
                tx.execute(
                    "INSERT INTO account_ledger
                        (account_user_id, asset, amount, type, timestamp, device_id, note)
                     VALUES (?, 'usdc', ?, 'ONCHAIN_DEPOSIT_IN', ?, ?, ?)",
                    params![
                        account_user_id.as_str(),
                        amount_usdc_cents,
                        now,
                        requester_device_id,
                        format!("deposit {} to {}", tx_signature, effective_address),
                    ],
                )?;
                tx.execute(
                    "INSERT INTO account_ledger
                        (account_user_id, asset, amount, type, timestamp, device_id, note)
                     VALUES (?, 'credits', ?, 'ONCHAIN_DEPOSIT_CREDIT', ?, ?, ?)",
                    params![
                        account_user_id.as_str(),
                        amount_credits,
                        now,
                        requester_device_id,
                        format!("credited from deposit {}", tx_signature),
                    ],
                )?;
            }
        }
    }

    tx.commit()?;
    drop(conn);
    account_onchain_summary(pool, &account_user_id)
}

/// Memo that binds a treasury deposit to an account: `teale:deposit:<account_user_id>`.
/// The app shows this exact string next to the treasury address; the gateway
/// requires it as the transaction's Memo-program instruction.
pub const TREASURY_DEPOSIT_MEMO_PREFIX: &str = "teale:deposit:";

pub fn treasury_deposit_memo(account_user_id: &str) -> String {
    format!("{TREASURY_DEPOSIT_MEMO_PREFIX}{account_user_id}")
}

/// Record a custodial deposit: USDC sent to the treasury with the account's
/// deposit memo, already verified on-chain by `solana::verify_treasury_deposit`.
/// Credits the account at the published rate. Idempotent on tx_signature -
/// an identical replay returns the summary without double-crediting, a
/// mismatched replay is a conflict.
pub fn record_account_treasury_deposit(
    pool: &DbPool,
    requester_device_id: &str,
    tx_signature: &str,
    amount_usdc_cents: i64,
    source_address: Option<&str>,
    treasury_address: &str,
) -> Result<AccountOnchainSnapshot, AccountOnchainError> {
    if amount_usdc_cents <= 0 {
        return Err(AccountOnchainError::InvalidUsdcAmount);
    }
    let amount_credits = credits_from_usdc_cents(amount_usdc_cents)
        .map_err(|_| AccountOnchainError::InvalidUsdcAmount)?;

    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;
    let Some(account_user_id) = account_user_id_for_device_locked(&tx, requester_device_id) else {
        return Err(AccountOnchainError::AccountNotLinked);
    };
    // Ensures the account wallet row exists.
    let _ = load_account_wallet_state_locked(&tx, &account_user_id)?;

    let existing: Option<(String, String, i64)> = tx
        .query_row(
            "SELECT account_user_id, solana_address, amount_usdc_cents
             FROM account_onchain_deposits
             WHERE tx_signature = ?",
            [tx_signature],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();

    match existing {
        Some((existing_account, existing_address, existing_amount)) => {
            if existing_account != account_user_id
                || existing_address != treasury_address
                || existing_amount != amount_usdc_cents
            {
                return Err(AccountOnchainError::DepositConflict);
            }
        }
        None => {
            let deposit_id = format!("dep_{}", uuid::Uuid::new_v4().simple());
            tx.execute(
                "INSERT INTO account_onchain_deposits
                    (deposit_id, account_user_id, tx_signature, solana_address,
                     source_address, amount_usdc_cents, amount_credits, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    deposit_id,
                    account_user_id.as_str(),
                    tx_signature,
                    treasury_address,
                    source_address,
                    amount_usdc_cents,
                    amount_credits,
                    now,
                ],
            )?;
            tx.execute(
                "UPDATE account_wallets
                 SET balance_credits = balance_credits + ?,
                     usdc_cents = usdc_cents + ?,
                     deposited_usdc_cents_total = deposited_usdc_cents_total + ?,
                     updated_at = ?
                 WHERE account_user_id = ?",
                params![
                    amount_credits,
                    amount_usdc_cents,
                    amount_usdc_cents,
                    now,
                    account_user_id.as_str(),
                ],
            )?;
            tx.execute(
                "INSERT INTO account_ledger
                    (account_user_id, asset, amount, type, timestamp, device_id, note)
                 VALUES (?, 'usdc', ?, 'ONCHAIN_DEPOSIT_IN', ?, ?, ?)",
                params![
                    account_user_id.as_str(),
                    amount_usdc_cents,
                    now,
                    requester_device_id,
                    format!("treasury deposit {tx_signature}"),
                ],
            )?;
            tx.execute(
                "INSERT INTO account_ledger
                    (account_user_id, asset, amount, type, timestamp, device_id, note)
                 VALUES (?, 'credits', ?, 'ONCHAIN_DEPOSIT_CREDIT', ?, ?, ?)",
                params![
                    account_user_id.as_str(),
                    amount_credits,
                    now,
                    requester_device_id,
                    format!("credited from treasury deposit {tx_signature}"),
                ],
            )?;
        }
    }

    tx.commit()?;
    drop(conn);
    account_onchain_summary(pool, &account_user_id)
}

pub fn get_withdrawal_by_request(
    pool: &DbPool,
    request_id: &str,
) -> Result<Option<AccountWithdrawalRecord>, AccountOnchainError> {
    let conn = pool.lock();
    let record = conn
        .query_row(
            "SELECT withdrawal_id, request_id, account_user_id, destination_address,
                    amount_usdc_cents, amount_credits, status, tx_signature, created_at,
                    completed_at
             FROM account_withdrawals
             WHERE request_id = ?",
            [request_id],
            |r| {
                Ok(AccountWithdrawalRecord {
                    withdrawal_id: r.get(0)?,
                    request_id: r.get(1)?,
                    account_user_id: r.get(2)?,
                    destination_address: r.get(3)?,
                    amount_usdc_cents: r.get(4)?,
                    amount_credits: r.get(5)?,
                    status: r.get(6)?,
                    tx_signature: r.get(7)?,
                    created_at: r.get(8)?,
                    completed_at: r.get(9)?,
                })
            },
        )
        .ok();
    Ok(record)
}

pub fn list_pending_withdrawals(
    pool: &DbPool,
    limit: usize,
) -> Result<Vec<AccountWithdrawalRecord>, AccountOnchainError> {
    let conn = pool.lock();
    let mut stmt = conn.prepare(
        "SELECT withdrawal_id, request_id, account_user_id, destination_address,
                amount_usdc_cents, amount_credits, status, tx_signature, created_at,
                completed_at
         FROM account_withdrawals
         WHERE status = 'pending'
         ORDER BY created_at ASC
         LIMIT ?",
    )?;
    let rows = stmt
        .query_map([limit as i64], |r| {
            Ok(AccountWithdrawalRecord {
                withdrawal_id: r.get(0)?,
                request_id: r.get(1)?,
                account_user_id: r.get(2)?,
                destination_address: r.get(3)?,
                amount_usdc_cents: r.get(4)?,
                amount_credits: r.get(5)?,
                status: r.get(6)?,
                tx_signature: r.get(7)?,
                created_at: r.get(8)?,
                completed_at: r.get(9)?,
            })
        })?
        .filter_map(|r| r.ok())
        .collect();
    Ok(rows)
}

/// Complete a pending withdrawal with a treasury-paid, on-chain-verified
/// payout. The balance check + debit happen HERE (pending requests hold no
/// funds); the payout signature must already be verified by
/// `solana::verify_treasury_payout`. Idempotent: re-completing with the same
/// signature returns the record; a different signature conflicts.
pub fn complete_account_withdrawal_from_treasury(
    pool: &DbPool,
    request_id: &str,
    tx_signature: &str,
) -> Result<AccountWithdrawalRecord, AccountOnchainError> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    let existing = tx
        .query_row(
            "SELECT withdrawal_id, request_id, account_user_id, destination_address,
                    amount_usdc_cents, amount_credits, status, tx_signature, created_at,
                    completed_at
             FROM account_withdrawals
             WHERE request_id = ?",
            [request_id],
            |r| {
                Ok(AccountWithdrawalRecord {
                    withdrawal_id: r.get(0)?,
                    request_id: r.get(1)?,
                    account_user_id: r.get(2)?,
                    destination_address: r.get(3)?,
                    amount_usdc_cents: r.get(4)?,
                    amount_credits: r.get(5)?,
                    status: r.get(6)?,
                    tx_signature: r.get(7)?,
                    created_at: r.get(8)?,
                    completed_at: r.get(9)?,
                })
            },
        )
        .ok();

    let Some(existing) = existing else {
        return Err(AccountOnchainError::WithdrawalNotPending);
    };
    if existing.status != "pending" {
        if existing.tx_signature.as_deref() == Some(tx_signature) {
            return Ok(existing);
        }
        return Err(AccountOnchainError::WithdrawalConflict);
    }

    let signature_in_use: Option<String> = tx
        .query_row(
            "SELECT request_id FROM account_withdrawals WHERE tx_signature = ?",
            [tx_signature],
            |r| r.get(0),
        )
        .ok();
    if signature_in_use.is_some() {
        return Err(AccountOnchainError::WithdrawalSignatureConflict);
    }

    // Funds were reserved at request time; completing only finalizes totals.
    tx.execute(
        "UPDATE account_wallets
         SET withdrawn_usdc_cents_total = withdrawn_usdc_cents_total + ?,
             updated_at = ?
         WHERE account_user_id = ?",
        params![
            existing.amount_usdc_cents,
            now,
            existing.account_user_id.as_str(),
        ],
    )?;
    tx.execute(
        "INSERT INTO account_ledger
            (account_user_id, asset, amount, type, timestamp, device_id, note)
         VALUES (?, 'credits', ?, 'ONCHAIN_WITHDRAWAL_BURN', ?, ?, ?)",
        params![
            existing.account_user_id.as_str(),
            -existing.amount_credits,
            now,
            "treasury-payout",
            format!("burned for treasury payout {request_id}"),
        ],
    )?;
    tx.execute(
        "INSERT INTO account_ledger
            (account_user_id, asset, amount, type, timestamp, device_id, note)
         VALUES (?, 'usdc', ?, 'ONCHAIN_WITHDRAWAL_OUT', ?, ?, ?)",
        params![
            existing.account_user_id.as_str(),
            -existing.amount_usdc_cents,
            now,
            "treasury-payout",
            format!(
                "treasury payout {} to {}",
                request_id, existing.destination_address
            ),
        ],
    )?;
    tx.execute(
        "UPDATE account_withdrawals
         SET status = 'submitted', tx_signature = ?, completed_at = ?
         WHERE request_id = ?",
        params![tx_signature, now, request_id],
    )?;

    let record = tx.query_row(
        "SELECT withdrawal_id, request_id, account_user_id, destination_address,
                amount_usdc_cents, amount_credits, status, tx_signature, created_at,
                completed_at
         FROM account_withdrawals
         WHERE request_id = ?",
        [request_id],
        |r| {
            Ok(AccountWithdrawalRecord {
                withdrawal_id: r.get(0)?,
                request_id: r.get(1)?,
                account_user_id: r.get(2)?,
                destination_address: r.get(3)?,
                amount_usdc_cents: r.get(4)?,
                amount_credits: r.get(5)?,
                status: r.get(6)?,
                tx_signature: r.get(7)?,
                created_at: r.get(8)?,
                completed_at: r.get(9)?,
            })
        },
    )?;
    tx.commit()?;
    Ok(record)
}

/// Reject a pending withdrawal and refund the reserved credits in full.
/// Signed/completed withdrawals cannot be rejected - the USDC already moved.
pub fn reject_account_withdrawal(
    pool: &DbPool,
    request_id: &str,
    reason: Option<&str>,
) -> Result<AccountWithdrawalRecord, AccountOnchainError> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    let existing = tx
        .query_row(
            "SELECT withdrawal_id, request_id, account_user_id, destination_address,
                    amount_usdc_cents, amount_credits, status, tx_signature, created_at,
                    completed_at
             FROM account_withdrawals
             WHERE request_id = ?",
            [request_id],
            |r| {
                Ok(AccountWithdrawalRecord {
                    withdrawal_id: r.get(0)?,
                    request_id: r.get(1)?,
                    account_user_id: r.get(2)?,
                    destination_address: r.get(3)?,
                    amount_usdc_cents: r.get(4)?,
                    amount_credits: r.get(5)?,
                    status: r.get(6)?,
                    tx_signature: r.get(7)?,
                    created_at: r.get(8)?,
                    completed_at: r.get(9)?,
                })
            },
        )
        .ok();

    let Some(existing) = existing else {
        return Err(AccountOnchainError::WithdrawalNotPending);
    };
    if existing.status != "pending" {
        return Err(AccountOnchainError::WithdrawalConflict);
    }

    tx.execute(
        "UPDATE account_wallets
         SET balance_credits = balance_credits + ?,
             usdc_cents = usdc_cents + ?,
             updated_at = ?
         WHERE account_user_id = ?",
        params![
            existing.amount_credits,
            existing.amount_usdc_cents,
            now,
            existing.account_user_id.as_str(),
        ],
    )?;
    tx.execute(
        "INSERT INTO account_ledger
            (account_user_id, asset, amount, type, timestamp, device_id, note)
         VALUES (?, 'credits', ?, 'ONCHAIN_WITHDRAWAL_REFUND', ?, ?, ?)",
        params![
            existing.account_user_id.as_str(),
            existing.amount_credits,
            now,
            "treasury-payout",
            format!(
                "refunded rejected withdrawal {} ({})",
                request_id,
                reason.unwrap_or("no reason given")
            ),
        ],
    )?;
    tx.execute(
        "UPDATE account_withdrawals
         SET status = 'rejected', completed_at = ?
         WHERE request_id = ?",
        params![now, request_id],
    )?;

    let record = tx.query_row(
        "SELECT withdrawal_id, request_id, account_user_id, destination_address,
                amount_usdc_cents, amount_credits, status, tx_signature, created_at,
                completed_at
         FROM account_withdrawals
         WHERE request_id = ?",
        [request_id],
        |r| {
            Ok(AccountWithdrawalRecord {
                withdrawal_id: r.get(0)?,
                request_id: r.get(1)?,
                account_user_id: r.get(2)?,
                destination_address: r.get(3)?,
                amount_usdc_cents: r.get(4)?,
                amount_credits: r.get(5)?,
                status: r.get(6)?,
                tx_signature: r.get(7)?,
                created_at: r.get(8)?,
                completed_at: r.get(9)?,
            })
        },
    )?;
    tx.commit()?;
    Ok(record)
}

pub fn submit_account_withdrawal(
    pool: &DbPool,
    requester_device_id: &str,
    req: &AccountWithdrawalRequest,
) -> Result<AccountWithdrawalRecord, AccountOnchainError> {
    let request_id = normalized_optional_string(Some(req.request_id.as_str()))
        .ok_or(AccountOnchainError::MissingRequestId)?;
    let destination_address = normalized_optional_string(Some(req.destination_address.as_str()))
        .ok_or(AccountOnchainError::MissingDestinationAddress)?;
    if req.amount_usdc_cents <= 0 {
        return Err(AccountOnchainError::InvalidUsdcAmount);
    }

    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;
    let Some(account_user_id) = account_user_id_for_device_locked(&tx, requester_device_id) else {
        return Err(AccountOnchainError::AccountNotLinked);
    };
    let wallet_state = load_account_wallet_state_locked(&tx, &account_user_id)?;
    if !wallet_state.solana_enabled || wallet_state.solana_address.is_none() {
        return Err(AccountOnchainError::SolanaWalletNotEnabled);
    }

    let amount_credits = credits_from_usdc_cents(req.amount_usdc_cents)?;
    let provided_signature = normalized_optional_string(req.tx_signature.as_deref());

    if let Some(signature) = provided_signature.as_deref() {
        let existing_by_signature: Option<String> = tx
            .query_row(
                "SELECT request_id FROM account_withdrawals WHERE tx_signature = ?",
                [signature],
                |r| r.get(0),
            )
            .ok();
        if let Some(existing_request_id) = existing_by_signature {
            if existing_request_id != request_id {
                return Err(AccountOnchainError::WithdrawalSignatureConflict);
            }
        }
    }

    let existing: Option<AccountWithdrawalRecord> = tx
        .query_row(
            "SELECT withdrawal_id, request_id, account_user_id, destination_address,
                    amount_usdc_cents, amount_credits, status, tx_signature, created_at,
                    completed_at
             FROM account_withdrawals
             WHERE request_id = ?",
            [request_id.as_str()],
            |r| {
                Ok(AccountWithdrawalRecord {
                    withdrawal_id: r.get(0)?,
                    request_id: r.get(1)?,
                    account_user_id: r.get(2)?,
                    destination_address: r.get(3)?,
                    amount_usdc_cents: r.get(4)?,
                    amount_credits: r.get(5)?,
                    status: r.get(6)?,
                    tx_signature: r.get(7)?,
                    created_at: r.get(8)?,
                    completed_at: r.get(9)?,
                })
            },
        )
        .ok();

    if let Some(existing) = existing.clone() {
        let request_matches = existing.account_user_id.as_str() == account_user_id.as_str()
            && existing.destination_address.as_str() == destination_address.as_str()
            && existing.amount_usdc_cents == req.amount_usdc_cents
            && existing.amount_credits == amount_credits;
        if !request_matches {
            return Err(AccountOnchainError::WithdrawalConflict);
        }
        if existing.status != "pending" {
            if provided_signature.is_some()
                && existing.tx_signature.as_deref() != provided_signature.as_deref()
            {
                return Err(AccountOnchainError::WithdrawalConflict);
            }
            return Ok(existing);
        }
        if provided_signature.is_none() {
            // Idempotent resubmit of a still-pending request: funds are
            // already reserved from the first submission - return as-is.
            tx.commit()?;
            drop(conn);
            return Ok(existing);
        }
    } else {
        let withdrawal_id = format!("wd_{}", uuid::Uuid::new_v4().simple());
        tx.execute(
            "INSERT INTO account_withdrawals
                (withdrawal_id, request_id, account_user_id, destination_address,
                 amount_usdc_cents, amount_credits, status, tx_signature, created_at, completed_at)
             VALUES (?, ?, ?, ?, ?, ?, 'pending', NULL, ?, NULL)",
            params![
                withdrawal_id,
                request_id.as_str(),
                account_user_id.as_str(),
                destination_address.as_str(),
                req.amount_usdc_cents,
                amount_credits,
                now,
            ],
        )?;
    }

    // Funds are reserved at REQUEST time (pending) or burned at completion
    // (signed self-custody path). A pending request can no longer fail at
    // payout because the supplier spent the credits meanwhile.
    let Some(tx_signature) = provided_signature else {
        if wallet_state.balance_credits < amount_credits {
            return Err(AccountOnchainError::InsufficientWithdrawable {
                balance: wallet_state.balance_credits,
                redeemable_credits: wallet_state.balance_credits,
                required: amount_credits,
            });
        }
        tx.execute(
            "UPDATE account_wallets
             SET balance_credits = balance_credits - ?,
                 usdc_cents = usdc_cents - ?,
                 updated_at = ?
             WHERE account_user_id = ?",
            params![
                amount_credits,
                req.amount_usdc_cents,
                now,
                account_user_id.as_str(),
            ],
        )?;
        tx.execute(
            "INSERT INTO account_ledger
                (account_user_id, asset, amount, type, timestamp, device_id, note)
             VALUES (?, 'credits', ?, 'ONCHAIN_WITHDRAWAL_HOLD', ?, ?, ?)",
            params![
                account_user_id.as_str(),
                -amount_credits,
                now,
                requester_device_id,
                format!("reserved for withdrawal request {request_id}"),
            ],
        )?;
        tx.commit()?;
        drop(conn);
        let withdrawals = list_account_withdrawals_for_device(pool, requester_device_id, 1)?;
        return withdrawals.into_iter().next().ok_or_else(|| {
            AccountOnchainError::Other(anyhow::anyhow!("withdrawal not found after insert"))
        });
    };

    // Custodial model: every credit is backed by the treasury, so the full
    // balance is withdrawable. (Pre-custody, withdrawals were limited to
    // deposit-backed credits because only deposited USDC existed on-chain.)
    let was_reserved = existing
        .as_ref()
        .map(|e| e.status == "pending")
        .unwrap_or(false);
    let redeemable_credits = credits_from_usdc_cents(redeemable_usdc_cents(
        wallet_state.deposited_usdc_cents_total,
        wallet_state.withdrawn_usdc_cents_total,
    ))?;
    if was_reserved {
        // Funds were reserved when the pending request was created; only
        // finalize the withdrawn totals.
        tx.execute(
            "UPDATE account_wallets
             SET withdrawn_usdc_cents_total = withdrawn_usdc_cents_total + ?,
                 updated_at = ?
             WHERE account_user_id = ?",
            params![req.amount_usdc_cents, now, account_user_id.as_str()],
        )?;
    } else {
        let available_withdrawable = wallet_state.balance_credits;
        if available_withdrawable < amount_credits {
            return Err(AccountOnchainError::InsufficientWithdrawable {
                balance: wallet_state.balance_credits,
                redeemable_credits,
                required: amount_credits,
            });
        }
        tx.execute(
            "UPDATE account_wallets
             SET balance_credits = balance_credits - ?,
                 usdc_cents = usdc_cents - ?,
                 withdrawn_usdc_cents_total = withdrawn_usdc_cents_total + ?,
                 updated_at = ?
             WHERE account_user_id = ?",
            params![
                amount_credits,
                req.amount_usdc_cents,
                req.amount_usdc_cents,
                now,
                account_user_id.as_str(),
            ],
        )?;
    }
    tx.execute(
        "INSERT INTO account_ledger
            (account_user_id, asset, amount, type, timestamp, device_id, note)
         VALUES (?, 'credits', ?, 'ONCHAIN_WITHDRAWAL_BURN', ?, ?, ?)",
        params![
            account_user_id.as_str(),
            -amount_credits,
            now,
            requester_device_id,
            format!("burned for withdrawal {request_id}"),
        ],
    )?;
    tx.execute(
        "INSERT INTO account_ledger
            (account_user_id, asset, amount, type, timestamp, device_id, note)
         VALUES (?, 'usdc', ?, 'ONCHAIN_WITHDRAWAL_OUT', ?, ?, ?)",
        params![
            account_user_id.as_str(),
            -req.amount_usdc_cents,
            now,
            requester_device_id,
            format!("withdrawal {request_id} to {destination_address}"),
        ],
    )?;
    tx.execute(
        "UPDATE account_withdrawals
         SET status = 'submitted', tx_signature = ?, completed_at = ?
         WHERE request_id = ?",
        params![tx_signature.as_str(), now, request_id.as_str()],
    )?;

    let record = tx.query_row(
        "SELECT withdrawal_id, request_id, account_user_id, destination_address,
                amount_usdc_cents, amount_credits, status, tx_signature, created_at,
                completed_at
         FROM account_withdrawals
         WHERE request_id = ?",
        [request_id.as_str()],
        |r| {
            Ok(AccountWithdrawalRecord {
                withdrawal_id: r.get(0)?,
                request_id: r.get(1)?,
                account_user_id: r.get(2)?,
                destination_address: r.get(3)?,
                amount_usdc_cents: r.get(4)?,
                amount_credits: r.get(5)?,
                status: r.get(6)?,
                tx_signature: r.get(7)?,
                created_at: r.get(8)?,
                completed_at: r.get(9)?,
            })
        },
    )?;

    tx.commit()?;
    Ok(record)
}

fn list_account_transactions_locked(
    conn: &rusqlite::Connection,
    account_user_id: &str,
    limit: i64,
) -> anyhow::Result<Vec<AccountLedgerEntry>> {
    let mut stmt = conn.prepare(
        "SELECT id, account_user_id, asset, amount, type, timestamp, device_id, note
         FROM account_ledger
         WHERE account_user_id = ?
         ORDER BY timestamp DESC, id DESC
         LIMIT ?",
    )?;
    let rows = stmt.query_map(params![account_user_id, limit], |r| {
        Ok(AccountLedgerEntry {
            id: r.get(0)?,
            account_user_id: r.get(1)?,
            asset: r.get(2)?,
            amount: r.get(3)?,
            type_: r.get(4)?,
            timestamp: r.get(5)?,
            device_id: r.get(6)?,
            note: r.get(7)?,
        })
    })?;
    Ok(rows.filter_map(|row| row.ok()).collect())
}

/// Called after a chat completion. Distributes:
///   - consumer SPENT (negative) — debited from the paying device, account
///     wallet, or share-key issuer/pool
///   - provider DIRECT_EARN (70% of effective cost)
///   - AVAILABILITY_EARN to all other eligible online devices (25%, pro-rata)
///   - OPS_FEE (5%) internal — plus any integer-division leftover and the
///     25% that rolls to ops when no eligible pool recipients exist
///
/// Non-negative balance invariant: if the consumer's balance at commit time
/// is below `cost`, the debit is capped at the available balance and every
/// earner's share is scaled proportionally (down to `effective_cost`). The
/// shortfall is recorded on the SPENT row's `note`. The primary defense is
/// the pre-flight balance check in the chat handler; this guard catches the
/// concurrent-request edge case.
///
/// When the consumer is a `Share` principal, the key's `consumed_credits` is
/// incremented inside the same transaction so budget enforcement stays
/// consistent with wallet accounting.
pub fn settle_request(
    pool: &DbPool,
    consumer: &ConsumerPrincipal,
    provider_device_id: Option<&str>,
    online_device_ids: &[String],
    cost: i64,
    request_id: &str,
    model: &str,
) -> anyhow::Result<()> {
    if cost <= 0 {
        return Ok(());
    }

    // Account-principal spend (API keys) takes a separate path: the consumer
    // side debits the account_wallet credit balance and stamps the api_key_id
    // for per-key usage rollups, while the provider/availability/ops earnings
    // continue to flow into device wallets exactly as for device spends.
    if let ConsumerPrincipal::Account {
        account_user_id,
        api_key_id,
    } = consumer
    {
        return settle_request_account(
            pool,
            account_user_id,
            api_key_id.as_deref(),
            provider_device_id,
            online_device_ids,
            cost,
            request_id,
            model,
        );
    }

    let paying_device_id = consumer
        .paying_device_id()
        .expect("device/share consumer must have a paying device id");

    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    // Compute the effective (actually-payable) cost. For device principals
    // this is bounded by the wallet balance; for share-keys, by the key's
    // pre-funded pool remainder. In both cases the non-negative invariant
    // holds: we never debit more than the source can cover.
    tx.execute(
        "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
        [paying_device_id],
    )?;
    // Share-key funded status (only relevant for Share principals). Keys
    // minted post-refactor (`funded=1`) have a pre-stocked pool; legacy keys
    // (`funded=0`) still debit the issuer's wallet at settle time until an
    // operator runs the retroactive-funding migration.
    let share_funded = match consumer {
        ConsumerPrincipal::Share { key_id, .. } => tx
            .query_row(
                "SELECT funded FROM share_keys WHERE key_id = ?",
                [key_id],
                |r| r.get::<_, i64>(0),
            )
            .ok(),
        _ => None,
    };
    let effective_cost = match consumer {
        ConsumerPrincipal::Device(_) => {
            let bal: i64 = tx
                .query_row(
                    "SELECT balance FROM balances WHERE device_id = ?",
                    [paying_device_id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            cost.min(bal.max(0))
        }
        ConsumerPrincipal::Share { key_id, .. } => {
            if share_funded == Some(1) {
                // New semantics: debit from the pre-funded pool.
                let remaining = sum_share_key_contributions_tx(&tx, key_id).unwrap_or(0);
                cost.min(remaining.max(0))
            } else {
                // Legacy pre-refactor key: debit directly from the issuer's
                // wallet, capped at wallet balance AND the key's remaining
                // budget (the original cap semantics).
                let bal: i64 = tx
                    .query_row(
                        "SELECT balance FROM balances WHERE device_id = ?",
                        [paying_device_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                let key_remaining: i64 = tx
                    .query_row(
                        "SELECT budget_credits - consumed_credits FROM share_keys WHERE key_id = ?",
                        [key_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                cost.min(bal.max(0)).min(key_remaining.max(0))
            }
        }
        ConsumerPrincipal::Account { .. } => unreachable!("Account is handled above"),
    };
    let shortfall = cost - effective_cost;

    // Split the effective (actually-payable) amount 70/25/5.
    let direct_earn = effective_cost * 70 / 100;
    let pool_share = effective_cost * 25 / 100;
    let ops_fee = effective_cost - direct_earn - pool_share;

    // Filter provider + paying device out of availability recipients.
    let recipients: Vec<&String> = online_device_ids
        .iter()
        .filter(|d| Some(d.as_str()) != provider_device_id && d.as_str() != paying_device_id)
        .collect();

    let per_peer = if recipients.is_empty() {
        0
    } else {
        pool_share / recipients.len() as i64
    };
    let availability_used = per_peer * recipients.len() as i64;
    // Whatever we couldn't split into whole credits folds back to ops; the
    // entire pool does so if there are no recipients.
    let pool_leftover = pool_share - availability_used;

    let note_base = match consumer {
        ConsumerPrincipal::Device(_) => format!("model={}", model),
        ConsumerPrincipal::Share { key_id, .. } => {
            format!("share_key:{} model={}", key_id, model)
        }
        ConsumerPrincipal::Account { .. } => unreachable!("Account is handled above"),
    };
    let note = if shortfall > 0 {
        format!("{} shortfall={}", note_base, shortfall)
    } else {
        note_base
    };

    // Record the SPENT ledger entry against the paying device for audit
    // attribution regardless of source (device wallet OR share-key pool). We
    // always record it (even at effective_cost==0) so the request shows up
    // in wallet history.
    tx.execute(
        "INSERT INTO ledger (device_id, type, amount, timestamp, ref_request_id, note)
         VALUES (?, 'SPENT', ?, ?, ?, ?)",
        params![paying_device_id, -effective_cost, now, request_id, &note],
    )?;
    if effective_cost > 0 {
        match consumer {
            ConsumerPrincipal::Device(_) => {
                // Device path: debit the wallet and bump total_spent.
                tx.execute(
                    "UPDATE balances SET balance = balance - ?, total_spent = total_spent + ?
                     WHERE device_id = ?",
                    params![effective_cost, effective_cost, paying_device_id],
                )?;
            }
            ConsumerPrincipal::Share { key_id, .. } => {
                // Always bump the key's consumed_credits ticker so budget
                // exhaustion tracks across both semantics.
                tx.execute(
                    "UPDATE share_keys SET consumed_credits = consumed_credits + ?
                     WHERE key_id = ?",
                    params![effective_cost, key_id],
                )?;
                if share_funded == Some(1) {
                    apply_pro_rata_share_key_spend_tx(&tx, key_id, effective_cost)?;
                    // New: pool already holds the funds; just bump
                    // total_spent on the issuer's wallet to keep cumulative
                    // accounting coherent (from the wallet-owner's
                    // perspective, a share-key spend IS their spend — they
                    // funded it at mint time).
                    tx.execute(
                        "UPDATE balances SET total_spent = total_spent + ?
                         WHERE device_id = ?",
                        params![effective_cost, paying_device_id],
                    )?;
                } else {
                    // Legacy: debit the issuer's wallet directly.
                    tx.execute(
                        "UPDATE balances SET balance = balance - ?, total_spent = total_spent + ?
                         WHERE device_id = ?",
                        params![effective_cost, effective_cost, paying_device_id],
                    )?;
                }
            }
            ConsumerPrincipal::Account { .. } => unreachable!("Account is handled above"),
        }
    }

    // Provider DIRECT_EARN
    if let Some(provider) = provider_device_id {
        if direct_earn > 0 {
            tx.execute(
                "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
                [provider],
            )?;
            tx.execute(
                "INSERT INTO ledger (device_id, type, amount, timestamp, ref_request_id, note)
                 VALUES (?, 'DIRECT_EARN', ?, ?, ?, ?)",
                params![provider, direct_earn, now, request_id, &note],
            )?;
            tx.execute(
                "UPDATE balances SET balance = balance + ?, total_earned = total_earned + ?
                 WHERE device_id = ?",
                params![direct_earn, direct_earn, provider],
            )?;
        }
    }

    // Availability earns
    if per_peer > 0 {
        for peer in &recipients {
            tx.execute(
                "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
                [peer.as_str()],
            )?;
            tx.execute(
                "INSERT INTO ledger (device_id, type, amount, timestamp, ref_request_id, note)
                 VALUES (?, 'AVAILABILITY_EARN', ?, ?, ?, ?)",
                params![peer.as_str(), per_peer, now, request_id, &note],
            )?;
            tx.execute(
                "UPDATE balances SET balance = balance + ?, total_earned = total_earned + ?
                 WHERE device_id = ?",
                params![per_peer, per_peer, peer.as_str()],
            )?;
        }
    }

    // Ops fee + pool leftover — recorded under the sentinel `__ops__` device.
    let ops_total = ops_fee + pool_leftover;
    if ops_total > 0 {
        tx.execute(
            "INSERT OR IGNORE INTO balances (device_id) VALUES ('__ops__')",
            [],
        )?;
        tx.execute(
            "INSERT INTO ledger (device_id, type, amount, timestamp, ref_request_id, note)
             VALUES ('__ops__', 'OPS_FEE', ?, ?, ?, ?)",
            params![ops_total, now, request_id, &note],
        )?;
        tx.execute(
            "UPDATE balances SET balance = balance + ?, total_earned = total_earned + ?
             WHERE device_id = '__ops__'",
            params![ops_total, ops_total],
        )?;
    }

    tx.commit()?;
    Ok(())
}

/// Settlement when a centralized 3rd-party provider served the request.
/// Pays 95% to the provider's wallet (`provider_wallets`) and 5% to the Teale
/// ops account (`__ops__` in the device ledger). No availability pool — the
/// 25% availability slice exists to reward the idle distributed fleet for
/// keeping models warm; that incentive doesn't apply to a centralized vendor.
///
/// The consumer-debit path is identical to `settle_request`: the same
/// `effective_cost` cap (consumer balance OR share-key remainder) holds the
/// non-negative invariant. If the consumer can't cover `cost`, both the
/// provider's earn and the ops fee scale down proportionally.
pub fn settle_provider_request(
    pool: &DbPool,
    consumer: &ConsumerPrincipal,
    provider_id: &str,
    cost: i64,
    request_id: &str,
    model: &str,
) -> anyhow::Result<()> {
    if cost <= 0 {
        return Ok(());
    }
    let paying_device_id = consumer.paying_device_id();

    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    if let Some(paying_device_id) = paying_device_id {
        tx.execute(
            "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
            [paying_device_id],
        )?;
    }
    let share_funded = match consumer {
        ConsumerPrincipal::Share { key_id, .. } => tx
            .query_row(
                "SELECT funded FROM share_keys WHERE key_id = ?",
                [key_id],
                |r| r.get::<_, i64>(0),
            )
            .ok(),
        _ => None,
    };
    let effective_cost = match consumer {
        ConsumerPrincipal::Device(_) => {
            let paying_device_id = paying_device_id.expect("device principal has device id");
            let bal: i64 = tx
                .query_row(
                    "SELECT balance FROM balances WHERE device_id = ?",
                    [paying_device_id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            cost.min(bal.max(0))
        }
        ConsumerPrincipal::Account {
            account_user_id, ..
        } => {
            let bal: i64 = tx
                .query_row(
                    "SELECT balance_credits FROM account_wallets WHERE account_user_id = ?",
                    [account_user_id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            cost.min(bal.max(0))
        }
        ConsumerPrincipal::Share { key_id, .. } => {
            let paying_device_id = paying_device_id.expect("share principal has issuer device id");
            if share_funded == Some(1) {
                let remaining = sum_share_key_contributions_tx(&tx, key_id).unwrap_or(0);
                cost.min(remaining.max(0))
            } else {
                let bal: i64 = tx
                    .query_row(
                        "SELECT balance FROM balances WHERE device_id = ?",
                        [paying_device_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                let key_remaining: i64 = tx
                    .query_row(
                        "SELECT budget_credits - consumed_credits FROM share_keys WHERE key_id = ?",
                        [key_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                cost.min(bal.max(0)).min(key_remaining.max(0))
            }
        }
    };
    let shortfall = cost - effective_cost;

    let provider_earn = effective_cost * 95 / 100;
    let ops_fee = effective_cost - provider_earn;

    let note_base = match consumer {
        ConsumerPrincipal::Device(_) => format!("provider={} model={}", provider_id, model),
        ConsumerPrincipal::Account {
            account_user_id, ..
        } => format!(
            "account={} provider={} model={}",
            account_user_id, provider_id, model
        ),
        ConsumerPrincipal::Share { key_id, .. } => format!(
            "share_key:{} provider={} model={}",
            key_id, provider_id, model
        ),
    };
    let note = if shortfall > 0 {
        format!("{} shortfall={}", note_base, shortfall)
    } else {
        note_base
    };

    // Consumer debit — identical bookkeeping to settle_request, just routed
    // to whichever wallet table backs the principal.
    match consumer {
        ConsumerPrincipal::Device(_) | ConsumerPrincipal::Share { .. } => {
            let paying_device_id = paying_device_id.expect("device-backed principal has device id");
            tx.execute(
                "INSERT INTO ledger (device_id, type, amount, timestamp, ref_request_id, note)
                 VALUES (?, 'SPENT', ?, ?, ?, ?)",
                params![paying_device_id, -effective_cost, now, request_id, &note],
            )?;
        }
        ConsumerPrincipal::Account {
            account_user_id,
            api_key_id,
        } => {
            tx.execute(
                "INSERT INTO account_ledger
                    (account_user_id, asset, amount, type, timestamp, device_id, note, api_key_id)
                 VALUES (?, 'credits', ?, 'INFERENCE_SPENT', ?, NULL, ?, ?)",
                params![
                    account_user_id,
                    -effective_cost,
                    now,
                    &note,
                    api_key_id.as_deref()
                ],
            )?;
        }
    }
    if effective_cost > 0 {
        match consumer {
            ConsumerPrincipal::Device(_) => {
                let paying_device_id = paying_device_id.expect("device principal has device id");
                tx.execute(
                    "UPDATE balances SET balance = balance - ?, total_spent = total_spent + ?
                     WHERE device_id = ?",
                    params![effective_cost, effective_cost, paying_device_id],
                )?;
            }
            ConsumerPrincipal::Account {
                account_user_id,
                api_key_id,
            } => {
                tx.execute(
                    "UPDATE account_wallets
                     SET balance_credits = balance_credits - ?, updated_at = ?
                     WHERE account_user_id = ?",
                    params![effective_cost, now, account_user_id],
                )?;
                if let Some(key_id) = api_key_id {
                    tx.execute(
                        "UPDATE api_keys SET usage_credits = usage_credits + ?, last_used_at = ?
                         WHERE key_id = ?",
                        params![effective_cost, now, key_id],
                    )?;
                }
            }
            ConsumerPrincipal::Share { key_id, .. } => {
                let paying_device_id =
                    paying_device_id.expect("share principal has issuer device id");
                tx.execute(
                    "UPDATE share_keys SET consumed_credits = consumed_credits + ?
                     WHERE key_id = ?",
                    params![effective_cost, key_id],
                )?;
                if share_funded == Some(1) {
                    apply_pro_rata_share_key_spend_tx(&tx, key_id, effective_cost)?;
                    tx.execute(
                        "UPDATE balances SET total_spent = total_spent + ?
                         WHERE device_id = ?",
                        params![effective_cost, paying_device_id],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE balances SET balance = balance - ?, total_spent = total_spent + ?
                         WHERE device_id = ?",
                        params![effective_cost, effective_cost, paying_device_id],
                    )?;
                }
            }
        }
    }

    // Provider earn — credited to provider_wallets + provider_ledger.
    if provider_earn > 0 {
        tx.execute(
            "INSERT OR IGNORE INTO provider_wallets (provider_id, updated_at) VALUES (?, ?)",
            params![provider_id, now],
        )?;
        tx.execute(
            "INSERT INTO provider_ledger
                (provider_id, type, amount, timestamp, ref_request_id, model_id, note)
             VALUES (?, 'PROVIDER_EARN', ?, ?, ?, ?, ?)",
            params![provider_id, provider_earn, now, request_id, model, &note],
        )?;
        tx.execute(
            "UPDATE provider_wallets
             SET balance_credits = balance_credits + ?,
                 total_earned = total_earned + ?,
                 updated_at = ?
             WHERE provider_id = ?",
            params![provider_earn, provider_earn, now, provider_id],
        )?;
    }

    // Ops fee — recorded under the sentinel `__ops__` device, same shape as
    // the distributed-path OPS_FEE so existing wallet tooling sees it.
    if ops_fee > 0 {
        tx.execute(
            "INSERT OR IGNORE INTO balances (device_id) VALUES ('__ops__')",
            [],
        )?;
        tx.execute(
            "INSERT INTO ledger (device_id, type, amount, timestamp, ref_request_id, note)
             VALUES ('__ops__', 'OPS_FEE', ?, ?, ?, ?)",
            params![ops_fee, now, request_id, &note],
        )?;
        tx.execute(
            "UPDATE balances SET balance = balance + ?, total_earned = total_earned + ?
             WHERE device_id = '__ops__'",
            params![ops_fee, ops_fee],
        )?;
    }

    tx.commit()?;
    Ok(())
}

/// Records a provider payout: debits `provider_wallets.balance_credits` and
/// writes a `PROVIDER_PAYOUT` row. v1 has no real off-ramp — this is the
/// audit marker an operator uses when they've manually settled the provider
/// out-of-band (USDC wire, invoice, etc.).
pub fn record_provider_payout(
    pool: &DbPool,
    provider_id: &str,
    amount: i64,
    destination: Option<&str>,
) -> anyhow::Result<()> {
    if amount <= 0 {
        anyhow::bail!("payout amount must be positive");
    }
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    let bal: i64 = tx
        .query_row(
            "SELECT balance_credits FROM provider_wallets WHERE provider_id = ?",
            [provider_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if amount > bal {
        anyhow::bail!(
            "payout exceeds provider balance: requested={} available={}",
            amount,
            bal
        );
    }

    let note = destination
        .map(|d| format!("dest={}", d))
        .unwrap_or_default();
    tx.execute(
        "INSERT INTO provider_ledger (provider_id, type, amount, timestamp, note)
         VALUES (?, 'PROVIDER_PAYOUT', ?, ?, ?)",
        params![provider_id, -amount, now, &note],
    )?;
    tx.execute(
        "UPDATE provider_wallets
         SET balance_credits = balance_credits - ?,
             total_paid_out = total_paid_out + ?,
             updated_at = ?
         WHERE provider_id = ?",
        params![amount, amount, now, provider_id],
    )?;
    tx.commit()?;
    Ok(())
}

/// Snapshot of a provider's wallet for the admin & public surfaces.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderWalletView {
    #[serde(rename = "providerID")]
    pub provider_id: String,
    #[serde(rename = "balanceCredits")]
    pub balance_credits: i64,
    #[serde(rename = "totalEarned")]
    pub total_earned: i64,
    #[serde(rename = "totalPaidOut")]
    pub total_paid_out: i64,
}

pub fn get_provider_wallet(
    pool: &DbPool,
    provider_id: &str,
) -> anyhow::Result<Option<ProviderWalletView>> {
    let conn = pool.lock();
    let row = conn
        .query_row(
            "SELECT balance_credits, total_earned, total_paid_out
             FROM provider_wallets WHERE provider_id = ?",
            [provider_id],
            |r| {
                Ok(ProviderWalletView {
                    provider_id: provider_id.to_string(),
                    balance_credits: r.get(0)?,
                    total_earned: r.get(1)?,
                    total_paid_out: r.get(2)?,
                })
            },
        )
        .ok();
    Ok(row)
}

/// Account-rooted spend on the distributed fleet (API key path). Debits the
/// account_wallet's `balance_credits`, writes a SPENT row to `account_ledger`
/// with the originating `api_key_id`, increments `api_keys.usage_credits`,
/// and then distributes the same 70/25/5 split into device wallets that the
/// device-rooted path uses.
///
/// A sponsored account pays with credits created here for this request, up to
/// what its daily ceiling still allows, instead of with its balance.
#[allow(clippy::too_many_arguments)]
fn settle_request_account(
    pool: &DbPool,
    account_user_id: &str,
    api_key_id: Option<&str>,
    provider_device_id: Option<&str>,
    online_device_ids: &[String],
    cost: i64,
    request_id: &str,
    model: &str,
) -> anyhow::Result<()> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    let budget = account_budget_locked(&tx, account_user_id, api_key_id, now)?;
    let effective_cost = cost.min(budget.available.max(0));
    let shortfall = cost - effective_cost;

    let direct_earn = effective_cost * 70 / 100;
    let pool_share = effective_cost * 25 / 100;
    let ops_fee = effective_cost - direct_earn - pool_share;

    let recipients: Vec<&String> = online_device_ids
        .iter()
        .filter(|d| Some(d.as_str()) != provider_device_id)
        .collect();

    let per_peer = if recipients.is_empty() {
        0
    } else {
        pool_share / recipients.len() as i64
    };
    let availability_used = per_peer * recipients.len() as i64;
    let pool_leftover = pool_share - availability_used;

    let note_base = match api_key_id {
        Some(k) => format!("api_key:{} model={}", k, model),
        None => format!("model={}", model),
    };
    let note = if shortfall > 0 {
        format!("{} shortfall={}", note_base, shortfall)
    } else {
        note_base.clone()
    };

    // Created and spent in this one transaction: the sponsored account's
    // balance is the same before and after.
    if budget.sponsored && effective_cost > 0 {
        // The grant helper floors the pool at zero. Record only the extra
        // issuance needed for this request, then debit the full grant as
        // usual. No extra balance stays in the pool for other uses.
        tx.execute(
            "UPDATE mint_pool
             SET total_minted = total_minted + (?1 - remaining), remaining = ?1
             WHERE id = 1 AND remaining < ?1",
            [effective_cost],
        )?;
        credit_account_wallet_tx(
            &tx,
            account_user_id,
            effective_cost,
            LedgerType::SponsorMint.as_str(),
            None,
            &format!("request:{}", request_id),
            now,
        )?;
    }

    // SPENT row on account_ledger. We always record (even at effective_cost==0)
    // so the request shows up in account history.
    tx.execute(
        "INSERT INTO account_ledger
            (account_user_id, asset, amount, type, timestamp, device_id, note, api_key_id)
         VALUES (?, 'credits', ?, 'SPENT', ?, NULL, ?, ?)",
        params![account_user_id, -effective_cost, now, &note, api_key_id],
    )?;

    if effective_cost > 0 {
        tx.execute(
            "UPDATE account_wallets
             SET balance_credits = balance_credits - ?, updated_at = ?
             WHERE account_user_id = ?",
            params![effective_cost, now, account_user_id],
        )?;
        if let Some(key_id) = api_key_id {
            tx.execute(
                "UPDATE api_keys SET usage_credits = usage_credits + ?, last_used_at = ?
                 WHERE key_id = ?",
                params![effective_cost, now, key_id],
            )?;
        }
    }

    // Provider DIRECT_EARN — into a device wallet.
    if let Some(provider) = provider_device_id {
        if direct_earn > 0 {
            tx.execute(
                "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
                [provider],
            )?;
            tx.execute(
                "INSERT INTO ledger (device_id, type, amount, timestamp, ref_request_id, note)
                 VALUES (?, 'DIRECT_EARN', ?, ?, ?, ?)",
                params![provider, direct_earn, now, request_id, &note],
            )?;
            tx.execute(
                "UPDATE balances SET balance = balance + ?, total_earned = total_earned + ?
                 WHERE device_id = ?",
                params![direct_earn, direct_earn, provider],
            )?;
        }
    }

    if per_peer > 0 {
        for peer in &recipients {
            tx.execute(
                "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
                [peer.as_str()],
            )?;
            tx.execute(
                "INSERT INTO ledger (device_id, type, amount, timestamp, ref_request_id, note)
                 VALUES (?, 'AVAILABILITY_EARN', ?, ?, ?, ?)",
                params![peer.as_str(), per_peer, now, request_id, &note],
            )?;
            tx.execute(
                "UPDATE balances SET balance = balance + ?, total_earned = total_earned + ?
                 WHERE device_id = ?",
                params![per_peer, per_peer, peer.as_str()],
            )?;
        }
    }

    let ops_total = ops_fee + pool_leftover;
    if ops_total > 0 {
        tx.execute(
            "INSERT OR IGNORE INTO balances (device_id) VALUES ('__ops__')",
            [],
        )?;
        tx.execute(
            "INSERT INTO ledger (device_id, type, amount, timestamp, ref_request_id, note)
             VALUES ('__ops__', 'OPS_FEE', ?, ?, ?, ?)",
            params![ops_total, now, request_id, &note],
        )?;
        tx.execute(
            "UPDATE balances SET balance = balance + ?, total_earned = total_earned + ?
             WHERE device_id = '__ops__'",
            params![ops_total, ops_total],
        )?;
    }

    tx.commit()?;
    Ok(())
}

fn load_active_availability_sessions(
    tx: &rusqlite::Transaction<'_>,
) -> anyhow::Result<Vec<ActiveAvailabilitySession>> {
    let mut stmt = tx.prepare(
        "SELECT device_id, model_id, started_at, last_accrued_at, accrued_credits
         FROM availability_sessions",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(ActiveAvailabilitySession {
            device_id: row.get(0)?,
            model_id: row.get(1)?,
            started_at: row.get(2)?,
            _last_accrued_at: row.get(3)?,
            accrued_credits: row.get(4)?,
        })
    })?;
    Ok(rows.filter_map(Result::ok).collect())
}

fn finalize_availability_session(
    tx: &rusqlite::Transaction<'_>,
    session: &ActiveAvailabilitySession,
    ended_at: i64,
) -> anyhow::Result<()> {
    if session.accrued_credits > 0 {
        let duration_secs = ended_at.saturating_sub(session.started_at).max(1);
        let note = match session.model_id.as_deref() {
            Some(model_id) => format!(
                "availability session ended // model={} // duration={}s",
                model_id, duration_secs
            ),
            None => format!("availability session ended // duration={}s", duration_secs),
        };
        tx.execute(
            "INSERT INTO ledger (device_id, type, amount, timestamp, note)
             VALUES (?, ?, ?, ?, ?)",
            params![
                session.device_id,
                LedgerType::AvailabilitySession.as_str(),
                session.accrued_credits,
                ended_at,
                note,
            ],
        )?;
    }

    tx.execute(
        "DELETE FROM availability_sessions WHERE device_id = ?",
        [session.device_id.as_str()],
    )?;
    Ok(())
}

/// Credit currently available devices immediately while keeping one active
/// availability session per device. A single ledger row is emitted only when a
/// session ends because the device disappears, becomes unavailable, or changes
/// models.
pub fn reconcile_availability_sessions(
    pool: &DbPool,
    recipients: &[DripRecipient],
) -> anyhow::Result<AvailabilityReconcileReport> {
    let mut conn = pool.lock();
    let tx = conn.transaction()?;
    let now = unix_now();
    let active_sessions = load_active_availability_sessions(&tx)?;
    let recipient_map: HashMap<&str, &DripRecipient> = recipients
        .iter()
        .map(|recipient| (recipient.device_id.as_str(), recipient))
        .collect();
    let mut report = AvailabilityReconcileReport::default();

    for session in &active_sessions {
        let still_matching = recipient_map
            .get(session.device_id.as_str())
            .is_some_and(|recipient| recipient.model_id == session.model_id);
        if !still_matching {
            finalize_availability_session(&tx, session, now)?;
            report.finalized_sessions += 1;
        }
    }

    let total_needed: i64 = recipients
        .iter()
        .map(|recipient| recipient.credits.max(0))
        .sum();
    if total_needed > 0 {
        let remaining: i64 =
            tx.query_row("SELECT remaining FROM mint_pool WHERE id = 1", [], |r| {
                r.get(0)
            })?;
        if remaining < total_needed {
            tracing::warn!(
                "mint_pool remaining ({}) < drip amount ({}), skipping",
                remaining,
                total_needed
            );
            tx.commit()?;
            return Ok(report);
        }

        tx.execute(
            "UPDATE mint_pool SET remaining = remaining - ? WHERE id = 1",
            params![total_needed],
        )?;
    }

    for recipient in recipients {
        tx.execute(
            "INSERT OR IGNORE INTO devices (device_id, first_seen, last_seen) VALUES (?, ?, ?)",
            params![recipient.device_id.as_str(), now, now],
        )?;
        tx.execute(
            "UPDATE devices SET last_seen = ? WHERE device_id = ?",
            params![now, recipient.device_id.as_str()],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
            [recipient.device_id.as_str()],
        )?;
        tx.execute(
            "UPDATE balances SET balance = balance + ?, total_earned = total_earned + ?
             WHERE device_id = ?",
            params![
                recipient.credits,
                recipient.credits,
                recipient.device_id.as_str()
            ],
        )?;
        tx.execute(
            "INSERT INTO availability_sessions
                 (device_id, model_id, started_at, last_accrued_at, accrued_credits)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(device_id) DO UPDATE SET
                 model_id = excluded.model_id,
                 last_accrued_at = excluded.last_accrued_at,
                 accrued_credits = availability_sessions.accrued_credits + excluded.accrued_credits",
            params![
                recipient.device_id.as_str(),
                recipient.model_id.as_deref(),
                now,
                now,
                recipient.credits,
            ],
        )?;
        report.credited_devices += 1;
    }

    tx.commit()?;
    Ok(report)
}

/// Spawn the drip loop.
pub fn spawn_drip_loop(pool: DbPool, snapshot: impl Fn() -> Vec<DripRecipient> + Send + 'static) {
    let pool = Arc::clone(&pool);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(DRIP_INTERVAL_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let recipients = snapshot();
            match reconcile_availability_sessions(&pool, &recipients) {
                Ok(report) => {
                    if report.credited_devices > 0 || report.finalized_sessions > 0 {
                        tracing::debug!(
                            "availability reconcile: credited {} devices, finalized {} sessions",
                            report.credited_devices,
                            report.finalized_sessions
                        );
                    }
                }
                Err(e) => tracing::warn!("drip error: {}", e),
            }
        }
    });
}

// ── Share keys ───────────────────────────────────────────────────────────────
//
// Temporary scoped bearer tokens minted by a device for community previews.
// The key is a **pre-funded pool**: at mint time we atomically debit the
// issuer's wallet by `budget_credits` and record that as the key's pool.
// Subsequent bearer spend debits the pool (not the issuer's wallet) in
// `settle_request`, and a revoke refunds the unspent remainder back to the
// issuer. This decouples share-key spending from the issuer's live wallet
// balance: once minted, the bearer has a committed allowance.

/// Mint a share key. Atomically debits the issuer's wallet by the key's
/// budget and records the key row with `funded=1`. Fails if the issuer can't
/// cover the budget (non-negative-wallet invariant).
pub fn mint_share_key(
    pool: &DbPool,
    issuer_device_id: &str,
    label: Option<&str>,
    expires_in_seconds: i64,
    budget_credits: i64,
) -> anyhow::Result<ShareKeyMinted> {
    if !(SHARE_KEY_MIN_EXPIRES_IN..=SHARE_KEY_MAX_EXPIRES_IN).contains(&expires_in_seconds) {
        anyhow::bail!(
            "expiresInSeconds must be between {} and {}",
            SHARE_KEY_MIN_EXPIRES_IN,
            SHARE_KEY_MAX_EXPIRES_IN
        );
    }
    if !(SHARE_KEY_MIN_BUDGET..=SHARE_KEY_MAX_BUDGET).contains(&budget_credits) {
        anyhow::bail!(
            "budgetCredits must be between {} and {}",
            SHARE_KEY_MIN_BUDGET,
            SHARE_KEY_MAX_BUDGET
        );
    }
    let normalized_label = label.map(|s| s.trim()).filter(|s| !s.is_empty());
    if let Some(l) = normalized_label {
        if l.chars().count() > SHARE_KEY_MAX_LABEL_LEN {
            anyhow::bail!("label must be ≤ {} chars", SHARE_KEY_MAX_LABEL_LEN);
        }
    }

    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    let active: i64 = tx.query_row(
        "SELECT COUNT(*) FROM share_keys
         WHERE issuer_device_id = ? AND revoked_at IS NULL AND expires_at > ?",
        params![issuer_device_id, now],
        |r| r.get(0),
    )?;
    if active >= SHARE_KEY_MAX_ACTIVE_PER_ISSUER {
        anyhow::bail!(
            "too many active share keys ({} max)",
            SHARE_KEY_MAX_ACTIVE_PER_ISSUER
        );
    }

    // Ensure the issuer has a balance row before we read, then check it can
    // cover the budget. The invariant is hard: wallets must never go negative.
    tx.execute(
        "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
        [issuer_device_id],
    )?;
    let issuer_balance: i64 = tx.query_row(
        "SELECT balance FROM balances WHERE device_id = ?",
        [issuer_device_id],
        |r| r.get(0),
    )?;
    if issuer_balance < budget_credits {
        anyhow::bail!(
            "insufficient wallet balance: have {}, need {}",
            issuer_balance,
            budget_credits
        );
    }

    let key_id = uuid::Uuid::new_v4().simple().to_string();
    let funding_id = new_share_key_funding_id();
    let token = format!("tok_share_{}", uuid::Uuid::new_v4().simple());
    let expires_at = now + expires_in_seconds;

    tx.execute(
        "INSERT INTO share_keys
         (key_id, token, issuer_device_id, label, expires_at, budget_credits,
          consumed_credits, created_at, revoked_at, funded, funding_id, refunds_settled_at)
         VALUES (?, ?, ?, ?, ?, ?, 0, ?, NULL, 1, ?, NULL)",
        params![
            &key_id,
            &token,
            issuer_device_id,
            normalized_label,
            expires_at,
            budget_credits,
            now,
            &funding_id,
        ],
    )?;
    // Debit issuer: balance drops but total_spent does NOT — the funds are
    // transferred to the share-key pool, not spent. They come back on revoke.
    tx.execute(
        "UPDATE balances SET balance = balance - ? WHERE device_id = ?",
        params![budget_credits, issuer_device_id],
    )?;
    tx.execute(
        "INSERT INTO ledger (device_id, type, amount, timestamp, note)
         VALUES (?, ?, ?, ?, ?)",
        params![
            issuer_device_id,
            LedgerType::ShareKeyFund.as_str(),
            -budget_credits,
            now,
            format!("share_key:{} funded", key_id),
        ],
    )?;
    insert_share_key_contribution_tx(
        &tx,
        &key_id,
        issuer_device_id,
        budget_credits,
        budget_credits,
        now,
        None,
        None,
    )?;
    tx.commit()?;

    Ok(ShareKeyMinted {
        key_id,
        funding_id,
        token,
        label: normalized_label.map(|s| s.to_string()),
        budget_credits,
        expires_at,
        created_at: now,
    })
}

/// Resolve a bearer against the share-keys table. Returns:
/// - `Ok(Some(resolved))` for a valid, live, un-exhausted key
/// - `Ok(None)` if the token isn't a share key (caller should fall through)
/// - `Err(rejection)` if the token IS a share key but should be rejected
pub fn resolve_share_key(
    pool: &DbPool,
    token: &str,
) -> Result<Option<ResolvedShareKey>, ShareKeyRejection> {
    let conn = pool.lock();
    let row: Option<(String, String, i64, i64, i64, Option<i64>)> = conn
        .query_row(
            "SELECT key_id, issuer_device_id, expires_at, budget_credits,
                    consumed_credits, revoked_at
             FROM share_keys WHERE token = ?",
            [token],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .ok();
    drop(conn);

    let (key_id, issuer_device_id, expires_at, budget_credits, consumed_credits, revoked_at) =
        match row {
            Some(r) => r,
            None => return Ok(None),
        };

    if revoked_at.is_some() {
        return Err(ShareKeyRejection::Revoked);
    }
    if expires_at <= unix_now() {
        return Err(ShareKeyRejection::Expired);
    }
    if consumed_credits >= budget_credits {
        return Err(ShareKeyRejection::Exhausted);
    }
    Ok(Some(ResolvedShareKey {
        key_id,
        issuer_device_id,
        budget_credits,
        consumed_credits,
        expires_at,
    }))
}

/// List keys owned by `issuer_device_id`, newest first. Excludes the raw token.
pub fn list_share_keys(pool: &DbPool, issuer_device_id: &str) -> Vec<ShareKeyPublic> {
    let conn = pool.lock();
    let mut stmt = match conn.prepare(
        "SELECT sk.key_id, sk.funding_id, sk.label, sk.budget_credits, sk.consumed_credits,
                COALESCE(
                    CASE
                        WHEN sk.funded = 1 THEN (
                            SELECT SUM(skc.remaining_credits)
                            FROM share_key_contributions skc
                            WHERE skc.key_id = sk.key_id
                        )
                        ELSE sk.budget_credits - sk.consumed_credits
                    END,
                    0
                ) AS remaining_credits,
                sk.expires_at, sk.created_at, sk.revoked_at
         FROM share_keys sk WHERE sk.issuer_device_id = ?
         ORDER BY created_at DESC",
    ) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    stmt.query_map([issuer_device_id], |r| {
        Ok(ShareKeyPublic {
            key_id: r.get(0)?,
            funding_id: r.get(1)?,
            label: r.get(2)?,
            budget_credits: r.get(3)?,
            consumed_credits: r.get(4)?,
            remaining_credits: r.get(5)?,
            expires_at: r.get(6)?,
            created_at: r.get(7)?,
            revoked_at: r.get(8)?,
        })
    })
    .ok()
    .map(|iter| iter.filter_map(|r| r.ok()).collect())
    .unwrap_or_default()
}

/// Soft-revoke a key and refund each funder's unspent contribution back to
/// that funder atomically. Returns `true` if a row was updated (key belongs to
/// issuer, not already revoked), `false` if no matching row was found.
pub fn revoke_share_key(
    pool: &DbPool,
    issuer_device_id: &str,
    key_id: &str,
) -> anyhow::Result<bool> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    // Look up the key's state under the transaction lock so the refund
    // amount doesn't race with concurrent settlements. Only revoke-and-refund
    // if the key is still live, owned by this issuer, and funded (old
    // un-funded keys were not paid for so have nothing to refund).
    let row: Option<(i64, i64, i64, Option<i64>)> = tx
        .query_row(
            "SELECT budget_credits, consumed_credits, funded, refunds_settled_at
             FROM share_keys
             WHERE key_id = ? AND issuer_device_id = ? AND revoked_at IS NULL",
            params![key_id, issuer_device_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok();
    let (budget, consumed, funded, refunds_settled_at) = match row {
        Some(v) => v,
        None => {
            tx.rollback()?;
            return Ok(false);
        }
    };

    tx.execute(
        "UPDATE share_keys SET revoked_at = ? WHERE key_id = ?",
        params![now, key_id],
    )?;

    let refund = (budget - consumed).max(0);
    if funded == 1 && refunds_settled_at.is_none() {
        let _ = refund;
        let _ = refund_share_key_contributions_tx(&tx, key_id, now, "revoked")?;
        tx.execute(
            "UPDATE share_keys SET refunds_settled_at = ? WHERE key_id = ?",
            params![now, key_id],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

/// Outcome of the startup retroactive-funding pass for pre-refactor share
/// keys. Surfaced to the caller mainly for logging.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ShareKeyMigrationReport {
    pub funded_fully: usize,
    pub funded_partially: usize,
    pub skipped_revoked: usize,
    pub total_debited_credits: i64,
    pub total_shrunk_credits: i64,
}

/// One-shot migration: retroactively pre-fund share-key pools that existed
/// before the pre-funded-pool refactor. For each row with `funded=0`:
///
/// - **Revoked/expired keys** are marked funded without debiting (their
///   budget is moot; they can no longer be spent).
/// - **Live keys** get `(budget - consumed)` debited from the issuer. If the
///   issuer's wallet can't cover the full remainder, the key's budget is
///   shrunk to `consumed + issuer_balance` and only the affordable portion
///   is debited — preserving the non-negative-wallet invariant.
///
/// Idempotent: rows are marked `funded=1` after processing, so re-runs are
/// cheap no-ops.
pub fn migrate_unfunded_share_keys(pool: &DbPool) -> anyhow::Result<ShareKeyMigrationReport> {
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;

    let rows: Vec<ShareKeyMigrationRow> = {
        let mut stmt = tx.prepare(
            "SELECT key_id, issuer_device_id, budget_credits, consumed_credits,
                    expires_at, revoked_at, funding_id
             FROM share_keys WHERE funded = 0",
        )?;
        let collected: Vec<_> = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        collected
    };

    let mut report = ShareKeyMigrationReport::default();
    for (key_id, issuer, budget, consumed, expires_at, revoked_at, funding_id) in rows {
        ensure_share_key_funding_id_tx(&tx, &key_id, funding_id)?;
        let is_dead = revoked_at.is_some() || expires_at <= now;
        if is_dead {
            tx.execute(
                "UPDATE share_keys SET funded = 1, refunds_settled_at = ? WHERE key_id = ?",
                params![revoked_at.unwrap_or(now), &key_id],
            )?;
            insert_share_key_contribution_tx(
                &tx,
                &key_id,
                &issuer,
                budget.max(1),
                0,
                revoked_at.unwrap_or(expires_at),
                Some(revoked_at.unwrap_or(now)),
                Some(if revoked_at.is_some() {
                    "legacy_revoked"
                } else {
                    "legacy_expired"
                }),
            )?;
            report.skipped_revoked += 1;
            continue;
        }

        let owed = (budget - consumed).max(0);
        if owed == 0 {
            tx.execute(
                "UPDATE share_keys SET funded = 1 WHERE key_id = ?",
                [&key_id],
            )?;
            insert_share_key_contribution_tx(
                &tx,
                &key_id,
                &issuer,
                budget.max(1),
                0,
                now,
                None,
                None,
            )?;
            report.funded_fully += 1;
            continue;
        }

        tx.execute(
            "INSERT OR IGNORE INTO balances (device_id) VALUES (?)",
            [&issuer],
        )?;
        let issuer_balance: i64 = tx.query_row(
            "SELECT balance FROM balances WHERE device_id = ?",
            [&issuer],
            |r| r.get(0),
        )?;

        let debit = owed.min(issuer_balance.max(0));
        let new_budget = consumed + debit;

        if debit > 0 {
            tx.execute(
                "UPDATE balances SET balance = balance - ? WHERE device_id = ?",
                params![debit, issuer],
            )?;
            tx.execute(
                "INSERT INTO ledger (device_id, type, amount, timestamp, note)
                 VALUES (?, ?, ?, ?, ?)",
                params![
                    issuer,
                    LedgerType::ShareKeyFund.as_str(),
                    -debit,
                    now,
                    format!("share_key:{} retroactive funding", key_id),
                ],
            )?;
        }
        // If we couldn't cover the full owed amount, shrink the key's budget
        // so that `budget - consumed == debit`. This keeps the pool balance
        // exactly equal to what we successfully pre-funded.
        if new_budget < budget {
            tx.execute(
                "UPDATE share_keys SET budget_credits = ?, funded = 1 WHERE key_id = ?",
                params![new_budget, key_id],
            )?;
            report.funded_partially += 1;
            report.total_shrunk_credits += budget - new_budget;
            insert_share_key_contribution_tx(
                &tx,
                &key_id,
                &issuer,
                debit.max(1),
                debit,
                now,
                None,
                None,
            )?;
        } else {
            tx.execute(
                "UPDATE share_keys SET funded = 1 WHERE key_id = ?",
                [&key_id],
            )?;
            report.funded_fully += 1;
            insert_share_key_contribution_tx(
                &tx,
                &key_id,
                &issuer,
                debit.max(1),
                debit,
                now,
                None,
                None,
            )?;
        }
        report.total_debited_credits += debit;
    }

    tx.commit()?;
    Ok(report)
}

/// Columns pulled from the `share_keys` row during a public preview:
/// `(label, budget_credits, consumed_credits, expires_at, issuer_device_id, revoked_at)`.
type PreviewRow = (Option<String>, i64, i64, i64, String, Option<i64>);

/// Public preview — no auth required. Looks up a key by token and exposes
/// only the fields needed to render the `/try/:token` landing page.
pub fn preview_share_key(pool: &DbPool, token: &str) -> Option<ShareKeyPreview> {
    let conn = pool.lock();
    let row: Option<PreviewRow> = conn
        .query_row(
            "SELECT sk.label, sk.budget_credits, sk.consumed_credits, sk.expires_at,
                    sk.issuer_device_id, sk.revoked_at
             FROM share_keys sk WHERE sk.token = ?",
            [token],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .ok();
    let (label, budget_credits, consumed_credits, expires_at, issuer_device_id, revoked_at) = row?;
    // Hide revoked keys from the public preview — they look like 404s.
    if revoked_at.is_some() {
        return None;
    }
    let issuer_display_name: Option<String> = conn
        .query_row(
            "SELECT username FROM devices WHERE device_id = ?",
            [&issuer_device_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten();
    Some(ShareKeyPreview {
        label,
        budget_credits,
        consumed_credits,
        expires_at,
        issuer_display_name,
    })
}

pub fn preview_share_key_funding(
    pool: &DbPool,
    funding_id: &str,
) -> Option<ShareKeyFundingPreview> {
    let conn = pool.lock();
    let now = unix_now();
    let row: Option<ShareKeyFundingPreviewRow> = conn
        .query_row(
            "SELECT sk.label, sk.budget_credits, sk.consumed_credits, sk.expires_at,
                    sk.issuer_device_id, sk.revoked_at, sk.funded
             FROM share_keys sk
             WHERE sk.funding_id = ?",
            [funding_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .ok();
    let (label, budget_credits, consumed_credits, expires_at, issuer_device_id, revoked_at, funded) =
        row?;
    if revoked_at.is_some() || expires_at <= now || funded != 1 {
        return None;
    }
    let issuer_display_name: Option<String> = conn
        .query_row(
            "SELECT username FROM devices WHERE device_id = ?",
            [&issuer_device_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten();
    let remaining_credits: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(remaining_credits), 0)
             FROM share_key_contributions WHERE key_id = (
                 SELECT key_id FROM share_keys WHERE funding_id = ?
             )",
            [funding_id],
            |r| r.get(0),
        )
        .unwrap_or((budget_credits - consumed_credits).max(0));
    Some(ShareKeyFundingPreview {
        funding_id: funding_id.to_string(),
        label,
        issuer_display_name,
        budget_credits,
        consumed_credits,
        remaining_credits,
        expires_at,
    })
}

// ── Account email codes ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct AccountEmailCodeRequest {
    pub email: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountEmailCodeVerification {
    #[serde(rename = "accountUserID")]
    pub account_user_id: String,
    pub email: String,
}

pub fn normalize_account_email(value: &str) -> Option<String> {
    let trimmed = value.trim().to_lowercase();
    (trimmed.contains('@') && trimmed.contains('.') && trimmed.len() <= 320).then_some(trimmed)
}

pub fn account_user_id_for_email(email: &str) -> String {
    format!("email:{}", email)
}

pub fn create_account_email_code(
    pool: &DbPool,
    email: &str,
    code: &str,
) -> anyhow::Result<AccountEmailCodeRequest> {
    let email =
        normalize_account_email(email).ok_or_else(|| anyhow::anyhow!("valid email is required"))?;
    let code_hash = hash_account_email_code(&email, code);
    let conn = pool.lock();
    let now = unix_now();
    let recent: Option<i64> = conn
        .query_row(
            "SELECT created_at FROM account_email_codes
             WHERE email = ? AND consumed_at IS NULL
             ORDER BY created_at DESC LIMIT 1",
            [&email],
            |r| r.get(0),
        )
        .ok();
    if let Some(created_at) = recent {
        if now - created_at < EMAIL_CODE_RESEND_WINDOW_SECONDS {
            anyhow::bail!("wait before requesting another code");
        }
    }
    let expires_at = now + EMAIL_CODE_TTL_SECONDS;
    conn.execute(
        "INSERT INTO account_email_codes
            (id, email, code_hash, created_at, expires_at, attempts, consumed_at)
         VALUES (?, ?, ?, ?, ?, 0, NULL)",
        params![
            uuid::Uuid::new_v4().simple().to_string(),
            email.as_str(),
            code_hash,
            now,
            expires_at,
        ],
    )?;
    Ok(AccountEmailCodeRequest { email, expires_at })
}

pub fn verify_account_email_code(
    pool: &DbPool,
    email: &str,
    code: &str,
) -> anyhow::Result<AccountEmailCodeVerification> {
    let email =
        normalize_account_email(email).ok_or_else(|| anyhow::anyhow!("valid email is required"))?;
    let normalized_code = code.trim();
    if normalized_code.len() != 6 || !normalized_code.chars().all(|c| c.is_ascii_digit()) {
        anyhow::bail!("code must be 6 digits");
    }
    let expected_hash = hash_account_email_code(&email, normalized_code);
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;
    let row: Option<(String, String, i64, i64)> = tx
        .query_row(
            "SELECT id, code_hash, expires_at, attempts FROM account_email_codes
             WHERE email = ? AND consumed_at IS NULL
             ORDER BY created_at DESC LIMIT 1",
            [&email],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok();
    let Some((id, code_hash, expires_at, attempts)) = row else {
        anyhow::bail!("code not found or already used");
    };
    if expires_at < now {
        anyhow::bail!("code expired");
    }
    if attempts >= EMAIL_CODE_MAX_ATTEMPTS {
        anyhow::bail!("too many code attempts");
    }
    if code_hash != expected_hash {
        tx.execute(
            "UPDATE account_email_codes SET attempts = attempts + 1 WHERE id = ?",
            [&id],
        )?;
        tx.commit()?;
        anyhow::bail!("invalid code");
    }
    tx.execute(
        "UPDATE account_email_codes SET consumed_at = ?, attempts = attempts + 1 WHERE id = ?",
        params![now, id],
    )?;
    tx.commit()?;
    Ok(AccountEmailCodeVerification {
        account_user_id: account_user_id_for_email(&email),
        email,
    })
}

fn hash_account_email_code(email: &str, code: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(email.as_bytes());
    hasher.update(b":");
    hasher.update(code.as_bytes());
    hex::encode(hasher.finalize())
}

// ── Account sessions (passwordless gateway auth) ────────────────────────────

/// Session lifetime: 30 days, sliding (resolution past the half-life extends
/// it back out to a full TTL).
pub const ACCOUNT_SESSION_TTL_SECONDS: i64 = 30 * 24 * 60 * 60;

/// A resolved (valid) account session.
#[derive(Debug, Clone)]
pub struct AccountSession {
    pub session_id: String,
    pub account_user_id: String,
    pub expires_at: i64,
}

/// A freshly issued session, including the only copy of the plaintext token.
#[derive(Debug, Clone)]
pub struct AccountSessionIssued {
    pub session_id: String,
    pub token: String,
    pub account_user_id: String,
    pub expires_at: i64,
}

/// Generate a new opaque session token (`tsess_` + 256 bits of randomness).
/// Only its SHA-256 hash is ever stored.
pub fn generate_account_session_token() -> String {
    format!(
        "tsess_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn hash_account_session_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"account-session:");
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

/// Resolve the account id a login should bind to. Users who previously
/// linked with a Supabase UUID keep that id (wallets, balances, and devices
/// follow the email); net-new emails get a deterministic `email:{addr}` id.
pub fn account_user_id_for_login(pool: &DbPool, email: &str) -> anyhow::Result<String> {
    let email =
        normalize_account_email(email).ok_or_else(|| anyhow::anyhow!("valid email is required"))?;
    let conn = pool.lock();
    let existing: Option<String> = conn
        .query_row(
            "SELECT account_user_id FROM account_wallets WHERE LOWER(email) = ?",
            [&email],
            |r| r.get(0),
        )
        .ok();
    if let Some(id) = existing {
        return Ok(id);
    }
    let account_user_id = account_user_id_for_email(&email);
    let now = unix_now();
    conn.execute(
        "INSERT INTO account_wallets
            (account_user_id, display_name, phone, email, github_username,
             balance_credits, usdc_cents, created_at, updated_at)
         VALUES (?, NULL, NULL, ?, NULL, 0, 0, ?, ?)
         ON CONFLICT(account_user_id) DO NOTHING",
        params![account_user_id, email, now, now],
    )?;
    Ok(account_user_id)
}

/// Mint a session for an account. Returns the plaintext token once; only the
/// hash is persisted.
pub fn create_account_session(
    pool: &DbPool,
    account_user_id: &str,
    device_id: Option<&str>,
    device_name: Option<&str>,
) -> anyhow::Result<AccountSessionIssued> {
    let token = generate_account_session_token();
    let token_hash = hash_account_session_token(&token);
    let session_id = uuid::Uuid::new_v4().simple().to_string();
    let conn = pool.lock();
    let now = unix_now();
    let expires_at = now + ACCOUNT_SESSION_TTL_SECONDS;
    conn.execute(
        "INSERT INTO account_sessions
            (id, account_user_id, token_hash, created_at, expires_at,
             last_seen_at, device_id, device_name, revoked_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL)",
        params![
            session_id,
            account_user_id,
            token_hash,
            now,
            expires_at,
            now,
            device_id,
            device_name,
        ],
    )?;
    Ok(AccountSessionIssued {
        session_id,
        token,
        account_user_id: account_user_id.to_string(),
        expires_at,
    })
}

/// Resolve a session token to a live session. Expired or revoked tokens miss.
/// Sliding renewal: past the half-life, the expiry is extended to a fresh TTL.
pub fn resolve_account_session(pool: &DbPool, token: &str) -> Option<AccountSession> {
    if !token.starts_with("tsess_") {
        return None;
    }
    let token_hash = hash_account_session_token(token);
    let conn = pool.lock();
    let now = unix_now();
    let row: Option<(String, String, i64)> = conn
        .query_row(
            "SELECT id, account_user_id, expires_at FROM account_sessions
             WHERE token_hash = ? AND revoked_at IS NULL",
            [token_hash.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    let (session_id, account_user_id, mut expires_at) = row?;
    if expires_at < now {
        return None;
    }
    if now > expires_at - ACCOUNT_SESSION_TTL_SECONDS / 2 {
        expires_at = now + ACCOUNT_SESSION_TTL_SECONDS;
        let _ = conn.execute(
            "UPDATE account_sessions SET expires_at = ?, last_seen_at = ? WHERE id = ?",
            params![expires_at, now, session_id],
        );
    } else {
        let _ = conn.execute(
            "UPDATE account_sessions SET last_seen_at = ? WHERE id = ?",
            params![now, session_id],
        );
    }
    Some(AccountSession {
        session_id,
        account_user_id,
        expires_at,
    })
}

/// Revoke a session by its plaintext token (logout). Returns true if a live
/// session was revoked.
pub fn revoke_account_session(pool: &DbPool, token: &str) -> bool {
    let token_hash = hash_account_session_token(token);
    let conn = pool.lock();
    let now = unix_now();
    conn.execute(
        "UPDATE account_sessions SET revoked_at = ? WHERE token_hash = ? AND revoked_at IS NULL",
        params![now, token_hash],
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

/// The email address attached to an account wallet, if any.
pub fn account_email_for_user(pool: &DbPool, account_user_id: &str) -> Option<String> {
    let conn = pool.lock();
    conn.query_row(
        "SELECT email FROM account_wallets WHERE account_user_id = ?",
        [account_user_id],
        |r| r.get(0),
    )
    .ok()
    .flatten()
}

/// Create an email login code row that also carries a single-use magic-link
/// token. Both the code and the link token are SHA-256 hashed at rest.
pub fn create_account_email_login_code(
    pool: &DbPool,
    email: &str,
    code: &str,
    link_token: &str,
) -> anyhow::Result<AccountEmailCodeRequest> {
    let email =
        normalize_account_email(email).ok_or_else(|| anyhow::anyhow!("valid email is required"))?;
    let code_hash = hash_account_email_code(&email, code);
    let link_token_hash = hash_account_session_token(link_token);
    let conn = pool.lock();
    let now = unix_now();
    let recent: Option<i64> = conn
        .query_row(
            "SELECT created_at FROM account_email_codes
             WHERE email = ? AND consumed_at IS NULL
             ORDER BY created_at DESC LIMIT 1",
            [&email],
            |r| r.get(0),
        )
        .ok();
    if let Some(created_at) = recent {
        if now - created_at < EMAIL_CODE_RESEND_WINDOW_SECONDS {
            anyhow::bail!("wait before requesting another code");
        }
    }
    let expires_at = now + EMAIL_CODE_TTL_SECONDS;
    conn.execute(
        "INSERT INTO account_email_codes
            (id, email, code_hash, created_at, expires_at, attempts, consumed_at, link_token_hash)
         VALUES (?, ?, ?, ?, ?, 0, NULL, ?)",
        params![
            uuid::Uuid::new_v4().simple().to_string(),
            email.as_str(),
            code_hash,
            now,
            expires_at,
            link_token_hash,
        ],
    )?;
    Ok(AccountEmailCodeRequest { email, expires_at })
}

/// Verify a magic-link token (single-use, same TTL as the code it rode in
/// with). Consumes the underlying code row on success.
pub fn verify_account_email_link_token(
    pool: &DbPool,
    link_token: &str,
) -> anyhow::Result<AccountEmailCodeVerification> {
    let link_token_hash = hash_account_session_token(link_token);
    let mut conn = pool.lock();
    let now = unix_now();
    let tx = conn.transaction()?;
    let row: Option<(String, String, i64)> = tx
        .query_row(
            "SELECT id, email, expires_at FROM account_email_codes
             WHERE link_token_hash = ? AND consumed_at IS NULL
             ORDER BY created_at DESC LIMIT 1",
            [link_token_hash.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    let Some((id, email, expires_at)) = row else {
        anyhow::bail!("link not found or already used");
    };
    if expires_at < now {
        anyhow::bail!("link expired");
    }
    tx.execute(
        "UPDATE account_email_codes SET consumed_at = ? WHERE id = ?",
        params![now, id],
    )?;
    tx.commit()?;
    Ok(AccountEmailCodeVerification {
        account_user_id: account_user_id_for_email(&email),
        email,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_in_memory;

    #[test]
    fn account_session_lifecycle() {
        let pool = open_in_memory().unwrap();
        let account = account_user_id_for_login(&pool, "Pilot@Example.com").unwrap();
        assert_eq!(account, "email:pilot@example.com");

        let issued = create_account_session(&pool, &account, Some("dev1"), Some("My Mac")).unwrap();
        assert!(issued.token.starts_with("tsess_"));
        let resolved = resolve_account_session(&pool, &issued.token).unwrap();
        assert_eq!(resolved.account_user_id, account);
        assert_eq!(resolved.session_id, issued.session_id);

        // Tokens are hashed at rest: the plaintext appears nowhere.
        let conn = pool.lock();
        let stored: String = conn
            .query_row("SELECT token_hash FROM account_sessions LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        drop(conn);
        assert_ne!(stored, issued.token);
        assert_eq!(stored.len(), 64);

        // Wrong and prefix-less tokens miss.
        assert!(resolve_account_session(&pool, "tsess_wrong").is_none());
        assert!(resolve_account_session(&pool, "not-a-session").is_none());

        // Revoke kills the session.
        assert!(revoke_account_session(&pool, &issued.token));
        assert!(resolve_account_session(&pool, &issued.token).is_none());
        assert!(!revoke_account_session(&pool, &issued.token));
    }

    #[test]
    fn login_binds_existing_wallet_by_email() {
        let pool = open_in_memory().unwrap();
        // A user who previously linked with a Supabase UUID keeps that id.
        link_device_to_account(
            &pool,
            "dev-supabase",
            "4f0c3d1e-uuid-style-id",
            &AccountLinkMetadata {
                device_name: None,
                platform: None,
                display_name: None,
                phone: None,
                email: Some("pilot@example.com".to_string()),
                github_username: None,
            },
        )
        .unwrap();
        let account = account_user_id_for_login(&pool, "PILOT@example.com").unwrap();
        assert_eq!(account, "4f0c3d1e-uuid-style-id");
    }

    #[test]
    fn email_login_code_and_link_token() {
        let pool = open_in_memory().unwrap();
        let created =
            create_account_email_login_code(&pool, "pilot@example.com", "123456", "linktok1")
                .unwrap();
        assert_eq!(created.email, "pilot@example.com");

        // Code path works and consumes the row.
        let verified = verify_account_email_code(&pool, "pilot@example.com", "123456").unwrap();
        assert_eq!(verified.email, "pilot@example.com");
        assert!(verify_account_email_code(&pool, "pilot@example.com", "123456").is_err());

        // A consumed row's link token no longer verifies.
        assert!(verify_account_email_link_token(&pool, "linktok1").is_err());

        // Fresh row: link path verifies and is single-use.
        create_account_email_login_code(&pool, "pilot@example.com", "654321", "linktok2").unwrap();
        let verified = verify_account_email_link_token(&pool, "linktok2").unwrap();
        assert_eq!(verified.email, "pilot@example.com");
        assert!(verify_account_email_link_token(&pool, "linktok2").is_err());
    }

    #[test]
    fn session_expiry_is_enforced() {
        let pool = open_in_memory().unwrap();
        let account = account_user_id_for_login(&pool, "old@example.com").unwrap();
        let issued = create_account_session(&pool, &account, None, None).unwrap();
        // Force the session into the past.
        let conn = pool.lock();
        conn.execute(
            "UPDATE account_sessions SET expires_at = 1 WHERE id = ?",
            [&issued.session_id],
        )
        .unwrap();
        drop(conn);
        assert!(resolve_account_session(&pool, &issued.token).is_none());
    }

    #[test]
    fn welcome_bonus_and_balance() {
        let pool = open_in_memory().unwrap();
        let dev = "abc123";
        assert!(upsert_device(&pool, dev).unwrap());
        let bal = record_bonus(&pool, dev, WELCOME_BONUS_CREDITS).unwrap();
        assert_eq!(bal, WELCOME_BONUS_CREDITS);
        let snap = get_balance(&pool, dev);
        assert_eq!(snap.balance_credits, WELCOME_BONUS_CREDITS);
        assert_eq!(snap.total_earned_credits, WELCOME_BONUS_CREDITS);
    }

    #[test]
    fn settlement_splits_correctly() {
        let pool = open_in_memory().unwrap();
        let consumer = "consumer";
        let provider = "provider";
        let peer1 = "peer1";
        let peer2 = "peer2";
        for d in &[consumer, provider, peer1, peer2] {
            upsert_device(&pool, d).unwrap();
        }
        record_bonus(&pool, consumer, 10_000).unwrap();

        let online = vec![provider.to_string(), peer1.to_string(), peer2.to_string()];
        settle_request(
            &pool,
            &ConsumerPrincipal::Device(consumer.to_string()),
            Some(provider),
            &online,
            100,
            "req1",
            "gemma",
        )
        .unwrap();

        // cost=100: direct=70, pool=25, ops=5. Pool 25 split 2 ways = 12 each,
        // leftover=1 folds back to ops → ops=5+1=6.
        assert_eq!(get_balance(&pool, consumer).balance_credits, 10_000 - 100);
        assert_eq!(get_balance(&pool, provider).balance_credits, 70);
        assert_eq!(get_balance(&pool, peer1).balance_credits, 12);
        assert_eq!(get_balance(&pool, peer2).balance_credits, 12);
        assert_eq!(get_balance(&pool, "__ops__").balance_credits, 6);
    }

    #[test]
    fn settlement_rolls_pool_to_ops_when_no_peers() {
        // Only consumer + provider online → pool has no recipients; the
        // 25% rolls into ops along with the 5% fee.
        let pool = open_in_memory().unwrap();
        let consumer = "c";
        let provider = "p";
        for d in &[consumer, provider] {
            upsert_device(&pool, d).unwrap();
        }
        record_bonus(&pool, consumer, 10_000).unwrap();

        settle_request(
            &pool,
            &ConsumerPrincipal::Device(consumer.to_string()),
            Some(provider),
            &[provider.to_string()],
            100,
            "req-empty",
            "gemma",
        )
        .unwrap();

        assert_eq!(get_balance(&pool, consumer).balance_credits, 10_000 - 100);
        assert_eq!(get_balance(&pool, provider).balance_credits, 70);
        // ops = 5% fee + 25% unclaimed pool = 30
        assert_eq!(get_balance(&pool, "__ops__").balance_credits, 30);
    }

    #[test]
    fn settlement_matches_catalog_for_kimi() {
        // Regression tying cost_credits to the models.yaml pricing: 1M
        // completion tokens at $1/M = 1,000,000 credits; with a 70/25/5
        // split and 2 peers, provider earns 700,000 and each peer 125,000.
        let pool = open_in_memory().unwrap();
        for d in &["consumer", "provider", "peer1", "peer2"] {
            upsert_device(&pool, d).unwrap();
        }
        // Seed the consumer so they can actually afford the spend.
        record_bonus(&pool, "consumer", 2_000_000).unwrap();

        // $0.50/M prompt, $1.00/M completion — Kimi K2.6 rates.
        let kimi_prompt = 0.00000050_f64;
        let kimi_completion = 0.00000100_f64;
        let cost = cost_credits(0, 1_000_000, kimi_prompt, kimi_completion);
        assert_eq!(cost, 1_000_000);

        settle_request(
            &pool,
            &ConsumerPrincipal::Device("consumer".into()),
            Some("provider"),
            &["provider".into(), "peer1".into(), "peer2".into()],
            cost,
            "kimi-req",
            "kimi-k2.6",
        )
        .unwrap();

        assert_eq!(get_balance(&pool, "provider").balance_credits, 700_000);
        assert_eq!(get_balance(&pool, "peer1").balance_credits, 125_000);
        assert_eq!(get_balance(&pool, "peer2").balance_credits, 125_000);
        assert_eq!(get_balance(&pool, "__ops__").balance_credits, 50_000);
    }

    #[test]
    fn settlement_caps_at_consumer_balance_on_shortfall() {
        // Concurrent-request edge case: consumer has 40 credits but cost is
        // 100. Non-negative rule forces effective_cost = 40. All earners
        // scale down to the 70/25/5 split of 40 (= 28/10/2), keeping the
        // ledger balanced; the 60-credit shortfall is noted on the SPENT
        // row for audit.
        let pool = open_in_memory().unwrap();
        for d in &["consumer", "provider", "peer"] {
            upsert_device(&pool, d).unwrap();
        }
        record_bonus(&pool, "consumer", 40).unwrap();

        settle_request(
            &pool,
            &ConsumerPrincipal::Device("consumer".into()),
            Some("provider"),
            &["provider".into(), "peer".into()],
            100,
            "short-req",
            "gemma",
        )
        .unwrap();

        assert_eq!(get_balance(&pool, "consumer").balance_credits, 0);
        // 70% of 40 = 28
        assert_eq!(get_balance(&pool, "provider").balance_credits, 28);
        // 25% of 40 = 10, one peer → 10
        assert_eq!(get_balance(&pool, "peer").balance_credits, 10);
        // 40 - 28 - 10 = 2 to ops
        assert_eq!(get_balance(&pool, "__ops__").balance_credits, 2);

        let entries = list_transactions(&pool, "consumer", 10);
        assert!(
            entries.iter().any(|e| e
                .note
                .as_deref()
                .is_some_and(|n| n.contains("shortfall=60"))),
            "shortfall should be noted on the SPENT row"
        );
    }

    /// Helper that mirrors the admin-endpoint upsert path so the centralized
    /// settlement tests don't have to depend on the registry refresh.
    fn seed_provider_for_test(pool: &DbPool, provider_id: &str) {
        let conn = pool.lock();
        conn.execute(
            "INSERT INTO providers
                (provider_id, slug, display_name, base_url, wire_format,
                 auth_header_name, auth_secret_ref, status, data_collection,
                 zdr, quantization, created_at, updated_at)
             VALUES (?, 'acme', 'ACME', 'https://api.acme.example/v1',
                     'openai', 'Authorization', 'ACME_KEY', 'active', 'allow',
                     0, NULL, 0, 0)",
            [provider_id],
        )
        .unwrap();
    }

    #[test]
    fn provider_settlement_pays_95_5() {
        // 100-credit cost served by a centralized provider: 95 credits go
        // to the provider's wallet, 5 to ops, no availability pool.
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "consumer").unwrap();
        record_bonus(&pool, "consumer", 10_000).unwrap();
        seed_provider_for_test(&pool, "prov_acme");

        settle_provider_request(
            &pool,
            &ConsumerPrincipal::Device("consumer".into()),
            "prov_acme",
            100,
            "req-c1",
            "openai/gpt-oss-120b",
        )
        .unwrap();

        assert_eq!(get_balance(&pool, "consumer").balance_credits, 9_900);
        let wallet = get_provider_wallet(&pool, "prov_acme").unwrap().unwrap();
        assert_eq!(wallet.balance_credits, 95);
        assert_eq!(wallet.total_earned, 95);
        // Ops gets exactly 5 — no availability pool drift.
        assert_eq!(get_balance(&pool, "__ops__").balance_credits, 5);
    }

    #[test]
    fn provider_settlement_caps_at_consumer_balance() {
        // Consumer has only 40 credits but the upstream usage report would
        // imply a 100-credit cost. Effective cost clamps to 40, scaled
        // 95/5 → 38 to provider, 2 to ops.
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "consumer").unwrap();
        record_bonus(&pool, "consumer", 40).unwrap();
        seed_provider_for_test(&pool, "prov_acme");

        settle_provider_request(
            &pool,
            &ConsumerPrincipal::Device("consumer".into()),
            "prov_acme",
            100,
            "short-c1",
            "openai/gpt-oss-120b",
        )
        .unwrap();

        assert_eq!(get_balance(&pool, "consumer").balance_credits, 0);
        let wallet = get_provider_wallet(&pool, "prov_acme").unwrap().unwrap();
        assert_eq!(wallet.balance_credits, 38);
        assert_eq!(get_balance(&pool, "__ops__").balance_credits, 2);
    }

    #[test]
    fn provider_settlement_does_not_credit_availability_pool() {
        // Even if other devices are "online", the centralized path must NOT
        // pay an availability share. (The pool exists to reward idle fleet
        // for keeping models warm; a remote vendor doesn't share that
        // incentive.)
        let pool = open_in_memory().unwrap();
        for d in &["consumer", "peer1", "peer2"] {
            upsert_device(&pool, d).unwrap();
        }
        record_bonus(&pool, "consumer", 10_000).unwrap();
        seed_provider_for_test(&pool, "prov_acme");

        settle_provider_request(
            &pool,
            &ConsumerPrincipal::Device("consumer".into()),
            "prov_acme",
            100,
            "req-c2",
            "openai/gpt-oss-120b",
        )
        .unwrap();

        assert_eq!(get_balance(&pool, "peer1").balance_credits, 0);
        assert_eq!(get_balance(&pool, "peer2").balance_credits, 0);
    }

    #[test]
    fn provider_payout_debits_wallet_and_writes_audit_row() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "consumer").unwrap();
        record_bonus(&pool, "consumer", 10_000).unwrap();
        seed_provider_for_test(&pool, "prov_acme");

        settle_provider_request(
            &pool,
            &ConsumerPrincipal::Device("consumer".into()),
            "prov_acme",
            1_000,
            "req-payout",
            "openai/gpt-oss-120b",
        )
        .unwrap();
        let pre = get_provider_wallet(&pool, "prov_acme").unwrap().unwrap();
        assert_eq!(pre.balance_credits, 950);

        record_provider_payout(&pool, "prov_acme", 500, Some("usdc:0xabc")).unwrap();
        let post = get_provider_wallet(&pool, "prov_acme").unwrap().unwrap();
        assert_eq!(post.balance_credits, 450);
        assert_eq!(post.total_paid_out, 500);

        // Payouts above the wallet balance are rejected without mutation.
        let res = record_provider_payout(&pool, "prov_acme", 9_999, None);
        assert!(res.is_err(), "over-payout should error");
        let still = get_provider_wallet(&pool, "prov_acme").unwrap().unwrap();
        assert_eq!(still.balance_credits, 450);
    }

    #[test]
    fn drip_credits_online_devices() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "a").unwrap();
        upsert_device(&pool, "b").unwrap();
        reconcile_availability_sessions(
            &pool,
            &[
                DripRecipient {
                    device_id: "a".into(),
                    credits: 1,
                    model_id: Some("nousresearch/hermes-3-llama-3.1-8b".into()),
                },
                DripRecipient {
                    device_id: "b".into(),
                    credits: 4,
                    model_id: Some("mistralai/mistral-small-3.2-24b-instruct".into()),
                },
            ],
        )
        .unwrap();
        assert_eq!(get_balance(&pool, "a").balance_credits, 1);
        assert_eq!(get_balance(&pool, "b").balance_credits, 4);

        assert!(list_transactions(&pool, "b", 1).is_empty());

        reconcile_availability_sessions(&pool, &[]).unwrap();
        let entries = list_transactions(&pool, "b", 1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].type_, "AVAILABILITY_SESSION");
        assert_eq!(entries[0].amount, 4);
        assert!(entries[0]
            .note
            .as_deref()
            .is_some_and(|note| note.contains("mistralai/mistral-small-3.2-24b-instruct")));
    }

    #[test]
    fn drip_credits_creates_missing_device_rows() {
        let pool = open_in_memory().unwrap();

        reconcile_availability_sessions(
            &pool,
            &[DripRecipient {
                device_id: "fresh-device".into(),
                credits: 1,
                model_id: Some("nousresearch/hermes-3-llama-3.1-8b".into()),
            }],
        )
        .unwrap();

        assert_eq!(get_balance(&pool, "fresh-device").balance_credits, 1);

        reconcile_availability_sessions(&pool, &[]).unwrap();
        let entries = list_transactions(&pool, "fresh-device", 1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].type_, "AVAILABILITY_SESSION");
        assert_eq!(entries[0].amount, 1);
    }

    #[test]
    fn model_change_finalizes_previous_availability_session() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "a").unwrap();

        reconcile_availability_sessions(
            &pool,
            &[DripRecipient {
                device_id: "a".into(),
                credits: 1,
                model_id: Some("nousresearch/hermes-3-llama-3.1-8b".into()),
            }],
        )
        .unwrap();

        reconcile_availability_sessions(
            &pool,
            &[DripRecipient {
                device_id: "a".into(),
                credits: 4,
                model_id: Some("mistralai/mistral-small-3.2-24b-instruct".into()),
            }],
        )
        .unwrap();

        let entries = list_transactions(&pool, "a", 10);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].type_, "AVAILABILITY_SESSION");
        assert_eq!(entries[0].amount, 1);
        assert!(entries[0]
            .note
            .as_deref()
            .is_some_and(|note| note.contains("nousresearch/hermes-3-llama-3.1-8b")));
        assert_eq!(get_balance(&pool, "a").balance_credits, 5);
    }

    #[test]
    fn availability_tick_scales_from_hermes_pricing() {
        assert_eq!(availability_credits_per_tick(0.00000010, 0.00000020), 1);
        assert_eq!(availability_credits_per_tick(0.00000040, 0.00000080), 4);
        assert_eq!(availability_credits_per_tick(0.00000080, 0.00000160), 8);
    }

    #[test]
    fn cost_for_typical_turn() {
        // Llama 3.1 8B: $0.10/M prompt, $0.20/M completion.
        let p8b = 0.00000010_f64;
        let c8b = 0.00000020_f64;
        // 1000 prompt + 500 completion = 1000*0.1 + 500*0.2 = 200 credits.
        assert_eq!(cost_credits(1000, 500, p8b, c8b), 200);
        // Zero tokens still returns the 1-credit floor.
        assert_eq!(cost_credits(0, 0, p8b, c8b), 1);
        // 1M completion tokens of an $0.20/M model = 200,000 credits.
        assert_eq!(cost_credits(0, 1_000_000, p8b, c8b), 200_000);
    }

    #[test]
    fn challenge_consume_once() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "d1").unwrap();
        create_challenge(&pool, "d1", "nonce1").unwrap();
        assert!(consume_challenge(&pool, "d1", "nonce1").unwrap());
        // Second consume should fail
        assert!(!consume_challenge(&pool, "d1", "nonce1").unwrap());
    }

    // ── Share keys ──────────────────────────────────────────────────────

    #[test]
    fn mint_share_key_persists_and_is_resolvable() {
        let pool = open_in_memory().unwrap();
        let issuer = "issuer1";
        upsert_device(&pool, issuer).unwrap();
        // New semantics: mint pre-funds the pool from the issuer's wallet.
        record_bonus(&pool, issuer, 500).unwrap();

        let minted = mint_share_key(&pool, issuer, Some("demo"), 3600, 500).unwrap();
        assert!(minted.token.starts_with("tok_share_"));
        assert_eq!(minted.budget_credits, 500);
        assert_eq!(minted.label.as_deref(), Some("demo"));
        // Issuer's wallet was debited by the full budget at mint time.
        assert_eq!(get_balance(&pool, issuer).balance_credits, 0);

        let resolved = resolve_share_key(&pool, &minted.token).unwrap().unwrap();
        assert_eq!(resolved.key_id, minted.key_id);
        assert_eq!(resolved.issuer_device_id, issuer);
        assert_eq!(resolved.budget_credits, 500);
        assert_eq!(resolved.consumed_credits, 0);
        assert_eq!(resolved.remaining(), 500);
    }

    #[test]
    fn mint_share_key_rejects_when_issuer_cant_cover_budget() {
        let pool = open_in_memory().unwrap();
        let issuer = "broke";
        upsert_device(&pool, issuer).unwrap();
        // No bonus — issuer wallet is empty. Mint must refuse rather than
        // driving the wallet negative.
        let err = mint_share_key(&pool, issuer, None, 3600, 100).unwrap_err();
        assert!(
            err.to_string().contains("insufficient wallet balance"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn settle_share_key_debits_pool_and_bumps_consumed() {
        // Post-refactor: the share-key pool (not the issuer's wallet) is the
        // source of funds at settle time. The wallet was already debited at
        // mint. Earners still get paid out of the pool in the 70/25/5 split.
        let pool = open_in_memory().unwrap();
        let issuer = "alice";
        let provider = "provider";
        let peer = "peer1";
        for d in &[issuer, provider, peer] {
            upsert_device(&pool, d).unwrap();
        }
        record_bonus(&pool, issuer, 10_000).unwrap();

        let minted = mint_share_key(&pool, issuer, None, 3600, 1_000).unwrap();
        // After mint: issuer had 10_000 credits, 1_000 transferred into pool.
        assert_eq!(get_balance(&pool, issuer).balance_credits, 9_000);

        let online = vec![provider.to_string(), peer.to_string()];
        settle_request(
            &pool,
            &ConsumerPrincipal::Share {
                issuer_device_id: issuer.to_string(),
                key_id: minted.key_id.clone(),
            },
            Some(provider),
            &online,
            100,
            "reqX",
            "gemma",
        )
        .unwrap();

        // Settle doesn't re-debit the issuer — wallet stays at 9_000.
        assert_eq!(get_balance(&pool, issuer).balance_credits, 9_000);
        // Provider earned 70% of 100 = 70.
        assert_eq!(get_balance(&pool, provider).balance_credits, 70);
        // Peer earned the availability cut (≥1).
        assert!(get_balance(&pool, peer).balance_credits > 0);

        let resolved = resolve_share_key(&pool, &minted.token).unwrap().unwrap();
        assert_eq!(resolved.consumed_credits, 100);
        assert_eq!(resolved.remaining(), 900);

        // Ledger entry notes the key_id so wallet history is attributable.
        let entries = list_transactions(&pool, issuer, 10);
        assert!(entries
            .iter()
            .any(|e| e.note.as_deref().is_some_and(|n| n.contains("share_key:"))));
    }

    #[test]
    fn legacy_unfunded_share_key_still_debits_issuer_on_settle() {
        // Pre-refactor key with funded=0: settle must fall back to debiting
        // the issuer's wallet (old semantics) until an operator runs the
        // migration. This keeps existing tokens working between deploy and
        // admin-migrate without silently creating credits from thin air.
        let pool = open_in_memory().unwrap();
        let issuer = "alice";
        let provider = "provider";
        for d in &[issuer, provider] {
            upsert_device(&pool, d).unwrap();
        }
        record_bonus(&pool, issuer, 1_000).unwrap();

        // Insert a legacy row (funded=0, no mint-time debit).
        let now = unix_now();
        let key_id = "ki_legacy";
        let token = "tok_share_legacy";
        {
            let conn = pool.lock();
            conn.execute(
                "INSERT INTO share_keys
                 (key_id, token, issuer_device_id, label, expires_at,
                  budget_credits, consumed_credits, created_at, revoked_at, funded)
                 VALUES (?, ?, ?, NULL, ?, ?, 0, ?, NULL, 0)",
                params![key_id, token, issuer, now + 3600, 10_000i64, now],
            )
            .unwrap();
        }
        // Issuer wallet should still be 1000 (no mint-time debit under legacy).
        assert_eq!(get_balance(&pool, issuer).balance_credits, 1_000);

        settle_request(
            &pool,
            &ConsumerPrincipal::Share {
                issuer_device_id: issuer.to_string(),
                key_id: key_id.to_string(),
            },
            Some(provider),
            &[provider.to_string()],
            200,
            "reqL",
            "gemma",
        )
        .unwrap();

        // Legacy: issuer wallet dropped by 200 at settle (not at mint).
        assert_eq!(get_balance(&pool, issuer).balance_credits, 800);
        // Provider earned 70% of 200 = 140.
        assert_eq!(get_balance(&pool, provider).balance_credits, 140);
        // Consumed ticker advanced.
        let resolved = resolve_share_key(&pool, token).unwrap().unwrap();
        assert_eq!(resolved.consumed_credits, 200);
    }

    #[test]
    fn settle_share_key_caps_at_pool_remaining() {
        // Non-negative policy on the pool: if the settlement cost exceeds
        // what remains in the share-key pool, the debit caps at the pool's
        // remainder (earners paid proportionally, shortfall recorded).
        let pool = open_in_memory().unwrap();
        let issuer = "alice";
        let provider = "provider";
        for d in &[issuer, provider] {
            upsert_device(&pool, d).unwrap();
        }
        record_bonus(&pool, issuer, 1_000).unwrap();

        let minted = mint_share_key(&pool, issuer, None, 3600, 100).unwrap();
        // Pool = 100; cost = 500 — settle must cap at 100.
        settle_request(
            &pool,
            &ConsumerPrincipal::Share {
                issuer_device_id: issuer.to_string(),
                key_id: minted.key_id.clone(),
            },
            Some(provider),
            &[provider.to_string()],
            500,
            "reqY",
            "gemma",
        )
        .unwrap();

        // Issuer wallet untouched by settle (already debited at mint).
        assert_eq!(get_balance(&pool, issuer).balance_credits, 900);
        // Provider earned 70% of 100 (the capped amount).
        assert_eq!(get_balance(&pool, provider).balance_credits, 70);
        // Pool drained.
        let resolved = resolve_share_key(&pool, &minted.token).unwrap_err();
        assert_eq!(resolved, ShareKeyRejection::Exhausted);
    }

    #[test]
    fn revoke_share_key_blocks_resolve_and_refunds_unspent() {
        let pool = open_in_memory().unwrap();
        let issuer = "alice";
        upsert_device(&pool, issuer).unwrap();
        record_bonus(&pool, issuer, 100).unwrap();
        let minted = mint_share_key(&pool, issuer, None, 3600, 100).unwrap();
        // Mint transferred 100 into the pool.
        assert_eq!(get_balance(&pool, issuer).balance_credits, 0);

        assert!(resolve_share_key(&pool, &minted.token).unwrap().is_some());
        assert!(preview_share_key(&pool, &minted.token).is_some());

        assert!(revoke_share_key(&pool, issuer, &minted.key_id).unwrap());
        // Revoke refunded the full 100 back to the wallet (no spend occurred).
        assert_eq!(get_balance(&pool, issuer).balance_credits, 100);

        assert_eq!(
            resolve_share_key(&pool, &minted.token).unwrap_err(),
            ShareKeyRejection::Revoked,
        );
        assert!(preview_share_key(&pool, &minted.token).is_none());
        // Second revoke is a no-op.
        assert!(!revoke_share_key(&pool, issuer, &minted.key_id).unwrap());
        // Refund didn't duplicate.
        assert_eq!(get_balance(&pool, issuer).balance_credits, 100);
    }

    #[test]
    fn revoke_refund_after_partial_spend() {
        // After some spending, revoke refunds only the remainder.
        let pool = open_in_memory().unwrap();
        let issuer = "alice";
        let provider = "provider";
        upsert_device(&pool, issuer).unwrap();
        upsert_device(&pool, provider).unwrap();
        record_bonus(&pool, issuer, 1_000).unwrap();
        let minted = mint_share_key(&pool, issuer, None, 3600, 1_000).unwrap();
        assert_eq!(get_balance(&pool, issuer).balance_credits, 0);

        settle_request(
            &pool,
            &ConsumerPrincipal::Share {
                issuer_device_id: issuer.to_string(),
                key_id: minted.key_id.clone(),
            },
            Some(provider),
            &[provider.to_string()],
            300,
            "reqR",
            "gemma",
        )
        .unwrap();

        // Pool remainder = 700; revoke returns that much to the issuer.
        assert!(revoke_share_key(&pool, issuer, &minted.key_id).unwrap());
        assert_eq!(get_balance(&pool, issuer).balance_credits, 700);
    }

    #[test]
    fn revoke_share_key_scoped_to_issuer() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "alice").unwrap();
        upsert_device(&pool, "mallory").unwrap();
        record_bonus(&pool, "alice", 10).unwrap();
        let minted = mint_share_key(&pool, "alice", None, 3600, 10).unwrap();
        // Mallory can't revoke Alice's key.
        assert!(!revoke_share_key(&pool, "mallory", &minted.key_id).unwrap());
        assert!(resolve_share_key(&pool, &minted.token).unwrap().is_some());
    }

    #[test]
    fn expired_share_key_rejected() {
        let pool = open_in_memory().unwrap();
        let issuer = "alice";
        upsert_device(&pool, issuer).unwrap();

        // Insert an already-expired row directly (mint validates expires_in ≥ 60s).
        let now = unix_now();
        let key_id = "ki_expired";
        let token = "tok_share_expired";
        {
            let conn = pool.lock();
            conn.execute(
                "INSERT INTO share_keys
                 (key_id, token, issuer_device_id, label, expires_at,
                  budget_credits, consumed_credits, created_at, revoked_at)
                 VALUES (?, ?, ?, NULL, ?, ?, 0, ?, NULL)",
                params![key_id, token, issuer, now - 1, 100i64, now - 10],
            )
            .unwrap();
        }
        assert_eq!(
            resolve_share_key(&pool, token).unwrap_err(),
            ShareKeyRejection::Expired,
        );
    }

    #[test]
    fn exhausted_share_key_rejected() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "alice").unwrap();
        record_bonus(&pool, "alice", 50).unwrap();
        let minted = mint_share_key(&pool, "alice", None, 3600, 50).unwrap();
        {
            let conn = pool.lock();
            conn.execute(
                "UPDATE share_keys SET consumed_credits = budget_credits WHERE key_id = ?",
                [&minted.key_id],
            )
            .unwrap();
        }
        assert_eq!(
            resolve_share_key(&pool, &minted.token).unwrap_err(),
            ShareKeyRejection::Exhausted,
        );
    }

    #[test]
    fn list_share_keys_scopes_to_issuer() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "a").unwrap();
        upsert_device(&pool, "b").unwrap();
        record_bonus(&pool, "a", 30).unwrap();
        record_bonus(&pool, "b", 30).unwrap();
        mint_share_key(&pool, "a", Some("a-1"), 3600, 10).unwrap();
        mint_share_key(&pool, "a", Some("a-2"), 3600, 20).unwrap();
        mint_share_key(&pool, "b", Some("b-1"), 3600, 30).unwrap();

        let a_keys = list_share_keys(&pool, "a");
        assert_eq!(a_keys.len(), 2);
        assert!(a_keys.iter().all(|k| k.label.as_deref() != Some("b-1")));

        let b_keys = list_share_keys(&pool, "b");
        assert_eq!(b_keys.len(), 1);
        assert_eq!(b_keys[0].label.as_deref(), Some("b-1"));
    }

    #[test]
    fn mint_share_key_rejects_bad_bounds() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "a").unwrap();
        // Fund the issuer generously so the wallet-balance check doesn't
        // mask bound-validation errors we're actually testing.
        record_bonus(&pool, "a", 10_000).unwrap();
        assert!(
            mint_share_key(&pool, "a", None, 10, 100).is_err(),
            "too short TTL"
        );
        assert!(
            mint_share_key(&pool, "a", None, SHARE_KEY_MAX_EXPIRES_IN + 1, 100).is_err(),
            "too long TTL"
        );
        assert!(
            mint_share_key(&pool, "a", None, 3600, 0).is_err(),
            "zero budget"
        );
        assert!(
            mint_share_key(&pool, "a", None, 3600, SHARE_KEY_MAX_BUDGET + 1).is_err(),
            "over cap"
        );
        let over = "x".repeat(SHARE_KEY_MAX_LABEL_LEN + 1);
        assert!(
            mint_share_key(&pool, "a", Some(&over), 3600, 10).is_err(),
            "long label"
        );
    }

    #[test]
    fn preview_returns_issuer_display_name_when_set() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "a").unwrap();
        set_username(&pool, "a", "alice").unwrap();
        record_bonus(&pool, "a", 100).unwrap();
        let minted = mint_share_key(&pool, "a", Some("demo"), 3600, 100).unwrap();
        let preview = preview_share_key(&pool, &minted.token).unwrap();
        assert_eq!(preview.issuer_display_name.as_deref(), Some("alice"));
        assert_eq!(preview.label.as_deref(), Some("demo"));
        assert_eq!(preview.budget_credits, 100);
        assert_eq!(preview.consumed_credits, 0);
    }

    #[test]
    fn link_normalizes_uuid_case_into_one_account() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "device-a").unwrap();
        let upper = "270E90AF-1234-5678-9ABC-DEF012345678";
        let lower = &upper.to_ascii_lowercase();
        let meta = AccountLinkMetadata::default();
        link_device_to_account(&pool, "device-a", lower, &meta).unwrap();
        assert!(account_wallet_exists(&pool, upper).unwrap());
        assert!(account_wallet_exists(&pool, lower).unwrap());
        link_device_to_account(&pool, "device-a", upper, &meta).unwrap();
        let conn = pool.lock();
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM account_wallets WHERE account_user_id IN (?, ?)",
                [upper, lower.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1);
        // email: ids canonicalize to lowercase regardless of input case.
        assert_eq!(
            normalize_account_user_id("email:taylor@hou.vc"),
            "email:taylor@hou.vc"
        );
        assert_eq!(
            normalize_account_user_id("EMAIL:Taylor@Hou.vc"),
            "email:taylor@hou.vc"
        );
    }

    #[test]
    fn link_device_to_account_persists_summary() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "device-a").unwrap();

        link_device_to_account(
            &pool,
            "device-a",
            "user-123",
            &AccountLinkMetadata {
                device_name: Some("X1 Carbon".into()),
                platform: Some("windows".into()),
                display_name: Some("Taylor".into()),
                phone: Some("+15551234567".into()),
                email: None,
                github_username: Some("thou48".into()),
            },
        )
        .unwrap();

        let summary = account_summary_for_device(&pool, "device-a").unwrap();
        assert_eq!(summary.account_user_id, "user-123");
        assert_eq!(summary.display_name.as_deref(), Some("Taylor"));
        assert_eq!(summary.devices.len(), 1);
        assert_eq!(summary.devices[0].device_id, "device-a");
        assert_eq!(summary.devices[0].device_name.as_deref(), Some("X1 Carbon"));
    }

    #[test]
    fn account_join_rewards_grant_new_wallet_bonus() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "device-a").unwrap();
        link_device_to_account(
            &pool,
            "device-a",
            "user-123",
            &AccountLinkMetadata {
                phone: Some("+12813238228".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let rewards = apply_account_join_rewards(&pool, "device-a", "user-123", None).unwrap();
        assert_eq!(rewards.welcome_bonus_credits, WELCOME_BONUS_CREDITS);
        assert_eq!(rewards.referral_bonus_credits, 0);

        let summary = account_summary(&pool, "user-123").unwrap();
        assert_eq!(summary.balance_credits, WELCOME_BONUS_CREDITS);
        assert!(summary
            .transactions
            .iter()
            .any(|entry| entry.type_ == "BONUS" && entry.amount == WELCOME_BONUS_CREDITS));
    }

    #[test]
    fn sweep_moves_device_balance_into_account_wallet() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "device-a").unwrap();
        record_bonus(&pool, "device-a", 1_250).unwrap();
        link_device_to_account(
            &pool,
            "device-a",
            "user-123",
            &AccountLinkMetadata {
                device_name: Some("X1 Carbon".into()),
                platform: Some("windows".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let swept = sweep_device_to_account(&pool, "device-a", "device-a").unwrap();
        assert_eq!(swept.swept_credits, 1_250);
        assert_eq!(get_balance(&pool, "device-a").balance_credits, 0);
        assert_eq!(swept.account.balance_credits, 1_250);
        assert_eq!(swept.account.transactions.len(), 1);
        assert_eq!(swept.account.transactions[0].type_, "SWEEP_IN");

        let device_entries = list_transactions(&pool, "device-a", 10);
        assert!(device_entries
            .iter()
            .any(|entry| entry.type_ == "ACCOUNT_SWEEP_OUT" && entry.amount == -1_250));
    }

    #[test]
    fn transfer_from_device_wallet_to_device_updates_only_balances() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "device-a").unwrap();
        upsert_device(&pool, "device-b").unwrap();
        record_bonus(&pool, "device-a", 500).unwrap();

        let receipt =
            transfer_from_device_wallet(&pool, "device-a", "device-b", 125, Some("team lunch"))
                .unwrap();
        assert_eq!(receipt.sender_kind, "device");
        assert_eq!(receipt.sender_balance_credits, 375);
        assert_eq!(receipt.recipient.kind, "device");
        assert_eq!(get_balance(&pool, "device-a").balance_credits, 375);
        assert_eq!(get_balance(&pool, "device-b").balance_credits, 125);
        assert_eq!(get_balance(&pool, "device-a").total_spent_credits, 0);
        assert_eq!(get_balance(&pool, "device-b").total_earned_credits, 0);

        let sender_entries = list_transactions(&pool, "device-a", 10);
        assert!(sender_entries
            .iter()
            .any(|entry| entry.type_ == "TRANSFER_OUT" && entry.amount == -125));
        let recipient_entries = list_transactions(&pool, "device-b", 10);
        assert!(recipient_entries
            .iter()
            .any(|entry| entry.type_ == "TRANSFER_IN" && entry.amount == 125));
    }

    #[test]
    fn transfer_from_device_wallet_to_account_identifier_credits_account_wallet() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "sender").unwrap();
        upsert_device(&pool, "recipient-device").unwrap();
        record_bonus(&pool, "sender", 400).unwrap();
        link_device_to_account(
            &pool,
            "recipient-device",
            "user-123",
            &AccountLinkMetadata {
                phone: Some("+1 (555) 123-4567".into()),
                email: Some("Taylor@example.com".into()),
                github_username: Some("@TaylorHou".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let receipt =
            transfer_from_device_wallet(&pool, "sender", "taylor@example.com", 90, None).unwrap();
        assert_eq!(receipt.recipient.kind, "account");
        assert_eq!(
            receipt.recipient.account_user_id.as_deref(),
            Some("user-123")
        );
        assert_eq!(get_balance(&pool, "sender").balance_credits, 310);

        let summary = account_summary(&pool, "user-123").unwrap();
        assert_eq!(summary.balance_credits, 90);
        assert!(summary
            .transactions
            .iter()
            .any(|entry| entry.type_ == "TRANSFER_IN" && entry.amount == 90));
    }

    #[test]
    fn transfer_from_device_wallet_to_bare_account_wallet_id_credits_account_wallet() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "sender").unwrap();
        upsert_device(&pool, "recipient-device").unwrap();
        record_bonus(&pool, "sender", 400).unwrap();
        link_device_to_account(
            &pool,
            "recipient-device",
            "270E90AF-4661-4DF1-949B-1A0BA1F705EE",
            &AccountLinkMetadata {
                email: Some("account@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let receipt = transfer_from_device_wallet(
            &pool,
            "sender",
            "270E90AF-4661-4DF1-949B-1A0BA1F705EE",
            90,
            Some("alms from thou32"),
        )
        .unwrap();
        assert_eq!(receipt.recipient.kind, "account");
        assert_eq!(
            receipt.recipient.account_user_id.as_deref(),
            Some("270E90AF-4661-4DF1-949B-1A0BA1F705EE")
        );
        assert_eq!(get_balance(&pool, "sender").balance_credits, 310);

        let summary = account_summary(&pool, "270E90AF-4661-4DF1-949B-1A0BA1F705EE").unwrap();
        assert_eq!(summary.balance_credits, 90);
        assert!(summary
            .transactions
            .iter()
            .any(|entry| entry.type_ == "TRANSFER_IN" && entry.amount == 90));
    }

    #[test]
    fn transfer_from_account_wallet_to_device_debits_account_balance() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "sender-device").unwrap();
        upsert_device(&pool, "recipient-device").unwrap();
        record_bonus(&pool, "sender-device", 300).unwrap();
        link_device_to_account(
            &pool,
            "sender-device",
            "sender-account",
            &AccountLinkMetadata {
                email: Some("sender@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();
        sweep_device_to_account(&pool, "sender-device", "sender-device").unwrap();

        let receipt = transfer_from_account_wallet(
            &pool,
            "sender-device",
            "recipient-device",
            120,
            Some("bonus"),
        )
        .unwrap();
        assert_eq!(receipt.sender_kind, "account");
        assert_eq!(receipt.sender_id, "sender-account");
        assert_eq!(receipt.sender_balance_credits, 180);
        assert_eq!(get_balance(&pool, "recipient-device").balance_credits, 120);

        let account = account_summary(&pool, "sender-account").unwrap();
        assert_eq!(account.balance_credits, 180);
        assert!(account
            .transactions
            .iter()
            .any(|entry| entry.type_ == "TRANSFER_OUT" && entry.amount == -120));
    }

    #[test]
    fn account_principal_settlement_debits_account_wallet() {
        let pool = open_in_memory().unwrap();
        let owner_device = "owner-device";
        let provider = "provider";
        let peer = "peer";
        for device_id in &[owner_device, provider, peer] {
            upsert_device(&pool, device_id).unwrap();
        }
        record_bonus(&pool, owner_device, 300).unwrap();
        link_device_to_account(
            &pool,
            owner_device,
            "user-123",
            &AccountLinkMetadata {
                email: Some("taylor@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();
        sweep_device_to_account(&pool, owner_device, owner_device).unwrap();

        settle_request(
            &pool,
            &ConsumerPrincipal::Account {
                account_user_id: "user-123".into(),
                api_key_id: None,
            },
            Some(provider),
            &[provider.to_string(), peer.to_string()],
            200,
            "req-account",
            "qwen/qwen3.6-27b",
        )
        .unwrap();

        assert_eq!(account_balance_credits(&pool, "user-123"), 100);
        assert_eq!(get_balance(&pool, owner_device).balance_credits, 0);
        assert_eq!(get_balance(&pool, provider).balance_credits, 140);
        assert!(get_balance(&pool, peer).balance_credits > 0);

        let account = account_summary(&pool, "user-123").unwrap();
        assert!(account
            .transactions
            .iter()
            .any(|entry| entry.type_ == "SPENT" && entry.amount == -200));
    }

    #[test]
    fn remove_device_detaches_only_target_row() {
        let pool = open_in_memory().unwrap();
        for device_id in &["device-a", "device-b"] {
            upsert_device(&pool, device_id).unwrap();
            link_device_to_account(
                &pool,
                device_id,
                "user-123",
                &AccountLinkMetadata {
                    device_name: Some(device_id.to_string()),
                    platform: Some("windows".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        }

        let summary = remove_device_from_account(&pool, "device-a", "device-b").unwrap();
        assert_eq!(summary.devices.len(), 1);
        assert_eq!(summary.devices[0].device_id, "device-a");
        assert!(account_summary_for_device(&pool, "device-b").is_err());
    }

    #[test]
    fn onchain_deposit_enables_account_wallet_and_is_idempotent() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "device-a").unwrap();
        link_device_to_account(
            &pool,
            "device-a",
            "user-123",
            &AccountLinkMetadata {
                email: Some("taylor@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let req = AccountOnchainDepositIntent {
            solana_address: Some("7VFfQ8wW8p6Z1s4b7j7uC8V3s5Q6n2M4m1N9k3Lp2AbC".into()),
            tx_signature: Some("sol-tx-1".into()),
            source_address: Some("SourceWallet11111111111111111111111111111".into()),
            amount_usdc_cents: Some(125),
        };

        let snapshot = record_account_onchain_deposit(&pool, "device-a", &req).unwrap();
        assert!(snapshot.solana_enabled);
        assert_eq!(snapshot.deposited_usdc_cents_total, 125);
        assert_eq!(snapshot.redeemable_usdc_cents, 125);
        assert_eq!(snapshot.balance_credits, 1_250_000);
        assert_eq!(snapshot.withdrawable_credits, 1_250_000);

        let second = record_account_onchain_deposit(&pool, "device-a", &req).unwrap();
        assert_eq!(second.balance_credits, 1_250_000);
        assert_eq!(second.deposited_usdc_cents_total, 125);

        let account = account_summary_for_device(&pool, "device-a").unwrap();
        assert_eq!(account.balance_credits, 1_250_000);
        assert!(account
            .transactions
            .iter()
            .any(|entry| entry.type_ == "ONCHAIN_DEPOSIT_CREDIT" && entry.amount == 1_250_000));
        assert!(account
            .transactions
            .iter()
            .any(|entry| entry.type_ == "ONCHAIN_DEPOSIT_IN" && entry.amount == 125));
    }

    #[test]
    fn transferred_credits_do_not_move_withdrawable_principal() {
        let pool = open_in_memory().unwrap();
        for device_id in &["sender-device", "recipient-device"] {
            upsert_device(&pool, device_id).unwrap();
        }
        link_device_to_account(
            &pool,
            "sender-device",
            "sender-account",
            &AccountLinkMetadata {
                email: Some("sender@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();
        link_device_to_account(
            &pool,
            "recipient-device",
            "recipient-account",
            &AccountLinkMetadata {
                email: Some("recipient@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();
        record_account_onchain_deposit(
            &pool,
            "recipient-device",
            &AccountOnchainDepositIntent {
                solana_address: Some("RecipientWallet1111111111111111111111111111".into()),
                tx_signature: None,
                source_address: None,
                amount_usdc_cents: None,
            },
        )
        .unwrap();

        record_account_onchain_deposit(
            &pool,
            "sender-device",
            &AccountOnchainDepositIntent {
                solana_address: Some("8i2h8xYxD2yKgED7H2W9r7V7uR9t2N1k3M4p6Q7s8T9U".into()),
                tx_signature: Some("sol-deposit-2".into()),
                source_address: None,
                amount_usdc_cents: Some(200),
            },
        )
        .unwrap();

        transfer_from_account_wallet(
            &pool,
            "sender-device",
            "recipient@example.com",
            5_000,
            Some("gift"),
        )
        .unwrap();

        let sender = account_summary(&pool, "sender-account").unwrap();
        let recipient = account_summary(&pool, "recipient-account").unwrap();
        assert_eq!(sender.balance_credits, 1_995_000);
        assert_eq!(sender.withdrawable_credits, 1_995_000);
        assert_eq!(recipient.balance_credits, 5_000);
        assert_eq!(recipient.withdrawable_credits, 0);

        let err = submit_account_withdrawal(
            &pool,
            "recipient-device",
            &AccountWithdrawalRequest {
                request_id: "recipient-wd-1".into(),
                destination_address: "DestWallet111111111111111111111111111111".into(),
                amount_usdc_cents: 10,
                tx_signature: Some("recipient-sol-wd-1".into()),
            },
        )
        .unwrap_err();
        match err {
            AccountOnchainError::InsufficientWithdrawable {
                balance,
                redeemable_credits,
                required,
            } => {
                assert_eq!(balance, 5_000);
                assert_eq!(redeemable_credits, 0);
                assert_eq!(required, 100_000);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn treasury_deposit_credits_account_and_is_idempotent() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "device-a").unwrap();
        link_device_to_account(
            &pool,
            "device-a",
            "user-123",
            &AccountLinkMetadata {
                email: Some("treasury@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let summary = record_account_treasury_deposit(
            &pool,
            "device-a",
            "sol-treasury-dep-1",
            100_000, // $1,000.00
            Some("SenderWallet1111111111111111111111111111111"),
            "TreasuryWallet11111111111111111111111111111",
        )
        .unwrap();
        assert_eq!(summary.balance_credits, 1_000_000_000); // 1M credits per $1
        assert_eq!(summary.deposited_usdc_cents_total, 100_000);

        // Identical replay: same summary, no double credit.
        let replay = record_account_treasury_deposit(
            &pool,
            "device-a",
            "sol-treasury-dep-1",
            100_000,
            Some("SenderWallet1111111111111111111111111111111"),
            "TreasuryWallet11111111111111111111111111111",
        )
        .unwrap();
        assert_eq!(replay.balance_credits, summary.balance_credits);

        // Same signature, different amount: conflict, balance unchanged.
        let err = record_account_treasury_deposit(
            &pool,
            "device-a",
            "sol-treasury-dep-1",
            50_000,
            None,
            "TreasuryWallet11111111111111111111111111111",
        )
        .unwrap_err();
        assert!(matches!(err, AccountOnchainError::DepositConflict));
        let after = account_onchain_summary_for_device(&pool, "device-a").unwrap();
        assert_eq!(after.balance_credits, 1_000_000_000);
    }

    #[test]
    fn treasury_deposit_requires_linked_account() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "device-a").unwrap();
        let err = record_account_treasury_deposit(
            &pool,
            "device-a",
            "sol-treasury-dep-2",
            100,
            None,
            "TreasuryWallet11111111111111111111111111111",
        )
        .unwrap_err();
        assert!(matches!(err, AccountOnchainError::AccountNotLinked));
    }

    #[test]
    fn treasury_completion_debits_and_is_idempotent() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "device-a").unwrap();
        link_device_to_account(
            &pool,
            "device-a",
            "user-123",
            &AccountLinkMetadata {
                email: Some("payout@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();
        record_account_treasury_deposit(
            &pool,
            "device-a",
            "sol-treasury-dep-9",
            10_000,
            None,
            "TreasuryWallet11111111111111111111111111111",
        )
        .unwrap();
        pool.lock()
            .execute(
                "UPDATE account_wallets SET solana_enabled = 1, solana_address = 'TreasuryWallet11111111111111111111111111111' WHERE account_user_id = 'user-123'",
                [],
            )
            .unwrap();

        let pending = submit_account_withdrawal(
            &pool,
            "device-a",
            &AccountWithdrawalRequest {
                request_id: "wd-t1".into(),
                destination_address: "DestWallet333333333333333333333333333333".into(),
                amount_usdc_cents: 2_500,
                tx_signature: None,
            },
        )
        .unwrap();
        assert_eq!(pending.status, "pending");

        // Funds are reserved at request time.
        let before = account_onchain_summary_for_device(&pool, "device-a").unwrap();
        assert_eq!(before.balance_credits, 75_000_000); // $100 deposit - $25 held

        let record =
            complete_account_withdrawal_from_treasury(&pool, "wd-t1", "sol-payout-1").unwrap();
        assert_eq!(record.status, "submitted");
        assert_eq!(record.tx_signature.as_deref(), Some("sol-payout-1"));
        let after = account_onchain_summary_for_device(&pool, "device-a").unwrap();
        assert_eq!(after.balance_credits, 75_000_000); // no double debit
        assert_eq!(after.withdrawn_usdc_cents_total, 2_500);

        // Idempotent same-signature replay.
        let replay =
            complete_account_withdrawal_from_treasury(&pool, "wd-t1", "sol-payout-1").unwrap();
        assert_eq!(replay.status, "submitted");
        // Different signature conflicts.
        assert!(matches!(
            complete_account_withdrawal_from_treasury(&pool, "wd-t1", "sol-payout-2"),
            Err(AccountOnchainError::WithdrawalConflict)
        ));
        // Unknown request id.
        assert!(matches!(
            complete_account_withdrawal_from_treasury(&pool, "wd-nope", "sol-payout-3"),
            Err(AccountOnchainError::WithdrawalNotPending)
        ));
    }

    #[test]
    fn rejected_withdrawal_refunds_the_reserve() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "device-a").unwrap();
        link_device_to_account(
            &pool,
            "device-a",
            "user-123",
            &AccountLinkMetadata {
                email: Some("reject@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();
        record_account_treasury_deposit(
            &pool,
            "device-a",
            "sol-treasury-dep-10",
            5_000,
            None,
            "TreasuryWallet11111111111111111111111111111",
        )
        .unwrap();
        pool.lock()
            .execute(
                "UPDATE account_wallets SET solana_enabled = 1, solana_address = 'TreasuryWallet11111111111111111111111111111' WHERE account_user_id = 'user-123'",
                [],
            )
            .unwrap();

        let pending = submit_account_withdrawal(
            &pool,
            "device-a",
            &AccountWithdrawalRequest {
                request_id: "wd-r1".into(),
                destination_address: "DestWallet666666666666666666666666666666".into(),
                amount_usdc_cents: 1_000,
                tx_signature: None,
            },
        )
        .unwrap();
        assert_eq!(pending.status, "pending");
        let held = account_onchain_summary_for_device(&pool, "device-a").unwrap();
        assert_eq!(held.balance_credits, 40_000_000); // $50 - $10 reserved

        // Idempotent resubmit does not reserve twice.
        let again = submit_account_withdrawal(
            &pool,
            "device-a",
            &AccountWithdrawalRequest {
                request_id: "wd-r1".into(),
                destination_address: "DestWallet666666666666666666666666666666".into(),
                amount_usdc_cents: 1_000,
                tx_signature: None,
            },
        )
        .unwrap();
        assert_eq!(again.status, "pending");
        let still = account_onchain_summary_for_device(&pool, "device-a").unwrap();
        assert_eq!(still.balance_credits, 40_000_000);

        let rejected =
            reject_account_withdrawal(&pool, "wd-r1", Some("destination failed review")).unwrap();
        assert_eq!(rejected.status, "rejected");
        let refunded = account_onchain_summary_for_device(&pool, "device-a").unwrap();
        assert_eq!(refunded.balance_credits, 50_000_000); // fully refunded

        // Rejecting twice or completing a rejected request both fail cleanly.
        assert!(matches!(
            reject_account_withdrawal(&pool, "wd-r1", None),
            Err(AccountOnchainError::WithdrawalConflict)
        ));
        assert!(matches!(
            complete_account_withdrawal_from_treasury(&pool, "wd-r1", "sol-payout-9"),
            Err(AccountOnchainError::WithdrawalConflict)
        ));
    }

    #[test]
    fn earned_credits_are_withdrawable_under_custody() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "device-a").unwrap();
        link_device_to_account(
            &pool,
            "device-a",
            "user-123",
            &AccountLinkMetadata {
                email: Some("earner@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();
        // Simulate earned (never deposited) credits.
        pool.lock()
            .execute(
                "UPDATE account_wallets SET balance_credits = 5000000, solana_enabled = 1, solana_address = 'EarnWallet5555555555555555555555555555555' WHERE account_user_id = 'user-123'",
                [],
            )
            .unwrap();
        let pending = submit_account_withdrawal(
            &pool,
            "device-a",
            &AccountWithdrawalRequest {
                request_id: "wd-e1".into(),
                destination_address: "DestWallet444444444444444444444444444444".into(),
                amount_usdc_cents: 400, // 4M credits of the 5M balance; zero deposited
                tx_signature: Some("sol-selfcustody-earned".into()),
            },
        )
        .unwrap();
        assert_eq!(pending.status, "submitted");
    }

    #[test]
    fn completed_withdrawals_are_idempotent_and_reduce_headroom() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "device-a").unwrap();
        link_device_to_account(
            &pool,
            "device-a",
            "user-123",
            &AccountLinkMetadata {
                email: Some("withdraw@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();

        record_account_onchain_deposit(
            &pool,
            "device-a",
            &AccountOnchainDepositIntent {
                solana_address: Some("9h3k5m7p9r2t4v6x8z1B3D5F7H9J2L4N6P8R1T3V5X7".into()),
                tx_signature: Some("sol-deposit-3".into()),
                source_address: None,
                amount_usdc_cents: Some(100),
            },
        )
        .unwrap();

        let pending = submit_account_withdrawal(
            &pool,
            "device-a",
            &AccountWithdrawalRequest {
                request_id: "wd-1".into(),
                destination_address: "DestWallet222222222222222222222222222222".into(),
                amount_usdc_cents: 40,
                tx_signature: None,
            },
        )
        .unwrap();
        assert_eq!(pending.status, "pending");

        let submitted = submit_account_withdrawal(
            &pool,
            "device-a",
            &AccountWithdrawalRequest {
                request_id: "wd-1".into(),
                destination_address: "DestWallet222222222222222222222222222222".into(),
                amount_usdc_cents: 40,
                tx_signature: Some("sol-withdraw-1".into()),
            },
        )
        .unwrap();
        assert_eq!(submitted.status, "submitted");
        assert_eq!(submitted.tx_signature.as_deref(), Some("sol-withdraw-1"));

        let repeat = submit_account_withdrawal(
            &pool,
            "device-a",
            &AccountWithdrawalRequest {
                request_id: "wd-1".into(),
                destination_address: "DestWallet222222222222222222222222222222".into(),
                amount_usdc_cents: 40,
                tx_signature: Some("sol-withdraw-1".into()),
            },
        )
        .unwrap();
        assert_eq!(repeat.withdrawal_id, submitted.withdrawal_id);

        let summary = account_summary_for_device(&pool, "device-a").unwrap();
        assert_eq!(summary.balance_credits, 600_000);
        assert_eq!(summary.withdrawn_usdc_cents_total, 40);
        assert_eq!(summary.redeemable_usdc_cents, 60);
        assert_eq!(summary.withdrawable_credits, 600_000);

        let err = submit_account_withdrawal(
            &pool,
            "device-a",
            &AccountWithdrawalRequest {
                request_id: "wd-2".into(),
                destination_address: "DestWallet333333333333333333333333333333".into(),
                amount_usdc_cents: 70,
                tx_signature: Some("sol-withdraw-2".into()),
            },
        )
        .unwrap_err();
        match err {
            AccountOnchainError::InsufficientWithdrawable {
                balance,
                redeemable_credits,
                required,
            } => {
                assert_eq!(balance, 600_000);
                assert_eq!(redeemable_credits, 600_000);
                assert_eq!(required, 700_000);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn device_referral_pays_both_sides_once() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "referrer-device").unwrap();
        let code = referral_code_for_device(&pool, "referrer-device").unwrap();

        let rewards =
            apply_device_join_rewards(&pool, "new-device", Some(code.code.as_str())).unwrap();
        assert_eq!(rewards.welcome_bonus_credits, WELCOME_BONUS_CREDITS);
        assert_eq!(rewards.referral_bonus_credits, REFERRAL_BONUS_CREDITS);
        assert_eq!(
            get_balance(&pool, "new-device").balance_credits,
            WELCOME_BONUS_CREDITS + REFERRAL_BONUS_CREDITS
        );
        assert_eq!(
            get_balance(&pool, "referrer-device").balance_credits,
            REFERRAL_BONUS_CREDITS
        );

        let err =
            apply_device_join_rewards(&pool, "new-device", Some(code.code.as_str())).unwrap_err();
        assert!(matches!(err, ReferralError::DeviceAlreadyClaimed));
    }

    #[test]
    fn account_referral_pays_new_account_and_referrer_account() {
        let pool = open_in_memory().unwrap();
        for device_id in &["ref-device", "new-device"] {
            upsert_device(&pool, device_id).unwrap();
        }
        link_device_to_account(
            &pool,
            "ref-device",
            "ref-account",
            &AccountLinkMetadata {
                email: Some("ref@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();
        apply_account_join_rewards(&pool, "ref-device", "ref-account", None).unwrap();
        let code = referral_code_for_device(&pool, "ref-device").unwrap();

        link_device_to_account(
            &pool,
            "new-device",
            "new-account",
            &AccountLinkMetadata {
                email: Some("new@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let rewards =
            apply_account_join_rewards(&pool, "new-device", "new-account", Some(&code.code))
                .unwrap();
        assert_eq!(rewards.welcome_bonus_credits, WELCOME_BONUS_CREDITS);
        assert_eq!(rewards.referral_bonus_credits, REFERRAL_BONUS_CREDITS);

        let referrer = account_summary(&pool, "ref-account").unwrap();
        let referred = account_summary(&pool, "new-account").unwrap();
        assert_eq!(
            referrer.balance_credits,
            WELCOME_BONUS_CREDITS + REFERRAL_BONUS_CREDITS
        );
        assert_eq!(
            referred.balance_credits,
            WELCOME_BONUS_CREDITS + REFERRAL_BONUS_CREDITS
        );
    }

    #[test]
    fn reset_genesis_clears_wallet_and_referral_state() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "referrer").unwrap();
        let code = referral_code_for_device(&pool, "referrer").unwrap();
        apply_device_join_rewards(&pool, "new-device", Some(&code.code)).unwrap();
        link_device_to_account(
            &pool,
            "new-device",
            "user-123",
            &AccountLinkMetadata {
                phone: Some("+12813238228".into()),
                ..Default::default()
            },
        )
        .unwrap();
        apply_account_join_rewards(&pool, "new-device", "user-123", None).unwrap();
        record_account_onchain_deposit(
            &pool,
            "new-device",
            &AccountOnchainDepositIntent {
                solana_address: Some("GenesisWallet1111111111111111111111111111".into()),
                tx_signature: Some("genesis-deposit-1".into()),
                source_address: None,
                amount_usdc_cents: Some(100),
            },
        )
        .unwrap();

        let report = reset_genesis(&pool).unwrap();
        assert!(report.devices_cleared >= 2);
        assert!(report.referral_codes_cleared >= 1);
        assert_eq!(crate::db::INITIAL_MINT_POOL, report.mint_pool_reset_to);
        assert!(account_summary_for_device(&pool, "new-device").is_err());
        assert_eq!(get_balance(&pool, "new-device").balance_credits, 0);
        let code_after = referral_code_for_device(&pool, "brand-new-device").unwrap();
        assert!(code_after.code.starts_with("ref_"));
    }

    // ── admin_mint ────────────────────────────────────────────────────────

    #[test]
    fn admin_mint_credits_wallet_and_debits_mint_pool() {
        let pool = open_in_memory().unwrap();
        let dev = "dev1";
        let bal = admin_mint(&pool, dev, 50_000_000, "manual top-up").unwrap();
        assert_eq!(bal, 50_000_000);
        let snap = get_balance(&pool, dev);
        assert_eq!(snap.balance_credits, 50_000_000);
        assert_eq!(snap.total_earned_credits, 50_000_000);
        // Ledger entry is of type ADMIN_MINT.
        let entries = list_transactions(&pool, dev, 5);
        assert!(entries.iter().any(|e| e.type_ == "ADMIN_MINT"));
    }

    #[test]
    fn admin_mint_rejects_non_positive() {
        let pool = open_in_memory().unwrap();
        assert!(admin_mint(&pool, "d", 0, "").is_err());
        assert!(admin_mint(&pool, "d", -1, "").is_err());
    }

    // ── Retroactive share-key funding migration ───────────────────────────

    #[test]
    fn migrate_unfunded_share_keys_retroactively_debits_issuer() {
        let pool = open_in_memory().unwrap();
        let issuer = "alice";
        upsert_device(&pool, issuer).unwrap();
        record_bonus(&pool, issuer, 1_000).unwrap();

        // Simulate an OLD (pre-refactor) share key: funded=0, issuer wallet
        // never debited at mint.
        let now = unix_now();
        {
            let conn = pool.lock();
            conn.execute(
                "INSERT INTO share_keys
                 (key_id, token, issuer_device_id, label, expires_at,
                  budget_credits, consumed_credits, created_at, revoked_at, funded)
                 VALUES (?, ?, ?, NULL, ?, ?, ?, ?, NULL, 0)",
                params![
                    "ki1",
                    "tok_share_old1",
                    issuer,
                    now + 3600,
                    400i64,
                    100i64,
                    now
                ],
            )
            .unwrap();
        }

        let report = migrate_unfunded_share_keys(&pool).unwrap();
        assert_eq!(report.funded_fully, 1);
        assert_eq!(report.funded_partially, 0);
        assert_eq!(report.total_debited_credits, 300); // budget 400 - consumed 100
                                                       // Issuer debited by owed amount.
        assert_eq!(get_balance(&pool, issuer).balance_credits, 700);

        // Idempotent: running again is a no-op.
        let again = migrate_unfunded_share_keys(&pool).unwrap();
        assert_eq!(
            again.funded_fully + again.funded_partially + again.skipped_revoked,
            0
        );
        assert_eq!(get_balance(&pool, issuer).balance_credits, 700);
    }

    #[test]
    fn migrate_shrinks_budget_when_issuer_cant_cover() {
        let pool = open_in_memory().unwrap();
        let issuer = "alice";
        upsert_device(&pool, issuer).unwrap();
        record_bonus(&pool, issuer, 50).unwrap();

        let now = unix_now();
        {
            let conn = pool.lock();
            conn.execute(
                "INSERT INTO share_keys
                 (key_id, token, issuer_device_id, label, expires_at,
                  budget_credits, consumed_credits, created_at, revoked_at, funded)
                 VALUES (?, ?, ?, NULL, ?, ?, ?, ?, NULL, 0)",
                params![
                    "ki2",
                    "tok_share_old2",
                    issuer,
                    now + 3600,
                    1_000i64,
                    10i64,
                    now
                ],
            )
            .unwrap();
        }

        let report = migrate_unfunded_share_keys(&pool).unwrap();
        assert_eq!(report.funded_partially, 1);
        assert_eq!(report.total_debited_credits, 50);
        // Shrunk by (owed 990) - (debit 50) = 940.
        assert_eq!(report.total_shrunk_credits, 940);
        // Issuer drained to 0; pool budget reduced to consumed+50 = 60.
        assert_eq!(get_balance(&pool, issuer).balance_credits, 0);
        let resolved = resolve_share_key(&pool, "tok_share_old2").unwrap().unwrap();
        assert_eq!(resolved.budget_credits, 60);
        assert_eq!(resolved.remaining(), 50);
    }

    #[test]
    fn migrate_skips_revoked_and_expired_keys() {
        let pool = open_in_memory().unwrap();
        let issuer = "alice";
        upsert_device(&pool, issuer).unwrap();
        record_bonus(&pool, issuer, 1_000).unwrap();
        let before = get_balance(&pool, issuer).balance_credits;

        let now = unix_now();
        {
            let conn = pool.lock();
            // Revoked — funded=0 but should be skipped (no debit).
            conn.execute(
                "INSERT INTO share_keys
                 (key_id, token, issuer_device_id, label, expires_at,
                  budget_credits, consumed_credits, created_at, revoked_at, funded)
                 VALUES (?, ?, ?, NULL, ?, ?, 0, ?, ?, 0)",
                params![
                    "kr",
                    "tok_share_rev",
                    issuer,
                    now + 3600,
                    500i64,
                    now,
                    now - 1
                ],
            )
            .unwrap();
            // Already-expired.
            conn.execute(
                "INSERT INTO share_keys
                 (key_id, token, issuer_device_id, label, expires_at,
                  budget_credits, consumed_credits, created_at, revoked_at, funded)
                 VALUES (?, ?, ?, NULL, ?, ?, 0, ?, NULL, 0)",
                params!["ke", "tok_share_exp", issuer, now - 1, 500i64, now - 10],
            )
            .unwrap();
        }

        let report = migrate_unfunded_share_keys(&pool).unwrap();
        assert_eq!(report.skipped_revoked, 2);
        assert_eq!(report.total_debited_credits, 0);
        // Issuer balance unchanged.
        assert_eq!(get_balance(&pool, issuer).balance_credits, before);
    }

    type ContributionRow = (String, i64, i64, Option<i64>, Option<String>);

    fn contribution_rows(pool: &DbPool, key_id: &str) -> Vec<ContributionRow> {
        let conn = pool.lock();
        let mut stmt = conn
            .prepare(
                "SELECT funder_device_id, funded_credits, remaining_credits, refunded_at, refund_reason
                 FROM share_key_contributions
                 WHERE key_id = ?
                 ORDER BY created_at ASC, contribution_id ASC",
            )
            .unwrap();
        stmt.query_map([key_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    }

    #[test]
    fn mint_share_key_creates_funding_id_and_initial_contribution() {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, "issuer").unwrap();
        record_bonus(&pool, "issuer", 250).unwrap();

        let minted = mint_share_key(&pool, "issuer", Some("demo"), 3600, 250).unwrap();
        assert!(minted.funding_id.starts_with("skf_"));

        let rows = contribution_rows(&pool, &minted.key_id);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "issuer");
        assert_eq!(rows[0].1, 250);
        assert_eq!(rows[0].2, 250);

        let listed = list_share_keys(&pool, "issuer");
        assert_eq!(listed[0].funding_id, minted.funding_id);
        assert_eq!(listed[0].remaining_credits, 250);
    }

    #[test]
    fn transfer_to_share_key_adds_a_new_contribution() {
        let pool = open_in_memory().unwrap();
        for device in &["issuer", "donor"] {
            upsert_device(&pool, device).unwrap();
        }
        record_bonus(&pool, "issuer", 100).unwrap();
        record_bonus(&pool, "donor", 75).unwrap();

        let minted = mint_share_key(&pool, "issuer", None, 3600, 100).unwrap();
        let receipt = transfer_to_share_key(&pool, "donor", &minted.funding_id, 75).unwrap();

        assert_eq!(receipt.budget_credits, 175);
        assert_eq!(receipt.remaining_credits, 175);
        assert_eq!(receipt.sender_balance_credits, 0);

        let rows = contribution_rows(&pool, &minted.key_id);
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .any(|row| row.0 == "issuer" && row.1 == 100 && row.2 == 100));
        assert!(rows
            .iter()
            .any(|row| row.0 == "donor" && row.1 == 75 && row.2 == 75));
    }

    #[test]
    fn transfer_to_share_key_rejects_insufficient_balance_without_mutation() {
        let pool = open_in_memory().unwrap();
        for device in &["issuer", "donor"] {
            upsert_device(&pool, device).unwrap();
        }
        record_bonus(&pool, "issuer", 100).unwrap();
        record_bonus(&pool, "donor", 10).unwrap();

        let minted = mint_share_key(&pool, "issuer", None, 3600, 100).unwrap();
        let err = transfer_to_share_key(&pool, "donor", &minted.funding_id, 50).unwrap_err();
        assert_eq!(
            err,
            FundShareKeyError::InsufficientBalance {
                balance: 10,
                required: 50,
            }
        );

        assert_eq!(get_balance(&pool, "donor").balance_credits, 10);
        let rows = contribution_rows(&pool, &minted.key_id);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2, 100);
    }

    #[test]
    fn pro_rata_spend_uses_largest_remainder_with_oldest_tiebreak() {
        let pool = open_in_memory().unwrap();
        for device in &["issuer", "donor"] {
            upsert_device(&pool, device).unwrap();
        }
        record_bonus(&pool, "issuer", 100).unwrap();
        record_bonus(&pool, "donor", 100).unwrap();

        let minted = mint_share_key(&pool, "issuer", None, 3600, 100).unwrap();
        transfer_to_share_key(&pool, "donor", &minted.funding_id, 100).unwrap();
        {
            let conn = pool.lock();
            conn.execute(
                "UPDATE share_key_contributions
                 SET created_at = created_at + 1
                 WHERE key_id = ? AND funder_device_id = 'donor'",
                params![&minted.key_id],
            )
            .unwrap();
        }

        let mut conn = pool.lock();
        let tx = conn.transaction().unwrap();
        apply_pro_rata_share_key_spend_tx(&tx, &minted.key_id, 1).unwrap();
        tx.commit().unwrap();
        drop(conn);

        let rows = contribution_rows(&pool, &minted.key_id);
        assert_eq!(rows[0].0, "issuer");
        assert_eq!(rows[0].2, 99);
        assert_eq!(rows[1].0, "donor");
        assert_eq!(rows[1].2, 100);
    }

    #[test]
    fn revoke_refunds_each_funder_not_just_the_issuer() {
        let pool = open_in_memory().unwrap();
        for device in &["issuer", "donor", "provider"] {
            upsert_device(&pool, device).unwrap();
        }
        record_bonus(&pool, "issuer", 100).unwrap();
        record_bonus(&pool, "donor", 100).unwrap();

        let minted = mint_share_key(&pool, "issuer", None, 3600, 100).unwrap();
        transfer_to_share_key(&pool, "donor", &minted.funding_id, 100).unwrap();
        settle_request(
            &pool,
            &ConsumerPrincipal::Share {
                issuer_device_id: "issuer".into(),
                key_id: minted.key_id.clone(),
            },
            Some("provider"),
            &["provider".into()],
            60,
            "req-refund",
            "gemma",
        )
        .unwrap();

        assert!(revoke_share_key(&pool, "issuer", &minted.key_id).unwrap());
        assert_eq!(get_balance(&pool, "issuer").balance_credits, 70);
        assert_eq!(get_balance(&pool, "donor").balance_credits, 70);

        let rows = contribution_rows(&pool, &minted.key_id);
        assert_eq!(rows[0].2, 0);
        assert_eq!(rows[1].2, 0);
        assert_eq!(rows[0].4.as_deref(), Some("revoked"));
        assert_eq!(rows[1].4.as_deref(), Some("revoked"));
    }

    #[test]
    fn refund_expired_share_keys_is_idempotent() {
        let pool = open_in_memory().unwrap();
        for device in &["issuer", "donor"] {
            upsert_device(&pool, device).unwrap();
        }
        record_bonus(&pool, "issuer", 100).unwrap();
        record_bonus(&pool, "donor", 40).unwrap();

        let minted = mint_share_key(&pool, "issuer", None, 3600, 100).unwrap();
        transfer_to_share_key(&pool, "donor", &minted.funding_id, 40).unwrap();
        {
            let conn = pool.lock();
            conn.execute(
                "UPDATE share_keys SET expires_at = ? WHERE key_id = ?",
                params![unix_now() - 1, &minted.key_id],
            )
            .unwrap();
        }

        let report = refund_expired_share_keys(&pool).unwrap();
        assert_eq!(report.keys_closed, 1);
        assert_eq!(report.contributions_refunded, 2);
        assert_eq!(report.credits_refunded, 140);
        assert_eq!(get_balance(&pool, "issuer").balance_credits, 100);
        assert_eq!(get_balance(&pool, "donor").balance_credits, 40);

        let again = refund_expired_share_keys(&pool).unwrap();
        assert_eq!(again, ExpiredShareKeyRefundReport::default());
    }

    #[test]
    fn backfill_funded_share_keys_adds_funding_id_and_contribution() {
        let pool = open_in_memory().unwrap();
        let issuer = "issuer";
        upsert_device(&pool, issuer).unwrap();
        let now = unix_now();
        {
            let conn = pool.lock();
            conn.execute(
                "INSERT INTO share_keys
                 (key_id, token, issuer_device_id, label, expires_at, budget_credits,
                  consumed_credits, created_at, revoked_at, funded, funding_id, refunds_settled_at)
                 VALUES (?, ?, ?, NULL, ?, ?, ?, ?, NULL, 1, NULL, NULL)",
                params![
                    "kb1",
                    "tok_share_backfill",
                    issuer,
                    now + 3600,
                    100i64,
                    30i64,
                    now
                ],
            )
            .unwrap();
        }

        let report = backfill_funded_share_key_contributions(&pool).unwrap();
        assert_eq!(report.keys_backfilled, 1);
        assert_eq!(report.funding_ids_backfilled, 1);
        let listed = list_share_keys(&pool, issuer);
        assert_eq!(listed[0].remaining_credits, 70);
        assert!(listed[0].funding_id.starts_with("skf_"));
        let rows = contribution_rows(&pool, "kb1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2, 70);
    }

    #[test]
    fn migrate_unfunded_share_keys_creates_contribution_rows() {
        let pool = open_in_memory().unwrap();
        let issuer = "issuer";
        upsert_device(&pool, issuer).unwrap();
        record_bonus(&pool, issuer, 500).unwrap();
        let now = unix_now();
        {
            let conn = pool.lock();
            conn.execute(
                "INSERT INTO share_keys
                 (key_id, token, issuer_device_id, label, expires_at, budget_credits,
                  consumed_credits, created_at, revoked_at, funded, funding_id, refunds_settled_at)
                 VALUES (?, ?, ?, NULL, ?, ?, ?, ?, NULL, 0, NULL, NULL)",
                params![
                    "km1",
                    "tok_share_migrate",
                    issuer,
                    now + 3600,
                    400i64,
                    100i64,
                    now
                ],
            )
            .unwrap();
        }

        let report = migrate_unfunded_share_keys(&pool).unwrap();
        assert_eq!(report.funded_fully, 1);
        let listed = list_share_keys(&pool, issuer);
        assert_eq!(listed[0].remaining_credits, 300);
        assert!(listed[0].funding_id.starts_with("skf_"));
        let rows = contribution_rows(&pool, "km1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, 300);
        assert_eq!(rows[0].2, 300);
    }

    fn seed_account_with_balance(account: &str, device: &str, credits: i64) -> DbPool {
        let pool = open_in_memory().unwrap();
        upsert_device(&pool, device).unwrap();
        link_device_to_account(&pool, device, account, &AccountLinkMetadata::default()).unwrap();
        // Fund the account wallet directly via the SQL path used by deposits.
        let conn = pool.lock();
        conn.execute(
            "UPDATE account_wallets SET balance_credits = ?, updated_at = ?
             WHERE account_user_id = ?",
            params![credits, unix_now(), account],
        )
        .unwrap();
        drop(conn);
        pool
    }

    #[test]
    fn api_key_settle_debits_account_and_attributes_usage() {
        use crate::api_keys::{create_api_key, get_api_key, CreateApiKeyParams};
        let pool = seed_account_with_balance("acc-1", "device-1", 10_000);
        let minted = create_api_key(
            &pool,
            "acc-1",
            CreateApiKeyParams {
                name: Some("primary".into()),
                ..Default::default()
            },
        )
        .unwrap();

        // Provider device must exist before earning.
        upsert_device(&pool, "provider").unwrap();

        settle_request(
            &pool,
            &ConsumerPrincipal::Account {
                account_user_id: "acc-1".into(),
                api_key_id: Some(minted.public.key_id.clone()),
            },
            Some("provider"),
            &["provider".to_string()],
            100,
            "req-key-1",
            "kimi",
        )
        .unwrap();

        let snapshot = credits_snapshot(&pool, "acc-1").unwrap();
        assert_eq!(snapshot.balance_credits, 10_000 - 100);
        assert_eq!(snapshot.total_usage_credits, 100);

        let key = get_api_key(&pool, "acc-1", &minted.public.key_id).unwrap();
        assert_eq!(key.usage_credits, 100);

        // Provider got 70% of 100 = 70.
        assert_eq!(get_balance(&pool, "provider").balance_credits, 70);
        // No peers online so 25% rolls into ops along with the 5%.
        assert_eq!(get_balance(&pool, "__ops__").balance_credits, 30);
    }

    #[test]
    fn api_key_credit_limit_caps_settlement() {
        use crate::api_keys::{create_api_key, get_api_key, CreateApiKeyParams};
        let pool = seed_account_with_balance("acc-2", "device-2", 10_000);
        let minted = create_api_key(
            &pool,
            "acc-2",
            CreateApiKeyParams {
                name: Some("capped".into()),
                credit_limit: Some(50),
                ..Default::default()
            },
        )
        .unwrap();
        upsert_device(&pool, "provider").unwrap();

        // First settlement at cost=40 fits under the limit.
        settle_request(
            &pool,
            &ConsumerPrincipal::Account {
                account_user_id: "acc-2".into(),
                api_key_id: Some(minted.public.key_id.clone()),
            },
            Some("provider"),
            &["provider".to_string()],
            40,
            "req-cap-1",
            "kimi",
        )
        .unwrap();

        // Second settlement at cost=30 should be capped to 10 by the limit.
        settle_request(
            &pool,
            &ConsumerPrincipal::Account {
                account_user_id: "acc-2".into(),
                api_key_id: Some(minted.public.key_id.clone()),
            },
            Some("provider"),
            &["provider".to_string()],
            30,
            "req-cap-2",
            "kimi",
        )
        .unwrap();

        let key = get_api_key(&pool, "acc-2", &minted.public.key_id).unwrap();
        assert_eq!(key.usage_credits, 50);
        let snap = credits_snapshot(&pool, "acc-2").unwrap();
        assert_eq!(snap.total_usage_credits, 50);
    }

    /// Every credit row and balance, without times and with api key ids
    /// replaced by their names, one per line.
    fn credit_state(pool: &DbPool) -> String {
        let conn = pool.lock();
        let mut out = String::new();
        for sql in [
            "SELECT 'account_ledger', l.id, l.account_user_id, l.asset, l.amount, l.type,
                    l.device_id, REPLACE(l.note, COALESCE(l.api_key_id, 'no key'), 'KEY'), k.name
             FROM account_ledger l LEFT JOIN api_keys k ON k.key_id = l.api_key_id ORDER BY l.id",
            "SELECT 'ledger', l.id, l.device_id, l.type, l.amount, l.ref_request_id,
                    CASE WHEN l.note LIKE 'api_key:%'
                         THEN 'api_key:KEY' || SUBSTR(l.note, INSTR(l.note, ' ')) ELSE l.note END
             FROM ledger l ORDER BY l.id",
            "SELECT 'balances', device_id, balance, total_earned, total_spent
             FROM balances ORDER BY device_id",
            "SELECT 'account_wallets', account_user_id, balance_credits, usdc_cents
             FROM account_wallets ORDER BY account_user_id",
            "SELECT 'api_keys', name, credit_limit, usage_credits FROM api_keys ORDER BY name",
            "SELECT 'mint_pool', total_minted, remaining FROM mint_pool",
        ] {
            let mut stmt = conn.prepare(sql).unwrap();
            let columns = stmt.column_count();
            let mut rows = stmt.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                let cells: Vec<String> = (0..columns)
                    .map(|i| match row.get_ref(i).unwrap() {
                        rusqlite::types::ValueRef::Integer(n) => n.to_string(),
                        rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into(),
                        _ => "-".to_string(),
                    })
                    .collect();
                out.push_str(&cells.join(" | "));
                out.push('\n');
            }
        }
        out
    }

    /// An account with a wallet of `credits`, one unlimited key and one with
    /// a limit of 50, two suppliers and nothing else.
    fn account_with_keys(credits: i64) -> (DbPool, String, String) {
        use crate::api_keys::{create_api_key, CreateApiKeyParams};
        let pool = seed_account_with_balance("acc", "own-device", 0);
        record_account_bonus(&pool, "acc", credits, None, "seed").unwrap();
        for device_id in ["supplier", "peer"] {
            upsert_device(&pool, device_id).unwrap();
        }
        let key = |name: &str, credit_limit| {
            let params = CreateApiKeyParams {
                name: Some(name.into()),
                credit_limit,
                ..Default::default()
            };
            create_api_key(&pool, "acc", params).unwrap().public.key_id
        };
        let (open, limited) = (key("open", None), key("limited", Some(50)));
        (pool, open, limited)
    }

    fn settle_as_account(pool: &DbPool, key_id: Option<&str>, cost: i64, request_id: &str) {
        settle_request(
            pool,
            &ConsumerPrincipal::Account {
                account_user_id: "acc".into(),
                api_key_id: key_id.map(str::to_string),
            },
            Some("supplier"),
            &["supplier".to_string(), "peer".to_string()],
            cost,
            request_id,
            "model-a",
        )
        .unwrap();
    }

    /// What `account_without_a_sponsorship_settles_as_it_always_did` left on
    /// main before sponsorships existed (95da46c), row for row.
    const ORDINARY_ACCOUNT_BEFORE_SPONSORSHIPS: &str = "\
account_ledger | 1 | acc | credits | 1000 | BONUS | - | seed | -
account_ledger | 2 | acc | credits | -333 | SPENT | - | api_key:KEY model=model-a | open
account_ledger | 3 | acc | credits | -40 | SPENT | - | api_key:KEY model=model-a | limited
account_ledger | 4 | acc | credits | -10 | SPENT | - | api_key:KEY model=model-a shortfall=30 | limited
account_ledger | 5 | acc | credits | -101 | SPENT | - | model=model-a | -
account_ledger | 6 | acc | credits | -516 | SPENT | - | api_key:KEY model=model-a shortfall=9483 | open
account_ledger | 7 | acc | credits | 0 | SPENT | - | api_key:KEY model=model-a shortfall=7 | open
ledger | 1 | supplier | DIRECT_EARN | 233 | r1 | api_key:KEY model=model-a
ledger | 2 | peer | AVAILABILITY_EARN | 83 | r1 | api_key:KEY model=model-a
ledger | 3 | __ops__ | OPS_FEE | 17 | r1 | api_key:KEY model=model-a
ledger | 4 | supplier | DIRECT_EARN | 28 | r2 | api_key:KEY model=model-a
ledger | 5 | peer | AVAILABILITY_EARN | 10 | r2 | api_key:KEY model=model-a
ledger | 6 | __ops__ | OPS_FEE | 2 | r2 | api_key:KEY model=model-a
ledger | 7 | supplier | DIRECT_EARN | 7 | r3 | api_key:KEY model=model-a shortfall=30
ledger | 8 | peer | AVAILABILITY_EARN | 2 | r3 | api_key:KEY model=model-a shortfall=30
ledger | 9 | __ops__ | OPS_FEE | 1 | r3 | api_key:KEY model=model-a shortfall=30
ledger | 10 | supplier | DIRECT_EARN | 70 | r4 | model=model-a
ledger | 11 | peer | AVAILABILITY_EARN | 25 | r4 | model=model-a
ledger | 12 | __ops__ | OPS_FEE | 6 | r4 | model=model-a
ledger | 13 | supplier | DIRECT_EARN | 361 | r5 | api_key:KEY model=model-a shortfall=9483
ledger | 14 | peer | AVAILABILITY_EARN | 129 | r5 | api_key:KEY model=model-a shortfall=9483
ledger | 15 | __ops__ | OPS_FEE | 26 | r5 | api_key:KEY model=model-a shortfall=9483
balances | __ops__ | 52 | 52 | 0
balances | own-device | 0 | 0 | 0
balances | peer | 249 | 249 | 0
balances | supplier | 699 | 699 | 0
account_wallets | acc | 0 | 0
api_keys | limited | 50 | 50
api_keys | open | - | 849
mint_pool | 1000000000 | 999999000
";

    #[test]
    fn account_without_a_sponsorship_settles_as_it_always_did() {
        let (pool, open, limited) = account_with_keys(1_000);
        settle_as_account(&pool, Some(&open), 333, "r1");
        settle_as_account(&pool, Some(&limited), 40, "r2");
        // Over the key's limit, without a key, over the balance, empty.
        settle_as_account(&pool, Some(&limited), 40, "r3");
        settle_as_account(&pool, None, 101, "r4");
        settle_as_account(&pool, Some(&open), 9_999, "r5");
        settle_as_account(&pool, Some(&open), 7, "r6");
        settle_as_account(&pool, Some(&open), 0, "r7");
        let state = credit_state(&pool);
        assert_eq!(state, ORDINARY_ACCOUNT_BEFORE_SPONSORSHIPS, "\n{state}");
    }

    fn sponsor(pool: &DbPool, ceiling: Option<i64>) {
        sponsorships::set(pool, sponsorships::AccountName::Id("acc"), ceiling, "test").unwrap();
    }

    /// The amount and note of the account's rows of one type, oldest first.
    fn account_rows(pool: &DbPool, type_: &str) -> Vec<(i64, String)> {
        let conn = pool.lock();
        let mut stmt = conn
            .prepare(
                "SELECT amount, note FROM account_ledger
                 WHERE account_user_id = 'acc' AND type = ? ORDER BY id",
            )
            .unwrap();
        stmt.query_map([type_], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Everything but the account's own wallet, and the credits Teale created
    /// for the request, is what the same request leaves for a paying account.
    #[test]
    fn sponsored_request_with_an_empty_wallet_differs_from_a_paid_one_only_by_its_mint() {
        let (paid, paid_key, _) = account_with_keys(1_000);
        settle_as_account(&paid, Some(&paid_key), 333, "r1");
        let (pool, key, _) = account_with_keys(0);
        sponsor(&pool, Some(1_000));
        settle_as_account(&pool, Some(&key), 333, "r1");

        assert_eq!(account_balance_credits(&pool, "acc"), 0);
        // 70 percent to the supplier, 25 to the peer, the rest to Teale.
        assert_eq!(get_balance(&pool, "supplier").balance_credits, 233);
        assert_eq!(get_balance(&pool, "peer").balance_credits, 83);
        assert_eq!(get_balance(&pool, "__ops__").balance_credits, 17);
        let usage = crate::api_keys::get_api_key(&pool, "acc", &key).unwrap();
        assert_eq!(usage.usage_credits, 333);

        let only_in = |a: &str, b: &str| -> Vec<String> {
            let known: Vec<&str> = b.lines().collect();
            let new = a.lines().filter(|line| !known.contains(line));
            new.map(str::to_string).collect()
        };
        let (paid, sponsored) = (credit_state(&paid), credit_state(&pool));
        assert_eq!(
            only_in(&sponsored, &paid),
            [
                "account_ledger | 1 | acc | credits | 0 | BONUS | - | seed | -",
                "account_ledger | 2 | acc | credits | 333 | SPONSOR_MINT | - | request:r1 | -",
                "account_ledger | 3 | acc | credits | -333 | SPENT | - | api_key:KEY model=model-a | open",
                "account_wallets | acc | 0 | 0",
                "mint_pool | 1000000000 | 999999667",
            ]
        );
        assert_eq!(
            only_in(&paid, &sponsored),
            [
                "account_ledger | 1 | acc | credits | 1000 | BONUS | - | seed | -",
                "account_ledger | 2 | acc | credits | -333 | SPENT | - | api_key:KEY model=model-a | open",
                "account_wallets | acc | 667 | 0",
                "mint_pool | 1000000000 | 999999000",
            ]
        );
    }

    #[test]
    fn sponsored_settlement_leaves_the_accounts_own_credit_alone() {
        let (pool, key, _) = account_with_keys(100);
        sponsor(&pool, Some(1_000));
        settle_as_account(&pool, Some(&key), 60, "r1");
        settle_as_account(&pool, None, 500, "r2");
        assert_eq!(account_balance_credits(&pool, "acc"), 100);
        assert_eq!(
            account_rows(&pool, "SPONSOR_MINT"),
            [(60, "request:r1".into()), (500, "request:r2".into())]
        );
    }

    #[test]
    fn sponsored_settlement_stops_at_the_ceiling() {
        // The wallet could pay, but past the ceiling nothing pays.
        let (pool, key, _) = account_with_keys(5_000);
        sponsor(&pool, Some(100));
        settle_as_account(&pool, Some(&key), 70, "r1");
        settle_as_account(&pool, Some(&key), 70, "r2");
        settle_as_account(&pool, Some(&key), 70, "r3");
        let note = |rest: &str| format!("api_key:{key} model=model-a{rest}");
        assert_eq!(
            account_rows(&pool, "SPENT"),
            [
                (-70, note("")),
                (-30, note(" shortfall=40")),
                (0, note(" shortfall=70")),
            ]
        );
        assert_eq!(
            account_rows(&pool, "SPONSOR_MINT"),
            [(70, "request:r1".into()), (30, "request:r2".into())]
        );
        assert_eq!(account_balance_credits(&pool, "acc"), 5_000);
        assert_eq!(get_balance(&pool, "supplier").balance_credits, 49 + 21);
    }

    #[test]
    fn requests_racing_the_last_credits_never_pass_the_ceiling() {
        for _ in 0..20 {
            let (pool, key, _) = account_with_keys(0);
            sponsor(&pool, Some(100));
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|scope| {
                for i in 0..4 {
                    let (pool, key, start) = (&pool, &key, &start);
                    scope.spawn(move || {
                        start.wait();
                        settle_as_account(pool, Some(key), 60, &format!("r{i}"));
                    });
                }
            });
            let amounts = |type_| -> Vec<i64> {
                let rows = account_rows(&pool, type_);
                rows.into_iter().map(|(amount, _)| amount).collect()
            };
            assert_eq!(amounts("SPENT"), [-60, -40, 0, 0]);
            assert_eq!(amounts("SPONSOR_MINT"), [60, 40]);
            assert_eq!(account_balance_credits(&pool, "acc"), 0);
        }
    }

    #[test]
    fn a_keys_own_limit_still_caps_a_sponsored_request() {
        let (pool, _, limited) = account_with_keys(0);
        sponsor(&pool, Some(1_000));
        settle_as_account(&pool, Some(&limited), 40, "r1");
        settle_as_account(&pool, Some(&limited), 40, "r2");
        settle_as_account(&pool, Some(&limited), 40, "r3");
        let amounts: Vec<i64> = account_rows(&pool, "SPENT").iter().map(|r| r.0).collect();
        assert_eq!(amounts, [-40, -10, 0]);
        assert_eq!(account_rows(&pool, "SPONSOR_MINT").len(), 2);
        assert_eq!(account_balance_credits(&pool, "acc"), 0);
        // The key is spent, the account is not.
        settle_as_account(&pool, None, 40, "r4");
        assert_eq!(account_rows(&pool, "SPONSOR_MINT").len(), 3);
    }

    #[test]
    fn a_lifted_account_pays_from_its_wallet_again() {
        let (pool, key, _) = account_with_keys(50);
        sponsor(&pool, Some(1_000));
        settle_as_account(&pool, Some(&key), 200, "r1");
        assert_eq!(account_balance_credits(&pool, "acc"), 50);
        sponsor(&pool, None);
        settle_as_account(&pool, Some(&key), 200, "r2");
        assert_eq!(account_balance_credits(&pool, "acc"), 0);
        assert_eq!(account_rows(&pool, "SPONSOR_MINT").len(), 1);
        let (amount, note) = account_rows(&pool, "SPENT").pop().unwrap();
        assert_eq!(amount, -50);
        assert!(note.ends_with("shortfall=150"), "{note}");
    }

    /// The provider path has its own settlement and no check before it: a
    /// sponsorship does not reach it, the account's wallet pays as before.
    #[test]
    fn centralized_provider_spend_is_not_sponsored() {
        let (pool, key, _) = account_with_keys(100);
        seed_provider_for_test(&pool, "prov");
        sponsor(&pool, Some(1_000));
        let consumer = ConsumerPrincipal::Account {
            account_user_id: "acc".into(),
            api_key_id: Some(key),
        };
        settle_provider_request(&pool, &consumer, "prov", 60, "r1", "model-a").unwrap();
        assert_eq!(account_balance_credits(&pool, "acc"), 40);
        assert_eq!(account_rows(&pool, "SPONSOR_MINT"), []);
        assert_eq!(sponsorships::remaining(&pool, "acc"), Some(1_000));
    }

    #[test]
    fn sponsor_supply_counts_credits_beyond_the_last_pool_balance() {
        let (pool, key, _) = account_with_keys(0);
        let seed = crate::db::INITIAL_MINT_POOL;
        admin_mint(&pool, "own-device", seed - 10, "grant").unwrap();
        sponsor(&pool, Some(100));

        // Cross zero, then settle again with the pool already empty.
        for (request, paid) in [("r1", 60), ("r2", 100)] {
            settle_as_account(&pool, Some(&key), 60, request);
            let snapshot = mint_pool_snapshot(&pool).unwrap();
            let owed = solvency_liabilities(&pool).unwrap();
            let ops = get_balance(&pool, "__ops__").balance_credits;
            let wallets = owed.account_credits + owed.device_credits + ops;
            assert_eq!(wallets, seed - 10 + paid);
            assert_eq!(snapshot.remaining, 0);
            assert_eq!(snapshot.total_minted - snapshot.remaining, wallets);
        }
    }

    #[test]
    fn sponsor_settlement_rolls_back_if_a_late_payout_fails() {
        let (pool, key, _) = account_with_keys(70);
        sponsor(&pool, Some(100));
        let before = credit_state(&pool);
        pool.lock()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_payout BEFORE INSERT ON ledger
                 WHEN NEW.type = 'OPS_FEE'
                 BEGIN SELECT RAISE(ABORT, 'payout unavailable'); END;",
            )
            .unwrap();
        let err = settle_request_account(
            &pool,
            "acc",
            Some(&key),
            Some("supplier"),
            &["peer".into()],
            100,
            "r1",
            "model-a",
        )
        .unwrap_err();
        assert!(err.to_string().contains("payout unavailable"));
        assert_eq!(credit_state(&pool), before);
    }

    /// The three views that audit the ledger still add up: every credit out
    /// of the mint pool lies in a wallet, every wallet is the sum of its
    /// rows, and the anchors cover and prove every device row.
    #[test]
    fn supply_and_anchors_add_up_after_sponsored_requests() {
        use crate::anchoring;
        let (pool, open, limited) = account_with_keys(500);
        admin_mint(&pool, "own-device", 1_000, "grant").unwrap();
        let assert_adds_up = |spent_by_teale: i64| {
            let liabilities = solvency_liabilities(&pool).unwrap();
            let ops = get_balance(&pool, "__ops__").balance_credits;
            let outstanding = liabilities.device_credits + liabilities.account_credits + ops;
            let mint = mint_pool_snapshot(&pool).unwrap();
            assert_eq!(outstanding, mint.total_minted - mint.remaining);
            assert_eq!(outstanding, 500 + 1_000 + spent_by_teale);
            let unequal: i64 = pool
                .lock()
                .query_row(
                    "SELECT (SELECT COUNT(*) FROM balances b WHERE balance !=
                                (SELECT COALESCE(SUM(amount), 0) FROM ledger
                                 WHERE device_id = b.device_id))
                          + (SELECT COUNT(*) FROM account_wallets w WHERE balance_credits !=
                                (SELECT COALESCE(SUM(amount), 0) FROM account_ledger
                                 WHERE account_user_id = w.account_user_id))",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(unequal, 0, "a wallet is not the sum of its rows");
        };
        let assert_anchored = |tx_signature: &str| {
            let anchor = anchoring::prepare_anchor(&pool).unwrap().unwrap().record;
            anchoring::confirm_anchor(&pool, anchor.id, tx_signature).unwrap();
            let (first, last) = (anchor.first_entry_id, anchor.last_entry_id);
            assert_eq!(anchor.entry_count, last - first + 1);
            for entry_id in first..=last {
                let found = anchoring::inclusion_proof(&pool, entry_id)
                    .unwrap()
                    .unwrap();
                let bytes = |text: &str| -> [u8; 32] {
                    hex::decode(text).unwrap().try_into().expect("32 bytes")
                };
                let (leaf, root) = (bytes(&found.entry_hash), bytes(&anchor.merkle_root));
                assert!(anchoring::verify_proof(&leaf, &found.proof, &root));
            }
            last
        };

        settle_as_account(&pool, Some(&open), 101, "own");
        assert_adds_up(0);
        let first_range = assert_anchored("tx-1");

        sponsor(&pool, Some(600));
        settle_as_account(&pool, Some(&open), 333, "r1");
        settle_as_account(&pool, Some(&limited), 60, "r2");
        settle_as_account(&pool, Some(&open), 500, "r3");
        assert_eq!(account_balance_credits(&pool, "acc"), 399);
        // 333, the key's 50 and the last 116: all that the ceiling of 600
        // left after the 101 of the same day.
        assert_adds_up(499);
        assert!(assert_anchored("tx-2") > first_range);
    }

    #[test]
    fn api_key_resolves_via_token_and_disabled_blocked() {
        use crate::api_keys::{
            create_api_key, resolve_api_key, update_api_key, CreateApiKeyParams, UpdateApiKeyParams,
        };
        let pool = seed_account_with_balance("acc-3", "device-3", 1_000);
        let minted = create_api_key(&pool, "acc-3", CreateApiKeyParams::default()).unwrap();

        let resolved = resolve_api_key(&pool, &minted.token).expect("must resolve");
        assert_eq!(resolved.account_user_id, "acc-3");
        assert!(!resolved.disabled);

        update_api_key(
            &pool,
            "acc-3",
            &minted.public.key_id,
            UpdateApiKeyParams {
                disabled: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        let after = resolve_api_key(&pool, &minted.token).unwrap();
        assert!(after.disabled);
    }

    #[test]
    fn api_key_delete_revokes_used_key_without_breaking_ledger_history() {
        use crate::api_keys::{create_api_key, delete_api_key, get_api_key, CreateApiKeyParams};
        let pool = seed_account_with_balance("acc-4", "device-4", 1_000);
        let minted = create_api_key(&pool, "acc-4", CreateApiKeyParams::default()).unwrap();
        upsert_device(&pool, "provider").unwrap();

        settle_request(
            &pool,
            &ConsumerPrincipal::Account {
                account_user_id: "acc-4".into(),
                api_key_id: Some(minted.public.key_id.clone()),
            },
            Some("provider"),
            &["provider".to_string()],
            25,
            "req-delete-used-key",
            "qwen",
        )
        .unwrap();

        delete_api_key(&pool, "acc-4", &minted.public.key_id).unwrap();
        let key = get_api_key(&pool, "acc-4", &minted.public.key_id).unwrap();
        assert!(key.disabled);
        assert_eq!(key.usage_credits, 25);
    }

    #[test]
    fn demand_weighting_reallocates_without_changing_total() {
        fn catalog_model(id: &str, aliases: &[&str]) -> crate::catalog::CatalogModel {
            crate::catalog::CatalogModel {
                id: id.to_string(),
                display_name: id.to_string(),
                owned_by: "test".to_string(),
                context_length: 8192,
                max_output_tokens: 4096,
                params_b: 8.0,
                pricing_prompt: "0.0000001".to_string(),
                pricing_completion: "0.0000002".to_string(),
                quantization: None,
                supported_parameters: vec![],
                description: None,
                aliases: aliases.iter().map(|a| a.to_string()).collect(),
                is_virtual: false,
                routing_tags: vec![],
                estimated_ttft_ms: None,
                estimated_tps: None,
                default_reasoning_effort: None,
            }
        }
        let catalog = vec![
            catalog_model("hot/model", &["hot-alias"]),
            catalog_model("cold/model", &[]),
        ];
        let recipients = vec![
            DripRecipient {
                device_id: "a".into(),
                credits: 10,
                model_id: Some("hot/model".into()),
            },
            DripRecipient {
                device_id: "b".into(),
                credits: 10,
                model_id: Some("cold/model".into()),
            },
            DripRecipient {
                device_id: "c".into(),
                credits: 4,
                model_id: Some("uncatalogued-x".into()),
            },
        ];
        // hot/model sees 90 requests (10 via its alias), cold/model 0, uncatalogued-x 10.
        let demand = vec![
            ("hot/model".to_string(), 80usize),
            ("hot-alias".to_string(), 10usize),
            ("uncatalogued-x".to_string(), 10usize),
        ];
        let out = apply_demand_weighting(recipients, &demand, &catalog);
        let total_in = 10 + 10 + 4;
        let total_out: i64 = out.iter().map(|r| r.credits).sum();
        // total is reallocated, not inflated (allow ±2 rounding drift)
        assert!(
            (total_out - total_in).abs() <= 2,
            "total {} -> {}",
            total_in,
            total_out
        );
        let hot = out.iter().find(|r| r.device_id == "a").unwrap().credits;
        let cold = out.iter().find(|r| r.device_id == "b").unwrap().credits;
        let uncatalogued = out.iter().find(|r| r.device_id == "c").unwrap().credits;
        // hot (90% of demand) earns much more than its 10-credit base share;
        // cold (0 demand) falls to ~the 5% floor; uncatalogued matches by raw id.
        assert!(hot > 15, "hot={}", hot);
        assert!(cold <= 2, "cold={}", cold);
        assert!(uncatalogued > 0, "uncatalogued={}", uncatalogued);

        // zero demand anywhere: flat pass-through (bootstrap behavior)
        let flat = apply_demand_weighting(
            vec![
                DripRecipient {
                    device_id: "a".into(),
                    credits: 10,
                    model_id: Some("hot/model".into()),
                },
                DripRecipient {
                    device_id: "b".into(),
                    credits: 10,
                    model_id: Some("cold/model".into()),
                },
            ],
            &[],
            &catalog,
        );
        assert_eq!(
            flat.iter().map(|r| r.credits).collect::<Vec<_>>(),
            vec![10, 10]
        );
    }
}

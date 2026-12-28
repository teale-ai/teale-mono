//! SQLite persistence for the gateway ledger.
//!
//! Single connection (WAL mode) guarded by a parking_lot::Mutex — fine for
//! our single-machine write volume. Migrations run at startup.

use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use rusqlite::Connection;

use crate::ledger;

pub type DbPool = Arc<Mutex<Connection>>;

pub const INITIAL_MINT_POOL: i64 = 1_000_000_000;

const MIGRATIONS: &[&str] = &[
    // 001_init.sql inlined
    r#"
    CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY);

    CREATE TABLE IF NOT EXISTS mint_pool (
        id INTEGER PRIMARY KEY CHECK(id = 1),
        total_minted INTEGER NOT NULL,
        remaining INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS devices (
        device_id TEXT PRIMARY KEY,
        username TEXT,
        first_seen INTEGER NOT NULL,
        last_seen INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS tokens (
        token TEXT PRIMARY KEY,
        device_id TEXT NOT NULL,
        expires_at INTEGER NOT NULL,
        FOREIGN KEY (device_id) REFERENCES devices(device_id)
    );

    CREATE INDEX IF NOT EXISTS idx_tokens_device ON tokens(device_id);

    CREATE TABLE IF NOT EXISTS challenges (
        device_id TEXT NOT NULL,
        nonce TEXT NOT NULL,
        expires_at INTEGER NOT NULL,
        PRIMARY KEY (device_id, nonce)
    );

    CREATE TABLE IF NOT EXISTS ledger (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        device_id TEXT NOT NULL,
        type TEXT NOT NULL,
        amount INTEGER NOT NULL,
        timestamp INTEGER NOT NULL,
        ref_request_id TEXT,
        note TEXT
    );

    CREATE INDEX IF NOT EXISTS idx_ledger_device_ts ON ledger(device_id, timestamp DESC);

    CREATE TABLE IF NOT EXISTS balances (
        device_id TEXT PRIMARY KEY,
        balance INTEGER NOT NULL DEFAULT 0,
        total_earned INTEGER NOT NULL DEFAULT 0,
        total_spent INTEGER NOT NULL DEFAULT 0
    );

    CREATE TABLE IF NOT EXISTS groups (
        id TEXT PRIMARY KEY,
        title TEXT NOT NULL,
        created_by TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS group_members (
        group_id TEXT NOT NULL,
        device_id TEXT NOT NULL,
        joined_at INTEGER NOT NULL,
        PRIMARY KEY (group_id, device_id)
    );

    CREATE INDEX IF NOT EXISTS idx_group_members_device ON group_members(device_id);

    CREATE TABLE IF NOT EXISTS group_messages (
        id TEXT PRIMARY KEY,
        group_id TEXT NOT NULL,
        sender_device_id TEXT NOT NULL,
        type TEXT NOT NULL,
        content TEXT NOT NULL,
        ref_message_id TEXT,
        timestamp INTEGER NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_group_messages_ts ON group_messages(group_id, timestamp);

    CREATE TABLE IF NOT EXISTS group_memory (
        id TEXT PRIMARY KEY,
        group_id TEXT NOT NULL,
        category TEXT,
        text TEXT NOT NULL,
        source_message_id TEXT,
        created_at INTEGER NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_group_memory_group ON group_memory(group_id);
    "#,
    // 002_share_keys.sql — temporary scoped bearer tokens for community previews.
    r#"
    CREATE TABLE IF NOT EXISTS share_keys (
        key_id TEXT PRIMARY KEY,
        token TEXT NOT NULL UNIQUE,
        issuer_device_id TEXT NOT NULL,
        label TEXT,
        expires_at INTEGER NOT NULL,
        budget_credits INTEGER NOT NULL CHECK(budget_credits > 0),
        consumed_credits INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        revoked_at INTEGER,
        FOREIGN KEY (issuer_device_id) REFERENCES devices(device_id)
    );

    CREATE INDEX IF NOT EXISTS idx_share_keys_issuer
        ON share_keys(issuer_device_id, created_at DESC);
    "#,
    // 003_share_keys_funded.sql — track whether a share key has been
    // pre-funded from the issuer's wallet. Existing rows default to 0 and are
    // brought forward by the startup `migrate_unfunded_share_keys` pass in
    // the ledger module.
    r#"
    ALTER TABLE share_keys ADD COLUMN funded INTEGER NOT NULL DEFAULT 0;
    "#,
    // 004_share_key_funding_ids.sql — add public funding ids and refund-settled
    // marker so share keys can receive third-party contributions safely.
    r#"
    ALTER TABLE share_keys ADD COLUMN funding_id TEXT;
    ALTER TABLE share_keys ADD COLUMN refunds_settled_at INTEGER;

    CREATE UNIQUE INDEX IF NOT EXISTS idx_share_keys_funding_id
        ON share_keys(funding_id)
        WHERE funding_id IS NOT NULL;
    "#,
    // 005_share_key_contributions.sql — per-funder contribution ledger for
    // share-key pools so refunds return to original funders.
    r#"
    CREATE TABLE IF NOT EXISTS share_key_contributions (
        contribution_id TEXT PRIMARY KEY,
        key_id TEXT NOT NULL,
        funder_device_id TEXT NOT NULL,
        funded_credits INTEGER NOT NULL CHECK(funded_credits > 0),
        remaining_credits INTEGER NOT NULL CHECK(remaining_credits >= 0),
        created_at INTEGER NOT NULL,
        refunded_at INTEGER,
        refund_reason TEXT,
        FOREIGN KEY (key_id) REFERENCES share_keys(key_id),
        FOREIGN KEY (funder_device_id) REFERENCES devices(device_id)
    );

    CREATE INDEX IF NOT EXISTS idx_share_key_contributions_key_created
        ON share_key_contributions(key_id, created_at, contribution_id);
    CREATE INDEX IF NOT EXISTS idx_share_key_contributions_funder_created
        ON share_key_contributions(funder_device_id, created_at, contribution_id);
    "#,
    // 006_account_wallets.sql — account-level balances backed by linked devices.
    r#"
    CREATE TABLE IF NOT EXISTS account_wallets (
        account_user_id TEXT PRIMARY KEY,
        display_name TEXT,
        phone TEXT,
        email TEXT,
        github_username TEXT,
        balance_credits INTEGER NOT NULL DEFAULT 0,
        usdc_cents INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS account_devices (
        device_id TEXT PRIMARY KEY,
        account_user_id TEXT NOT NULL,
        device_name TEXT,
        platform TEXT,
        linked_at INTEGER NOT NULL,
        last_seen INTEGER NOT NULL,
        FOREIGN KEY (device_id) REFERENCES devices(device_id) ON DELETE CASCADE,
        FOREIGN KEY (account_user_id) REFERENCES account_wallets(account_user_id) ON DELETE CASCADE
    );

    CREATE INDEX IF NOT EXISTS idx_account_devices_account
        ON account_devices(account_user_id, last_seen DESC);

    CREATE TABLE IF NOT EXISTS account_ledger (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        account_user_id TEXT NOT NULL,
        asset TEXT NOT NULL,
        amount INTEGER NOT NULL,
        type TEXT NOT NULL,
        timestamp INTEGER NOT NULL,
        device_id TEXT,
        note TEXT,
        FOREIGN KEY (account_user_id) REFERENCES account_wallets(account_user_id) ON DELETE CASCADE
    );

    CREATE INDEX IF NOT EXISTS idx_account_ledger_account_ts
        ON account_ledger(account_user_id, timestamp DESC);
    "#,
    // 007_availability_sessions.sql - active per-device availability accrual
    // that is flushed into a single ledger row when the session ends.
    r#"
    CREATE TABLE IF NOT EXISTS availability_sessions (
        device_id TEXT PRIMARY KEY,
        model_id TEXT,
        started_at INTEGER NOT NULL,
        last_accrued_at INTEGER NOT NULL,
        accrued_credits INTEGER NOT NULL DEFAULT 0,
        FOREIGN KEY (device_id) REFERENCES devices(device_id) ON DELETE CASCADE
    );
    "#,
    // 008_account_api_keys.sql — historical: was main's first cut at API keys
    // before the OpenRouter-parity rewrite. Kept as a no-op so user_version=8
    // is preserved for already-deployed DBs; the table itself is dropped in
    // migration 012 below in favour of the richer `api_keys` schema (hashed
    // tokens, roles, credit limits).
    r#"
    CREATE TABLE IF NOT EXISTS account_api_keys (
        key_id TEXT PRIMARY KEY,
        token TEXT NOT NULL UNIQUE,
        account_user_id TEXT NOT NULL,
        label TEXT,
        created_at INTEGER NOT NULL,
        last_used_at INTEGER,
        revoked_at INTEGER,
        FOREIGN KEY (account_user_id) REFERENCES account_wallets(account_user_id) ON DELETE CASCADE
    );

    CREATE INDEX IF NOT EXISTS idx_account_api_keys_account_created
        ON account_api_keys(account_user_id, created_at DESC);
    "#,
    // 009_providers.sql — centralized 3rd-party inference vendors that join
    // the Teale marketplace. Mirrors OpenRouter's onboarding shape: each
    // provider declares a model menu with USD-string pricing and exposes an
    // OpenAI-compatible (or Anthropic-compatible) inference endpoint. Earnings
    // accrue to provider_wallets via the 95/5 settlement path.
    r#"
    CREATE TABLE IF NOT EXISTS providers (
        provider_id TEXT PRIMARY KEY,
        slug TEXT NOT NULL UNIQUE,
        display_name TEXT NOT NULL,
        base_url TEXT NOT NULL,
        wire_format TEXT NOT NULL DEFAULT 'openai',
        auth_header_name TEXT NOT NULL DEFAULT 'Authorization',
        auth_secret_ref TEXT NOT NULL,
        status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('active','disabled','probation')),
        data_collection TEXT NOT NULL DEFAULT 'allow' CHECK(data_collection IN ('allow','deny')),
        zdr INTEGER NOT NULL DEFAULT 0,
        quantization TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS provider_models (
        provider_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        pricing_prompt_usd TEXT NOT NULL,
        pricing_completion_usd TEXT NOT NULL,
        pricing_request_usd TEXT,
        min_context INTEGER,
        context_length INTEGER NOT NULL,
        max_output_tokens INTEGER,
        supported_features TEXT,
        input_modalities TEXT,
        deprecation_date TEXT,
        PRIMARY KEY (provider_id, model_id),
        FOREIGN KEY (provider_id) REFERENCES providers(provider_id) ON DELETE CASCADE
    );

    CREATE INDEX IF NOT EXISTS idx_provider_models_model
        ON provider_models(model_id);

    CREATE TABLE IF NOT EXISTS provider_health (
        provider_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        window_started_at INTEGER NOT NULL,
        success_count INTEGER NOT NULL DEFAULT 0,
        failure_count INTEGER NOT NULL DEFAULT 0,
        ttft_p50_ms INTEGER,
        ttft_p90_ms INTEGER,
        ttft_p99_ms INTEGER,
        tps_p50 INTEGER,
        tps_p90 INTEGER,
        tps_p99 INTEGER,
        last_outage_at INTEGER,
        PRIMARY KEY (provider_id, model_id),
        FOREIGN KEY (provider_id) REFERENCES providers(provider_id) ON DELETE CASCADE
    );

    CREATE TABLE IF NOT EXISTS provider_wallets (
        provider_id TEXT PRIMARY KEY,
        balance_credits INTEGER NOT NULL DEFAULT 0,
        total_earned INTEGER NOT NULL DEFAULT 0,
        total_paid_out INTEGER NOT NULL DEFAULT 0,
        usdc_cents INTEGER NOT NULL DEFAULT 0,
        payout_threshold INTEGER NOT NULL DEFAULT 0,
        payout_destination TEXT,
        updated_at INTEGER NOT NULL,
        FOREIGN KEY (provider_id) REFERENCES providers(provider_id) ON DELETE CASCADE
    );

    CREATE TABLE IF NOT EXISTS provider_ledger (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        provider_id TEXT NOT NULL,
        type TEXT NOT NULL,
        amount INTEGER NOT NULL,
        timestamp INTEGER NOT NULL,
        ref_request_id TEXT,
        model_id TEXT,
        note TEXT,
        FOREIGN KEY (provider_id) REFERENCES providers(provider_id) ON DELETE CASCADE
    );

    CREATE INDEX IF NOT EXISTS idx_provider_ledger_provider_ts
        ON provider_ledger(provider_id, timestamp DESC);
    "#,
    // 010_account_onchain_wallets.sql - account-level deposit-backed Solana
    // redemption state. Credits remain the fast internal rail; only explicitly
    // deposited principal is redeemable as on-chain USDC.
    r#"
    ALTER TABLE account_wallets ADD COLUMN solana_address TEXT;
    ALTER TABLE account_wallets ADD COLUMN solana_enabled INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE account_wallets ADD COLUMN deposited_usdc_cents_total INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE account_wallets ADD COLUMN withdrawn_usdc_cents_total INTEGER NOT NULL DEFAULT 0;

    UPDATE account_wallets
    SET deposited_usdc_cents_total = usdc_cents
    WHERE deposited_usdc_cents_total = 0
      AND withdrawn_usdc_cents_total = 0
      AND usdc_cents > 0;

    CREATE TABLE IF NOT EXISTS account_onchain_deposits (
        deposit_id TEXT PRIMARY KEY,
        account_user_id TEXT NOT NULL,
        tx_signature TEXT NOT NULL UNIQUE,
        solana_address TEXT NOT NULL,
        source_address TEXT,
        amount_usdc_cents INTEGER NOT NULL CHECK(amount_usdc_cents > 0),
        amount_credits INTEGER NOT NULL CHECK(amount_credits > 0),
        created_at INTEGER NOT NULL,
        FOREIGN KEY (account_user_id) REFERENCES account_wallets(account_user_id) ON DELETE CASCADE
    );

    CREATE INDEX IF NOT EXISTS idx_account_onchain_deposits_account_created
        ON account_onchain_deposits(account_user_id, created_at DESC);

    CREATE TABLE IF NOT EXISTS account_withdrawals (
        withdrawal_id TEXT PRIMARY KEY,
        request_id TEXT NOT NULL UNIQUE,
        account_user_id TEXT NOT NULL,
        destination_address TEXT NOT NULL,
        amount_usdc_cents INTEGER NOT NULL CHECK(amount_usdc_cents > 0),
        amount_credits INTEGER NOT NULL CHECK(amount_credits > 0),
        status TEXT NOT NULL,
        tx_signature TEXT UNIQUE,
        created_at INTEGER NOT NULL,
        completed_at INTEGER,
        FOREIGN KEY (account_user_id) REFERENCES account_wallets(account_user_id) ON DELETE CASCADE
    );

    CREATE INDEX IF NOT EXISTS idx_account_withdrawals_account_created
        ON account_withdrawals(account_user_id, created_at DESC);
    "#,
    // 011_referrals.sql - invite codes and one-time join claims for device or
    // account onboarding bonuses.
    r#"
    CREATE TABLE IF NOT EXISTS referral_codes (
        code TEXT PRIMARY KEY,
        owner_kind TEXT NOT NULL,
        owner_device_id TEXT UNIQUE,
        owner_account_user_id TEXT UNIQUE,
        created_at INTEGER NOT NULL,
        FOREIGN KEY (owner_device_id) REFERENCES devices(device_id) ON DELETE CASCADE,
        FOREIGN KEY (owner_account_user_id) REFERENCES account_wallets(account_user_id) ON DELETE CASCADE
    );

    CREATE TABLE IF NOT EXISTS referral_claims (
        claim_id TEXT PRIMARY KEY,
        code TEXT NOT NULL,
        referrer_kind TEXT NOT NULL,
        referrer_id TEXT NOT NULL,
        referred_kind TEXT NOT NULL,
        referred_device_id TEXT UNIQUE,
        referred_account_user_id TEXT UNIQUE,
        referrer_bonus_credits INTEGER NOT NULL,
        referred_bonus_credits INTEGER NOT NULL,
        created_at INTEGER NOT NULL,
        FOREIGN KEY (code) REFERENCES referral_codes(code) ON DELETE CASCADE,
        FOREIGN KEY (referred_device_id) REFERENCES devices(device_id) ON DELETE CASCADE,
        FOREIGN KEY (referred_account_user_id) REFERENCES account_wallets(account_user_id) ON DELETE CASCADE
    );

    CREATE INDEX IF NOT EXISTS idx_referral_claims_code_created
        ON referral_claims(code, created_at DESC);
    "#,
    // 012_api_keys.sql - programmatic API keys scoped to an account. Live keys
    // can call inference; provisioning keys can additionally manage other keys.
    // Spend is debited from the owning account_wallet's credit balance and
    // attributed back to the key via api_keys.usage_credits + api_key_id on
    // account_ledger rows. Hashed at rest; the plaintext token is returned to
    // the user only at creation time.
    //
    // Drops the legacy `account_api_keys` table from migration 008 — that
    // earlier model used plaintext tokens and no spend limits; this richer
    // schema replaces it.
    r#"
    DROP TABLE IF EXISTS account_api_keys;

    CREATE TABLE IF NOT EXISTS api_keys (
        key_id TEXT PRIMARY KEY,
        account_user_id TEXT NOT NULL,
        key_hash TEXT NOT NULL UNIQUE,
        prefix TEXT NOT NULL,
        name TEXT,
        role TEXT NOT NULL CHECK(role IN ('live', 'provisioning')),
        credit_limit INTEGER,
        usage_credits INTEGER NOT NULL DEFAULT 0,
        disabled INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        last_used_at INTEGER,
        FOREIGN KEY (account_user_id) REFERENCES account_wallets(account_user_id) ON DELETE CASCADE
    );

    CREATE INDEX IF NOT EXISTS idx_api_keys_account_created
        ON api_keys(account_user_id, created_at DESC);

    ALTER TABLE account_ledger ADD COLUMN api_key_id TEXT REFERENCES api_keys(key_id);

    CREATE INDEX IF NOT EXISTS idx_account_ledger_api_key
        ON account_ledger(api_key_id, timestamp DESC);
    "#,
    // 013_pins.sql — Private Inference Networks control plane. The gateway is
    // coordination-only: membership, netmaps, scheduling metadata, usage COUNTS.
    // PIN paths never touch ledger/balances (see spec §8).
    r#"
    CREATE TABLE IF NOT EXISTS pins (
        pin_id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        join_code TEXT NOT NULL,
        join_code_generation INTEGER NOT NULL DEFAULT 1,
        owner_account_user_id TEXT NOT NULL,
        netmap_generation INTEGER NOT NULL DEFAULT 1,
        settings TEXT NOT NULL DEFAULT '{}',
        created_at INTEGER NOT NULL,
        deleted_at INTEGER,
        FOREIGN KEY (owner_account_user_id) REFERENCES account_wallets(account_user_id)
    );
    CREATE INDEX IF NOT EXISTS idx_pins_join_code ON pins(join_code) WHERE deleted_at IS NULL;

    CREATE TABLE IF NOT EXISTS pin_roles (
        pin_id TEXT NOT NULL,
        account_user_id TEXT NOT NULL,
        role TEXT NOT NULL CHECK(role IN ('admin','modelrator')),
        granted_by TEXT,
        granted_at INTEGER NOT NULL,
        PRIMARY KEY (pin_id, account_user_id),
        FOREIGN KEY (pin_id) REFERENCES pins(pin_id) ON DELETE CASCADE
    );

    CREATE TABLE IF NOT EXISTS pin_members (
        pin_id TEXT NOT NULL,
        device_id TEXT NOT NULL,
        node_pubkey TEXT NOT NULL,
        display_name TEXT,
        status TEXT NOT NULL CHECK(status IN ('pending','active','disabled','removed')),
        serves_models INTEGER NOT NULL DEFAULT 1,
        allow_remote_models INTEGER NOT NULL DEFAULT 1,
        endpoints TEXT NOT NULL DEFAULT '[]',
        requested_at INTEGER NOT NULL,
        approved_by TEXT,
        joined_at INTEGER,
        last_seen INTEGER,
        removed_at INTEGER,
        removed_by TEXT,
        PRIMARY KEY (pin_id, device_id),
        FOREIGN KEY (pin_id) REFERENCES pins(pin_id) ON DELETE CASCADE
    );
    CREATE INDEX IF NOT EXISTS idx_pin_members_device ON pin_members(device_id);

    CREATE TABLE IF NOT EXISTS pin_usage (
        pin_id TEXT NOT NULL,
        day TEXT NOT NULL,
        provider_device_id TEXT NOT NULL,
        consumer_device_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        requests INTEGER NOT NULL DEFAULT 0,
        tokens_in INTEGER NOT NULL DEFAULT 0,
        tokens_out INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (pin_id, day, provider_device_id, consumer_device_id, model_id),
        FOREIGN KEY (pin_id) REFERENCES pins(pin_id) ON DELETE CASCADE
    );

    CREATE TABLE IF NOT EXISTS pin_model_policy (
        pin_id TEXT NOT NULL,
        device_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        desired_state TEXT NOT NULL CHECK(desired_state IN ('loaded','downloaded','none')),
        set_by TEXT NOT NULL,
        set_at INTEGER NOT NULL,
        applied_state TEXT,
        applied_at INTEGER,
        last_error TEXT,
        PRIMARY KEY (pin_id, device_id, model_id),
        FOREIGN KEY (pin_id) REFERENCES pins(pin_id) ON DELETE CASCADE
    );
    "#,
    // 014_pin_usage_batches.sql — idempotency ledger for provider usage
    // reports. A device retrying a batch whose ack was lost must not double
    // count tokens; batch ids are remembered and replays dropped.
    r#"
    CREATE TABLE IF NOT EXISTS pin_usage_batches (
        pin_id TEXT NOT NULL,
        provider_device_id TEXT NOT NULL,
        batch_id TEXT NOT NULL,
        received_at INTEGER NOT NULL,
        PRIMARY KEY (pin_id, provider_device_id, batch_id),
        FOREIGN KEY (pin_id) REFERENCES pins(pin_id) ON DELETE CASCADE
    );
    "#,
    // 015_pin_member_loaded_models.sql — devices advertise their loaded
    // models on /sync; persisted so netmaps (and offline-LAN scheduling on
    // peers) reflect devices the live registry hasn't heard from.
    r#"
    ALTER TABLE pin_members ADD COLUMN loaded_models TEXT NOT NULL DEFAULT '[]';
    "#,
    // 016_pin_member_wg_pubkey.sql — X25519 static key for data-plane Noise
    // peer authentication. Distinct from node_pubkey (Ed25519): CryptoKit
    // reuses the Ed25519 seed as the X25519 scalar, so the public keys are
    // unrelated and must be advertised separately.
    r#"
    ALTER TABLE pin_members ADD COLUMN wg_pubkey TEXT NOT NULL DEFAULT '';
    "#,
    // 017_account_email_codes.sql — short-lived verified email login codes
    // for human accounts. This avoids depending on Supabase Auth email
    // delivery for the gateway account-wallet identity.
    r#"
    CREATE TABLE IF NOT EXISTS account_email_codes (
        id TEXT PRIMARY KEY,
        email TEXT NOT NULL,
        code_hash TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL,
        attempts INTEGER NOT NULL DEFAULT 0,
        consumed_at INTEGER
    );

    CREATE INDEX IF NOT EXISTS idx_account_email_codes_email_created
        ON account_email_codes(email, created_at DESC);
    "#,
    // 014_ledger_anchoring.sql — external verifiability for the credit ledger.
    // Hashes live in a side table so the money path (INSERT INTO ledger) stays
    // untouched; anchors are Merkle roots published to Solana by an
    // operator-signed memo transaction. See docs/ledger-verifiability.md.
    r#"
    CREATE TABLE IF NOT EXISTS ledger_entry_hashes (
        entry_id INTEGER PRIMARY KEY,
        entry_hash TEXT NOT NULL,
        chain_hash TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS ledger_anchors (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        created_at INTEGER NOT NULL,
        first_entry_id INTEGER NOT NULL,
        last_entry_id INTEGER NOT NULL,
        entry_count INTEGER NOT NULL,
        merkle_root TEXT NOT NULL,
        chain_tip TEXT NOT NULL,
        memo TEXT NOT NULL,
        status TEXT NOT NULL DEFAULT 'pending',
        tx_signature TEXT,
        confirmed_at INTEGER
    );

    CREATE INDEX IF NOT EXISTS idx_ledger_anchors_status ON ledger_anchors(status);
    "#,
    // 018_account_sessions.sql — passwordless gateway-native auth. Opaque
    // session tokens (SHA-256 hashed at rest) for human accounts, plus a
    // single-use magic-link token on email code rows. See
    // docs/passwordless-auth-migration.md.
    r#"
    CREATE TABLE IF NOT EXISTS account_sessions (
        id TEXT PRIMARY KEY,
        account_user_id TEXT NOT NULL,
        token_hash TEXT NOT NULL UNIQUE,
        created_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL,
        last_seen_at INTEGER NOT NULL,
        device_id TEXT,
        device_name TEXT,
        revoked_at INTEGER
    );

    CREATE INDEX IF NOT EXISTS idx_account_sessions_account
        ON account_sessions(account_user_id);

    ALTER TABLE account_email_codes ADD COLUMN link_token_hash TEXT;
    "#,
    // 019_pin_member_offers_exit.sql — a member device offers itself as a
    // SOCKS5 exit node for this network (Phase 1 exit-node data plane).
    // Device-sovereign: set by the device on /sync; surfaced in the signed
    // netmap so consumers can pick an exit. Independent of serves_models —
    // a relay-only device (e.g. a MacBook Air behind NAT) can be a
    // dedicated exit provider.
    r#"
    ALTER TABLE pin_members ADD COLUMN offers_exit INTEGER NOT NULL DEFAULT 0;
    "#,
    // 020_taylor_email_change.sql — one-shot account email change (the
    // founder's explicit request, Sep 5 2026): taylor@hou.vc ->
    // taylor@teale.com. account_user_id (the PK/FK everywhere) is untouched,
    // so sessions, devices, balances, and history all carry over; logging in
    // with the new email resolves the same account via the wallet lookup.
    // Guarded: no-op if a teale.com wallet row already exists (e.g. he
    // signed up fresh first) — that case needs a manual merge instead.
    r#"
    UPDATE account_wallets
       SET email = 'taylor@teale.com',
           updated_at = CAST(strftime('%s','now') AS INTEGER)
     WHERE email = 'taylor@hou.vc'
       AND NOT EXISTS (SELECT 1 FROM account_wallets WHERE email = 'taylor@teale.com');
    "#,
    // 021_merge_taylor_case_split_accounts.sql — one-shot merge of the
    // founder's case-duplicated accounts into the canonical UPPERCASE row
    // (the April-era account that owns the networks and holds the balance).
    // Three rows collapse into one:
    //   canonical  270E90AF-4661-4DF1-949B-1A0BA1F705EE (110,039,367 credits)
    //   dupe       270e90af-4661-4df1-949b-1a0ba1f705ee (779,922 credits,
    //              github taylorhou, the 5 current fleet devices)
    //   email-acct email:taylor@hou.vc (89,292 credits, owns pins 0CTOPUS
    //              2ba90751 + houdini 615b4d98, 3 api_keys, 1 session)
    // Also reverses the bogus 100,000-credit welcome bonus (account_ledger
    // id 104) that the case-split re-link minted onto the canonical row.
    // Guarded: every statement is keyed to these exact ids, so it is a no-op
    // on any other database. Pre-deploy backup: teale-backup-pre-021.db on
    // the gateway volume (integrity-checked).
    r#"
    UPDATE OR IGNORE account_devices SET account_user_id = '270E90AF-4661-4DF1-949B-1A0BA1F705EE'
     WHERE account_user_id IN ('270e90af-4661-4df1-949b-1a0ba1f705ee', 'email:taylor@hou.vc');
    UPDATE OR IGNORE account_sessions SET account_user_id = '270E90AF-4661-4DF1-949B-1A0BA1F705EE'
     WHERE account_user_id IN ('270e90af-4661-4df1-949b-1a0ba1f705ee', 'email:taylor@hou.vc');
    UPDATE OR IGNORE api_keys SET account_user_id = '270E90AF-4661-4DF1-949B-1A0BA1F705EE'
     WHERE account_user_id IN ('270e90af-4661-4df1-949b-1a0ba1f705ee', 'email:taylor@hou.vc');
    UPDATE OR IGNORE account_onchain_deposits SET account_user_id = '270E90AF-4661-4DF1-949B-1A0BA1F705EE'
     WHERE account_user_id IN ('270e90af-4661-4df1-949b-1a0ba1f705ee', 'email:taylor@hou.vc');
    UPDATE OR IGNORE account_withdrawals SET account_user_id = '270E90AF-4661-4DF1-949B-1A0BA1F705EE'
     WHERE account_user_id IN ('270e90af-4661-4df1-949b-1a0ba1f705ee', 'email:taylor@hou.vc');
    UPDATE OR IGNORE referral_codes SET owner_account_user_id = '270E90AF-4661-4DF1-949B-1A0BA1F705EE'
     WHERE owner_account_user_id IN ('270e90af-4661-4df1-949b-1a0ba1f705ee', 'email:taylor@hou.vc');
    UPDATE OR IGNORE referral_claims SET referred_account_user_id = '270E90AF-4661-4DF1-949B-1A0BA1F705EE'
     WHERE referred_account_user_id IN ('270e90af-4661-4df1-949b-1a0ba1f705ee', 'email:taylor@hou.vc');
    UPDATE OR IGNORE pins SET owner_account_user_id = '270E90AF-4661-4DF1-949B-1A0BA1F705EE'
     WHERE owner_account_user_id IN ('270e90af-4661-4df1-949b-1a0ba1f705ee', 'email:taylor@hou.vc');
    UPDATE OR IGNORE pin_roles SET account_user_id = '270E90AF-4661-4DF1-949B-1A0BA1F705EE'
     WHERE account_user_id IN ('270e90af-4661-4df1-949b-1a0ba1f705ee', 'email:taylor@hou.vc');
    UPDATE OR IGNORE account_ledger SET account_user_id = '270E90AF-4661-4DF1-949B-1A0BA1F705EE'
     WHERE account_user_id IN ('270e90af-4661-4df1-949b-1a0ba1f705ee', 'email:taylor@hou.vc');

    UPDATE account_wallets SET
        email = 'taylor@teale.com',
        github_username = 'taylorhou',
        balance_credits = balance_credits
            + COALESCE((SELECT balance_credits FROM account_wallets WHERE account_user_id = '270e90af-4661-4df1-949b-1a0ba1f705ee'), 0)
            + COALESCE((SELECT balance_credits FROM account_wallets WHERE account_user_id = 'email:taylor@hou.vc'), 0)
            - 100000,
        usdc_cents = usdc_cents
            + COALESCE((SELECT usdc_cents FROM account_wallets WHERE account_user_id = '270e90af-4661-4df1-949b-1a0ba1f705ee'), 0)
            + COALESCE((SELECT usdc_cents FROM account_wallets WHERE account_user_id = 'email:taylor@hou.vc'), 0),
        updated_at = CAST(strftime('%s','now') AS INTEGER)
     WHERE account_user_id = '270E90AF-4661-4DF1-949B-1A0BA1F705EE'
       AND EXISTS (SELECT 1 FROM account_wallets WHERE account_user_id = '270e90af-4661-4df1-949b-1a0ba1f705ee');

    INSERT INTO account_ledger (account_user_id, asset, amount, type, timestamp, device_id, note)
     SELECT '270E90AF-4661-4DF1-949B-1A0BA1F705EE', 'credits', -100000, 'REVERSAL',
            CAST(strftime('%s','now') AS INTEGER), NULL,
            'Reversal of bogus welcome bonus (account_ledger id 104) minted by the case-split re-link'
     WHERE EXISTS (SELECT 1 FROM account_wallets WHERE account_user_id = '270e90af-4661-4df1-949b-1a0ba1f705ee');

    DELETE FROM account_wallets
     WHERE account_user_id IN ('270e90af-4661-4df1-949b-1a0ba1f705ee', 'email:taylor@hou.vc');
    "#,
    // 022_rename_legacy_dupe_network.sql — one-shot rename of the legacy
    // case-split dupe network. The account merge (021) left the canonical
    // account seeing TWO networks named 'teale-internal', which made
    // `--net teale-internal` ambiguous in the CLI. Fleet-verified Sep 5
    // 2026: the dupe (join-code gen 7) has zero live machines (active=0,
    // pending=0 across all five fleet Macs); the canonical network
    // (380ed740…) carries the real membership (active=4). Guarded: keyed
    // to the exact dupe pin_id + name, so it is a no-op on any other
    // database. Non-destructive display-name change only.
    r#"
    UPDATE pins SET name = 'teale-internal-legacy'
     WHERE pin_id = '49251acb-e669-4a1b-808f-994c96aacb07'
       AND name = 'teale-internal';
    "#,
    // node_bench_records.sql — one row per request the operator's node-bench
    // route dispatched, whatever its outcome (see node_bench_record.rs). No
    // prompt or answer text, no error message, no bearer. Nothing prunes it.
    r#"
    CREATE TABLE IF NOT EXISTS node_bench_records (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        ts INTEGER NOT NULL,
        run TEXT NOT NULL,
        seq INTEGER,
        node_id TEXT NOT NULL,
        model_id TEXT NOT NULL,
        relay_request_id TEXT NOT NULL,
        backend_response_id TEXT,
        outcome TEXT NOT NULL,
        error_code TEXT,
        backend_prompt_tokens INTEGER,
        backend_completion_tokens INTEGER,
        chunks INTEGER NOT NULL,
        output_chunks INTEGER NOT NULL,
        node_reported_tokens INTEGER,
        output_bytes INTEGER NOT NULL,
        max_tokens INTEGER NOT NULL,
        first_chunk_ms INTEGER,
        first_output_ms INTEGER,
        total_ms INTEGER NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_node_bench_records_node_ts
        ON node_bench_records(node_id, ts);
    "#,
    // account_sponsorships.sql — accounts whose fleet spend Teale pays for,
    // up to a daily ceiling (see sponsorships.rs). Append-only: every set and
    // every lift is a row, the newest one per account is its state, and a
    // NULL ceiling is a lift. The index on account_ledger answers what an
    // account spent in the last 24 hours, asked twice per sponsored request,
    // without reading the rows themselves.
    r#"
    CREATE TABLE IF NOT EXISTS account_sponsorships (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        account_user_id TEXT NOT NULL,
        daily_ceiling_credits INTEGER CHECK(daily_ceiling_credits > 0),
        note TEXT NOT NULL CHECK(note != ''),
        set_at INTEGER NOT NULL,
        FOREIGN KEY (account_user_id) REFERENCES account_wallets(account_user_id) ON DELETE CASCADE
    );

    CREATE INDEX IF NOT EXISTS idx_account_sponsorships_account
        ON account_sponsorships(account_user_id, id DESC);
    CREATE INDEX IF NOT EXISTS idx_account_ledger_spent
        ON account_ledger(account_user_id, timestamp, amount)
        WHERE type = 'SPENT' AND asset = 'credits';
    "#,
];

pub fn open<P: AsRef<Path>>(path: P) -> anyhow::Result<DbPool> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;

    migrate(&conn)?;
    seed_mint_pool(&conn)?;

    let pool = Arc::new(Mutex::new(conn));
    ledger::backfill_funded_share_key_contributions(&pool)?;
    Ok(pool)
}

/// Open an in-memory DB — used only by tests.
pub fn open_in_memory() -> anyhow::Result<DbPool> {
    let conn = Connection::open_in_memory()?;
    migrate(&conn)?;
    seed_mint_pool(&conn)?;
    let pool = Arc::new(Mutex::new(conn));
    ledger::backfill_funded_share_key_contributions(&pool)?;
    Ok(pool)
}

fn migrate(conn: &Connection) -> anyhow::Result<()> {
    // SQLite's built-in `user_version` pragma tracks which migrations have
    // already applied. Existing DBs from before versioning was added start at
    // 0; migrations 1 and 2 are idempotent (CREATE … IF NOT EXISTS) so they
    // re-run harmlessly, and we only advance the version after each batch.
    let current: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    for (i, sql) in MIGRATIONS.iter().enumerate() {
        let target = (i + 1) as i64;
        if target > current {
            conn.execute_batch(sql)?;
            // PRAGMA user_version doesn't accept a bound parameter; the value
            // is a controlled integer so string interpolation is safe here.
            conn.execute_batch(&format!("PRAGMA user_version = {}", target))?;
        }
    }
    Ok(())
}

fn seed_mint_pool(conn: &Connection) -> anyhow::Result<()> {
    let row: Option<i64> = conn
        .query_row("SELECT remaining FROM mint_pool WHERE id = 1", [], |r| {
            r.get(0)
        })
        .ok();
    if row.is_none() {
        conn.execute(
            "INSERT INTO mint_pool (id, total_minted, remaining) VALUES (1, ?, ?)",
            rusqlite::params![INITIAL_MINT_POOL, INITIAL_MINT_POOL],
        )?;
        tracing::info!(
            "seeded mint_pool with {} credits (=${})",
            INITIAL_MINT_POOL,
            INITIAL_MINT_POOL as f64 / 1_000_000.0
        );
    }
    Ok(())
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Removes the temp DB and its WAL/SHM sidecar files, even if an assert fails.
    struct TempDb(std::path::PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "teale-db-{}-{}-{}.sqlite",
                tag,
                std::process::id(),
                nanos
            ));
            TempDb(path)
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let mut p = self.0.clone().into_os_string();
                p.push(suffix);
                let _ = std::fs::remove_file(std::path::PathBuf::from(p));
            }
        }
    }

    fn snapshot(pool: &DbPool) -> (String, i64, i64, i64) {
        let conn = pool.lock();
        let journal: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        let foreign_keys: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        let remaining: i64 = conn
            .query_row("SELECT remaining FROM mint_pool WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        (journal, foreign_keys, version, remaining)
    }

    /// A database from before the node-bench records gains the table on its
    /// next open, and keeps its rows.
    #[test]
    fn existing_database_gains_node_bench_records_on_open() {
        let tmp = TempDb::new("node-bench");
        let before = MIGRATIONS
            .iter()
            .position(|sql| sql.contains("TABLE IF NOT EXISTS node_bench_records"))
            .unwrap();
        {
            let conn = Connection::open(&tmp.0).unwrap();
            for sql in &MIGRATIONS[..before] {
                conn.execute_batch(sql).unwrap();
            }
            conn.execute_batch(&format!(
                "PRAGMA user_version = {before};
                 INSERT INTO ledger (device_id, type, amount, timestamp) VALUES ('d', 'BONUS', 5, 1);"
            ))
            .unwrap();
        }

        let pool = open(&tmp.0).unwrap();
        assert_eq!(snapshot(&pool).2, MIGRATIONS.len() as i64);
        let conn = pool.lock();
        let count = |table: &str| -> i64 {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count("node_bench_records"), 0);
        assert_eq!(count("ledger"), 1);
    }

    /// A database from before sponsorships gains the table on its next open;
    /// the open after that changes neither the schema nor a row.
    #[test]
    fn existing_database_gains_account_sponsorships_once() {
        let tmp = TempDb::new("sponsorships");
        let before = MIGRATIONS
            .iter()
            .position(|sql| sql.contains("TABLE IF NOT EXISTS account_sponsorships"))
            .unwrap();
        {
            let conn = Connection::open(&tmp.0).unwrap();
            for sql in &MIGRATIONS[..before] {
                conn.execute_batch(sql).unwrap();
            }
            conn.execute_batch(&format!(
                "PRAGMA user_version = {before};
                 INSERT INTO account_wallets (account_user_id, balance_credits, created_at, updated_at)
                 VALUES ('acc', 7, 1, 1);"
            ))
            .unwrap();
        }
        let contents = |pool: &DbPool| -> Vec<String> {
            let conn = pool.lock();
            let read = |sql: &str| -> Vec<String> {
                let mut stmt = conn.prepare(sql).unwrap();
                let rows = stmt.query_map([], |r| r.get(0)).unwrap();
                rows.collect::<Result<_, _>>().unwrap()
            };
            let mut all = read("SELECT COALESCE(sql, name) FROM sqlite_schema ORDER BY name");
            all.extend(read(
                "SELECT account_user_id || balance_credits || updated_at FROM account_wallets",
            ));
            all.extend(read(
                "SELECT id || account_user_id || daily_ceiling_credits || note || set_at
                 FROM account_sponsorships",
            ));
            all
        };

        let first = {
            let pool = open(&tmp.0).unwrap();
            assert_eq!(snapshot(&pool).2, MIGRATIONS.len() as i64);
            pool.lock()
                .execute(
                    "INSERT INTO account_sponsorships
                        (account_user_id, daily_ceiling_credits, note, set_at)
                     VALUES ('acc', 5, 'n', 9)",
                    [],
                )
                .unwrap();
            contents(&pool)
        };
        assert!(first.contains(&"acc71".to_string()));
        assert!(first.contains(&"1acc5n9".to_string()));
        let pool = open(&tmp.0).unwrap();
        assert_eq!(snapshot(&pool).2, MIGRATIONS.len() as i64);
        assert_eq!(contents(&pool), first);
    }

    /// The production open path (file-backed, WAL, foreign keys on, migrations,
    /// mint-pool seed) is otherwise untested: every other test uses
    /// `open_in_memory`. This guards it across SQLite driver upgrades.
    #[test]
    fn open_on_disk_sets_pragmas_migrates_and_reopens() {
        let tmp = TempDb::new("open");

        let first = {
            let pool = open(&tmp.0).unwrap();
            snapshot(&pool)
        };
        assert_eq!(first.0.to_lowercase(), "wal");
        assert_eq!(first.1, 1, "foreign_keys must be ON");
        assert_eq!(first.2, MIGRATIONS.len() as i64);
        assert_eq!(first.3, INITIAL_MINT_POOL);

        // Re-opening an existing file must not re-run migrations or re-seed.
        let second = {
            let pool = open(&tmp.0).unwrap();
            snapshot(&pool)
        };
        assert_eq!(second, first);
    }
}

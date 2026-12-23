//! Per-request usage record: one `usage_records` row for every chat request
//! a relay device served to its end, settled or not.
//!
//! The row carries both ids a request has (the ledger's settlement id and
//! the relay request id the serving node logs) and every count the bill was
//! made from, so an operator can lay the list beside a supplier's own
//! server log. It holds no prompt or answer text, no buyer identity and no
//! API key. Nothing prunes the table.

use serde::Serialize;

use crate::db::DbPool;

/// Rows answered by `GET /v1/admin/usage` when no `limit` is given.
pub const DEFAULT_LIST_LIMIT: u32 = 1000;
/// Largest `limit` the admin route accepts.
pub const MAX_LIST_LIMIT: u32 = 10_000;

/// One served request. JSON keys are the column names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageRecord {
    /// Row id (0 before insert).
    pub id: i64,
    /// Unix seconds when the request finished.
    pub ts: i64,
    /// The ledger's `ref_request_id`; None when the request was not settled.
    pub settlement_id: Option<String>,
    /// `requestID` of the dispatch attempt that completed (the id the node logs).
    pub relay_request_id: String,
    /// Serving node id.
    pub device_id: String,
    /// Model id as billed.
    pub model_id: String,
    /// Backend `usage.prompt_tokens` as reported; None when it reported none.
    pub backend_prompt_tokens: Option<i64>,
    /// Backend `usage.completion_tokens` as reported; None when it reported none.
    pub backend_completion_tokens: Option<i64>,
    /// The gateway's own count of output-carrying chunks.
    pub output_chunks: i64,
    /// The node's reported `tokensOut` (a chunk count); None when none.
    pub node_reported_tokens: Option<i64>,
    /// Bytes of content, reasoning, reasoning_content and tool-call
    /// argument text, added up as the chunks passed.
    pub output_bytes: i64,
    /// The gateway's input estimate (bytes/4 + 16).
    pub prompt_estimate: i64,
    pub billed_prompt_tokens: i64,
    pub billed_completion_tokens: i64,
    /// Credits priced for the billed tokens; None when not settled.
    pub cost_credits: Option<i64>,
    pub settled: bool,
}

pub fn insert(pool: &DbPool, record: &UsageRecord) -> anyhow::Result<()> {
    let conn = pool.lock();
    conn.execute(
        "INSERT INTO usage_records
             (ts, settlement_id, relay_request_id, device_id, model_id,
              backend_prompt_tokens, backend_completion_tokens, output_chunks,
              node_reported_tokens, output_bytes, prompt_estimate,
              billed_prompt_tokens, billed_completion_tokens, cost_credits, settled)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        rusqlite::params![
            record.ts,
            record.settlement_id,
            record.relay_request_id,
            record.device_id,
            record.model_id,
            record.backend_prompt_tokens,
            record.backend_completion_tokens,
            record.output_chunks,
            record.node_reported_tokens,
            record.output_bytes,
            record.prompt_estimate,
            record.billed_prompt_tokens,
            record.billed_completion_tokens,
            record.cost_credits,
            record.settled,
        ],
    )?;
    Ok(())
}

/// Write `record` off the request's path: on the blocking pool when a tokio
/// runtime is running, inline otherwise. A failed insert logs one WARN and
/// never reaches the request.
pub fn spawn_insert(pool: DbPool, record: UsageRecord) {
    let write = move || {
        if let Err(e) = insert(&pool, &record) {
            tracing::warn!(
                relay_request_id = %record.relay_request_id,
                "usage record insert failed: {}",
                e
            );
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn_blocking(write);
        }
        Err(_) => write(),
    }
}

/// Rows of one serving device with `since <= ts < until`, oldest first.
pub fn list(
    pool: &DbPool,
    device_id: &str,
    since: i64,
    until: Option<i64>,
    limit: u32,
) -> anyhow::Result<Vec<UsageRecord>> {
    let conn = pool.lock();
    let mut stmt = conn.prepare(
        "SELECT id, ts, settlement_id, relay_request_id, device_id, model_id,
                backend_prompt_tokens, backend_completion_tokens, output_chunks,
                node_reported_tokens, output_bytes, prompt_estimate,
                billed_prompt_tokens, billed_completion_tokens, cost_credits, settled
           FROM usage_records
          WHERE device_id = ? AND ts >= ? AND ts < ?
          ORDER BY ts ASC, id ASC
          LIMIT ?",
    )?;
    let rows = stmt
        .query_map(
            rusqlite::params![device_id, since, until.unwrap_or(i64::MAX), limit],
            |r| {
                Ok(UsageRecord {
                    id: r.get(0)?,
                    ts: r.get(1)?,
                    settlement_id: r.get(2)?,
                    relay_request_id: r.get(3)?,
                    device_id: r.get(4)?,
                    model_id: r.get(5)?,
                    backend_prompt_tokens: r.get(6)?,
                    backend_completion_tokens: r.get(7)?,
                    output_chunks: r.get(8)?,
                    node_reported_tokens: r.get(9)?,
                    output_bytes: r.get(10)?,
                    prompt_estimate: r.get(11)?,
                    billed_prompt_tokens: r.get(12)?,
                    billed_completion_tokens: r.get(13)?,
                    cost_credits: r.get(14)?,
                    settled: r.get(15)?,
                })
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Saturating u64 -> SQLite INTEGER.
pub(crate) fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

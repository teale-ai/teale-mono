//! Node-bench record: one `node_bench_records` row for every request
//! POST /v1/admin/node-bench dispatched, whatever its outcome.
//!
//! The row carries the ids the node and its backend log and the token counts
//! they reported, so an operator can lay the list beside the node's own
//! server log. It holds no prompt or answer text, no error message and no
//! bearer. Nothing prunes the table.

use serde::Serialize;

use crate::db::DbPool;

/// Rows answered by `GET /v1/admin/node-bench/records` without a `limit`.
pub const DEFAULT_LIST_LIMIT: u32 = 1000;
/// Largest `limit` that route accepts.
pub const MAX_LIST_LIMIT: u32 = 10_000;

/// One dispatched request. JSON keys are the column names; the fields are
/// those of the route's answer (see `collect::MeasuredCompletion`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeBenchRecord {
    /// Row id (0 before insert).
    pub id: i64,
    /// Unix seconds when the request ended.
    pub ts: i64,
    pub run: String,
    pub seq: Option<i64>,
    pub node_id: String,
    pub model_id: String,
    pub relay_request_id: String,
    pub backend_response_id: Option<String>,
    pub outcome: String,
    pub error_code: Option<String>,
    pub backend_prompt_tokens: Option<i64>,
    pub backend_completion_tokens: Option<i64>,
    pub chunks: i64,
    pub output_chunks: i64,
    pub node_reported_tokens: Option<i64>,
    pub output_bytes: i64,
    pub max_tokens: i64,
    pub first_chunk_ms: Option<i64>,
    pub first_output_ms: Option<i64>,
    pub total_ms: i64,
}

pub fn insert(pool: &DbPool, record: &NodeBenchRecord) -> anyhow::Result<()> {
    let conn = pool.lock();
    conn.execute(
        "INSERT INTO node_bench_records
             (ts, run, seq, node_id, model_id, relay_request_id,
              backend_response_id, outcome, error_code, backend_prompt_tokens,
              backend_completion_tokens, chunks, output_chunks,
              node_reported_tokens, output_bytes, max_tokens, first_chunk_ms,
              first_output_ms, total_ms)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        rusqlite::params![
            record.ts,
            record.run,
            record.seq,
            record.node_id,
            record.model_id,
            record.relay_request_id,
            record.backend_response_id,
            record.outcome,
            record.error_code,
            record.backend_prompt_tokens,
            record.backend_completion_tokens,
            record.chunks,
            record.output_chunks,
            record.node_reported_tokens,
            record.output_bytes,
            record.max_tokens,
            record.first_chunk_ms,
            record.first_output_ms,
            record.total_ms,
        ],
    )?;
    Ok(())
}

/// Write `record` off the request's path. A failed insert logs one WARN and
/// never reaches the request.
pub fn spawn_insert(pool: DbPool, record: NodeBenchRecord) {
    tokio::spawn(async move {
        let relay_request_id = record.relay_request_id.clone();
        let written = tokio::task::spawn_blocking(move || insert(&pool, &record)).await;
        if let Err(e) = written.unwrap_or_else(|e| Err(e.into())) {
            tracing::warn!(
                relay_request_id = %relay_request_id,
                "node bench record insert failed: {}",
                e
            );
        }
    });
}

/// Rows of one node with `since <= ts < until`, oldest first; only those of
/// `run` when one is given.
pub fn list(
    pool: &DbPool,
    node_id: &str,
    run: Option<&str>,
    since: i64,
    until: Option<i64>,
    limit: u32,
) -> anyhow::Result<Vec<NodeBenchRecord>> {
    let conn = pool.lock();
    let mut stmt = conn.prepare(
        "SELECT id, ts, run, seq, node_id, model_id, relay_request_id,
                backend_response_id, outcome, error_code, backend_prompt_tokens,
                backend_completion_tokens, chunks, output_chunks,
                node_reported_tokens, output_bytes, max_tokens, first_chunk_ms,
                first_output_ms, total_ms
           FROM node_bench_records
          WHERE node_id = ?1 AND ts >= ?2 AND ts < ?3
            AND (?4 IS NULL OR run = ?4)
          ORDER BY ts ASC, id ASC
          LIMIT ?5",
    )?;
    let rows = stmt
        .query_map(
            rusqlite::params![node_id, since, until.unwrap_or(i64::MAX), run, limit],
            |r| {
                Ok(NodeBenchRecord {
                    id: r.get(0)?,
                    ts: r.get(1)?,
                    run: r.get(2)?,
                    seq: r.get(3)?,
                    node_id: r.get(4)?,
                    model_id: r.get(5)?,
                    relay_request_id: r.get(6)?,
                    backend_response_id: r.get(7)?,
                    outcome: r.get(8)?,
                    error_code: r.get(9)?,
                    backend_prompt_tokens: r.get(10)?,
                    backend_completion_tokens: r.get(11)?,
                    chunks: r.get(12)?,
                    output_chunks: r.get(13)?,
                    node_reported_tokens: r.get(14)?,
                    output_bytes: r.get(15)?,
                    max_tokens: r.get(16)?,
                    first_chunk_ms: r.get(17)?,
                    first_output_ms: r.get(18)?,
                    total_ms: r.get(19)?,
                })
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

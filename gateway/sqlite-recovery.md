# Gateway storage availability

**Decision proposed for a future change.** Move all durable gateway state
to one highly available managed PostgreSQL cluster with a single writable
primary. Run multiple gateway instances only after they can share the
same authoritative state safely. Keep the current single writer until
then. This note changes no database, deployment, machine or volume.

## Failure boundary

The Fly configuration mounts `gateway_data` at `/data`. The Rust gateway
uses one mutex-protected SQLite connection in WAL mode. The same volume holds PIN membership, devices, ledger entries,
balances and wallets. For a private audio request the gateway checks
`pins` and `pin_members` for a live network, an active requester without
serving or exit privileges, and an active supplier with the expected key.

Losing that machine or disk can stop every requester even when multiple
suppliers are healthy. Booting another machine on an older copy could
restore a revoked member or admit conflicting financial writes. A healthy
HTTP process is insufficient evidence of safe storage.

## Options and Fly prerequisites

| Choice | What the platform and application need | Failure behavior |
| --- | --- | --- |
| One writer with tested restore | A replacement Machine, a new volume with enough capacity, protected independent backups and an operator able to fence the old writer. Use SQLite-aware backups that capture committed WAL state. | Downtime includes provisioning, restore and reconciliation. Transactions since the last recoverable point may be missing. |
| Replicated SQLite with leader election | Separate volumes on independent hosts, a supported replication mechanism, a reliable lease service, writer routing and fencing on lease loss. Measure lag and verify WAL compatibility. | Promotion can shorten an outage. An asynchronous follower can still lose committed writes. Stale replicas cannot authorize requests. |
| Managed PostgreSQL with failover | Confirm the available Fly plan, region and failure domains, private connectivity, primary endpoint, pooling limits, synchronous durability, backups, point-in-time recovery and failover guarantees. Port the storage layer and SQL transactions. | The managed service owns election and fencing. Gateways reconnect to the writer and refuse requests while authority is uncertain. A regional outage still needs a separate recovery plan. |

The third option removes the disk attachment from the gateway failure
boundary and keeps authorization and financial state under one transaction
model. It requires the most application work. A second volume without
replication provides no safe automatic promotion. Backups and a tested
single-writer restore remain necessary while that work is pending.

## Conditions for cutover

1. Agree on maximum outage and acceptable data loss with operations.
   Require a demonstrated recovery path for every committed revocation
   and financial transaction. If the selected service cannot provide it,
   stop the cutover.
2. Port schema migrations, constraints and transactions. Replace
   process-local serialization with database constraints, row locking
   and idempotency for retried writes. Read authorization from the writer.
   On a database error deny access. Never fall back to an old local copy.
3. Rehearse with synthetic data. Pause writes, drain jobs, fence the old
   writer and take a consistent backup. Import once. Compare schema
   versions, row counts, foreign keys, wallet totals and membership
   including disabled, removed and requester-only cases. Reconcile
   revocations against the authoritative operations record before serving.
4. Test primary loss during a membership change and a ledger transaction,
   a network partition, restore to a clean database, and loss of one
   gateway. Verify no duplicate debit, no revived membership, and no
   successful authorization on stale data. Measure outage and data loss.
5. Gate readiness on the writer connection and schema version. Coordinate
   relay identity, per-supplier admission across instances, background
   tasks and secret revisions before adding another gateway. Existing
   relay sessions and in-flight notes are process-local and cannot move
   with the database.

Before the new writer accepts changes, rollback can reopen the fenced
original after verifying exclusivity. Afterwards, keep the old copy fenced.
Restore or reconcile the latest authoritative state before switching back.
A machine image rollback alone cannot reverse a data cutover.

# Phase 46: Observation Substrate for Autonomous Operations

## Objective

Phase 46 prepares RustyStore for the separate autonomous ops service without
putting AI into the data path. It fills the observation gaps identified in the
architecture review: zero-valued capacity/statistics, missing latency
distributions, undocumented event codes, and a lack of durable agent state.

No upload, download, replication, or deletion semantics change in this phase.

## Design

### 1. Real filesystem capacity

`FsChunkStore::disk_capacity()` now queries the chunk volume through
`statvfs(2)` on Unix and `GetDiskFreeSpaceExW` on Windows. A zero `total_bytes`
still means "unknown" (unsupported platform or failed syscall); it is no longer
the normal case. Heartbeats continue to carry the live available/used values,
so the coordinator's `available_bytes` and cluster stats are now meaningful.

The configured `NODE_CAPACITY_BYTES` remains the authoritative *quota* reported
at registration; the filesystem query supplies actual device availability.

### 2. Node observation fields

`proto/storage.proto` extends `NodeInfo` with `used_bytes`, `chunk_count`,
`last_seen_epoch_ms`, `lease_expiry_epoch_ms`, and `version`. Storage nodes
maintain a cached chunk count (initialized from the directory listing, updated
on writes/deletes, reconciled once a minute) instead of listing every chunk on
every 5-second heartbeat. The coordinator persists the count in
`storage_nodes.chunk_count` (additive `ALTER TABLE ... IF NOT EXISTS`).

The gateway `/api/v1/cluster/nodes` response now exposes the same fields, and
`docs/api/openapi.yaml` was corrected to show the actual top-level JSON array.

### 3. Real cluster statistics

`GetStats` no longer returns hard-coded zeros for files, chunks, and
under-replicated chunks. Two metadata queries provide:

- `cluster_object_counts()` — committed files and their chunks;
- `count_under_replicated_chunks()` — same predicate as the recovery detector,
  without materialising every row.

### 4. Latency histograms

`observability::OPERATION_DURATION` is a Prometheus histogram labelled by
`operation` and `outcome`. Upload, download, and replication recovery record
duration through `record_operation()`. Histogram buckets allow p50/p95/p99
queries without storing raw samples.

### 5. Stable event codes

`observability::events` defines the first four stable codes emitted as the
`event_code` tracing field:

| Code | Emitted by |
|---|---|
| `auth_failure` | gateway auth middleware |
| `upload_failed` | gateway upload handler |
| `recovery_failed` | coordinator recovery scheduler |
| `gc_completed` | coordinator orphan-GC task |

These codes are the initial contract for the ops observation engine. Renaming
one is a breaking change.

### 6. Ops state schema skeleton

`migrations/ops/schema.sql` defines `ops_*` tables for incidents, findings,
plans, approvals, executions, append-only audit, provider usage, policy state,
and action locks. It is intentionally separate from
`migrations/init/schema.sql` and is not applied by the coordinator. Later
phases give the ops service its own read-only metadata views and a dedicated
role; no table in this schema permits metadata mutation.

## Verification

- `cargo fmt --all -- --check`
- `cargo check --workspace --all-targets`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace` (PostgreSQL/full-stack tests remain gated by
  `TEST_DATABASE_URL` in local runs)
- New tests cover non-zero filesystem capacity, chunk-count tracking,
  histogram exposition, and stable event codes.

All four commands pass locally. The full-stack suite compiles and its new
observation assertions are included; they execute in CI where PostgreSQL is
provisioned via `TEST_DATABASE_URL`.

## Next phase

Phase 47 introduces the `OpsService` gRPC contract on the coordinator, the
dedicated mTLS identity, signed permits, and two-sided policy validation.

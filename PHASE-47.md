# Phase 47: Ops Control-Plane Trust Boundary

## Objective

Phase 47 adds a separate, locked-down coordinator control plane for the future
autonomous ops service. It proves the trust boundary before any AI-driven or
mutating operations exist.

No data-path semantics change. The ops endpoint is disabled by default.

## What landed

### 1. Dedicated OpsService (proto + coordinator)

`proto/storage.proto` defines `OpsService` with:

- `GetObservationSnapshot(GetObservationSnapshotRequest) -> GetObservationSnapshotResponse`
  - read-only cluster observation snapshot.
- `ExecuteOpsCommand(ExecuteOpsCommandRequest) -> ExecuteOpsCommandResponse`
  - permit-gated command execution.

`ExecuteOpsCommandRequest.command` is a oneof containing only `OpsNopCommand`.
No delete/mutation commands are representable in the schema.

### 2. Signed one-time permits

`crates/coordinator/src/ops.rs` validates permits before dispatch:

- `permit_id` / `plan_id` must be UUIDs.
- `issued_by` required.
- expiry and future-issued checks (`issued_epoch_ms` cannot be far in the future).
- policy digest must match the coordinator's locally loaded policy digest.
- command must be allowlisted by policy and implemented by coordinator.
- action digest must match canonical command digest.
- HMAC-SHA256 signature verified in constant time.
- nonce is single-use.

Replay protection:

- in-memory cache for fast rejection;
- durable coordinator table `ops_permit_nonces` (`migrations/init/schema.sql`)
  checked via `MetadataStore::consume_ops_permit_nonce()` so replay is rejected
  across coordinator restarts.

The durable nonce store is coordinator control-plane state (not
`migrations/ops/schema.sql`, which remains ops-service-owned state).

### 3. Canonical versioned policy artifact

`crates/common/src/ops_policy.rs` is the shared policy schema used by the
coordinator (and later the ops service) so both sides derive the same digest.

Policy rules (fail closed):

- strict JSON schema (`deny_unknown_fields`);
- supported schema version only (`schema_version=1`);
- known autonomy levels only;
- empty commands rejected;
- forbidden commands rejected (`delete_file`, `delete_chunk`, `remove_node`,
  `disable_auth`, `change_permissions`, `update_policy`, `set_kill_switch`,
  `raw_sql`, `shell`, `exec`, filesystem access);
- unimplemented commands rejected (only `nop` today);
- allowlist sorted/deduped before canonical digest.

`OPS_AUTONOMY_LEVEL` is an operator assertion only; if set it must match the
loaded policy.

### 4. Dedicated mTLS + identity pinning

The ops listener starts only when `OPS_GRPC_ADDR` is set and:

- `OPS_GRPC_TLS_CERT` / `OPS_GRPC_TLS_KEY` / `OPS_GRPC_TLS_CLIENT_CA` are
  configured (dedicated ops TLS vars, not shared `GRPC_TLS_*`);
- `OPS_GRPC_ALLOWED_CLIENT_CERT_SHA256` contains at least one valid SHA-256 hex
  fingerprint.

The coordinator checks the client certificate presented on the TLS connection.
Fingerprint matching accepts the SHA-256 of the raw peer certificate bytes
exposed by tonic/rustls and the DER-content hash when a PEM certificate is
provided.

### 5. Audit/event codes

`observability::events` adds stable codes:

- `ops_permit_rejected` (reason is low-cardinality; no secrets/signatures)
- `ops_command_executed`

### 6. Graceful shutdown

The ops gRPC server uses the shared coordinator shutdown watch channel and
`serve_with_shutdown`; it does not use an abort-on-shutdown task.

## Configuration

| Variable | Purpose |
|---|---|
| `OPS_GRPC_ADDR` | Enable ops gRPC listener (disabled when unset) |
| `OPS_GRPC_TLS_CERT` | Ops server certificate (PEM) |
| `OPS_GRPC_TLS_KEY` | Ops server private key (PEM) |
| `OPS_GRPC_TLS_CLIENT_CA` | Trusted ops client CA (PEM) |
| `OPS_GRPC_ALLOWED_CLIENT_CERT_SHA256` | Allowed ops client cert fingerprints |
| `OPS_PERMIT_SECRET` | HMAC-SHA256 permit signing secret |
| `OPS_POLICY_PATH` | Read-only policy JSON artifact path |
| `OPS_AUTONOMY_LEVEL` | Optional assertion matching policy autonomy level |

## Verification

Targeted (WSL/Linux):

- `cargo fmt --all -- --check`
- `cargo test -p common ops_policy -- --nocapture`
- `cargo clippy -p common -p coordinator -p metadata --all-targets -- -D warnings`
- `cargo test -p coordinator ops -- --nocapture`
- `cargo test -p rustystore_integration_tests --test ops_control_plane -- --nocapture`

Integration test coverage (`tests/tests/ops_control_plane.rs`):

- rejects unpinned client certificate;
- rejects missing client certificate (TLS handshake or service rejection);
- rejects expired permit;
- rejects policy digest mismatch;
- rejects action digest mismatch;
- accepts valid `nop`;
- rejects replayed permit.

## Remaining / next

- Add DB-backed replay integration test against a real PostgreSQL nonce table.
- Add coordinator startup integration test for `OPS_GRPC_ADDR` without required
  TLS/pin/secret config.
- Formalize permit issuer/key rotation and clock-skew policy.
- Add ops-service crate (Phase 48) with its own DB role/schema, using the same
  `common::ops_policy` artifact and signed-permit contract.
- Keep `ExecuteOpsCommand` deny-by-default; add commands only with explicit
  safety review, tests, and allowlist entries.


## Operational notes

- **Key rotation:** rotate OPS_PERMIT_SECRET with coordinated rollout; old permits are rejected after rotation. A dual-secret verification window is a follow-up.
- **Issuer binding:** permits carry issued_by; coordinators currently validate signature/policy/action/expiry/nonce but do not enforce an issuer allowlist. Add issuer pinning before multi-issuer production use.
- **Clock skew:** permits issued >60s in the future are rejected; expiry uses coordinator wall clock. Keep NTP-synchronized clocks.
- **Persistent replay semantics:** nonce is consumed before execution and stored in ops_permit_nonces with expires_at; duplicates are rejected by PK conflict. Expired nonces are opportunistically cleaned after a 1-day grace.

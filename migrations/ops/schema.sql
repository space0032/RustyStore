-- RustyStore autonomous ops state schema (Phase 46 skeleton)
--
-- This schema is deliberately NOT applied by the coordinator. It belongs to
-- the separate `rustystore-ops` service and is applied with its own dedicated
-- PostgreSQL role. Keeping it out of `migrations/init/schema.sql` preserves
-- the boundary between cluster metadata and operator/agent state:
--
--   * coordinator metadata: files, chunks, replicas, leases, recovery tasks
--   * ops state: incidents, findings, plans, approvals, executions, audit
--
-- The ops role has SELECT-only access to metadata views (added in later
-- phases) and full rights on these `ops_*` tables only. No table here grants
-- the AI a path to mutate cluster metadata.

-- One incident per deduplicated finding fingerprint. Status values are
-- controlled by the ops state machine: open, investigating, planned,
-- awaiting_approval, executing, verifying, resolved, escalated, closed.
CREATE TABLE IF NOT EXISTS ops_incidents (
    incident_id    UUID PRIMARY KEY,
    fingerprint    TEXT NOT NULL UNIQUE,
    status         TEXT NOT NULL DEFAULT 'open',
    severity       TEXT NOT NULL DEFAULT 'info',
    summary        TEXT NOT NULL DEFAULT '',
    evidence       JSONB NOT NULL DEFAULT '{}'::jsonb,
    opened_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_ops_incidents_status ON ops_incidents(status, opened_at DESC);

-- Individual normalized observations that contributed to an incident.
CREATE TABLE IF NOT EXISTS ops_findings (
    finding_id   UUID PRIMARY KEY,
    incident_id  UUID NOT NULL REFERENCES ops_incidents(incident_id) ON DELETE CASCADE,
    code         TEXT NOT NULL,
    severity     TEXT NOT NULL DEFAULT 'info',
    source       TEXT NOT NULL,
    observed_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    evidence     JSONB NOT NULL DEFAULT '{}'::jsonb
);

CREATE INDEX IF NOT EXISTS idx_ops_findings_incident ON ops_findings(incident_id, observed_at DESC);

-- AI-generated (or rule-generated) plans. The proposal is stored verbatim so
-- auditors can see exactly what the model returned before validation.
CREATE TABLE IF NOT EXISTS ops_plans (
    plan_id      UUID PRIMARY KEY,
    incident_id  UUID NOT NULL REFERENCES ops_incidents(incident_id) ON DELETE CASCADE,
    risk_level   TEXT NOT NULL DEFAULT 'low',
    status       TEXT NOT NULL DEFAULT 'draft',
    proposal     JSONB NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Human approvals. A permit is one-time use, expires, and is bound to a plan
-- digest; the coordinator re-validates the signed permit before execution.
CREATE TABLE IF NOT EXISTS ops_approvals (
    approval_id  UUID PRIMARY KEY,
    plan_id      UUID NOT NULL REFERENCES ops_plans(plan_id) ON DELETE CASCADE,
    approver     TEXT NOT NULL,
    decision     TEXT NOT NULL,
    plan_digest  TEXT NOT NULL,
    decided_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at   TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_ops_approvals_plan ON ops_approvals(plan_id, decided_at DESC);

-- Every tool invocation, including dry runs and denials.
CREATE TABLE IF NOT EXISTS ops_executions (
    execution_id UUID PRIMARY KEY,
    plan_id      UUID REFERENCES ops_plans(plan_id) ON DELETE SET NULL,
    permit_id    UUID,
    tool         TEXT NOT NULL,
    args_digest  TEXT NOT NULL,
    outcome      TEXT NOT NULL,
    detail       TEXT NOT NULL DEFAULT '',
    started_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at  TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_ops_executions_plan ON ops_executions(plan_id, started_at DESC);

-- Append-only audit log. Consumers must never UPDATE or DELETE rows here.
CREATE TABLE IF NOT EXISTS ops_audit_log (
    seq         BIGSERIAL PRIMARY KEY,
    occurred_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    actor       TEXT NOT NULL,
    action      TEXT NOT NULL,
    target      TEXT NOT NULL DEFAULT '',
    payload     JSONB NOT NULL DEFAULT '{}'::jsonb
);

CREATE INDEX IF NOT EXISTS idx_ops_audit_occurred ON ops_audit_log(occurred_at DESC);

-- Token and cost accounting per provider invocation.
CREATE TABLE IF NOT EXISTS ops_provider_usage (
    usage_id         BIGSERIAL PRIMARY KEY,
    incident_id      UUID,
    provider         TEXT NOT NULL,
    model            TEXT NOT NULL,
    prompt_tokens    BIGINT NOT NULL DEFAULT 0,
    completion_tokens BIGINT NOT NULL DEFAULT 0,
    estimated_cost   NUMERIC(18, 6) NOT NULL DEFAULT 0,
    outcome          TEXT NOT NULL,
    occurred_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_ops_provider_usage_time ON ops_provider_usage(occurred_at DESC);

-- Mirrors the read-only policy artifact loaded at startup. The ops service
-- cannot write this table; the coordinator compares the digest on every
-- permit-validated command.
CREATE TABLE IF NOT EXISTS ops_policy_state (
    policy_digest  TEXT PRIMARY KEY,
    autonomy_level TEXT NOT NULL,
    loaded_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Serializes actions across incidents so two findings cannot act on the same
-- object concurrently. Rows are removed after expiry by the ops service.
CREATE TABLE IF NOT EXISTS ops_action_locks (
    lock_key    TEXT PRIMARY KEY,
    incident_id UUID NOT NULL,
    expires_at  TIMESTAMPTZ NOT NULL
);

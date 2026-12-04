//! Observability: tracing + Prometheus metrics.
//!
//! Initializes a JSON-formatted tracing subscriber (filtered by RUST_LOG) and
//! exposes Prometheus counters/gauges for upload/download bytes, failures,
//! node health, and replication stats. The operation duration histogram is the
//! basis for p50/p95/p99 latency signals used by the ops observation engine.
//!
//! `events` defines the stable event codes emitted as structured tracing
//! fields. They are part of the ops observation contract: consumers may rely
//! on them, so renaming one is a breaking change.

use once_cell::sync::Lazy;
use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounter, IntGauge, Registry, TextEncoder,
};
use std::time::Duration;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Stable, machine-readable event codes for the autonomous ops plane.
pub mod events {
    /// Gateway rejected a request because authentication failed.
    pub const AUTH_FAILURE: &str = "auth_failure";
    /// A gateway upload did not complete.
    pub const UPLOAD_FAILED: &str = "upload_failed";
    /// A coordinator recovery task failed.
    pub const RECOVERY_FAILED: &str = "recovery_failed";
    /// A coordinator orphan-GC pass completed (successfully or with deletions).
    pub const GC_COMPLETED: &str = "gc_completed";
    /// An ops permit or command was rejected by the trust boundary.
    pub const OPS_PERMIT_REJECTED: &str = "ops_permit_rejected";
    /// An ops command was accepted and executed by the trust boundary.
    pub const OPS_COMMAND_EXECUTED: &str = "ops_command_executed";

    /// Emit an authentication failure with a stable reason code.
    pub fn auth_failure(reason: &str, path: &str) {
        tracing::warn!(
            event_code = AUTH_FAILURE,
            reason = reason,
            path = path,
            "authentication rejected"
        );
    }

    /// Emit an upload failure. The detail must not contain secrets or payload
    /// bytes; request ids and file ids are acceptable.
    pub fn upload_failed(detail: &str) {
        tracing::warn!(event_code = UPLOAD_FAILED, detail = detail, "upload failed");
    }

    /// Emit a recovery task failure.
    pub fn recovery_failed(detail: &str) {
        tracing::warn!(
            event_code = RECOVERY_FAILED,
            detail = detail,
            "replication recovery task failed"
        );
    }

    /// Emit a completed GC pass. Zero deletions are still a useful liveness
    /// signal for the ops engine.
    pub fn gc_completed(chunks_deleted: u64, bytes_deleted: u64, stale_uploads: u64) {
        tracing::info!(
            event_code = GC_COMPLETED,
            chunks_deleted = chunks_deleted,
            bytes_deleted = bytes_deleted,
            stale_uploads = stale_uploads,
            "orphan GC pass completed"
        );
    }

    /// Emit an ops trust-boundary rejection. `reason` must be stable and
    /// low-cardinality; do not include secrets or raw permit signatures.
    pub fn ops_permit_rejected(command: &str, reason: &str) {
        tracing::warn!(
            event_code = OPS_PERMIT_REJECTED,
            command = command,
            reason = reason,
            "ops command rejected"
        );
    }

    /// Emit an accepted ops command. This is an audit signal; command names are
    /// allowlisted and low-cardinality.
    pub fn ops_command_executed(command: &str, permit_id: &str) {
        tracing::info!(
            event_code = OPS_COMMAND_EXECUTED,
            command = command,
            permit_id = permit_id,
            "ops command executed"
        );
    }
}

/// Duration of a named operation, labelled by outcome (`success`/`failure`).
/// Prometheus histograms expose `_bucket`, `_sum`, and `_count` series, which
/// is enough to compute p50/p95/p99 without recording raw latency samples.
pub static OPERATION_DURATION: Lazy<HistogramVec> = Lazy::new(|| {
    HistogramVec::new(
        HistogramOpts::new(
            "rustystore_operation_duration_seconds",
            "Duration of named RustyStore operations in seconds",
        )
        .buckets(vec![
            0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
        ]),
        &["operation", "outcome"],
    )
    .unwrap()
});

/// Record one operation duration. `operation` should be a stable, low-cardinality
/// name such as `upload`, `download`, or `recovery`.
pub fn record_operation(operation: &str, outcome: &str, duration: Duration) {
    OPERATION_DURATION
        .with_label_values(&[operation, outcome])
        .observe(duration.as_secs_f64());
}

pub static REGISTRY: Lazy<Registry> = Lazy::new(Registry::new);

pub static UPLOADED_BYTES: Lazy<IntCounter> = Lazy::new(|| {
    IntCounter::new("rustystore_uploaded_bytes_total", "Total uploaded bytes").unwrap()
});

pub static DOWNLOADED_BYTES: Lazy<IntCounter> = Lazy::new(|| {
    IntCounter::new(
        "rustystore_downloaded_bytes_total",
        "Total downloaded bytes",
    )
    .unwrap()
});

pub static UPLOAD_FAILURES: Lazy<IntCounter> = Lazy::new(|| {
    IntCounter::new("rustystore_upload_failures_total", "Total upload failures").unwrap()
});

pub static ACTIVE_NODES: Lazy<IntGauge> =
    Lazy::new(|| IntGauge::new("rustystore_active_storage_nodes", "Active storage nodes").unwrap());

pub static UNDER_REPLICATED_CHUNKS: Lazy<IntGauge> = Lazy::new(|| {
    IntGauge::new(
        "rustystore_under_replicated_chunks",
        "Under-replicated chunks",
    )
    .unwrap()
});

pub static COORDINATOR_IS_LEADER: Lazy<IntGauge> = Lazy::new(|| {
    IntGauge::new(
        "rustystore_coordinator_is_leader",
        "Whether this coordinator holds the background-work lease (1 = leader)",
    )
    .unwrap()
});

pub static STORAGE_CHUNKS_STORED: Lazy<IntCounter> = Lazy::new(|| {
    IntCounter::new(
        "rustystore_storage_chunks_stored_total",
        "Chunks stored by this storage node",
    )
    .unwrap()
});

pub static STORAGE_BYTES_STORED: Lazy<IntCounter> = Lazy::new(|| {
    IntCounter::new(
        "rustystore_storage_bytes_stored_total",
        "Chunk bytes stored by this storage node",
    )
    .unwrap()
});

pub static STORAGE_CHUNKS_DELETED: Lazy<IntCounter> = Lazy::new(|| {
    IntCounter::new(
        "rustystore_storage_chunks_deleted_total",
        "Chunks deleted by this storage node",
    )
    .unwrap()
});

pub static ORPHAN_CHUNKS_DELETED: Lazy<IntCounter> = Lazy::new(|| {
    IntCounter::new(
        "rustystore_orphan_chunks_deleted_total",
        "Unreferenced chunk bytes reclaimed by the coordinator",
    )
    .unwrap()
});

pub static ORPHAN_BYTES_DELETED: Lazy<IntCounter> = Lazy::new(|| {
    IntCounter::new(
        "rustystore_orphan_bytes_deleted_total",
        "Unreferenced chunk bytes (size) reclaimed by the coordinator",
    )
    .unwrap()
});

pub static STALE_UPLOADS_REAPED: Lazy<IntCounter> = Lazy::new(|| {
    IntCounter::new(
        "rustystore_stale_uploads_reaped_total",
        "Abandoned upload sessions/files removed by the coordinator",
    )
    .unwrap()
});

pub fn init() -> Result<(), Box<dyn std::error::Error>> {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let fmt_layer = tracing_subscriber::fmt::layer().json();
    tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .init();
    Ok(())
}

pub fn prometheus_metrics() -> String {
    let mut buffer = Vec::new();
    let encoder = TextEncoder::new();
    let metric_families = REGISTRY.gather();
    encoder.encode(&metric_families, &mut buffer).unwrap();
    String::from_utf8(buffer).unwrap()
}

pub fn register_metrics() -> Result<(), Box<dyn std::error::Error>> {
    register(UPLOADED_BYTES.clone())?;
    register(DOWNLOADED_BYTES.clone())?;
    register(UPLOAD_FAILURES.clone())?;
    register(ACTIVE_NODES.clone())?;
    register(UNDER_REPLICATED_CHUNKS.clone())?;
    register(COORDINATOR_IS_LEADER.clone())?;
    register(STORAGE_CHUNKS_STORED.clone())?;
    register(STORAGE_BYTES_STORED.clone())?;
    register(STORAGE_CHUNKS_DELETED.clone())?;
    register(ORPHAN_CHUNKS_DELETED.clone())?;
    register(ORPHAN_BYTES_DELETED.clone())?;
    register(STALE_UPLOADS_REAPED.clone())?;
    register(OPERATION_DURATION.clone())?;
    Ok(())
}

/// Register a collector, treating re-registration as success so that
/// `register_metrics()` is idempotent (safe to call from multiple entry points
/// or tests in the same process).
fn register<C>(collector: C) -> Result<(), prometheus::Error>
where
    C: prometheus::core::Collector + 'static,
{
    match REGISTRY.register(Box::new(collector)) {
        Ok(()) => Ok(()),
        Err(prometheus::Error::AlreadyReg) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_render_contains_counters_and_is_idempotent() {
        register_metrics().unwrap();
        register_metrics().unwrap();

        UPLOADED_BYTES.inc();
        DOWNLOADED_BYTES.inc();
        ACTIVE_NODES.set(1);
        COORDINATOR_IS_LEADER.set(1);
        STORAGE_CHUNKS_STORED.inc();
        STORAGE_BYTES_STORED.inc_by(16);
        STORAGE_CHUNKS_DELETED.inc();
        ORPHAN_CHUNKS_DELETED.inc();
        ORPHAN_BYTES_DELETED.inc_by(8);
        STALE_UPLOADS_REAPED.inc();

        let text = prometheus_metrics();
        assert!(text.contains("rustystore_uploaded_bytes_total"), "{text}");
        assert!(text.contains("rustystore_downloaded_bytes_total"), "{text}");
        assert!(text.contains("rustystore_active_storage_nodes"), "{text}");
        assert!(text.contains("rustystore_coordinator_is_leader"), "{text}");
        assert!(
            text.contains("rustystore_storage_chunks_stored_total"),
            "{text}"
        );
        assert!(
            text.contains("rustystore_storage_bytes_stored_total"),
            "{text}"
        );
        assert!(
            text.contains("rustystore_storage_chunks_deleted_total"),
            "{text}"
        );
        assert!(
            text.contains("rustystore_orphan_chunks_deleted_total"),
            "{text}"
        );
        assert!(
            text.contains("rustystore_orphan_bytes_deleted_total"),
            "{text}"
        );
        assert!(
            text.contains("rustystore_stale_uploads_reaped_total"),
            "{text}"
        );
    }

    #[test]
    fn operation_duration_histogram_is_exposed() {
        register_metrics().unwrap();
        record_operation("upload", "success", Duration::from_millis(25));
        record_operation("download", "failure", Duration::from_millis(250));

        let text = prometheus_metrics();
        assert!(
            text.contains("rustystore_operation_duration_seconds_bucket"),
            "{text}"
        );
        assert!(text.contains("operation=\"upload\""), "{text}");
        assert!(text.contains("outcome=\"failure\""), "{text}");
    }

    #[test]
    fn event_codes_are_stable_and_distinct() {
        let codes = [
            events::AUTH_FAILURE,
            events::UPLOAD_FAILED,
            events::RECOVERY_FAILED,
            events::GC_COMPLETED,
            events::OPS_PERMIT_REJECTED,
            events::OPS_COMMAND_EXECUTED,
        ];
        assert_eq!(codes.len(), 6);
        let mut unique = std::collections::BTreeSet::new();
        for code in codes {
            assert!(unique.insert(code), "duplicate event code {code}");
            assert!(!code.starts_with("rustystore_"));
            assert!(code.chars().all(|c| c.is_ascii_lowercase() || c == '_'));
        }
    }
}

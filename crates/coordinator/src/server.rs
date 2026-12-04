//! Coordinator server runner.
//! Wires the Tonic service + background tasks to a TCP listener.

use crate::{Coordinator, OpsAuthorizer, OpsGrpcService, OpsPolicy};
use metadata::MetadataStore;
use proto::NodeServiceServer;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

pub struct CoordinatorServer;

impl CoordinatorServer {
    pub async fn run(
        addr: SocketAddr,
        store: Arc<MetadataStore>,
        replication_factor: i32,
        chunk_size_bytes: i64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        Self::run_with_shutdown(
            addr,
            store,
            replication_factor,
            chunk_size_bytes,
            common::shutdown::signal(),
        )
        .await
    }

    /// Serve until `shutdown` resolves, then stop accepting new requests and
    /// let in-flight requests finish.
    pub async fn run_with_shutdown(
        addr: SocketAddr,
        store: Arc<MetadataStore>,
        replication_factor: i32,
        chunk_size_bytes: i64,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let listener = tokio::net::TcpListener::bind(addr).await?;
        Self::serve_with_listener(
            listener,
            store,
            replication_factor,
            chunk_size_bytes,
            shutdown,
        )
        .await
    }

    /// Serve on an already-bound listener until `shutdown` resolves. Useful for
    /// embedding and for tests that need an ephemeral port.
    pub async fn serve_with_listener(
        listener: tokio::net::TcpListener,
        store: Arc<MetadataStore>,
        replication_factor: i32,
        chunk_size_bytes: i64,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let recovery_bandwidth_bytes_per_sec = std::env::var("RECOVERY_BANDWIDTH_BYTES_PER_SEC")
            .ok()
            .map(|raw| common::config::parse_value::<u64>("RECOVERY_BANDWIDTH_BYTES_PER_SEC", &raw))
            .transpose()?
            .filter(|rate| *rate > 0);
        let recovery_aggregate_bytes_per_sec = std::env::var("RECOVERY_AGGREGATE_BYTES_PER_SEC")
            .ok()
            .map(|raw| common::config::parse_value::<u64>("RECOVERY_AGGREGATE_BYTES_PER_SEC", &raw))
            .transpose()?
            .filter(|rate| *rate > 0);
        let recovery_priority_aging_secs: i64 =
            common::config::parse_env("RECOVERY_PRIORITY_AGING_SECS", 60)?;
        if recovery_priority_aging_secs < 0 {
            return Err("RECOVERY_PRIORITY_AGING_SECS must not be negative".into());
        }

        let listener_addr = listener.local_addr()?;
        let advertise_addr = std::env::var("COORDINATOR_ADVERTISE_ADDR")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| {
                let mut addr = listener_addr;
                if addr.ip().is_unspecified() {
                    addr.set_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
                }
                addr.to_string()
            });
        let advertise_addr =
            if advertise_addr.starts_with("http://") || advertise_addr.starts_with("https://") {
                advertise_addr
            } else {
                format!("http://{advertise_addr}")
            };

        let ops_store = Arc::clone(&store);
        let coordinator = Coordinator::new(
            store,
            replication_factor,
            chunk_size_bytes,
            crate::gc::GcConfig::from_env()?,
            recovery_bandwidth_bytes_per_sec,
            recovery_aggregate_bytes_per_sec,
            recovery_priority_aging_secs,
            advertise_addr,
        );
        let svc = coordinator.service();
        let cluster_svc = svc.clone();

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let mut data_shutdown_rx = shutdown_rx.clone();
        let ops_shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            shutdown.await;
            let _ = shutdown_tx.send(true);
        });

        // Ops control plane (Phase 47): separate listener + dedicated mTLS identity.
        // This keeps the trust boundary independent from the data-plane gRPC
        // server. When OPS_GRPC_ADDR is not set, the ops service is not exposed.
        let ops_handle = spawn_ops_server(ops_store, ops_shutdown_rx).await?;

        let mut builder = tonic::transport::Server::builder();
        if let Some(tls) = common::tls::server_config_from_env()? {
            builder = builder.tls_config(tls)?;
        }
        let serve_result = builder
            .add_service(cluster_svc.into_server())
            .add_service(NodeServiceServer::new(svc))
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::TcpListenerStream::new(listener),
                async move {
                    if !*data_shutdown_rx.borrow() {
                        let _ = data_shutdown_rx.changed().await;
                    }
                },
            )
            .await;

        if let Some(handle) = ops_handle {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!("ops gRPC server exited: {e}"),
                Err(e) if e.is_cancelled() => {}
                Err(e) => tracing::warn!("ops gRPC server task failed: {e}"),
            }
        }

        // Background tasks run as long as the Coordinator is alive.
        // The `Coordinator` struct holds the JoinHandles; dropping it
        // matches the process lifetime.
        drop(coordinator);
        serve_result.map_err(|e| e.into())
    }
}
async fn spawn_ops_server(
    store: Arc<MetadataStore>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<
    Option<tokio::task::JoinHandle<Result<(), tonic::transport::Error>>>,
    Box<dyn std::error::Error>,
> {
    let Some(addr_raw) = std::env::var("OPS_GRPC_ADDR")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    else {
        tracing::info!("OPS_GRPC_ADDR not set; ops control-plane gRPC is disabled");
        return Ok(None);
    };

    let addr: SocketAddr = addr_raw.parse()?;
    let tls = match common::tls::ops_server_config_from_env()? {
        Some(cfg) => cfg,
        None => {
            return Err(
                "OPS_GRPC_ADDR is set but OPS_GRPC_TLS_CERT/KEY/CLIENT_CA are not fully configured; refusing to expose ops service without dedicated mTLS"
                    .into(),
            );
        }
    };
    if std::env::var("OPS_GRPC_TLS_CLIENT_CA")
        .ok()
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
    {
        return Err("OPS_GRPC_TLS_CLIENT_CA is required for ops mTLS".into());
    }

    let policy = Arc::new(OpsPolicy::from_env().map_err(|e| e.to_string())?);
    let authorizer = Arc::new(
        OpsAuthorizer::from_env_with_store(Arc::clone(&policy), Some(Arc::clone(&store)))
            .map_err(|e| e.to_string())?,
    );
    let allowed_client_cert_digests = parse_allowed_cert_digests()?;
    if allowed_client_cert_digests.is_empty() {
        return Err(
            "OPS_GRPC_ALLOWED_CLIENT_CERT_SHA256 is required when OPS_GRPC_ADDR is set; refusing to expose ops service without identity pinning"
                .into(),
        );
    }
    let svc =
        OpsGrpcService::with_allowed_client_certs(store, authorizer, allowed_client_cert_digests);

    tracing::info!(
        "ops control-plane listening on {addr} (autonomy={}, policy_digest={})",
        policy.autonomy_level,
        policy.digest_hex
    );

    let handle = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .tls_config(tls)?
            .add_service(svc.into_server())
            .serve_with_shutdown(addr, async move {
                if !*shutdown_rx.borrow() {
                    let _ = shutdown_rx.changed().await;
                }
            })
            .await
    });
    Ok(Some(handle))
}

fn parse_allowed_cert_digests()
-> Result<std::collections::HashSet<String>, Box<dyn std::error::Error>> {
    let raw = std::env::var("OPS_GRPC_ALLOWED_CLIENT_CERT_SHA256")
        .ok()
        .unwrap_or_default();
    let mut out = std::collections::HashSet::new();
    for item in raw.split([',', ';', ' ', '\n', '\t']) {
        let digest = item.trim().to_ascii_lowercase();
        if digest.is_empty() {
            continue;
        }
        if digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!(
                "invalid OPS_GRPC_ALLOWED_CLIENT_CERT_SHA256 entry '{digest}': expected sha256 hex"
            )
            .into());
        }
        out.insert(digest);
    }
    Ok(out)
}

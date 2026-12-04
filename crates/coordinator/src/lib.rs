//! Cluster Coordinator.
//!
//! Maintains cluster metadata, node health/leases, placement decisions, file
//! manifests, and replication scheduling. Runs a Tonic gRPC service for
//! storage-node communication and background tasks for lease expiry,
//! under-replication detection, and recovery scheduling.

mod client;
pub mod gc;
pub mod http;
pub mod ops;
mod placement;
mod server;
mod service;
pub mod types;

pub use client::CoordinatorClient;
pub use gc::GcConfig;
pub use ops::{OpsAuthorizer, OpsGrpcService, OpsPolicy};
pub use placement::{PlacementResult, place_replicas};
pub use server::CoordinatorServer;
pub use service::{Coordinator, CoordinatorService};
pub use types::{ChunkLocationEntry, ChunkManifestEntry, ClusterStats, Manifest, NodeInfoEntry};

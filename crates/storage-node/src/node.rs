//! Storage node state and operations.
//!
//! Wraps the storage engine (FsChunkStore) with node identity. Provides chunk
//! store/retrieve/delete operations used by the gRPC service.

use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, RwLock};
use storage_engine::{ChunkMeta, ChunkStore, FsChunkStore, StoreResult};
use uuid::Uuid;

/// Inner state of a storage node, wrapped in Arc for sharing across gRPC
/// service instances.
#[derive(Clone)]
pub struct StorageNode {
    inner: Arc<StorageNodeInner>,
}

/// Internal node state.
pub(crate) struct StorageNodeInner {
    pub node_id: RwLock<Option<Uuid>>,
    pub store: FsChunkStore,
    /// Cached chunk count for heartbeats. Refreshing with a full directory
    /// listing on every 5-second heartbeat would be O(n) per node; instead we
    /// maintain the count on writes/deletes and periodically reconcile it.
    pub chunk_count: AtomicI64,
}

impl StorageNode {
    /// Create a new storage node with the given storage path.
    pub async fn new(storage_path: impl Into<PathBuf>) -> StoreResult<Self> {
        let store = FsChunkStore::new(storage_path);
        store.init().await?;
        let chunk_count = store.list_chunks().await?.len() as i64;

        Ok(Self {
            inner: Arc::new(StorageNodeInner {
                node_id: RwLock::new(None),
                store,
                chunk_count: AtomicI64::new(chunk_count),
            }),
        })
    }

    /// Get the current node ID, if registered.
    pub fn node_id(&self) -> Option<Uuid> {
        *self.inner.node_id.read().unwrap()
    }

    /// Adopt the node ID assigned by the coordinator during registration.
    pub fn set_node_id(&self, node_id: Uuid) {
        *self.inner.node_id.write().unwrap() = Some(node_id);
    }

    /// Query the current disk capacity of the storage volume.
    pub async fn capacity(&self) -> StoreResult<storage_engine::CapacityInfo> {
        self.inner.store.get_capacity().await
    }

    /// Cached number of stored chunks, used for heartbeat observation.
    pub fn chunk_count(&self) -> i64 {
        self.inner.chunk_count.load(Ordering::Relaxed).max(0)
    }

    /// Reconcile the cached count with the directory listing. Called
    /// periodically by the heartbeat loop so out-of-band file changes (or a
    /// race between concurrent writes of the same id) cannot drift forever.
    pub async fn refresh_chunk_count(&self) -> StoreResult<i64> {
        let count = self.inner.store.list_chunks().await?.len() as i64;
        self.inner.chunk_count.store(count, Ordering::Relaxed);
        Ok(count)
    }

    /// Store a chunk atomically (temp file -> fsync -> rename).
    /// Verifies SHA-256 before exposing the chunk to readers.
    pub async fn store_chunk(
        &self,
        chunk_id: &str,
        data: &[u8],
        expected_sha256: &str,
    ) -> StoreResult<()> {
        let existed = self.inner.store.chunk_exists(chunk_id).await?;
        self.inner
            .store
            .store_chunk(chunk_id, data, expected_sha256)
            .await?;
        if !existed {
            self.inner.chunk_count.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Open a streaming reader for a chunk.
    pub async fn open_chunk_reader(
        &self,
        chunk_id: &str,
    ) -> StoreResult<(ChunkMeta, Box<dyn tokio::io::AsyncRead + Unpin + Send>)> {
        self.inner.store.open_chunk_reader(chunk_id).await
    }

    /// Delete a chunk by id. Returns false if the chunk did not exist.
    pub async fn delete_chunk(&self, chunk_id: &str) -> StoreResult<bool> {
        let deleted = self.inner.store.delete_chunk(chunk_id).await?;
        if deleted {
            // `fetch_update` is deprecated on current Rust and `try_update`
            // is newer than the workspace MSRV, so use an explicit CAS loop.
            let mut current = self.inner.chunk_count.load(Ordering::Relaxed);
            loop {
                let next = current.saturating_sub(1).max(0);
                match self.inner.chunk_count.compare_exchange_weak(
                    current,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => current = actual,
                }
            }
        }
        Ok(deleted)
    }

    /// List stored chunks (metadata only), excluding in-progress temp files.
    pub async fn list_chunks(&self) -> StoreResult<Vec<storage_engine::StoredChunkInfo>> {
        self.inner.store.list_chunks().await
    }

    /// Get the storage path.
    pub fn storage_path(&self) -> &std::path::Path {
        self.inner.store.storage_path()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use storage_engine::FsChunkStore;

    #[tokio::test]
    async fn chunk_count_tracks_store_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let node = StorageNode::new(dir.path().join("chunks")).await.unwrap();
        assert_eq!(node.chunk_count(), 0);

        let data = b"chunk payload";
        let hash = FsChunkStore::sha256_hex(data);
        node.store_chunk("chunk-1", data, &hash).await.unwrap();
        assert_eq!(node.chunk_count(), 1);

        // Rewriting the same id must not inflate the count.
        node.store_chunk("chunk-1", data, &hash).await.unwrap();
        assert_eq!(node.chunk_count(), 1);

        node.refresh_chunk_count().await.unwrap();
        assert_eq!(node.chunk_count(), 1);

        assert!(node.delete_chunk("chunk-1").await.unwrap());
        assert_eq!(node.chunk_count(), 0);
    }
}

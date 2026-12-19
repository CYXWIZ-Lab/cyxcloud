//! Background purge of deleted shards
//!
//! Deleting a shard only marks it deleted in the store: its bytes stay in the
//! store's files until a flush and a compaction drop them. This task runs the
//! store's purge every few minutes while deletes are waiting, off the async
//! threads, so shard reads and writes never wait for it.

use cyxcloud_storage::RocksDbBackend;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

/// How often the node purges deleted shards from disk (when any are waiting)
pub const PURGE_INTERVAL: Duration = Duration::from_secs(300);

/// Purge deleted shards every `period`, the first time at once (deletes left
/// from before a restart). One purge at a time; a slow purge delays the next.
pub async fn run(storage: Arc<RocksDbBackend>, period: Duration) {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let store = storage.clone();
        match tokio::task::spawn_blocking(move || store.purge_deleted()).await {
            Ok(Ok(Some(report))) => info!(
                shards = report.chunks,
                whole_range = report.whole_range,
                elapsed_ms = report.elapsed.as_millis() as u64,
                "Purged deleted shards from disk"
            ),
            Ok(Ok(None)) => {}
            Ok(Err(e)) => warn!(error = %e, "Purging deleted shards failed; trying again later"),
            Err(e) => warn!(error = %e, "Purging deleted shards stopped; trying again later"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use cyxcloud_core::chunk::ChunkId;
    use cyxcloud_storage::backend::StorageBackendSync;
    use cyxcloud_storage::StorageConfig;
    use std::path::Path;
    use tempfile::TempDir;

    /// Whether a file of the store holds `marker` (a file the purge removes
    /// during the scan holds nothing; the empty LOCK file is held open).
    fn on_disk(dir: &Path, marker: &[u8]) -> bool {
        std::fs::read_dir(dir).unwrap().any(|entry| {
            let path = entry.unwrap().path();
            if !path.is_file() || path.file_name().is_some_and(|n| n == "LOCK") {
                return false;
            }
            match std::fs::read(&path) {
                Ok(bytes) => bytes.windows(marker.len()).any(|w| w == marker),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => panic!("cannot read {}: {e}", path.display()),
            }
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_node_removes_a_deleted_shard_from_disk_in_the_background() {
        let dir = TempDir::new().unwrap();
        let config = StorageConfig::new(dir.path()).with_compression(false);
        let storage = Arc::new(RocksDbBackend::open(config).unwrap());
        let marker = b"MARKER-a-shard-the-gateway-deleted";
        let id = ChunkId::from_data(marker);
        storage.put(id, Bytes::from_static(marker)).unwrap();
        storage.flush().unwrap();
        assert!(storage.delete(id).unwrap());
        assert!(on_disk(dir.path(), marker));

        let task = tokio::spawn(run(storage.clone(), Duration::from_millis(50)));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while on_disk(dir.path(), marker) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the deleted shard is still on disk"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        task.abort();
    }
}

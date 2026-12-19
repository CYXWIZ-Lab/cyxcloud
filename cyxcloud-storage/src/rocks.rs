//! RocksDB storage backend
//!
//! Production-grade chunk storage using RocksDB LSM tree.
//! Optimized for large values (chunks) with high write throughput.

use crate::backend::{StorageBackendSync, StorageStats};
use crate::StorageConfig;
use bytes::Bytes;
use cyxcloud_core::chunk::ChunkId;
use cyxcloud_core::error::{CyxCloudError, Result};
use parking_lot::Mutex;
use rocksdb::{
    BlockBasedOptions, BottommostLevelCompaction, Cache, CompactOptions, DBCompressionType,
    FlushOptions, Options, ReadOptions, WriteBatch, WriteOptions, DB, DEFAULT_COLUMN_FAMILY_NAME,
};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, info};

/// Column family names
const CF_CHUNKS: &str = "chunks";
const CF_METADATA: &str = "metadata";

/// Metadata entry `SIZE_PREFIX ++ chunk id` holds the chunk's byte length
/// (u64 LE), written in the same batch as the chunk, so the totals come from
/// these small entries and a put never reads the chunk itself.
const SIZE_PREFIX: &[u8] = b"size:";
/// Present once every stored chunk has its size entry (stores written before
/// size entries get them in one scan at the next open).
const SIZES_INDEXED: &[u8] = b"sizes-indexed";
/// Metadata entry `PURGE_PREFIX ++ chunk id`: the chunk was deleted and its
/// bytes may still be in the store's files until the next purge (see
/// `purge_deleted`). Written in the delete's batch, so a restart keeps it.
/// Value: when the chunk was deleted (Unix nanoseconds, u64 LE).
const PURGE_PREFIX: &[u8] = b"purge:";
/// RocksDB's default target SST file size (open() keeps it): about what a
/// compaction of one key's range rewrites.
const SST_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Locks that make a put's or delete's check and write one step per chunk id.
const STRIPES: usize = 64;

fn size_key(id: &[u8]) -> Vec<u8> {
    [SIZE_PREFIX, id].concat()
}

fn purge_key(id: &[u8]) -> Vec<u8> {
    [PURGE_PREFIX, id].concat()
}

/// Whether a purge of `pending` deleted chunks compacts the whole chunk
/// range: when compacting each deleted key's range would rewrite about as
/// much as the store holds (chunk ids are hashes, so deleted keys are spread
/// over the whole range and their ranges do not merge).
fn purge_whole_range(pending: usize, bytes_used: u64) -> bool {
    (pending as u64).saturating_mul(SST_FILE_BYTES) >= bytes_used
}

/// A deleted chunk waiting for a purge.
struct PendingPurge {
    /// The chunk's key
    key: Box<[u8]>,
    /// Its purge entry's value (when it was deleted)
    stamp: Box<[u8]>,
}

/// What one purge did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PurgeReport {
    /// Deleted chunks whose bytes were removed from the store's files
    pub chunks: usize,
    /// The whole chunk range was compacted (else only the deleted keys')
    pub whole_range: bool,
    /// How long the purge took
    pub elapsed: Duration,
}

fn read_u64(bytes: &[u8]) -> Option<u64> {
    bytes.try_into().ok().map(u64::from_le_bytes)
}

fn add_saturating(counter: &AtomicU64, v: u64) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |x| {
        Some(x.saturating_add(v))
    });
}

fn sub_saturating(counter: &AtomicU64, v: u64) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |x| {
        Some(x.saturating_sub(v))
    });
}

/// RocksDB-based storage backend
pub struct RocksDbBackend {
    /// RocksDB instance
    db: DB,

    /// Configuration
    config: StorageConfig,

    /// Operation counters
    reads: AtomicU64,
    writes: AtomicU64,
    deletes: AtomicU64,

    /// Latency tracking (cumulative microseconds)
    read_latency_total_us: AtomicU64,
    write_latency_total_us: AtomicU64,

    /// Chunks stored and their bytes (value lengths): summed from the size
    /// entries at open, then kept by put and delete, so stats() is cheap
    /// (the health check and the heartbeat call it every few seconds).
    chunk_count: AtomicU64,
    bytes_used: AtomicU64,

    /// One lock per stripe of chunk ids (see STRIPES)
    stripes: Vec<Mutex<()>>,
}

impl RocksDbBackend {
    /// Open or create a RocksDB storage at the given path
    pub fn open(config: StorageConfig) -> Result<Self> {
        info!(path = ?config.path, "Opening RocksDB storage");

        let mut opts = Options::default();
        opts.create_if_missing(true);
        opts.create_missing_column_families(true);

        // Performance tuning for chunk storage
        opts.set_max_open_files(1000);
        opts.set_keep_log_file_num(10);
        opts.set_max_total_wal_size(256 * 1024 * 1024); // 256 MB WAL
        opts.increase_parallelism(config.compaction_threads as i32);
        opts.set_max_background_jobs(config.compaction_threads as i32);

        // Compression for chunks (LZ4 is fast)
        if config.compression {
            opts.set_compression_type(DBCompressionType::Lz4);
        }

        // Block cache for read performance
        let cache = Cache::new_lru_cache(config.cache_size);
        let mut block_opts = BlockBasedOptions::default();
        block_opts.set_block_cache(&cache);
        block_opts.set_block_size(64 * 1024); // 64KB blocks (good for 4MB chunks)
        block_opts.set_cache_index_and_filter_blocks(true);
        // exists() and get() answer "not stored" without reading the levels.
        block_opts.set_bloom_filter(10.0, false);
        block_opts.set_pin_l0_filter_and_index_blocks_in_cache(true);
        opts.set_block_based_table_factory(&block_opts);

        // Optimize for large values (chunks are typically 256KB - 64MB)
        opts.set_min_write_buffer_number(2);
        opts.set_max_write_buffer_number(4);
        opts.set_write_buffer_size(64 * 1024 * 1024); // 64 MB write buffer

        // Column family options
        let cf_descriptors = vec![
            rocksdb::ColumnFamilyDescriptor::new(CF_CHUNKS, opts.clone()),
            rocksdb::ColumnFamilyDescriptor::new(CF_METADATA, Self::metadata_options()),
        ];

        // Create directory if it doesn't exist
        std::fs::create_dir_all(&config.path).map_err(|e| {
            CyxCloudError::Storage(format!("Failed to create storage directory: {}", e))
        })?;

        // Open database
        let db = DB::open_cf_descriptors(&opts, &config.path, cf_descriptors)
            .map_err(|e| CyxCloudError::Storage(format!("Failed to open RocksDB: {}", e)))?;

        if db
            .get_cf(&Self::cf(&db, CF_METADATA)?, SIZES_INDEXED)
            .map_err(|e| CyxCloudError::Storage(format!("Read failed: {}", e)))?
            .is_none()
        {
            Self::index_sizes(&db)?;
        }
        let (chunk_count, bytes_used) = Self::sum_sizes(&db)?;
        info!(
            chunk_count,
            bytes_used, "RocksDB storage opened successfully"
        );

        Ok(Self {
            db,
            config,
            reads: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            deletes: AtomicU64::new(0),
            read_latency_total_us: AtomicU64::new(0),
            write_latency_total_us: AtomicU64::new(0),
            chunk_count: AtomicU64::new(chunk_count),
            bytes_used: AtomicU64::new(bytes_used),
            stripes: (0..STRIPES).map(|_| Mutex::new(())).collect(),
        })
    }

    /// The metadata family holds the size entries put and delete look up
    /// first: a bloom filter answers "no entry" (a new chunk) cheaply.
    fn metadata_options() -> Options {
        let mut block_opts = BlockBasedOptions::default();
        block_opts.set_bloom_filter(10.0, false);
        let mut opts = Options::default();
        opts.set_block_based_table_factory(&block_opts);
        opts
    }

    fn cf<'a>(db: &'a DB, name: &str) -> Result<std::sync::Arc<rocksdb::BoundColumnFamily<'a>>> {
        db.cf_handle(name)
            .ok_or_else(|| CyxCloudError::Storage(format!("{} column family missing", name)))
    }

    /// Give every stored chunk its size entry (a store written before size
    /// entries): one scan of the chunks, outside the block cache.
    fn index_sizes(db: &DB) -> Result<()> {
        info!("Indexing stored chunk sizes (once per store)");
        let chunks = Self::cf(db, CF_CHUNKS)?;
        let meta = Self::cf(db, CF_METADATA)?;
        let mut read_opts = ReadOptions::default();
        read_opts.fill_cache(false);
        let mut batch = WriteBatch::default();
        let (mut indexed, mut bytes) = (0u64, 0u64);
        for item in db.iterator_cf_opt(&chunks, read_opts, rocksdb::IteratorMode::Start) {
            let (key, value) =
                item.map_err(|e| CyxCloudError::Storage(format!("Scan failed: {}", e)))?;
            batch.put_cf(&meta, size_key(&key), (value.len() as u64).to_le_bytes());
            indexed += 1;
            bytes += value.len() as u64;
            if indexed % 10_000 == 0 {
                info!(indexed, bytes, "Indexing stored chunk sizes");
            }
            if batch.len() >= 1000 {
                db.write(std::mem::take(&mut batch))
                    .map_err(|e| CyxCloudError::Storage(format!("Write failed: {}", e)))?;
            }
        }
        info!(indexed, bytes, "Chunk sizes indexed");
        batch.put_cf(&meta, SIZES_INDEXED, []);
        db.write(batch)
            .map_err(|e| CyxCloudError::Storage(format!("Write failed: {}", e)))
    }

    /// Chunk count and bytes from the size entries.
    fn sum_sizes(db: &DB) -> Result<(u64, u64)> {
        let meta = Self::cf(db, CF_METADATA)?;
        let (mut count, mut bytes) = (0u64, 0u64);
        let mode = rocksdb::IteratorMode::From(SIZE_PREFIX, rocksdb::Direction::Forward);
        for item in db.iterator_cf(&meta, mode) {
            let (key, value) =
                item.map_err(|e| CyxCloudError::Storage(format!("Scan failed: {}", e)))?;
            if !key.starts_with(SIZE_PREFIX) {
                break;
            }
            count += 1;
            bytes = bytes.saturating_add(read_u64(&value).unwrap_or(0));
        }
        Ok((count, bytes))
    }

    /// The stored size of a chunk, from its size entry (None: not stored;
    /// a damaged entry counts as 0 bytes, as sum_sizes counts it).
    fn stored_size(&self, key: &[u8]) -> Result<Option<u64>> {
        Ok(self
            .db
            .get_pinned_cf(&self.cf_metadata(), size_key(key))
            .map_err(|e| CyxCloudError::Storage(format!("Read failed: {}", e)))?
            .map(|v| read_u64(&v).unwrap_or(0)))
    }

    fn stripe(&self, key: &[u8]) -> &Mutex<()> {
        &self.stripes[key.first().copied().unwrap_or(0) as usize % STRIPES]
    }

    /// Open with default configuration
    pub fn open_default<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open(StorageConfig::new(path.as_ref()))
    }

    /// Get the chunks column family handle
    fn cf_chunks(&self) -> std::sync::Arc<rocksdb::BoundColumnFamily<'_>> {
        self.db
            .cf_handle(CF_CHUNKS)
            .expect("Chunks column family should exist")
    }

    /// Get the metadata column family handle
    #[allow(dead_code)]
    fn cf_metadata(&self) -> std::sync::Arc<rocksdb::BoundColumnFamily<'_>> {
        self.db
            .cf_handle(CF_METADATA)
            .expect("Metadata column family should exist")
    }

    /// Flush every column family's memtable to SST files. The write-ahead
    /// log is shared by the families, and a log file is removed only once
    /// no family needs it, so the default family is flushed too.
    fn flush_all(&self) -> Result<()> {
        let mut opts = FlushOptions::default();
        opts.set_wait(true);
        let default = Self::cf(&self.db, DEFAULT_COLUMN_FAMILY_NAME)?;
        self.db
            .flush_cfs_opt(&[&self.cf_chunks(), &self.cf_metadata(), &default], &opts)
            .map_err(|e| CyxCloudError::Storage(format!("Flush failed: {}", e)))
    }

    /// The deleted chunks waiting for a purge.
    fn pending_purges(&self) -> Result<Vec<PendingPurge>> {
        let mode = rocksdb::IteratorMode::From(PURGE_PREFIX, rocksdb::Direction::Forward);
        let mut pending = Vec::new();
        for item in self.db.iterator_cf(&self.cf_metadata(), mode) {
            let (key, stamp) =
                item.map_err(|e| CyxCloudError::Storage(format!("Scan failed: {}", e)))?;
            let Some(id) = key.strip_prefix(PURGE_PREFIX) else {
                break;
            };
            pending.push(PendingPurge {
                key: Box::from(id),
                stamp,
            });
        }
        Ok(pending)
    }

    /// Remove the bytes of deleted chunks from the store's files. A delete
    /// only writes a tombstone: the old bytes stay in the write-ahead log
    /// and in SST files until a flush and a compaction drop them. Returns
    /// None when no delete is waiting. Blocks for the flush and the
    /// compaction (run it off the async threads); reads, writes and
    /// RocksDB's own compactions go on meanwhile.
    pub fn purge_deleted(&self) -> Result<Option<PurgeReport>> {
        let pending = self.pending_purges()?;
        if pending.is_empty() {
            return Ok(None);
        }
        let whole_range = purge_whole_range(pending.len(), self.bytes_used.load(Ordering::Relaxed));
        self.purge(&pending, whole_range).map(Some)
    }

    fn purge(&self, pending: &[PendingPurge], whole_range: bool) -> Result<PurgeReport> {
        let start = Instant::now();

        // Memtables to SST files: a value deleted while still in the
        // memtable is dropped here, and the log files holding the deleted
        // values are no longer needed and get removed.
        self.flush_all()?;

        // Compaction drops a tombstone and the values it hides once it
        // reaches the bottommost level; ForceOptimized makes RocksDB rewrite
        // that level too (by default it skips it without a compaction
        // filter), once per file.
        let mut opts = CompactOptions::default();
        opts.set_exclusive_manual_compaction(false);
        opts.set_bottommost_level_compaction(BottommostLevelCompaction::ForceOptimized);
        let chunks = self.cf_chunks();
        if whole_range {
            self.db
                .compact_range_cf_opt(&chunks, None::<&[u8]>, None::<&[u8]>, &opts);
        } else {
            for p in pending {
                self.db
                    .compact_range_cf_opt(&chunks, Some(&p.key), Some(&p.key), &opts);
            }
        }

        // Clear the entries this purge covered. A chunk deleted again since
        // (stored again, then deleted) has a newer stamp and waits for the
        // next purge.
        let meta = self.cf_metadata();
        for p in pending {
            let _guard = self.stripe(&p.key).lock();
            let entry = purge_key(&p.key);
            let current = self
                .db
                .get_pinned_cf(&meta, &entry)
                .map_err(|e| CyxCloudError::Storage(format!("Read failed: {}", e)))?;
            if current.as_deref() == Some(&*p.stamp) {
                self.db
                    .delete_cf(&meta, &entry)
                    .map_err(|e| CyxCloudError::Storage(format!("Delete failed: {}", e)))?;
            }
        }

        Ok(PurgeReport {
            chunks: pending.len(),
            whole_range,
            elapsed: start.elapsed(),
        })
    }
}

impl StorageBackendSync for RocksDbBackend {
    fn put(&self, id: ChunkId, data: Bytes) -> Result<()> {
        let start = Instant::now();
        let key = id.as_bytes();

        // Check, write and count as one step for this id.
        let _guard = self.stripe(key).lock();

        // Chunk ids are content hashes: an id already stored holds the same
        // bytes (or a damaged copy being repaired), so writing it again
        // needs no new room and does not count again.
        let existing = self.stored_size(key)?;
        let len = data.len() as u64;

        // Check capacity if set
        if existing.is_none() && self.config.max_capacity > 0 {
            let current_size = self.bytes_used.load(Ordering::Relaxed);
            if current_size.saturating_add(len) > self.config.max_capacity {
                return Err(CyxCloudError::StorageFull {
                    used: current_size,
                    capacity: self.config.max_capacity,
                });
            }
        }

        // Configure write options
        let mut write_opts = WriteOptions::default();
        write_opts.set_sync(false); // Async writes for performance

        // The chunk and its size entry in one batch
        let mut batch = WriteBatch::default();
        batch.put_cf(&self.cf_chunks(), key, &data);
        batch.put_cf(&self.cf_metadata(), size_key(key), len.to_le_bytes());
        self.db
            .write_opt(batch, &write_opts)
            .map_err(|e| CyxCloudError::Storage(format!("Write failed: {}", e)))?;
        match existing {
            None => {
                add_saturating(&self.chunk_count, 1);
                add_saturating(&self.bytes_used, len);
            }
            Some(old) => {
                add_saturating(&self.bytes_used, len);
                sub_saturating(&self.bytes_used, old);
            }
        }

        // Track latency and count
        let elapsed_us = start.elapsed().as_micros() as u64;
        self.write_latency_total_us
            .fetch_add(elapsed_us, Ordering::Relaxed);
        self.writes.fetch_add(1, Ordering::Relaxed);
        debug!(chunk_id = %id, size = data.len(), latency_us = elapsed_us, "Stored chunk");

        Ok(())
    }

    fn get(&self, id: ChunkId) -> Result<Option<Bytes>> {
        let start = Instant::now();
        let key = id.as_bytes();

        let result = self
            .db
            .get_cf(&self.cf_chunks(), key)
            .map_err(|e| CyxCloudError::Storage(format!("Read failed: {}", e)))?;

        // Track latency and count
        let elapsed_us = start.elapsed().as_micros() as u64;
        self.read_latency_total_us
            .fetch_add(elapsed_us, Ordering::Relaxed);
        self.reads.fetch_add(1, Ordering::Relaxed);

        Ok(result.map(Bytes::from))
    }

    fn delete(&self, id: ChunkId) -> Result<bool> {
        let key = id.as_bytes();

        let _guard = self.stripe(key).lock();

        // Its size first (and whether it is there at all)
        let Some(size) = self.stored_size(key)? else {
            return Ok(false);
        };

        // The bytes stay in the store's files until the next purge.
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let mut batch = WriteBatch::default();
        batch.delete_cf(&self.cf_chunks(), key);
        batch.delete_cf(&self.cf_metadata(), size_key(key));
        batch.put_cf(&self.cf_metadata(), purge_key(key), stamp.to_le_bytes());
        self.db
            .write(batch)
            .map_err(|e| CyxCloudError::Storage(format!("Delete failed: {}", e)))?;
        sub_saturating(&self.chunk_count, 1);
        sub_saturating(&self.bytes_used, size);

        self.deletes.fetch_add(1, Ordering::Relaxed);
        debug!(chunk_id = %id, "Deleted chunk");

        Ok(true)
    }

    fn exists(&self, id: ChunkId) -> Result<bool> {
        let key = id.as_bytes();

        // Use key_may_exist for fast path
        if !self.db.key_may_exist_cf(&self.cf_chunks(), key) {
            return Ok(false);
        }

        // Confirm with actual read (key_may_exist can have false positives)
        let result = self
            .db
            .get_cf(&self.cf_chunks(), key)
            .map_err(|e| CyxCloudError::Storage(format!("Exists check failed: {}", e)))?;

        Ok(result.is_some())
    }

    fn stats(&self) -> Result<StorageStats> {
        let chunk_count = self.chunk_count.load(Ordering::Relaxed);
        let bytes_used = self.bytes_used.load(Ordering::Relaxed);

        // Calculate average latencies
        let reads = self.reads.load(Ordering::Relaxed);
        let writes = self.writes.load(Ordering::Relaxed);
        let read_latency_total = self.read_latency_total_us.load(Ordering::Relaxed);
        let write_latency_total = self.write_latency_total_us.load(Ordering::Relaxed);

        let avg_read_latency_us = read_latency_total.checked_div(reads).unwrap_or(0);
        let avg_write_latency_us = write_latency_total.checked_div(writes).unwrap_or(0);

        let stats = StorageStats {
            chunk_count,
            bytes_used,
            bytes_capacity: self.config.max_capacity,
            reads,
            writes,
            deletes: self.deletes.load(Ordering::Relaxed),
            avg_read_latency_us,
            avg_write_latency_us,
        };

        Ok(stats)
    }

    fn list_chunks(&self) -> Result<Vec<ChunkId>> {
        let mut chunks = Vec::new();

        let iter = self
            .db
            .iterator_cf(&self.cf_chunks(), rocksdb::IteratorMode::Start);

        for (key, _) in iter.flatten() {
            if key.len() == 32 {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&key);
                chunks.push(ChunkId::from_bytes(arr));
            }
        }

        Ok(chunks)
    }

    fn flush(&self) -> Result<()> {
        self.flush_all()?;

        debug!("Flushed storage to disk");
        Ok(())
    }
}

impl Drop for RocksDbBackend {
    fn drop(&mut self) {
        info!("Closing RocksDB storage");
        // RocksDB handles cleanup automatically
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_backend() -> (RocksDbBackend, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig::new(temp_dir.path());
        let backend = RocksDbBackend::open(config).unwrap();
        (backend, temp_dir)
    }

    #[test]
    fn stats_follow_puts_and_deletes_and_survive_a_reopen() {
        let temp_dir = TempDir::new().unwrap();
        let backend = RocksDbBackend::open(StorageConfig::new(temp_dir.path())).unwrap();
        let a = ChunkId::from_data(b"a");
        let b = ChunkId::from_data(b"b");
        backend.put(a, Bytes::from_static(b"12345")).unwrap();
        backend.put(a, Bytes::from_static(b"12345")).unwrap(); // same chunk again
        backend.put(b, Bytes::from_static(b"123")).unwrap();
        let s = backend.stats().unwrap();
        assert_eq!((s.chunk_count, s.bytes_used), (2, 8));
        assert!(backend.delete(a).unwrap());
        assert!(!backend.delete(a).unwrap());
        let s = backend.stats().unwrap();
        assert_eq!((s.chunk_count, s.bytes_used), (1, 3));
        drop(backend);
        let reopened = RocksDbBackend::open(StorageConfig::new(temp_dir.path())).unwrap();
        let s = reopened.stats().unwrap();
        assert_eq!((s.chunk_count, s.bytes_used), (1, 3));
    }

    #[test]
    fn concurrent_puts_and_deletes_of_one_chunk_count_it_once() {
        let temp_dir = TempDir::new().unwrap();
        let backend =
            std::sync::Arc::new(RocksDbBackend::open(StorageConfig::new(temp_dir.path())).unwrap());
        let id = ChunkId::from_data(b"shared");
        let run = |f: fn(&RocksDbBackend, ChunkId)| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let b = backend.clone();
                    std::thread::spawn(move || f(&b, id))
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
        };
        run(|b, id| b.put(id, Bytes::from_static(b"1234")).unwrap());
        let s = backend.stats().unwrap();
        assert_eq!((s.chunk_count, s.bytes_used), (1, 4));
        // Another chunk stays, so a delete counted twice would show (not
        // floor at zero).
        backend
            .put(ChunkId::from_data(b"other"), Bytes::from_static(b"12"))
            .unwrap();
        run(|b, id| {
            b.delete(id).unwrap();
        });
        let s = backend.stats().unwrap();
        assert_eq!(
            (s.chunk_count, s.bytes_used),
            (1, 2),
            "each delete counted once"
        );
    }

    #[test]
    fn a_store_without_size_entries_is_indexed_once_at_open() {
        let temp_dir = TempDir::new().unwrap();
        {
            let backend = RocksDbBackend::open(StorageConfig::new(temp_dir.path())).unwrap();
            backend
                .put(ChunkId::from_data(b"x"), Bytes::from_static(b"abcdef"))
                .unwrap();
            backend
                .put(ChunkId::from_data(b"y"), Bytes::from_static(b"gh"))
                .unwrap();
            // As a store written before size entries: chunks only.
            let meta = backend.cf_metadata();
            for id in [ChunkId::from_data(b"x"), ChunkId::from_data(b"y")] {
                backend
                    .db
                    .delete_cf(&meta, size_key(id.as_bytes()))
                    .unwrap();
            }
            backend.db.delete_cf(&meta, SIZES_INDEXED).unwrap();
        }
        let reopened = RocksDbBackend::open(StorageConfig::new(temp_dir.path())).unwrap();
        let s = reopened.stats().unwrap();
        assert_eq!((s.chunk_count, s.bytes_used), (2, 8));
        assert!(
            reopened
                .db
                .get_cf(&reopened.cf_metadata(), SIZES_INDEXED)
                .unwrap()
                .is_some(),
            "indexed once: the marker is set"
        );
    }

    #[test]
    fn repairing_a_chunk_with_other_bytes_keeps_one_count() {
        let (backend, _dir) = create_test_backend();
        let id = ChunkId::from_data(b"r");
        backend.put(id, Bytes::from_static(b"damaged!!")).unwrap();
        backend.put(id, Bytes::from_static(b"good")).unwrap();
        let s = backend.stats().unwrap();
        assert_eq!((s.chunk_count, s.bytes_used), (1, 4));
    }

    /// How often `marker` appears in the store's files (the empty LOCK
    /// file is held by the open store and skipped).
    fn occurrences_on_disk(dir: &Path, marker: &[u8]) -> usize {
        let mut count = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if !path.is_file() || path.file_name().is_some_and(|n| n == "LOCK") {
                continue;
            }
            // RocksDB may remove a file (its own compactions) meanwhile.
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => panic!("cannot read {}: {e}", path.display()),
            };
            count += bytes.windows(marker.len()).filter(|w| *w == marker).count();
        }
        count
    }

    /// A chunk value that carries `marker` once, amid other bytes.
    fn marked_value(marker: &[u8]) -> Bytes {
        let filler: Vec<u8> = (0..32 * 1024u32).map(|i| (i % 251) as u8).collect();
        Bytes::from([&filler[..], marker, &filler[..]].concat())
    }

    /// Uncompressed, so a scan of the files sees every stored value.
    fn open_uncompressed(dir: &Path) -> RocksDbBackend {
        RocksDbBackend::open(StorageConfig::new(dir).with_compression(false)).unwrap()
    }

    #[test]
    fn a_purge_removes_deleted_bytes_from_every_file() {
        for whole_range in [false, true] {
            let temp_dir = TempDir::new().unwrap();
            let backend = open_uncompressed(temp_dir.path());
            let (in_sst, in_log, kept) = (
                &b"MARKER-deleted-from-an-sst-file"[..],
                &b"MARKER-deleted-from-the-log"[..],
                &b"MARKER-kept-chunk"[..],
            );
            let (a, b, k) = (
                ChunkId::from_data(in_sst),
                ChunkId::from_data(in_log),
                ChunkId::from_data(kept),
            );
            backend.put(a, marked_value(in_sst)).unwrap();
            backend.put(k, marked_value(kept)).unwrap();
            backend.flush().unwrap(); // a and k now in an SST file
            backend.put(b, marked_value(in_log)).unwrap(); // b in the log only
            assert!(backend.delete(a).unwrap());
            assert!(backend.delete(b).unwrap());

            // The scan sees the bytes a delete leaves behind.
            assert!(occurrences_on_disk(temp_dir.path(), in_sst) > 0);
            assert!(occurrences_on_disk(temp_dir.path(), in_log) > 0);

            let pending = backend.pending_purges().unwrap();
            assert_eq!(pending.len(), 2);
            let report = backend.purge(&pending, whole_range).unwrap();
            assert_eq!((report.chunks, report.whole_range), (2, whole_range));

            assert_eq!(
                occurrences_on_disk(temp_dir.path(), in_sst),
                0,
                "whole_range {whole_range}: deleted bytes left in an SST file"
            );
            assert_eq!(
                occurrences_on_disk(temp_dir.path(), in_log),
                0,
                "whole_range {whole_range}: deleted bytes left in the log"
            );
            // The scan also reads SST files: the kept chunk is found there.
            assert!(occurrences_on_disk(temp_dir.path(), kept) > 0);
            assert_eq!(backend.get(k).unwrap().unwrap(), marked_value(kept));
            let s = backend.stats().unwrap();
            assert_eq!(
                (s.chunk_count, s.bytes_used),
                (1, marked_value(kept).len() as u64)
            );
            assert_eq!(
                backend.purge_deleted().unwrap(),
                None,
                "nothing left to purge"
            );
        }
    }

    #[test]
    fn a_delete_waits_for_its_purge_across_a_restart() {
        let temp_dir = TempDir::new().unwrap();
        let marker = &b"MARKER-deleted-before-a-restart"[..];
        let id = ChunkId::from_data(marker);
        {
            let backend = open_uncompressed(temp_dir.path());
            backend.put(id, marked_value(marker)).unwrap();
            backend.flush().unwrap();
            assert!(backend.delete(id).unwrap());
        }
        let backend = open_uncompressed(temp_dir.path());
        assert!(occurrences_on_disk(temp_dir.path(), marker) > 0);
        let report = backend
            .purge_deleted()
            .unwrap()
            .expect("the delete is still pending");
        assert_eq!(report.chunks, 1);
        assert_eq!(occurrences_on_disk(temp_dir.path(), marker), 0);
    }

    #[test]
    fn chunks_not_deleted_survive_a_purge_intact() {
        for whole_range in [false, true] {
            let temp_dir = TempDir::new().unwrap();
            let backend = open_uncompressed(temp_dir.path());
            let ids: Vec<ChunkId> = (0..20u8).map(|i| ChunkId::from_data(&[i])).collect();
            let value = |i: usize| Bytes::from(vec![i as u8; 10_000 + i]);
            for (i, id) in ids.iter().enumerate() {
                backend.put(*id, value(i)).unwrap();
            }
            backend.flush().unwrap();
            for id in ids.iter().step_by(2) {
                assert!(backend.delete(*id).unwrap());
            }
            let pending = backend.pending_purges().unwrap();
            backend.purge(&pending, whole_range).unwrap();
            let mut kept_bytes = 0;
            for (i, id) in ids.iter().enumerate() {
                if i % 2 == 0 {
                    assert_eq!(backend.get(*id).unwrap(), None);
                } else {
                    assert_eq!(backend.get(*id).unwrap().unwrap(), value(i));
                    kept_bytes += value(i).len() as u64;
                }
            }
            let s = backend.stats().unwrap();
            assert_eq!((s.chunk_count, s.bytes_used), (10, kept_bytes));
        }
    }

    #[test]
    fn a_chunk_deleted_again_during_a_purge_waits_for_the_next() {
        let (backend, _dir) = create_test_backend();
        let id = ChunkId::from_data(b"again");
        backend.put(id, Bytes::from_static(b"first")).unwrap();
        backend.delete(id).unwrap();
        let pending = backend.pending_purges().unwrap();
        std::thread::sleep(Duration::from_millis(2)); // a later stamp
        backend.put(id, Bytes::from_static(b"first")).unwrap();
        backend.delete(id).unwrap();
        backend.purge(&pending, false).unwrap();
        assert_eq!(backend.pending_purges().unwrap().len(), 1);
        assert_eq!(backend.purge_deleted().unwrap().map(|r| r.chunks), Some(1));
        assert!(backend.pending_purges().unwrap().is_empty());
    }

    #[test]
    fn a_purge_compacts_the_whole_range_when_that_rewrites_less() {
        assert!(purge_whole_range(1, 0));
        assert!(purge_whole_range(1, SST_FILE_BYTES));
        assert!(!purge_whole_range(1, SST_FILE_BYTES + 1));
        assert!(!purge_whole_range(10, 100 * SST_FILE_BYTES));
        assert!(purge_whole_range(100, 100 * SST_FILE_BYTES));
    }

    #[test]
    fn test_put_get() {
        let (backend, _dir) = create_test_backend();
        let id = ChunkId::from_data(b"test");
        let data = Bytes::from_static(b"hello world");

        backend.put(id, data.clone()).unwrap();
        let retrieved = backend.get(id).unwrap().unwrap();
        assert_eq!(retrieved, data);
    }

    #[test]
    fn test_persistence() {
        let temp_dir = TempDir::new().unwrap();
        let config = StorageConfig::new(temp_dir.path());
        let id = ChunkId::from_data(b"persist");
        let data = Bytes::from_static(b"persistent data");

        // Write and close
        {
            let backend = RocksDbBackend::open(config.clone()).unwrap();
            backend.put(id, data.clone()).unwrap();
            backend.flush().unwrap();
        }

        // Reopen and verify
        {
            let backend = RocksDbBackend::open(config).unwrap();
            let retrieved = backend.get(id).unwrap().unwrap();
            assert_eq!(retrieved, data);
        }
    }

    #[test]
    fn test_delete() {
        let (backend, _dir) = create_test_backend();
        let id = ChunkId::from_data(b"delete_me");
        let data = Bytes::from_static(b"to be deleted");

        backend.put(id, data).unwrap();
        assert!(backend.exists(id).unwrap());

        assert!(backend.delete(id).unwrap());
        assert!(!backend.exists(id).unwrap());
    }

    #[test]
    fn test_large_chunk() {
        let (backend, _dir) = create_test_backend();
        let id = ChunkId::from_data(b"large");
        let data = Bytes::from(vec![42u8; 4 * 1024 * 1024]); // 4 MB

        backend.put(id, data.clone()).unwrap();
        let retrieved = backend.get(id).unwrap().unwrap();
        assert_eq!(retrieved, data);
    }

    #[test]
    fn test_list_chunks() {
        let (backend, _dir) = create_test_backend();

        let ids: Vec<ChunkId> = (0..10).map(|i| ChunkId::from_data(&[i])).collect();

        for id in &ids {
            backend.put(*id, Bytes::from_static(b"data")).unwrap();
        }

        let listed = backend.list_chunks().unwrap();
        assert_eq!(listed.len(), 10);
    }

    #[test]
    fn test_latency_tracking() {
        let (backend, _dir) = create_test_backend();

        // Initially no operations, no latency
        let stats = backend.stats().unwrap();
        assert_eq!(stats.reads, 0);
        assert_eq!(stats.writes, 0);
        assert_eq!(stats.avg_read_latency_us, 0);
        assert_eq!(stats.avg_write_latency_us, 0);

        // Perform some writes
        for i in 0..10u8 {
            let id = ChunkId::from_data(&[i]);
            let data = Bytes::from(vec![i; 1024]);
            backend.put(id, data).unwrap();
        }

        // Check write stats
        let stats = backend.stats().unwrap();
        assert_eq!(stats.writes, 10);
        // Write latency should be non-zero (at least 1 microsecond per op typically)
        // but we don't assert on exact value since it's system-dependent

        // Perform some reads
        for i in 0..10u8 {
            let id = ChunkId::from_data(&[i]);
            backend.get(id).unwrap();
        }

        // Check read stats
        let stats = backend.stats().unwrap();
        assert_eq!(stats.reads, 10);
        assert_eq!(stats.writes, 10);
        // Average latencies should be tracked
        // They may be 0 on very fast systems, so we just check they don't panic
    }
}

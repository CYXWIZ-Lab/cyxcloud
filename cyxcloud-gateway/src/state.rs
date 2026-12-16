//! Application State
//!
//! Shared state for all gateway components.
//! Integrates with cyxcloud-metadata for persistent storage.
//! Uses NodeClient for chunk operations with storage nodes.

#![allow(unused_imports)]
#![allow(unused_variables)]

use bytes::Bytes;
use cyxcloud_core::{
    crypto::ContentHash, reassemble_chunks, split_into_chunks, ErasureEncoder, ShardData,
    DATA_SHARDS, DEFAULT_CHUNK_SIZE, PARITY_SHARDS, TOTAL_SHARDS,
};
use cyxcloud_metadata::{
    CreateChunk, MetadataConfig, MetadataError, MetadataService, PlacementConfig, PlacementEngine,
    PlacementNode,
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::auth::{AuthConfig, AuthService, Claims};
use crate::node_client::{ChunkMeta, NodeClient, NodeClientConfig};
use crate::s3_api::{ObjectInfo, ObjectMetadata, S3Error, S3Result};
use crate::websocket::EventHub;

/// Maximum number of in-memory buckets (development mode)
const MAX_MEMORY_BUCKETS: usize = 1000;

/// Maximum total bytes stored in memory (256 MB)
const MAX_MEMORY_BYTES: usize = 256 * 1024 * 1024;

/// Gateway configuration
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    /// PostgreSQL connection URL
    pub database_url: Option<String>,

    /// Redis connection URL
    pub redis_url: Option<String>,

    /// Use in-memory storage (for development/testing)
    pub use_memory_storage: bool,

    /// How long to keep retrying the metadata database at start-up before
    /// giving up. A gateway with a database URL never runs from memory.
    pub database_connect_wait: std::time::Duration,

    /// The storage master key (files are sealed before they reach the nodes)
    pub storage_key: Option<crate::storage_key::MasterKey>,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            database_url: None,
            redis_url: None,
            use_memory_storage: true, // Default to memory for easy development
            database_connect_wait: std::time::Duration::from_secs(60),
            storage_key: None,
        }
    }
}

impl GatewayConfig {
    /// Create config for production with database
    /// How long start-up waits for the metadata database before giving up
    pub fn with_database_connect_wait(mut self, wait: std::time::Duration) -> Self {
        self.database_connect_wait = wait;
        self
    }

    pub fn with_database(database_url: impl Into<String>) -> Self {
        Self {
            database_url: Some(database_url.into()),
            redis_url: None,
            use_memory_storage: false,
            database_connect_wait: std::time::Duration::from_secs(60),
            storage_key: None,
        }
    }

    /// Create config from environment variables
    pub fn from_env() -> Self {
        let database_url = std::env::var("DATABASE_URL").ok();
        let redis_url = std::env::var("REDIS_URL").ok();
        let use_memory = std::env::var("USE_MEMORY_STORAGE")
            .map(|v| v == "1" || v.to_lowercase() == "true")
            .unwrap_or(database_url.is_none());

        Self {
            database_url,
            redis_url,
            use_memory_storage: use_memory,
            database_connect_wait: std::time::Duration::from_secs(60),
            storage_key: None,
        }
    }
}

/// Application state shared across all handlers
pub struct AppState {
    /// Event hub for WebSocket broadcasts
    pub event_hub: Arc<EventHub>,

    /// Metadata service (when using database)
    metadata: Option<Arc<MetadataService>>,

    /// Node client for chunk operations
    node_client: Arc<NodeClient>,

    /// Authentication service
    auth: Arc<AuthService>,

    /// In-memory bucket storage (for development)
    memory_buckets: RwLock<HashMap<String, BucketState>>,

    /// Total bytes stored in memory across all buckets
    memory_bytes_used: std::sync::atomic::AtomicUsize,

    /// Whether using memory storage
    use_memory: bool,

    /// The storage master key: files are sealed before they reach the
    /// nodes when it is set (--storage-key)
    storage_key: Option<Arc<crate::storage_key::MasterKey>>,
}

/// Why a stored file cannot be served: which chunk, and the reason.
pub fn chunk_failure_text(index: usize, count: usize, why: &str, detail: &str) -> String {
    let mut text = format!(
        "chunk {} of {} could not be served: {}",
        index + 1,
        count,
        why
    );
    if !detail.is_empty() {
        text.push_str(&format!(" ({})", detail));
    }
    text
}

/// What storing an object produced.
#[derive(Debug, Clone)]
pub struct PutOutcome {
    /// Hex content hash (database) or MD5 (memory), as S3 reports it.
    pub etag: String,
    /// The file record, when the gateway has a metadata store.
    pub file_id: Option<Uuid>,
}

/// A shard a node accepted: what its chunk row and location row record.
#[derive(Debug, Clone)]
pub struct SentShard {
    pub shard_id: Vec<u8>,
    pub chunk_index: i32,
    pub shard_index: i32,
    pub is_parity: bool,
    pub size_bytes: i32,
    pub node_address: String,
}

/// Records the shards `sent` for generation `generation` of file `file_id`
/// (a chunk row and a location row each). Returns how many shards of each
/// chunk are stored and recorded; a shard whose row could not be written
/// does not count (nobody could find it).
pub(crate) async fn record_shards(
    meta: &MetadataService,
    nodes: &[cyxcloud_metadata::Node],
    file_id: Uuid,
    generation: i32,
    chunk_count: usize,
    sent: &[SentShard],
) -> Vec<usize> {
    let mut per_chunk = vec![0usize; chunk_count];
    for shard in sent {
        let create_chunk = CreateChunk {
            chunk_id: shard.shard_id.clone(),
            file_id,
            generation,
            chunk_index: shard.chunk_index,
            shard_index: shard.shard_index,
            is_parity: shard.is_parity,
            size_bytes: shard.size_bytes,
            replication_factor: crate::rebalancer_daemon::SHARD_COPIES as i32,
        };
        if let Err(e) = meta.register_chunk(create_chunk).await {
            warn!(error = %e, "Failed to register chunk in database");
            continue;
        }
        if let Some(node) = nodes.iter().find(|n| n.grpc_address == shard.node_address) {
            if let Err(e) = meta.record_chunk_location(&shard.shard_id, node.id).await {
                warn!(error = %e, "Failed to record shard location");
            }
        }
        if let Some(n) = per_chunk.get_mut(shard.chunk_index as usize) {
            *n += 1;
        }
    }
    per_chunk
}

/// Bucket state for in-memory storage
struct BucketState {
    objects: HashMap<String, StoredObject>,
    created_at: chrono::DateTime<chrono::Utc>,
}

/// Stored object for in-memory storage
struct StoredObject {
    data: Bytes,
    content_type: String,
    etag: String,
    created_at: chrono::DateTime<chrono::Utc>,
}

impl AppState {
    /// Create a new application state with in-memory storage
    pub fn new() -> Self {
        Self {
            event_hub: Arc::new(EventHub::new(1024)),
            metadata: None,
            node_client: Arc::new(NodeClient::new(NodeClientConfig::default())),
            auth: Arc::new(AuthService::from_env()),
            memory_buckets: RwLock::new(HashMap::new()),
            memory_bytes_used: std::sync::atomic::AtomicUsize::new(0),
            use_memory: true,
            storage_key: None,
        }
    }

    /// Create application state with configuration
    pub async fn with_config(config: GatewayConfig) -> Result<Self, MetadataError> {
        let metadata = if let Some(ref db_url) = config.database_url {
            if !config.use_memory_storage {
                let meta_config = MetadataConfig {
                    database_url: db_url.clone(),
                    redis_url: config.redis_url.clone(),
                    ..Default::default()
                };

                // 2026-10-22: a pool time-out at start-up made the gateway fall
                // back to memory and refuse every node silently. Retry while the
                // database comes up; if it does not, stop with the reason.
                let deadline = std::time::Instant::now() + config.database_connect_wait;
                let service = loop {
                    match MetadataService::new(meta_config.clone()).await {
                        Ok(service) => break service,
                        Err(e) if std::time::Instant::now() < deadline => {
                            warn!(
                                error = %e,
                                retry_in_secs = 2,
                                "Metadata database not reachable yet; retrying"
                            );
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        }
                        Err(e) => {
                            error!(
                                error = %e,
                                waited_secs = config.database_connect_wait.as_secs(),
                                "Metadata database unreachable; refusing to start without it"
                            );
                            return Err(e);
                        }
                    }
                };
                info!("Connected to metadata database");
                // A gateway on a database of another shape fails later, request
                // by request; it does not start.
                if let Err(e) = service.migrate().await {
                    error!(
                        error = %e,
                        "The database could not be brought up to date; nothing was started. \
                         \"previously applied but has been modified\" means this build's \
                         migration files differ from the ones the database was made with"
                    );
                    return Err(e);
                }
                Some(Arc::new(service))
            } else {
                None
            }
        } else {
            None
        };

        let use_memory = metadata.is_none();
        if use_memory {
            info!("Using in-memory storage");
        }

        // Build auth service, optionally with Redis for persistent token revocation
        let mut auth_service = AuthService::from_env();
        if let Some(ref redis_url) = config.redis_url {
            match redis::Client::open(redis_url.as_str()) {
                Ok(client) => match client.get_multiplexed_async_connection().await {
                    Ok(conn) => {
                        auth_service = auth_service.with_redis(conn);
                    }
                    Err(e) => {
                        warn!(error = %e, "Failed to connect Redis for token revocation (in-memory only)");
                    }
                },
                Err(e) => {
                    warn!(error = %e, "Invalid Redis URL for token revocation (in-memory only)");
                }
            }
        }

        Ok(Self {
            event_hub: Arc::new(EventHub::new(1024)),
            metadata,
            node_client: Arc::new(NodeClient::new(NodeClientConfig::default())),
            auth: Arc::new(auth_service),
            memory_buckets: RwLock::new(HashMap::new()),
            memory_bytes_used: std::sync::atomic::AtomicUsize::new(0),
            use_memory,
            storage_key: config.storage_key.map(Arc::new),
        })
    }

    /// The storage master key, when files are sealed before the nodes
    pub fn storage_key(&self) -> Option<&crate::storage_key::MasterKey> {
        self.storage_key.as_deref()
    }

    /// Get metadata service reference
    pub fn metadata_service(&self) -> Option<&MetadataService> {
        self.metadata.as_ref().map(|m| m.as_ref())
    }

    /// Get cloned Arc to metadata service (for async operations)
    pub fn metadata_service_arc(&self) -> Option<Arc<MetadataService>> {
        self.metadata.clone()
    }

    /// Get node client reference
    pub fn node_client(&self) -> &NodeClient {
        &self.node_client
    }

    /// Get authentication service reference
    /// The CyxCloud user id for a validated token, with its users row in
    /// place (buckets reference users). Without a metadata store the id is
    /// derived only.
    pub async fn user_for_claims(&self, claims: &Claims) -> Result<Uuid, String> {
        let id = claims.user_uuid();
        if let Some(ref meta) = self.metadata {
            meta.ensure_user(id)
                .await
                .map_err(|e| format!("could not record the user: {}", e))?;
        }
        Ok(id)
    }

    pub fn auth_service(&self) -> &AuthService {
        &self.auth
    }

    /// Get cloned Arc to auth service
    pub fn auth_service_arc(&self) -> Arc<AuthService> {
        self.auth.clone()
    }

    // =========================================================================
    // BUCKET OPERATIONS
    // =========================================================================

    /// Check if bucket exists
    pub async fn bucket_exists(&self, name: &str) -> S3Result<bool> {
        if self.use_memory {
            let buckets = self.memory_buckets.read().await;
            return Ok(buckets.contains_key(name));
        }

        // Use metadata service
        if let Some(ref meta) = self.metadata {
            match meta.get_bucket(name).await {
                Ok(bucket) => Ok(bucket.is_some()),
                Err(e) => {
                    warn!(error = %e, bucket = name, "Failed to check bucket existence");
                    Err(S3Error::Internal(e.to_string()))
                }
            }
        } else {
            Ok(false)
        }
    }

    /// The bucket `name` owned by `owner`, created if missing (the owner's
    /// users row too). An existing bucket is left as it is.
    pub async fn ensure_bucket_for(&self, name: &str, owner: Uuid) -> S3Result<()> {
        if self.bucket_exists(name).await? {
            return Ok(());
        }
        if self.use_memory {
            return self.create_memory_bucket(name).await;
        }
        if let Some(ref meta) = self.metadata {
            meta.ensure_user(owner)
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?;
            if let Err(e) = meta.create_bucket(name, owner).await {
                // Another request created it between the check and the insert: it exists, as wanted.
                if self.bucket_created_meanwhile(name).await {
                    return Ok(());
                }
                return Err(S3Error::Internal(e.to_string()));
            }
            info!(bucket = name, owner = %owner, "Bucket created (database)");
            return Ok(());
        }
        Err(S3Error::Internal(
            "No storage backend available".to_string(),
        ))
    }

    /// Create a bucket owned by `owner` (the signed-in user; their users row
    /// too)
    pub async fn create_bucket(&self, name: &str, owner: Uuid) -> S3Result<()> {
        if self.use_memory {
            return self.create_memory_bucket(name).await;
        }

        // Use metadata service
        if let Some(ref meta) = self.metadata {
            // Check if exists
            if let Ok(Some(_)) = meta.get_bucket(name).await {
                return Err(S3Error::BucketAlreadyExists(name.to_string()));
            }

            meta.ensure_user(owner)
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?;
            if let Err(e) = meta.create_bucket(name, owner).await {
                // Another request created it between the check and the insert (the name is unique).
                if self.bucket_created_meanwhile(name).await {
                    return Err(S3Error::BucketAlreadyExists(name.to_string()));
                }
                return Err(S3Error::Internal(e.to_string()));
            }

            info!(bucket = name, owner = %owner, "Bucket created (database)");
            Ok(())
        } else {
            Err(S3Error::Internal(
                "No storage backend available".to_string(),
            ))
        }
    }

    /// After a failed insert: true when the bucket exists now, so the insert lost a race with
    /// another request creating the same name, rather than failing for another reason.
    async fn bucket_created_meanwhile(&self, name: &str) -> bool {
        match self.metadata {
            Some(ref meta) => matches!(meta.get_bucket(name).await, Ok(Some(_))),
            None => false,
        }
    }

    async fn create_memory_bucket(&self, name: &str) -> S3Result<()> {
        {
            let mut buckets = self.memory_buckets.write().await;

            if buckets.contains_key(name) {
                return Err(S3Error::BucketAlreadyExists(name.to_string()));
            }

            if buckets.len() >= MAX_MEMORY_BUCKETS {
                return Err(S3Error::Internal(format!(
                    "Maximum number of in-memory buckets ({}) reached",
                    MAX_MEMORY_BUCKETS
                )));
            }

            buckets.insert(
                name.to_string(),
                BucketState {
                    objects: HashMap::new(),
                    created_at: chrono::Utc::now(),
                },
            );

            info!(bucket = name, "Bucket created (memory)");
        }
        Ok(())
    }

    /// Delete a bucket
    pub async fn delete_bucket(&self, name: &str) -> S3Result<()> {
        if self.use_memory {
            let mut buckets = self.memory_buckets.write().await;
            buckets.remove(name);
            info!(bucket = name, "Bucket deleted (memory)");
            return Ok(());
        }

        // Use metadata service
        if let Some(ref meta) = self.metadata {
            // Check if bucket exists
            let bucket = meta
                .get_bucket(name)
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?;

            if bucket.is_none() {
                return Err(S3Error::NoSuchBucket(name.to_string()));
            }

            // Check if bucket is empty
            let is_empty = meta
                .bucket_is_empty(name)
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?;

            if !is_empty {
                return Err(S3Error::BucketNotEmpty(name.to_string()));
            }

            // Delete the bucket
            meta.delete_bucket(name)
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?;

            info!(bucket = name, "Bucket deleted (database)");
            return Ok(());
        }

        Err(S3Error::Internal(
            "No storage backend available".to_string(),
        ))
    }

    /// Check if bucket is empty
    pub async fn bucket_is_empty(&self, name: &str) -> S3Result<bool> {
        if self.use_memory {
            let buckets = self.memory_buckets.read().await;
            let bucket = buckets
                .get(name)
                .ok_or_else(|| S3Error::NoSuchBucket(name.to_string()))?;
            return Ok(bucket.objects.is_empty());
        }

        // Use metadata service
        if let Some(ref meta) = self.metadata {
            let is_empty = meta
                .bucket_is_empty(name)
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?;
            return Ok(is_empty);
        }

        // No backend, assume empty
        Ok(true)
    }

    // =========================================================================
    // OBJECT OPERATIONS
    // =========================================================================

    /// Stores an object owned by `owner` (an authenticated user) and reports
    /// the file record it made, which a dataset can then reference. The
    /// in-memory store keeps no file records (file_id is None there).
    pub async fn put_object_as(
        &self,
        owner: Uuid,
        bucket: &str,
        key: &str,
        data: Bytes,
        content_type: &str,
    ) -> S3Result<PutOutcome> {
        if self.use_memory {
            let new_size = data.len();

            // Check memory limit
            let current_bytes = self
                .memory_bytes_used
                .load(std::sync::atomic::Ordering::Relaxed);
            if current_bytes + new_size > MAX_MEMORY_BYTES {
                return Err(S3Error::Internal(format!(
                    "In-memory storage limit ({} MB) exceeded",
                    MAX_MEMORY_BYTES / (1024 * 1024)
                )));
            }

            let mut buckets = self.memory_buckets.write().await;
            let bucket_state = buckets
                .get_mut(bucket)
                .ok_or_else(|| S3Error::NoSuchBucket(bucket.to_string()))?;

            // Calculate ETag (MD5 hash)
            let etag = format!("{:x}", md5::compute(&data));

            // Track size delta (subtract old object size if overwriting)
            let old_size = bucket_state
                .objects
                .get(key)
                .map(|o| o.data.len())
                .unwrap_or(0);

            bucket_state.objects.insert(
                key.to_string(),
                StoredObject {
                    data,
                    content_type: content_type.to_string(),
                    etag: etag.clone(),
                    created_at: chrono::Utc::now(),
                },
            );

            // Update tracked memory usage
            if new_size >= old_size {
                self.memory_bytes_used
                    .fetch_add(new_size - old_size, std::sync::atomic::Ordering::Relaxed);
            } else {
                self.memory_bytes_used
                    .fetch_sub(old_size - new_size, std::sync::atomic::Ordering::Relaxed);
            }

            // Publish event
            drop(buckets);
            self.publish_file_created(bucket, key, 0).await;

            return Ok(PutOutcome {
                etag,
                file_id: None,
            });
        }

        // Use metadata service + node storage with erasure coding
        if let Some(ref meta) = self.metadata {
            // Get bucket info
            meta.get_bucket(bucket)
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?
                .ok_or_else(|| S3Error::NoSuchBucket(bucket.to_string()))?;

            // Get available nodes
            let nodes = meta
                .get_online_nodes()
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?;

            // Need at least TOTAL_SHARDS (14) nodes for optimal distribution
            // but can work with fewer using replication
            if nodes.is_empty() {
                return Err(S3Error::Internal("No storage nodes available".to_string()));
            }

            // The record keeps the hash and size of the bytes the client sent
            // (what every client checks); the nodes get them sealed when the
            // gateway has a storage key.
            let file_id = Uuid::new_v4();
            let content_hash = cyxcloud_core::ContentHash::compute(&data);
            let plain_len = data.len();
            let for_nodes =
                crate::storage_key::for_nodes(self.storage_key.as_deref(), file_id, data)
                    .map_err(|e| S3Error::Internal(format!("could not seal the file: {}", e)))?;
            let (wrapped_key, key_id) = match &for_nodes.stored_as {
                crate::storage_key::StoredAs::Plain => (None, None),
                crate::storage_key::StoredAs::Sealed {
                    wrapped_key,
                    key_id,
                } => (Some(wrapped_key.clone()), Some(key_id.clone())),
            };

            // Split the stored bytes into chunks
            let chunks = split_into_chunks(&for_nodes.bytes, DEFAULT_CHUNK_SIZE, Some(file_id))
                .map_err(|e| S3Error::Internal(e.to_string()))?;
            let chunk_count = chunks.len();

            info!(
                bucket = bucket,
                key = key,
                size = plain_len,
                stored_size = for_nodes.bytes.len(),
                encryption = for_nodes.stored_as.encryption(),
                chunks = chunk_count,
                total_shards = chunk_count * TOTAL_SHARDS,
                "Storing object with {} chunks ({} total shards using {}/{} erasure coding)",
                chunk_count,
                chunk_count * TOTAL_SHARDS,
                DATA_SHARDS,
                PARITY_SHARDS
            );

            // Create file record FIRST so chunks can reference it (foreign key)
            let create_file = cyxcloud_metadata::CreateFile {
                id: Some(file_id),
                name: key.split('/').last().unwrap_or(key).to_string(),
                path: format!("{}/{}", bucket, key),
                content_hash: content_hash.as_bytes().to_vec(),
                size_bytes: plain_len as i64,
                chunk_count: chunk_count as i32,
                data_shards: DATA_SHARDS as i32,
                parity_shards: PARITY_SHARDS as i32,
                chunk_size: DEFAULT_CHUNK_SIZE as i32,
                owner_id: Some(owner),
                bucket: Some(bucket.to_string()),
                content_type: Some(content_type.to_string()),
                metadata: None,
                encryption: for_nodes.stored_as.encryption().to_string(),
                wrapped_key,
                key_id,
            };
            let file = meta
                .register_file(create_file)
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?;
            let encrypted = for_nodes.stored_as != crate::storage_key::StoredAs::Plain;
            drop(for_nodes);

            debug!(file_id = %file.id, "File record created, now storing shards");

            let placement_nodes: Vec<PlacementNode> =
                nodes.iter().map(PlacementNode::from_node).collect();
            let sent = self
                .send_shards(&placement_nodes, &chunks, encrypted)
                .await?;
            drop(chunks);
            let stored_per_chunk =
                record_shards(meta, &nodes, file.id, 0, chunk_count, &sent).await;

            // Every chunk needs DATA_SHARDS stored and recorded shards; a total
            // across chunks can hide one chunk that cannot be read back
            if let Some((short_chunk, have)) = stored_per_chunk
                .iter()
                .enumerate()
                .find(|(_, n)| **n < DATA_SHARDS)
            {
                error!(
                    chunk = short_chunk,
                    have = *have,
                    need = DATA_SHARDS,
                    "Insufficient shards stored; the file is not kept"
                );
                // no half-stored file in listings
                if let Err(e) = meta.delete_file(file.id).await {
                    warn!(error = %e, file_id = %file.id, "Could not remove the failed upload's file record");
                }
                return Err(S3Error::Internal(format!(
                    "chunk {} of {} could not be stored: {} of {} shards stored and recorded, {} needed",
                    short_chunk + 1,
                    chunk_count,
                    have,
                    TOTAL_SHARDS,
                    DATA_SHARDS
                )));
            }

            // Calculate ETag
            let etag = hex::encode(content_hash.as_bytes());

            info!(
                bucket = bucket,
                key = key,
                file_id = %file.id,
                etag = %etag,
                shards_stored = stored_per_chunk.iter().sum::<usize>(),
                "Object stored successfully with erasure coding"
            );

            // Publish event
            self.publish_file_created(bucket, key, plain_len as u64)
                .await;

            return Ok(PutOutcome {
                etag,
                file_id: Some(file.id),
            });
        }

        Err(S3Error::Internal(
            "No storage backend available".to_string(),
        ))
    }

    /// Erasure-codes each chunk into 10 + 4 shards and stores every shard on
    /// the node the placement engine picks (another node if that one fails).
    /// Returns the shards that were stored and where; nothing is recorded in
    /// the database here.
    pub(crate) async fn send_shards(
        &self,
        placement_nodes: &[PlacementNode],
        chunks: &[cyxcloud_core::Chunk],
        encrypted: bool,
    ) -> S3Result<Vec<SentShard>> {
        let erasure_encoder = ErasureEncoder::new()
            .map_err(|e| S3Error::Internal(format!("Failed to create erasure encoder: {}", e)))?;
        let placement_engine = PlacementEngine::new(PlacementConfig::default());
        let mut sent = Vec::with_capacity(chunks.len() * TOTAL_SHARDS);

        for chunk in chunks {
            // Encode chunk into shards using erasure coding
            // For large chunks (> 1MB), use parallel encoding
            let shards = if chunk.data.len() > 1024 * 1024 {
                erasure_encoder.encode_parallel(&chunk.data)
            } else {
                erasure_encoder.encode(&chunk.data)
            }
            .map_err(|e| S3Error::Internal(format!("Erasure encoding failed: {}", e)))?;

            debug!(
                chunk_index = chunk.metadata.index,
                chunk_size = chunk.data.len(),
                shard_count = shards.len(),
                "Encoded chunk into {} shards",
                shards.len()
            );

            // Each shard needs 1 replica (erasure coding provides redundancy)
            let placement_decisions =
                placement_engine.select_nodes(placement_nodes, shards.len(), 1, None);

            for (shard, decision) in shards.iter().zip(placement_decisions.iter()) {
                if decision.nodes.is_empty() {
                    warn!(
                        shard_index = shard.index,
                        "No nodes available for shard, skipping"
                    );
                    continue;
                }

                // shard_id = hash(shard bytes), which the storage node
                // validates before storing
                let shard_id = ContentHash::compute(&shard.data).as_bytes().to_vec();
                let shard_meta = ChunkMeta {
                    size: shard.data.len() as u64,
                    index: chunk.metadata.index,
                    total_chunks: chunk.metadata.total_chunks,
                    parent_id: chunk.metadata.parent_id,
                    created_at: chunk.metadata.created_at,
                    encrypted,
                    shard_index: Some(shard.index as u32),
                };

                // The chosen node first, then any other
                let target = &decision.nodes[0].grpc_address;
                let candidates = std::iter::once(target).chain(
                    placement_nodes
                        .iter()
                        .map(|n| &n.grpc_address)
                        .filter(|a| *a != target),
                );
                for address in candidates {
                    match self
                        .node_client
                        .store_chunk(
                            address,
                            &shard_id,
                            shard.data.clone(),
                            Some(shard_meta.clone()),
                        )
                        .await
                    {
                        Ok(()) => {
                            debug!(
                                chunk_index = chunk.metadata.index,
                                shard_index = shard.index,
                                node = %address,
                                is_parity = shard.is_parity,
                                "Shard stored successfully"
                            );
                            sent.push(SentShard {
                                shard_id: shard_id.clone(),
                                chunk_index: chunk.metadata.index as i32,
                                shard_index: shard.index as i32,
                                is_parity: shard.is_parity,
                                size_bytes: shard.data.len() as i32,
                                node_address: address.clone(),
                            });
                            break;
                        }
                        Err(e) => warn!(
                            error = %e,
                            chunk_index = chunk.metadata.index,
                            shard_index = shard.index,
                            node = %address,
                            "Failed to store shard; trying another node"
                        ),
                    }
                }
            }
        }
        Ok(sent)
    }

    /// Get an object
    pub async fn get_object(&self, bucket: &str, key: &str) -> S3Result<Bytes> {
        if self.use_memory {
            let buckets = self.memory_buckets.read().await;
            let bucket_state = buckets
                .get(bucket)
                .ok_or_else(|| S3Error::NoSuchBucket(bucket.to_string()))?;

            let obj = bucket_state
                .objects
                .get(key)
                .ok_or_else(|| S3Error::NoSuchKey(key.to_string()))?;

            return Ok(obj.data.clone());
        }

        // Use metadata service + node retrieval with erasure decoding
        if let Some(ref meta) = self.metadata {
            // Get file info from database
            let file_path = format!("{}/{}", bucket, key);
            let file = meta
                .get_file_by_path(&file_path)
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?
                .ok_or_else(|| S3Error::NoSuchKey(key.to_string()))?;

            return self.read_file(&file).await;
        }

        Err(S3Error::NoSuchKey(key.to_string()))
    }

    /// The bytes of a stored file, erasure-decoded chunk by chunk from the
    /// storage nodes and opened when the gateway sealed it: what S3 GET
    /// (with or without a Range), StreamData and StreamBatches return. A chunk
    /// that cannot be rebuilt fails with its position ("chunk 2 of 3 ...").
    pub async fn read_file(&self, file: &cyxcloud_metadata::File) -> S3Result<Bytes> {
        let meta = self
            .metadata
            .as_ref()
            .ok_or_else(|| S3Error::Internal("No metadata store".to_string()))?;
        // The shards of the generation this record describes (a record read
        // just before a re-encryption switched still matches its shards).
        let shard_records = meta
            .database()
            .get_file_generation_chunks(file.id, file.generation)
            .await
            .map_err(|e| S3Error::Internal(e.to_string()))?;
        // Batch-fetch all chunk locations for this file (avoids N+1 queries)
        let all_locations = meta
            .get_file_chunk_locations(file.id)
            .await
            .map_err(|e| S3Error::Internal(e.to_string()))?;
        self.assemble(Some(meta), file, &shard_records, &all_locations)
            .await
    }

    /// Fetches, checks, decodes and (for a sealed file) opens the shards in
    /// `shard_records`, found at `all_locations`, and checks the result
    /// against the record's content hash.
    pub(crate) async fn assemble(
        &self,
        meta: Option<&MetadataService>,
        file: &cyxcloud_metadata::File,
        shard_records: &[cyxcloud_metadata::Chunk],
        all_locations: &HashMap<Vec<u8>, Vec<String>>,
    ) -> S3Result<Bytes> {
        if shard_records.is_empty() {
            return Err(S3Error::Internal("No shards found for file".to_string()));
        }
        let stored_as = crate::storage_key::StoredAs::from_record(
            &file.encryption,
            file.wrapped_key.as_deref(),
            file.key_id.as_deref(),
        )
        .map_err(|e| S3Error::Internal(format!("file {}: {}", file.path, e)))?;
        let mut reader =
            crate::storage_key::PlainReader::new(&stored_as, file.id, self.storage_key.as_deref())
                .map_err(|e| S3Error::Internal(format!("file {}: {}", file.path, e)))?;
        let stored_len = stored_as.stored_len(file.size_bytes.max(0) as u64) as usize;

        let num_chunks = file.chunk_count as usize;
        info!(
            path = %file.path,
            file_id = %file.id,
            shards = shard_records.len(),
            chunks = num_chunks,
            encryption = %file.encryption,
            "Retrieving object with erasure decoding"
        );

        // Group shard records by chunk_index
        let mut chunk_shards: HashMap<i32, Vec<&cyxcloud_metadata::Chunk>> = HashMap::new();
        for shard in shard_records {
            chunk_shards
                .entry(shard.chunk_index)
                .or_default()
                .push(shard);
        }

        // Create erasure decoder
        let erasure_decoder = ErasureEncoder::new()
            .map_err(|e| S3Error::Internal(format!("Failed to create erasure decoder: {}", e)))?;

        // Decode each chunk in order and turn it into the file's bytes at
        // once (the sealed form is never held whole)
        let mut result = Vec::with_capacity(file.size_bytes.max(0) as usize);

        for chunk_idx in 0..num_chunks as i32 {
            let shards = chunk_shards.get(&chunk_idx).ok_or_else(|| {
                S3Error::Internal(format!("No shards found for chunk {}", chunk_idx))
            })?;

            // Retrieve shards from storage nodes
            // We need at least DATA_SHARDS (10) out of TOTAL_SHARDS (14)
            let mut shard_opts: Vec<Option<ShardData>> = vec![None; TOTAL_SHARDS];
            let mut retrieved_count = 0;

            for shard_record in shards {
                if retrieved_count >= DATA_SHARDS {
                    // We have enough shards, no need to retrieve more
                    break;
                }

                let shard_idx = shard_record.shard_index as usize;
                if shard_idx >= TOTAL_SHARDS {
                    warn!(shard_index = shard_idx, "Invalid shard index, skipping");
                    continue;
                }

                // Look up node addresses from batch-fetched map
                let addresses = all_locations
                    .get(&shard_record.chunk_id)
                    .cloned()
                    .unwrap_or_default();

                if addresses.is_empty() {
                    debug!(
                        chunk_index = chunk_idx,
                        shard_index = shard_idx,
                        "No nodes have this shard, will try to reconstruct"
                    );
                    continue;
                }

                // Retrieve the shard from any node that holds it; every node's
                // bytes are checked against the shard id, liars are counted.
                let fetch = self
                    .node_client
                    .get_chunk_from_any_reporting(&addresses, &shard_record.chunk_id)
                    .await;
                if let Some(meta) = meta {
                    for node in &fetch.corrupt_nodes {
                        self.record_corrupt_shard(meta, node, &shard_record.chunk_id)
                            .await;
                    }
                }
                match fetch.data {
                    Some(data) => {
                        debug!(
                            chunk_index = chunk_idx,
                            shard_index = shard_idx,
                            size = data.len(),
                            "Shard retrieved and verified"
                        );
                        shard_opts[shard_idx] = Some(ShardData::new(
                            shard_idx as u8,
                            data,
                            shard_record.is_parity,
                        ));
                        retrieved_count += 1;
                    }
                    None => {
                        debug!(
                            error = ?fetch.last_error,
                            chunk_index = chunk_idx,
                            shard_index = shard_idx,
                            "Failed to retrieve shard, will try to reconstruct"
                        );
                    }
                }
            }

            // Check if we have enough shards to decode
            if retrieved_count < DATA_SHARDS {
                error!(
                    chunk_index = chunk_idx,
                    retrieved = retrieved_count,
                    required = DATA_SHARDS,
                    "Insufficient shards for erasure decoding"
                );
                return Err(S3Error::Internal(chunk_failure_text(
                    chunk_idx as usize,
                    num_chunks,
                    "not enough shards are held by online nodes",
                    &format!("have {}, need {}", retrieved_count, DATA_SHARDS),
                )));
            }

            // Calculate the original chunk size for this chunk
            // For the last chunk, it may be smaller
            let chunk_size = if chunk_idx == (num_chunks as i32 - 1) {
                // Last chunk: remaining stored bytes
                let full_chunks_size = (num_chunks - 1) * file.chunk_size as usize;
                stored_len.checked_sub(full_chunks_size).ok_or_else(|| {
                    S3Error::Internal(format!(
                        "file {}: its record's sizes do not fit together",
                        file.path
                    ))
                })?
            } else {
                file.chunk_size as usize
            };

            // Decode shards back to original chunk data
            let decoded = erasure_decoder
                .decode(&shard_opts, chunk_size)
                .map_err(|e| {
                    S3Error::Internal(format!(
                        "Erasure decoding failed for chunk {}: {}",
                        chunk_idx, e
                    ))
                })?;

            debug!(
                chunk_index = chunk_idx,
                decoded_size = decoded.len(),
                "Chunk decoded successfully"
            );
            let bytes = reader.push(&decoded).map_err(|e| {
                S3Error::Internal(chunk_failure_text(
                    chunk_idx as usize,
                    num_chunks,
                    "its encrypted bytes did not open",
                    &e.to_string(),
                ))
            })?;
            result.extend_from_slice(&bytes);
        }
        let tail = reader.finish().map_err(|e| {
            S3Error::Internal(format!(
                "file {}: its encrypted bytes did not open ({})",
                file.path, e
            ))
        })?;
        result.extend_from_slice(&tail);

        // Trim to exact original size (should already be correct, but be safe)
        result.truncate(file.size_bytes.max(0) as usize);

        // The whole file must hash to what was recorded at upload: shard-level
        // checks catch a lying node, this catches everything else (a wrong
        // record, a decoding bug, a shard that hashes right but belongs elsewhere).
        if !file.content_hash.is_empty() {
            let actual = ContentHash::compute(&result);
            if actual.as_bytes() != file.content_hash.as_slice() {
                error!(
                    path = %file.path,
                    file_id = %file.id,
                    expected = %hex::encode(&file.content_hash),
                    actual = %actual.to_hex(),
                    "Assembled file does not match its recorded hash"
                );
                return Err(S3Error::Internal(format!(
                    "assembled file {} does not match its recorded hash (expected {}, got {}): a node served bad data or the record is wrong",
                    file.path,
                    hex::encode(&file.content_hash),
                    actual.to_hex()
                )));
            }
        }

        info!(
            path = %file.path,
            size = result.len(),
            "Object retrieved, decoded and verified"
        );

        Ok(Bytes::from(result))
    }

    /// Give the node client every registered node's access secret, so the
    /// gateway can talk to nodes that registered before it (re)started.
    pub async fn load_node_secrets(&self) {
        let Some(meta) = &self.metadata else {
            return;
        };
        match meta.database().get_all_nodes().await {
            Ok(nodes) => {
                let mut loaded = 0usize;
                for node in nodes {
                    if let Some(secret) = &node.access_secret {
                        self.node_client
                            .set_access_secret(&node.grpc_address, secret)
                            .await;
                        loaded += 1;
                    }
                }
                info!(nodes = loaded, "Loaded node access secrets");
            }
            Err(e) => warn!(error = %e, "Could not load node access secrets"),
        }
    }

    /// Count a corrupt shard against the node that served it
    async fn record_corrupt_shard(
        &self,
        meta: &cyxcloud_metadata::MetadataService,
        node_address: &str,
        chunk_id: &[u8],
    ) {
        match meta.record_node_corruption(node_address).await {
            Ok(Some(failures)) => warn!(
                node = %node_address,
                chunk_id = %hex::encode(chunk_id),
                failures,
                "Node served a corrupt shard; failure recorded"
            ),
            Ok(None) => warn!(
                node = %node_address,
                chunk_id = %hex::encode(chunk_id),
                "Node served a corrupt shard; no node record has that address"
            ),
            Err(e) => error!(
                error = %e,
                node = %node_address,
                "Could not record the corrupt shard against the node"
            ),
        }
    }

    /// Get object range
    pub async fn get_object_range(
        &self,
        bucket: &str,
        key: &str,
        start: u64,
        end: u64,
    ) -> S3Result<Bytes> {
        let data = self.get_object(bucket, key).await?;
        byte_range(&data, start, end)
    }

    /// Get object with content hash verification
    ///
    /// Returns the object data only if the content hash matches the expected hash.
    /// Used by DataStream service to ensure data integrity during training.
    pub async fn get_object_verified(
        &self,
        bucket: &str,
        key: &str,
        expected_hash: &[u8],
    ) -> S3Result<Bytes> {
        let data = self.get_object(bucket, key).await?;

        // Compute actual hash
        let actual_hash = ContentHash::compute(&data);

        // Verify hash matches
        if actual_hash.as_bytes() != expected_hash {
            warn!(
                bucket = bucket,
                key = key,
                expected = hex::encode(expected_hash),
                actual = actual_hash.to_hex(),
                "Content hash verification failed"
            );
            return Err(S3Error::Internal(format!(
                "Content hash mismatch for {}/{}: expected {}, got {}",
                bucket,
                key,
                hex::encode(expected_hash),
                actual_hash.to_hex()
            )));
        }

        debug!(
            bucket = bucket,
            key = key,
            hash = actual_hash.to_hex(),
            "Object retrieved with verified hash"
        );

        Ok(data)
    }

    /// Delete an object
    pub async fn delete_object(&self, bucket: &str, key: &str) -> S3Result<()> {
        if self.use_memory {
            let mut buckets = self.memory_buckets.write().await;
            let bucket_state = buckets
                .get_mut(bucket)
                .ok_or_else(|| S3Error::NoSuchBucket(bucket.to_string()))?;

            if let Some(removed) = bucket_state.objects.remove(key) {
                self.memory_bytes_used
                    .fetch_sub(removed.data.len(), std::sync::atomic::Ordering::Relaxed);
            }

            // Publish event
            drop(buckets);
            self.publish_file_deleted(bucket, key).await;

            return Ok(());
        }

        // Use metadata service
        if let Some(ref meta) = self.metadata {
            // Get file info from database
            let file_path = format!("{}/{}", bucket, key);
            let file = meta
                .get_file_by_path(&file_path)
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?;

            if let Some(file) = file {
                // Delete the file (soft delete)
                meta.delete_file(file.id)
                    .await
                    .map_err(|e| S3Error::Internal(e.to_string()))?;

                info!(bucket = bucket, key = key, file_id = %file.id, "Object deleted (database)");

                // Publish event
                self.publish_file_deleted(bucket, key).await;
            }
            // If file doesn't exist, that's okay for DELETE

            return Ok(());
        }

        Err(S3Error::Internal(
            "No storage backend available".to_string(),
        ))
    }

    /// Get object metadata
    pub async fn get_object_metadata(
        &self,
        bucket: &str,
        key: &str,
    ) -> S3Result<Option<ObjectMetadata>> {
        if self.use_memory {
            let buckets = self.memory_buckets.read().await;
            let bucket_state = buckets
                .get(bucket)
                .ok_or_else(|| S3Error::NoSuchBucket(bucket.to_string()))?;

            let obj = match bucket_state.objects.get(key) {
                Some(o) => o,
                None => return Ok(None),
            };

            return Ok(Some(ObjectMetadata {
                key: key.to_string(),
                size: obj.data.len() as u64,
                content_type: obj.content_type.clone(),
                etag: obj.etag.clone(),
                last_modified: obj.created_at.to_rfc3339(),
            }));
        }

        // Use metadata service
        if let Some(ref meta) = self.metadata {
            // Get file info from database
            let file_path = format!("{}/{}", bucket, key);
            let file = meta
                .get_file_by_path(&file_path)
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?;

            if let Some(file) = file {
                return Ok(Some(ObjectMetadata {
                    key: key.to_string(),
                    size: file.size_bytes as u64,
                    content_type: file
                        .content_type
                        .unwrap_or_else(|| "application/octet-stream".to_string()),
                    etag: hex::encode(&file.content_hash),
                    last_modified: file.updated_at.to_rfc3339(),
                }));
            }

            return Ok(None);
        }

        Ok(None)
    }

    /// List objects in bucket
    pub async fn list_objects(
        &self,
        bucket: &str,
        prefix: &str,
        _delimiter: Option<&str>,
        max_keys: i32,
        _continuation_token: Option<&str>,
    ) -> S3Result<(Vec<ObjectInfo>, bool, Option<String>)> {
        if self.use_memory {
            let buckets = self.memory_buckets.read().await;
            let bucket_state = buckets
                .get(bucket)
                .ok_or_else(|| S3Error::NoSuchBucket(bucket.to_string()))?;

            let mut objects: Vec<_> = bucket_state
                .objects
                .iter()
                .filter(|(k, _)| k.starts_with(prefix))
                .map(|(k, v)| ObjectInfo {
                    key: k.clone(),
                    last_modified: v.created_at.to_rfc3339(),
                    etag: v.etag.clone(),
                    size: v.data.len() as u64,
                    storage_class: "STANDARD".to_string(),
                })
                .collect();

            objects.sort_by(|a, b| a.key.cmp(&b.key));

            let is_truncated = objects.len() > max_keys as usize;
            let objects: Vec<_> = objects.into_iter().take(max_keys as usize).collect();

            return Ok((objects, is_truncated, None));
        }

        // Use metadata service for file listing
        if let Some(ref meta) = self.metadata {
            let db = meta.database();
            let files = db
                .list_files_in_bucket(bucket, Some(prefix), max_keys as i64, 0)
                .await
                .map_err(|e| S3Error::Internal(e.to_string()))?;

            // Stored paths are "<bucket>/<key>"; clients name objects by key.
            let in_bucket = format!("{}/", bucket);
            let objects: Vec<ObjectInfo> = files
                .into_iter()
                .map(|f| ObjectInfo {
                    key: f
                        .path
                        .strip_prefix(&in_bucket)
                        .unwrap_or(&f.path)
                        .to_string(),
                    last_modified: f.created_at.to_rfc3339(),
                    etag: hex::encode(&f.content_hash),
                    size: f.size_bytes as u64,
                    storage_class: "STANDARD".to_string(),
                })
                .collect();

            let is_truncated = objects.len() >= max_keys as usize;
            return Ok((objects, is_truncated, None));
        }

        Ok((Vec::new(), false, None))
    }

    // =========================================================================
    // GRPC DATA SERVICE OPERATIONS
    // =========================================================================

    /// Get dataset info
    pub async fn get_dataset(
        &self,
        dataset_id: &str,
    ) -> Result<
        Option<crate::grpc_api::data_service::DatasetInfo>,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        if let Some(ref meta) = self.metadata {
            // Try to parse as UUID
            if let Ok(uuid) = Uuid::parse_str(dataset_id) {
                if let Ok(Some(file)) = meta.get_file(uuid).await {
                    return Ok(Some(crate::grpc_api::data_service::DatasetInfo {
                        id: file.id.to_string(),
                        name: file.name.clone(),
                        size_bytes: file.size_bytes as u64,
                        num_samples: 0, // Would need to parse from metadata
                        num_chunks: file.chunk_count as u32,
                        sample_shape: vec![],
                        dtype: "float32".to_string(),
                        metadata_json: file.metadata.map(|m| m.to_string()).unwrap_or_default(),
                    }));
                }
            }
        }

        // Return placeholder for testing
        Ok(Some(crate::grpc_api::data_service::DatasetInfo {
            id: dataset_id.to_string(),
            name: "Placeholder Dataset".to_string(),
            size_bytes: 0,
            num_samples: 0,
            num_chunks: 0,
            sample_shape: vec![],
            dtype: "float32".to_string(),
            metadata_json: "{}".to_string(),
        }))
    }

    /// Get dataset chunks
    pub async fn get_dataset_chunks(
        &self,
        dataset_id: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        if let Some(ref meta) = self.metadata {
            if let Ok(uuid) = Uuid::parse_str(dataset_id) {
                let chunks = meta.get_file_chunks(uuid).await?;
                return Ok(chunks.iter().map(|c| hex::encode(&c.chunk_id)).collect());
            }
        }
        Ok(Vec::new())
    }

    /// Get chunk data
    pub async fn get_chunk_data(
        &self,
        chunk_id: &str,
    ) -> Result<Bytes, Box<dyn std::error::Error + Send + Sync>> {
        if let Some(ref meta) = self.metadata {
            // Get chunk locations
            let chunk_bytes = hex::decode(chunk_id)?;
            let locations = meta.get_chunk_locations(&chunk_bytes).await?;

            if locations.is_empty() {
                return Err("No nodes have this chunk".into());
            }

            debug!(chunk_id = chunk_id, nodes = ?locations, "Fetching chunk from storage nodes");

            // Retrieve chunk from any available node
            match self
                .node_client
                .get_chunk_from_any(&locations, &chunk_bytes)
                .await
            {
                Ok(data) => {
                    debug!(
                        chunk_id = chunk_id,
                        size = data.len(),
                        "Chunk retrieved successfully"
                    );
                    return Ok(data);
                }
                Err(e) => {
                    error!(chunk_id = chunk_id, error = %e, "Failed to retrieve chunk from any node");
                    return Err(format!("Failed to retrieve chunk: {}", e).into());
                }
            }
        }

        Err("Metadata service not available".into())
    }

    /// Prefetch chunk
    pub async fn prefetch_chunk(
        &self,
        _dataset_id: &str,
        _chunk_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // TODO: Implement caching/prefetching
        Ok(())
    }
}

/// Bytes `start..=end` (an HTTP Range) of an object's bytes; the end is
/// clipped to the object.
pub fn byte_range(data: &Bytes, start: u64, end: u64) -> S3Result<Bytes> {
    let start = start as usize;
    let end = (end as usize).saturating_add(1).min(data.len());
    if start >= data.len() {
        return Err(S3Error::InvalidRequest("Range out of bounds".to_string()));
    }
    Ok(data.slice(start..end))
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod sealed_storage_tests {
    //! The gateway's own write and read code against storage nodes that keep
    //! what they are sent: what a node's owner could read, and what every
    //! read path (S3 GET and Range, StreamData, StreamBatches: all of them
    //! read through `assemble`) gives back.
    use super::*;
    use crate::storage_key::{MasterKey, StoredAs};
    use cyxcloud_protocol::chunk::chunk_service_server::{ChunkService, ChunkServiceServer};
    use cyxcloud_protocol::chunk::{
        ChunkData, DeleteChunkRequest, DeleteChunkResponse, GetChunkRequest, GetChunkResponse,
        StoreChunkRequest, StoreChunkResponse, StreamChunksRequest, VerifyChunkRequest,
        VerifyChunkResponse,
    };
    use std::sync::Mutex;
    use tonic::transport::server::TcpIncoming;
    use tonic::{Request, Response, Status};

    type Held = Arc<Mutex<HashMap<Vec<u8>, Vec<u8>>>>;

    /// A storage node that keeps every shard: its `held` is what its owner
    /// could read on disk.
    #[derive(Clone, Default)]
    struct KeepingNode {
        held: Held,
    }

    #[tonic::async_trait]
    impl ChunkService for KeepingNode {
        async fn store_chunk(
            &self,
            r: Request<StoreChunkRequest>,
        ) -> Result<Response<StoreChunkResponse>, Status> {
            let r = r.into_inner();
            self.held.lock().unwrap().insert(r.chunk_id, r.data);
            Ok(Response::new(StoreChunkResponse {
                success: true,
                error: String::new(),
            }))
        }
        async fn get_chunk(
            &self,
            r: Request<GetChunkRequest>,
        ) -> Result<Response<GetChunkResponse>, Status> {
            let id = r.into_inner().chunk_id;
            let data = self.held.lock().unwrap().get(&id).cloned();
            Ok(Response::new(GetChunkResponse {
                found: data.is_some(),
                data: data.unwrap_or_default(),
                metadata: None,
            }))
        }
        async fn delete_chunk(
            &self,
            r: Request<DeleteChunkRequest>,
        ) -> Result<Response<DeleteChunkResponse>, Status> {
            let id = r.into_inner().chunk_id;
            let deleted = self.held.lock().unwrap().remove(&id).is_some();
            Ok(Response::new(DeleteChunkResponse { deleted }))
        }
        type StreamChunksStream = tokio_stream::wrappers::ReceiverStream<Result<ChunkData, Status>>;
        async fn stream_chunks(
            &self,
            _r: Request<StreamChunksRequest>,
        ) -> Result<Response<Self::StreamChunksStream>, Status> {
            Err(Status::unimplemented("fake node"))
        }
        async fn verify_chunk(
            &self,
            _r: Request<VerifyChunkRequest>,
        ) -> Result<Response<VerifyChunkResponse>, Status> {
            Err(Status::unimplemented("fake node"))
        }
    }

    struct Cluster {
        nodes: Vec<(String, Held)>,
        placement: Vec<PlacementNode>,
    }

    async fn cluster(n: usize) -> Cluster {
        let mut nodes = Vec::new();
        let mut placement = Vec::new();
        for i in 0..n {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let node = KeepingNode::default();
            let held = node.held.clone();
            tokio::spawn(async move {
                tonic::transport::Server::builder()
                    .add_service(ChunkServiceServer::new(node))
                    .serve_with_incoming(TcpIncoming::from(listener))
                    .await
                    .unwrap();
            });
            placement.push(PlacementNode {
                id: format!("node-{}", i),
                grpc_address: addr.clone(),
                datacenter: None,
                rack: None,
                region: None,
                latitude: None,
                longitude: None,
                storage_total: 1 << 40,
                storage_used: 0,
                bandwidth_mbps: 1000,
            });
            nodes.push((addr, held));
        }
        Cluster { nodes, placement }
    }

    fn gateway(key: Option<&MasterKey>) -> AppState {
        let mut state = AppState::new();
        state.storage_key = key.cloned().map(Arc::new);
        state
    }

    fn master() -> (tempfile::TempDir, MasterKey) {
        let dir = tempfile::tempdir().unwrap();
        let key = MasterKey::create(&dir.path().join("storage.key")).unwrap();
        (dir, key)
    }

    fn rows(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len + 64);
        let mut i = 0u64;
        while out.len() < len {
            out.extend_from_slice(format!("SECRET-ROW {:08};salary=9999\n", i).as_bytes());
            i += 1;
        }
        out.truncate(len);
        out
    }

    fn count(haystack: &[u8], needle: &[u8]) -> usize {
        haystack
            .windows(needle.len())
            .filter(|w| *w == needle)
            .count()
    }

    /// What put_object_as does with `plain`, minus the database: the record
    /// it writes and the shards it sends. Returns the record, its shard rows
    /// and where each shard went.
    async fn put(
        gw: &AppState,
        c: &Cluster,
        plain: &[u8],
    ) -> (
        cyxcloud_metadata::File,
        Vec<cyxcloud_metadata::Chunk>,
        HashMap<Vec<u8>, Vec<String>>,
    ) {
        let file_id = Uuid::new_v4();
        let content_hash = ContentHash::compute(plain);
        let for_nodes =
            crate::storage_key::for_nodes(gw.storage_key(), file_id, Bytes::copy_from_slice(plain))
                .unwrap();
        let chunks =
            split_into_chunks(&for_nodes.bytes, DEFAULT_CHUNK_SIZE, Some(file_id)).unwrap();
        let encrypted = for_nodes.stored_as != StoredAs::Plain;
        let sent = gw
            .send_shards(&c.placement, &chunks, encrypted)
            .await
            .unwrap();
        let mut file = crate::storage_ops::tests_support::file_record(file_id, plain);
        file.content_hash = content_hash.as_bytes().to_vec();
        file.chunk_count = chunks.len() as i32;
        file.encryption = for_nodes.stored_as.encryption().to_string();
        if let StoredAs::Sealed {
            wrapped_key,
            key_id,
        } = &for_nodes.stored_as
        {
            file.wrapped_key = Some(wrapped_key.clone());
            file.key_id = Some(key_id.clone());
        }
        let mut locations: HashMap<Vec<u8>, Vec<String>> = HashMap::new();
        let records = sent
            .iter()
            .map(|s| {
                locations
                    .entry(s.shard_id.clone())
                    .or_default()
                    .push(s.node_address.clone());
                cyxcloud_metadata::Chunk {
                    id: Uuid::new_v4(),
                    chunk_id: s.shard_id.clone(),
                    file_id,
                    chunk_index: s.chunk_index,
                    shard_index: s.shard_index,
                    is_parity: s.is_parity,
                    size_bytes: s.size_bytes,
                    replication_factor: 1,
                    current_replicas: 1,
                    status: "stored".into(),
                    created_at: chrono::Utc::now(),
                    verified_at: None,
                    generation: 0,
                }
            })
            .collect();
        (file, records, locations)
    }

    fn held_by_nodes(c: &Cluster) -> Vec<Vec<u8>> {
        c.nodes
            .iter()
            .flat_map(|(_, held)| held.lock().unwrap().values().cloned().collect::<Vec<_>>())
            .collect()
    }

    #[tokio::test]
    async fn nodes_hold_no_plain_bytes_and_every_read_gets_the_file_back() {
        let (_d, key) = master();
        let gw = gateway(Some(&key));
        let c = cluster(3).await;
        let plain = rows(9 * 1024 * 1024 + 777);
        let (file, records, locations) = put(&gw, &c, &plain).await;
        assert_eq!(file.encryption, "sealed-v1");
        assert_eq!(
            file.size_bytes as usize,
            plain.len(),
            "users see the plain size"
        );

        let held = held_by_nodes(&c);
        assert_eq!(held.len(), file.chunk_count as usize * TOTAL_SHARDS);
        for shard in &held {
            assert_eq!(count(shard, b"SECRET-ROW"), 0, "a node holds plain text");
            assert_eq!(count(shard, b"salary="), 0, "a node holds plain text");
        }

        let back = gw
            .assemble(None, &file, &records, &locations)
            .await
            .unwrap();
        assert_eq!(&back[..], &plain[..]);
        // S3 Range across a 64 KiB segment boundary and a 4 MB chunk boundary.
        for (start, end) in [(65_530u64, 65_545u64), (4_194_300, 4_194_310), (0, 0)] {
            assert_eq!(
                &byte_range(&back, start, end).unwrap()[..],
                &plain[start as usize..=end as usize]
            );
        }
    }

    #[tokio::test]
    async fn without_a_storage_key_the_nodes_can_read_the_file() {
        // The control for the test above: the same check finds plain text.
        let gw = gateway(None);
        let c = cluster(2).await;
        let plain = rows(300_000);
        let (file, records, locations) = put(&gw, &c, &plain).await;
        assert_eq!(file.encryption, "plain");
        let hits: usize = held_by_nodes(&c)
            .iter()
            .map(|s| count(s, b"SECRET-ROW"))
            .sum();
        assert!(hits > 1000, "{hits}");
        // Files stored plain stay readable by a gateway that has a key now.
        let (_d, key) = master();
        let later = gateway(Some(&key));
        let back = later
            .assemble(None, &file, &records, &locations)
            .await
            .unwrap();
        assert_eq!(&back[..], &plain[..]);
    }

    #[tokio::test]
    async fn empty_and_small_files_round_trip_sealed() {
        let (_d, key) = master();
        let gw = gateway(Some(&key));
        let c = cluster(1).await;
        for plain in [
            Vec::new(),
            b"x".to_vec(),
            rows(65_536),
            rows(4 * 1024 * 1024),
        ] {
            let (file, records, locations) = put(&gw, &c, &plain).await;
            assert!(
                file.chunk_count >= 1,
                "even an empty file has a sealed chunk"
            );
            let back = gw
                .assemble(None, &file, &records, &locations)
                .await
                .unwrap();
            assert_eq!(back.len(), plain.len());
            assert_eq!(&back[..], &plain[..]);
        }
    }

    #[tokio::test]
    async fn a_wrong_or_missing_storage_key_is_refused() {
        let (_d, key) = master();
        let (_d2, other) = master();
        let gw = gateway(Some(&key));
        let c = cluster(1).await;
        let (file, records, locations) = put(&gw, &c, &rows(1000)).await;

        let err = gateway(Some(&other))
            .assemble(None, &file, &records, &locations)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(key.id()) && err.contains(other.id()), "{err}");
        let err = gateway(None)
            .assemble(None, &file, &records, &locations)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no storage key"), "{err}");
    }

    #[tokio::test]
    async fn a_wrapped_key_moved_to_another_file_is_refused() {
        let (_d, key) = master();
        let gw = gateway(Some(&key));
        let c = cluster(1).await;
        let (a, _, _) = put(&gw, &c, &rows(1000)).await;
        let (mut b, b_records, b_locations) = put(&gw, &c, &rows(1000)).await;
        b.wrapped_key = a.wrapped_key.clone();
        let err = gw
            .assemble(None, &b, &b_records, &b_locations)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not open"), "{err}");
    }

    #[tokio::test]
    async fn a_file_a_client_sealed_is_sealed_again_and_comes_back_as_sent() {
        let (_d, key) = master();
        let gw = gateway(Some(&key));
        let c = cluster(2).await;
        let client_key = cyxcloud_core::EncryptionKey::generate();
        let plain = rows(200_000);
        let mut sealer = cyxcloud_core::sealed_file::Sealer::new(&client_key);
        let mut client_sealed = sealer.push(&plain).unwrap();
        client_sealed.extend(sealer.finish().unwrap());

        let (file, records, locations) = put(&gw, &c, &client_sealed).await;
        let back = gw
            .assemble(None, &file, &records, &locations)
            .await
            .unwrap();
        assert_eq!(
            &back[..],
            &client_sealed[..],
            "the gateway returns what the client sent"
        );
        let mut opener = cyxcloud_core::sealed_file::Opener::new(&client_key);
        let mut opened = opener.push(&back).unwrap();
        opened.extend(opener.finish().unwrap());
        assert_eq!(opened, plain);
    }

    #[tokio::test]
    async fn a_shard_changed_on_a_node_is_refused_or_rebuilt() {
        let (_d, key) = master();
        let gw = gateway(Some(&key));
        let c = cluster(1).await;
        let plain = rows(100_000);
        let (file, records, locations) = put(&gw, &c, &plain).await;
        // Change one data shard's bytes under its id: the node is caught by
        // the shard hash, the chunk is rebuilt from the others.
        {
            let held = &c.nodes[0].1;
            let mut held = held.lock().unwrap();
            let first = records.iter().find(|r| r.shard_index == 0).unwrap();
            held.get_mut(&first.chunk_id).unwrap()[0] ^= 1;
        }
        let back = gw
            .assemble(None, &file, &records, &locations)
            .await
            .unwrap();
        assert_eq!(&back[..], &plain[..]);
    }

    /// Upload and download of a large file through the gateway's code
    /// (seal, chunk, erasure-code, send to local nodes; fetch, check, decode,
    /// open, hash), with or without a storage key. A measurement, not a
    /// check: run in release, one at a time, with
    /// `CYXCLOUD_TIMING_MB=256 cargo test --release -p cyxcloud-gateway timing_ -- --ignored --nocapture`.
    async fn time_round_trip(sealed: bool) {
        let mb: usize = std::env::var("CYXCLOUD_TIMING_MB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(64);
        let (_d, key) = master();
        let gw = gateway(sealed.then_some(&key));
        let c = cluster(3).await;
        let plain = rows(mb * 1024 * 1024);
        let start = std::time::Instant::now();
        let (file, records, locations) = put(&gw, &c, &plain).await;
        let up = start.elapsed();
        let start = std::time::Instant::now();
        let back = gw
            .assemble(None, &file, &records, &locations)
            .await
            .unwrap();
        let down = start.elapsed();
        assert_eq!(back.len(), plain.len());
        let rate = |d: std::time::Duration| mb as f64 / d.as_secs_f64();
        println!(
            "TIMING sealed={} size={} MiB upload {:.2} s ({:.0} MiB/s) download {:.2} s ({:.0} MiB/s)",
            sealed,
            mb,
            up.as_secs_f64(),
            rate(up),
            down.as_secs_f64(),
            rate(down)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "a measurement; run on its own in release"]
    async fn timing_round_trip_plain() {
        time_round_trip(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "a measurement; run on its own in release"]
    async fn timing_round_trip_sealed() {
        time_round_trip(true).await;
    }

    #[tokio::test]
    async fn old_shards_are_deleted_from_their_node() {
        let c = cluster(1).await;
        let gw = gateway(None);
        let (_, records, _) = put(&gw, &c, b"abc").await;
        let id = &records[0].chunk_id;
        assert!(gw
            .node_client()
            .delete_chunk(&c.nodes[0].0, id)
            .await
            .unwrap());
        assert!(!gw
            .node_client()
            .delete_chunk(&c.nodes[0].0, id)
            .await
            .unwrap());
    }
}

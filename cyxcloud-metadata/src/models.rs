//! Database models for CyxCloud metadata
//!
//! These structs map directly to PostgreSQL tables.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

/// Node status enumeration
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
pub enum NodeStatus {
    Online,
    Offline,
    Recovering, // Quarantine period after coming back from offline/draining
    Draining,
    Maintenance,
}

impl Default for NodeStatus {
    fn default() -> Self {
        Self::Offline
    }
}

impl std::fmt::Display for NodeStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Online => write!(f, "online"),
            Self::Offline => write!(f, "offline"),
            Self::Recovering => write!(f, "recovering"),
            Self::Draining => write!(f, "draining"),
            Self::Maintenance => write!(f, "maintenance"),
        }
    }
}

/// File status enumeration
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
pub enum FileStatus {
    Pending,
    Uploading,
    Complete,
    Failed,
    Deleted,
}

impl Default for FileStatus {
    fn default() -> Self {
        Self::Pending
    }
}

/// Chunk status enumeration
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
pub enum ChunkStatus {
    Pending,
    Stored,
    Verified,
    Corrupted,
}

impl Default for ChunkStatus {
    fn default() -> Self {
        Self::Pending
    }
}

/// Location status enumeration
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
pub enum LocationStatus {
    Pending,
    Stored,
    Verified,
    Failed,
}

impl Default for LocationStatus {
    fn default() -> Self {
        Self::Pending
    }
}

/// Storage node in the network
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct Node {
    pub id: Uuid,
    pub peer_id: String,
    pub grpc_address: String,

    // Capacity
    pub storage_total: i64,
    pub storage_reserved: i64, // Gateway-reserved storage (2GB default)
    pub storage_used: i64,
    pub bandwidth_mbps: i32,
    pub max_connections: i32,

    // Location
    pub datacenter: Option<String>,
    pub rack: Option<i32>,
    pub region: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,

    // Status
    pub status: String,
    pub last_heartbeat: Option<DateTime<Utc>>,
    pub failure_count: i32,

    // Fault tolerance tracking
    pub first_offline_at: Option<DateTime<Utc>>,
    pub status_changed_at: Option<DateTime<Utc>>,

    // Metadata
    pub version: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,

    // Identity
    pub public_key: Option<String>,
    /// Secret the gateway presents on chunk RPCs to this node (TOFIX176 P2)
    pub access_secret: Option<String>,
}

impl Node {
    /// Returns the available storage capacity (total - reserved - used)
    pub fn storage_available(&self) -> i64 {
        (self.storage_total - self.storage_reserved - self.storage_used).max(0)
    }

    /// Returns the allocatable storage (total - reserved, for user data)
    pub fn storage_allocatable(&self) -> i64 {
        (self.storage_total - self.storage_reserved).max(0)
    }
}

/// Parameters for creating a new node
#[derive(Debug, Clone)]
pub struct CreateNode {
    pub peer_id: String,
    pub grpc_address: String,
    pub storage_total: i64,
    pub storage_reserved: i64, // Gateway-reserved storage
    /// Bytes the node already stores (its registration report)
    pub storage_used: i64,
    pub bandwidth_mbps: i32,
    pub datacenter: Option<String>,
    pub region: Option<String>,
    pub version: Option<String>,
    // Identity
    pub public_key: Option<String>,
    pub access_secret: Option<String>,
}

/// File metadata
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct File {
    pub id: Uuid,
    pub name: String,
    pub path: String,
    pub content_hash: Vec<u8>,

    // Size
    pub size_bytes: i64,
    pub chunk_count: i32,

    // Erasure coding
    pub data_shards: i32,
    pub parity_shards: i32,
    pub chunk_size: i32,

    // Ownership
    pub owner_id: Option<Uuid>,
    pub bucket: Option<String>,

    // Status
    pub status: String,

    // Metadata
    pub content_type: Option<String>,
    pub metadata: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Parameters for creating a new file
#[derive(Debug, Clone)]
pub struct CreateFile {
    /// Optional ID - if provided, use this ID; otherwise generate a new one
    pub id: Option<Uuid>,
    pub name: String,
    pub path: String,
    pub content_hash: Vec<u8>,
    pub size_bytes: i64,
    pub chunk_count: i32,
    pub data_shards: i32,
    pub parity_shards: i32,
    pub chunk_size: i32,
    pub owner_id: Option<Uuid>,
    pub bucket: Option<String>,
    pub content_type: Option<String>,
    pub metadata: Option<serde_json::Value>,
}

/// Chunk metadata
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct Chunk {
    pub id: Uuid,
    pub chunk_id: Vec<u8>,
    pub file_id: Uuid,

    // Position
    pub chunk_index: i32, // Which chunk of the file (0-based, for multi-chunk files)
    pub shard_index: i32, // Which shard within erasure coding (0-13)
    pub is_parity: bool,

    // Size
    pub size_bytes: i32,

    // Replication
    pub replication_factor: i32,
    pub current_replicas: i32,

    // Status
    pub status: String,

    // Metadata
    pub created_at: DateTime<Utc>,
    pub verified_at: Option<DateTime<Utc>>,
}

/// Parameters for creating a new chunk
#[derive(Debug, Clone)]
pub struct CreateChunk {
    pub chunk_id: Vec<u8>,
    pub file_id: Uuid,
    pub chunk_index: i32, // Which chunk of the file (0-based)
    pub shard_index: i32, // Which shard within erasure coding (0-13)
    pub is_parity: bool,
    pub size_bytes: i32,
    pub replication_factor: i32,
}

/// Chunk location (which node stores which chunk)
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct ChunkLocation {
    pub id: Uuid,
    pub chunk_id: Vec<u8>,
    pub node_id: Uuid,
    pub status: String,
    pub last_verified: Option<DateTime<Utc>>,
    pub verification_failures: i32,
    pub created_at: DateTime<Utc>,
}

/// User account
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct User {
    pub id: Uuid,
    pub email: Option<String>,
    pub username: Option<String>,
    pub storage_quota: i64,
    pub storage_used: i64,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Bucket (S3-compatible)
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct Bucket {
    pub id: Uuid,
    pub name: String,
    pub owner_id: Uuid,
    pub versioning_enabled: bool,
    pub public_read: bool,
    pub max_size_bytes: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Repair job for chunk replication
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct RepairJob {
    pub id: Uuid,
    pub chunk_id: Vec<u8>,
    pub source_node_id: Option<Uuid>,
    pub target_node_id: Uuid,
    pub status: String,
    pub priority: i32,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub error_message: Option<String>,
    pub retry_count: i32,
    pub created_at: DateTime<Utc>,
}

/// Chunk replication status view
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct ChunkReplicationStatus {
    pub chunk_id: Vec<u8>,
    pub file_id: Uuid,
    pub replication_factor: i32,
    pub current_replicas: i32,
    pub replicas_needed: i32,
    pub health_status: String,
}

/// Node storage summary view
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct NodeStorageSummary {
    pub id: Uuid,
    pub peer_id: String,
    pub grpc_address: String,
    pub storage_total: i64,
    pub storage_reserved: i64,
    pub storage_used: i64,
    pub storage_available: i64,
    pub storage_allocatable: i64,
    pub utilization_percent: Option<f64>,
    pub chunk_count: i64,
    pub status: String,
    pub last_heartbeat: Option<DateTime<Utc>>,
}

// =============================================================================
// DATASTREAM MODELS (Zero-copy ML Training Data)
// =============================================================================

/// Trust level for datasets
/// 0=self, 1=signed, 2=verified, 3=attested, 4=untrusted
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "int4")]
#[repr(i32)]
pub enum TrustLevel {
    /// Self-uploaded data (highest trust)
    SelfUploaded = 0,
    /// Cryptographically signed by trusted party
    Signed = 1,
    /// Hash verified against known good source
    Verified = 2,
    /// TEE/SGX attested
    Attested = 3,
    /// Untrusted (needs verification)
    Untrusted = 4,
}

impl Default for TrustLevel {
    fn default() -> Self {
        Self::Untrusted
    }
}

impl TrustLevel {
    pub fn from_i32(value: i32) -> Self {
        match value {
            0 => Self::SelfUploaded,
            1 => Self::Signed,
            2 => Self::Verified,
            3 => Self::Attested,
            _ => Self::Untrusted,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SelfUploaded => "self",
            Self::Signed => "signed",
            Self::Verified => "verified",
            Self::Attested => "attested",
            Self::Untrusted => "untrusted",
        }
    }
}

impl std::fmt::Display for TrustLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Dataset - Versioned collection of files for ML training
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct Dataset {
    pub id: Uuid,
    pub name: String,
    pub owner_id: Uuid,
    pub description: Option<String>,

    // Content addressing
    pub content_hash: Vec<u8>,
    pub total_size_bytes: i64,
    pub file_count: i32,

    // Schema (for structured data)
    pub schema: Option<serde_json::Value>,

    // Trust
    pub trust_level: i32,
    pub signature: Option<Vec<u8>>,
    pub verified_at: Option<DateTime<Utc>>,

    // Versioning
    pub version: i32,
    pub parent_version_id: Option<Uuid>,

    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Dataset {
    pub fn trust_level_enum(&self) -> TrustLevel {
        TrustLevel::from_i32(self.trust_level)
    }

    pub fn is_trusted(&self) -> bool {
        self.trust_level <= TrustLevel::Verified as i32
    }
}

/// Parameters for creating a new dataset
#[derive(Debug, Clone)]
pub struct CreateDataset {
    pub name: String,
    pub owner_id: Uuid,
    pub description: Option<String>,
    pub content_hash: Vec<u8>,
    pub total_size_bytes: i64,
    pub file_count: i32,
    pub schema: Option<serde_json::Value>,
    pub trust_level: TrustLevel,
    pub signature: Option<Vec<u8>>,
    pub parent_version_id: Option<Uuid>,
}

/// File within a dataset
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct DatasetFile {
    pub id: Uuid,
    pub dataset_id: Uuid,
    pub file_id: Uuid,
    pub path_in_dataset: String,
    pub content_hash: Vec<u8>,
    pub size_bytes: i64,
    pub file_index: i32,
    pub created_at: DateTime<Utc>,
}

/// Parameters for creating a dataset file reference
#[derive(Debug, Clone)]
pub struct CreateDatasetFile {
    pub dataset_id: Uuid,
    pub file_id: Uuid,
    pub path_in_dataset: String,
    pub content_hash: Vec<u8>,
    pub size_bytes: i64,
    pub file_index: i32,
}

/// Public dataset registry entry (ImageNet, CIFAR, etc.)
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct PublicDataset {
    pub id: Uuid,
    pub name: String,
    pub version: String,
    pub official_url: String,
    pub official_hash: Vec<u8>,
    pub paper_url: Option<String>,
    pub license: Option<String>,

    // CyxCloud cached copy
    pub cached_dataset_id: Option<Uuid>,
    pub cached_at: Option<DateTime<Utc>>,

    // Verification
    pub verified_by: Vec<String>,
    pub verified_at: DateTime<Utc>,

    pub created_at: DateTime<Utc>,
}

/// Short-lived token for Server Node direct data access
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct DataAccessToken {
    pub id: Uuid,
    pub dataset_id: Uuid,
    pub node_id: Option<Uuid>,
    pub user_id: Uuid,
    pub token_hash: Vec<u8>,
    pub scopes: Vec<String>,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

impl DataAccessToken {
    pub fn is_valid(&self) -> bool {
        self.revoked_at.is_none() && self.expires_at > Utc::now()
    }

    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope || s == "*")
    }
}

/// Parameters for creating a data access token
#[derive(Debug, Clone)]
pub struct CreateDataAccessToken {
    pub id: Uuid,
    pub dataset_id: Uuid,
    pub node_id: Option<Uuid>,
    pub user_id: Uuid,
    pub token_hash: Vec<u8>,
    pub scopes: Vec<String>,
    pub expires_at: DateTime<Utc>,
}

/// Dataset sharing between users
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct DatasetShare {
    pub id: Uuid,
    pub dataset_id: Uuid,
    pub shared_with_user_id: Uuid,
    pub shared_by_user_id: Uuid,
    pub permissions: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
}

impl DatasetShare {
    pub fn is_valid(&self) -> bool {
        self.expires_at.is_none_or(|exp| exp > Utc::now())
    }

    pub fn can_read(&self) -> bool {
        self.permissions.iter().any(|p| p == "read" || p == "*")
    }

    pub fn can_stream(&self) -> bool {
        self.permissions.iter().any(|p| p == "stream" || p == "*")
    }

    pub fn can_reshare(&self) -> bool {
        self.permissions.iter().any(|p| p == "reshare" || p == "*")
    }
}

/// Parameters for creating a dataset share
#[derive(Debug, Clone)]
pub struct CreateDatasetShare {
    pub dataset_id: Uuid,
    pub shared_with_user_id: Uuid,
    pub shared_by_user_id: Uuid,
    pub permissions: Vec<String>,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Dataset summary view (with trust info)
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct DatasetSummary {
    pub id: Uuid,
    pub name: String,
    pub owner_id: Uuid,
    pub description: Option<String>,
    pub total_size_bytes: i64,
    pub file_count: i32,
    pub trust_level: i32,
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub trust_label: Option<String>,
    pub public_dataset_name: Option<String>,
    pub public_verified_by: Option<Vec<String>>,
}

/// Dataset verification result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetVerification {
    pub dataset_id: Uuid,
    pub verified: bool,
    pub trust_level: TrustLevel,
    pub expected_hash: Vec<u8>,
    pub actual_hash: Option<Vec<u8>>,
    pub verified_at: DateTime<Utc>,
    pub verified_by: Option<String>,
    pub message: Option<String>,
}

/// Match result when checking against public datasets
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicDatasetMatch {
    pub public_dataset: PublicDataset,
    pub hash_matches: bool,
    pub confidence: f64,
}

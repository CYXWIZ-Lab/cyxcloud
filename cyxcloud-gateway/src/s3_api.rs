//! S3-Compatible REST API
//!
//! Implements a subset of the AWS S3 API for object storage operations.
//! Supports: PUT, GET, DELETE, HEAD, and LIST operations.
//!
//! Every request carries a CyxWiz sign-in token, and a user reaches only
//! their own bucket, `user-<their id>` ([`bucket_for_user`]).

#![allow(unused_imports)]

use crate::auth::AuthService;
use axum::{
    body::Body,
    extract::{Extension, Path, Query, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, head, put},
    Router,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use thiserror::Error;
use tokio_stream::StreamExt;
use tracing::{debug, info, instrument};

use crate::AppState;

/// The signed-in user an S3 request runs for, set by [`require_bucket_owner`].
#[derive(Clone, Copy, Debug)]
struct Caller(uuid::Uuid);

/// S3 API error types
#[derive(Error, Debug)]
pub enum S3Error {
    #[error("Bucket not found: {0}")]
    NoSuchBucket(String),

    #[error("Key not found: {0}")]
    NoSuchKey(String),

    #[error("Bucket already exists: {0}")]
    BucketAlreadyExists(String),

    #[error("Bucket not empty: {0}")]
    BucketNotEmpty(String),

    #[error("Access denied")]
    AccessDenied,

    #[error("No valid sign-in")]
    Unauthenticated,

    #[error("Invalid request: {0}")]
    InvalidRequest(String),

    #[error("Internal error: {0}")]
    Internal(String),
}

impl IntoResponse for S3Error {
    fn into_response(self) -> Response {
        let (status, error_code, message) = match &self {
            S3Error::NoSuchBucket(_) => (
                StatusCode::NOT_FOUND,
                "NoSuchBucket",
                "The specified bucket does not exist".to_string(),
            ),
            S3Error::NoSuchKey(_) => (
                StatusCode::NOT_FOUND,
                "NoSuchKey",
                "The specified key does not exist".to_string(),
            ),
            S3Error::BucketAlreadyExists(_) => (
                StatusCode::CONFLICT,
                "BucketAlreadyExists",
                "The specified bucket already exists".to_string(),
            ),
            S3Error::BucketNotEmpty(_) => (
                StatusCode::CONFLICT,
                "BucketNotEmpty",
                "The bucket is not empty".to_string(),
            ),
            S3Error::AccessDenied => (
                StatusCode::FORBIDDEN,
                "AccessDenied",
                "Access Denied".to_string(),
            ),
            S3Error::Unauthenticated => (
                StatusCode::UNAUTHORIZED,
                "Unauthenticated",
                "Sign in first: the request has no valid CyxWiz token".to_string(),
            ),
            S3Error::InvalidRequest(m) => {
                (StatusCode::BAD_REQUEST, "InvalidRequest", xml_escape(m))
            }
            S3Error::Internal(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalError",
                "An internal error occurred".to_string(),
            ),
        };

        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Error>
    <Code>{}</Code>
    <Message>{}</Message>
</Error>"#,
            error_code, message
        );

        Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/xml")
            .body(Body::from(body))
            .expect("S3 error response construction should never fail")
    }
}

pub type S3Result<T> = Result<T, S3Error>;

/// Validate an S3 object key for path traversal and invalid characters
fn validate_object_key(key: &str) -> S3Result<()> {
    if key.is_empty() {
        return Err(S3Error::InvalidRequest("Key cannot be empty".to_string()));
    }
    if key.contains("..") {
        return Err(S3Error::InvalidRequest(
            "Key cannot contain '..'".to_string(),
        ));
    }
    if key.starts_with('/') {
        return Err(S3Error::InvalidRequest(
            "Key cannot start with '/'".to_string(),
        ));
    }
    if key.contains('\0') {
        return Err(S3Error::InvalidRequest(
            "Key cannot contain null bytes".to_string(),
        ));
    }
    if key.bytes().any(|b| b < 0x20 && b != b'\t') {
        return Err(S3Error::InvalidRequest(
            "Key cannot contain control characters".to_string(),
        ));
    }
    if key.len() > 1024 {
        return Err(S3Error::InvalidRequest(
            "Key cannot exceed 1024 characters".to_string(),
        ));
    }
    Ok(())
}

/// Escape a string for safe inclusion in XML
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Query parameters for list objects
#[derive(Debug, Deserialize)]
pub struct ListObjectsQuery {
    #[serde(rename = "list-type")]
    pub list_type: Option<i32>,
    pub prefix: Option<String>,
    pub delimiter: Option<String>,
    #[serde(rename = "max-keys")]
    pub max_keys: Option<i32>,
    #[serde(rename = "continuation-token")]
    pub continuation_token: Option<String>,
    #[serde(rename = "start-after")]
    pub start_after: Option<String>,
}

/// Object metadata for listings
#[derive(Debug, Serialize)]
pub struct ObjectInfo {
    pub key: String,
    pub last_modified: String,
    pub etag: String,
    pub size: u64,
    pub storage_class: String,
}

/// List objects response
#[derive(Debug, Serialize)]
pub struct ListObjectsV2Response {
    pub name: String,
    pub prefix: Option<String>,
    pub max_keys: i32,
    pub is_truncated: bool,
    pub contents: Vec<ObjectInfo>,
    pub common_prefixes: Vec<String>,
    pub continuation_token: Option<String>,
    pub next_continuation_token: Option<String>,
    pub key_count: i32,
}

impl ListObjectsV2Response {
    fn to_xml(&self) -> String {
        let mut xml = String::from(r#"<?xml version="1.0" encoding="UTF-8"?>"#);
        xml.push_str("\n<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">");
        xml.push_str(&format!("\n  <Name>{}</Name>", self.name));

        if let Some(prefix) = &self.prefix {
            xml.push_str(&format!("\n  <Prefix>{}</Prefix>", prefix));
        } else {
            xml.push_str("\n  <Prefix/>");
        }

        xml.push_str(&format!("\n  <MaxKeys>{}</MaxKeys>", self.max_keys));
        xml.push_str(&format!(
            "\n  <IsTruncated>{}</IsTruncated>",
            self.is_truncated
        ));
        xml.push_str(&format!("\n  <KeyCount>{}</KeyCount>", self.key_count));

        for obj in &self.contents {
            xml.push_str("\n  <Contents>");
            xml.push_str(&format!("\n    <Key>{}</Key>", obj.key));
            xml.push_str(&format!(
                "\n    <LastModified>{}</LastModified>",
                obj.last_modified
            ));
            xml.push_str(&format!("\n    <ETag>{}</ETag>", obj.etag));
            xml.push_str(&format!("\n    <Size>{}</Size>", obj.size));
            xml.push_str(&format!(
                "\n    <StorageClass>{}</StorageClass>",
                obj.storage_class
            ));
            xml.push_str("\n  </Contents>");
        }

        for prefix in &self.common_prefixes {
            xml.push_str("\n  <CommonPrefixes>");
            xml.push_str(&format!("\n    <Prefix>{}</Prefix>", prefix));
            xml.push_str("\n  </CommonPrefixes>");
        }

        if let Some(token) = &self.next_continuation_token {
            xml.push_str(&format!(
                "\n  <NextContinuationToken>{}</NextContinuationToken>",
                token
            ));
        }

        xml.push_str("\n</ListBucketResult>");
        xml
    }
}

/// The one bucket a user may use: the website's `getUserBucket`.
pub fn bucket_for_user(user: &str) -> String {
    format!("user-{user}")
}

/// The sign-in check for every S3 route: a valid token, and the bucket in
/// the path is the token holder's own. Hands the handlers the [`Caller`].
async fn require_bucket_owner(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let Some(token) = token else {
        return S3Error::Unauthenticated.into_response();
    };
    let claims = match state.auth_service().validate_token(token).await {
        Ok(claims) => claims,
        Err(e) => {
            debug!(error = %e, "S3 request with a bad token");
            return S3Error::Unauthenticated.into_response();
        }
    };
    // An API key may do only what it was given.
    let needed = match *req.method() {
        Method::GET | Method::HEAD => "storage:read",
        Method::DELETE => "storage:delete",
        _ => "storage:write",
    };
    if !AuthService::allows(&claims, needed) {
        info!(user = %claims.sub, needed, "S3 request with an API key lacking the permission refused");
        return S3Error::AccessDenied.into_response();
    }
    // Inside the nest the path starts at the bucket: /<bucket>[/<key>].
    let bucket = req
        .uri()
        .path()
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or("");
    if bucket != bucket_for_user(&claims.sub) {
        info!(user = %claims.sub, bucket = %bucket, "S3 request for another user's bucket refused");
        return S3Error::AccessDenied.into_response();
    }
    match state.user_for_claims(&claims).await {
        Ok(user) => {
            req.extensions_mut().insert(Caller(user));
        }
        Err(e) => return S3Error::Internal(e).into_response(),
    }
    next.run(req).await
}

/// Create S3 API routes
pub fn routes(state: Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        // Bucket operations
        .route("/:bucket", put(create_bucket))
        .route("/:bucket", delete(delete_bucket))
        .route("/:bucket", head(head_bucket))
        .route("/:bucket", get(list_objects))
        // Object operations
        .route("/:bucket/*key", put(put_object))
        .route("/:bucket/*key", get(get_object))
        .route("/:bucket/*key", delete(delete_object))
        .route("/:bucket/*key", head(head_object))
        .route_layer(middleware::from_fn_with_state(state, require_bucket_owner))
}

// =============================================================================
// BUCKET OPERATIONS
// =============================================================================

/// PUT /:bucket - Create bucket
#[instrument(skip(state))]
async fn create_bucket(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Path(bucket): Path<String>,
) -> S3Result<impl IntoResponse> {
    info!(bucket = %bucket, "Creating bucket");

    // Check if bucket exists
    if state.bucket_exists(&bucket).await? {
        return Err(S3Error::BucketAlreadyExists(bucket));
    }

    // Create bucket in metadata
    state.create_bucket(&bucket, caller.0).await?;

    Ok((StatusCode::OK, [(header::LOCATION, format!("/{}", bucket))]))
}

/// DELETE /:bucket - Delete bucket
#[instrument(skip(state))]
async fn delete_bucket(
    State(state): State<Arc<AppState>>,
    Path(bucket): Path<String>,
) -> S3Result<impl IntoResponse> {
    info!(bucket = %bucket, "Deleting bucket");

    // Check if bucket exists
    if !state.bucket_exists(&bucket).await? {
        return Err(S3Error::NoSuchBucket(bucket));
    }

    // Check if bucket is empty
    if !state.bucket_is_empty(&bucket).await? {
        return Err(S3Error::InvalidRequest("Bucket is not empty".to_string()));
    }

    // Delete bucket
    state.delete_bucket(&bucket).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// HEAD /:bucket - Check if bucket exists
#[instrument(skip(state))]
async fn head_bucket(
    State(state): State<Arc<AppState>>,
    Path(bucket): Path<String>,
) -> S3Result<impl IntoResponse> {
    debug!(bucket = %bucket, "Checking bucket");

    if !state.bucket_exists(&bucket).await? {
        return Err(S3Error::NoSuchBucket(bucket));
    }

    Ok(StatusCode::OK)
}

/// GET /:bucket - List objects in bucket
#[instrument(skip(state))]
async fn list_objects(
    State(state): State<Arc<AppState>>,
    Path(bucket): Path<String>,
    Query(query): Query<ListObjectsQuery>,
) -> S3Result<impl IntoResponse> {
    debug!(bucket = %bucket, prefix = ?query.prefix, "Listing objects");

    if !state.bucket_exists(&bucket).await? {
        return Err(S3Error::NoSuchBucket(bucket));
    }

    let max_keys = query.max_keys.unwrap_or(1000).min(1000);
    let prefix = query.prefix.clone().unwrap_or_default();
    let delimiter = query.delimiter.clone();

    // Get objects from metadata
    let (objects, is_truncated, next_token) = state
        .list_objects(
            &bucket,
            &prefix,
            delimiter.as_deref(),
            max_keys,
            query.continuation_token.as_deref(),
        )
        .await?;

    let (objects, common_prefixes) = group_by_delimiter(objects, &prefix, delimiter.as_deref());

    // Build response
    let response = ListObjectsV2Response {
        name: bucket,
        prefix: Some(prefix),
        max_keys,
        is_truncated,
        key_count: (objects.len() + common_prefixes.len()) as i32,
        contents: objects,
        common_prefixes,
        continuation_token: query.continuation_token,
        next_continuation_token: next_token,
    };

    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/xml")],
        response.to_xml(),
    ))
}

/// S3 listing with a delimiter: a key whose part after `prefix` contains the
/// delimiter is not listed itself; it is summed up as one common prefix
/// ("folder"), `prefix` + the part up to and including the delimiter, listed
/// once. Without a delimiter (or an empty one) every object is listed.
fn group_by_delimiter(
    objects: Vec<ObjectInfo>,
    prefix: &str,
    delimiter: Option<&str>,
) -> (Vec<ObjectInfo>, Vec<String>) {
    let Some(delimiter) = delimiter.filter(|d| !d.is_empty()) else {
        return (objects, Vec::new());
    };
    let mut contents = Vec::new();
    let mut common_prefixes: Vec<String> = Vec::new();
    for object in objects {
        let rest = object.key.strip_prefix(prefix).unwrap_or(&object.key);
        match rest.find(delimiter) {
            Some(at) => {
                let folder = format!("{}{}", prefix, &rest[..at + delimiter.len()]);
                if !common_prefixes.contains(&folder) {
                    common_prefixes.push(folder);
                }
            }
            None => contents.push(object),
        }
    }
    common_prefixes.sort();
    (contents, common_prefixes)
}

// =============================================================================
// OBJECT OPERATIONS
// =============================================================================

/// PUT /:bucket/*key - Upload object
#[instrument(skip(state, body))]
async fn put_object(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Path((bucket, key)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> S3Result<impl IntoResponse> {
    validate_object_key(&key)?;
    info!(bucket = %bucket, key = %key, size = body.len(), "Uploading object");

    // Validate bucket exists
    if !state.bucket_exists(&bucket).await? {
        return Err(S3Error::NoSuchBucket(bucket));
    }

    // Get content type from headers
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();

    // Store object
    let etag = state
        .put_object_as(caller.0, &bucket, &key, body, &content_type)
        .await?
        .etag;

    Ok((StatusCode::OK, [(header::ETAG, format!("\"{}\"", etag))]))
}

/// GET /:bucket/*key - Download object
#[instrument(skip(state))]
async fn get_object(
    State(state): State<Arc<AppState>>,
    Path((bucket, key)): Path<(String, String)>,
    headers: HeaderMap,
) -> S3Result<Response> {
    validate_object_key(&key)?;
    debug!(bucket = %bucket, key = %key, "Getting object");

    // Validate bucket exists
    if !state.bucket_exists(&bucket).await? {
        return Err(S3Error::NoSuchBucket(bucket));
    }

    // Get object metadata
    let metadata = state
        .get_object_metadata(&bucket, &key)
        .await?
        .ok_or_else(|| S3Error::NoSuchKey(key.clone()))?;

    // Check for Range header
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| parse_range_header(s, metadata.size));

    // Get object data
    let (data, status) = if let Some((start, end)) = range {
        let partial = state.get_object_range(&bucket, &key, start, end).await?;
        (partial, StatusCode::PARTIAL_CONTENT)
    } else {
        let full = state.get_object(&bucket, &key).await?;
        (full, StatusCode::OK)
    };

    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, &metadata.content_type)
        .header(header::CONTENT_LENGTH, data.len())
        .header(header::ETAG, format!("\"{}\"", metadata.etag))
        .header(header::LAST_MODIFIED, &metadata.last_modified);

    if let Some((start, end)) = range {
        response = response.header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end, metadata.size),
        );
    }

    response
        .body(Body::from(data))
        .map_err(|e| S3Error::Internal(e.to_string()))
}

/// DELETE /:bucket/*key - Delete object
#[instrument(skip(state))]
async fn delete_object(
    State(state): State<Arc<AppState>>,
    Path((bucket, key)): Path<(String, String)>,
) -> S3Result<impl IntoResponse> {
    validate_object_key(&key)?;
    info!(bucket = %bucket, key = %key, "Deleting object");

    // Validate bucket exists
    if !state.bucket_exists(&bucket).await? {
        return Err(S3Error::NoSuchBucket(bucket));
    }

    // Delete object (idempotent - don't error if not found)
    state.delete_object(&bucket, &key).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// HEAD /:bucket/*key - Get object metadata
#[instrument(skip(state))]
async fn head_object(
    State(state): State<Arc<AppState>>,
    Path((bucket, key)): Path<(String, String)>,
) -> S3Result<Response> {
    validate_object_key(&key)?;
    debug!(bucket = %bucket, key = %key, "Head object");

    // Validate bucket exists
    if !state.bucket_exists(&bucket).await? {
        return Err(S3Error::NoSuchBucket(bucket));
    }

    // Get object metadata
    let metadata = state
        .get_object_metadata(&bucket, &key)
        .await?
        .ok_or_else(|| S3Error::NoSuchKey(key.clone()))?;

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, &metadata.content_type)
        .header(header::CONTENT_LENGTH, metadata.size)
        .header(header::ETAG, format!("\"{}\"", metadata.etag))
        .header(header::LAST_MODIFIED, &metadata.last_modified)
        .body(Body::empty())
        .map_err(|e| S3Error::Internal(e.to_string()))
}

// =============================================================================
// HELPERS
// =============================================================================

/// Parse Range header (e.g., "bytes=0-999")
fn parse_range_header(header: &str, total_size: u64) -> Option<(u64, u64)> {
    let header = header.strip_prefix("bytes=")?;
    let parts: Vec<&str> = header.split('-').collect();

    if parts.len() != 2 {
        return None;
    }

    let (start, end): (u64, u64) = if parts[0].is_empty() {
        // Suffix range: -500 means last 500 bytes
        let suffix: u64 = parts[1].parse().ok()?;
        (total_size.saturating_sub(suffix), total_size - 1)
    } else {
        let start: u64 = parts[0].parse().ok()?;
        let end: u64 = if parts[1].is_empty() {
            total_size - 1
        } else {
            parts[1].parse().ok()?
        };
        (start, end)
    };

    if start > end || start >= total_size {
        return None;
    }

    Some((start, end.min(total_size - 1)))
}

/// Object metadata returned by storage
#[derive(Debug, Clone)]
pub struct ObjectMetadata {
    pub key: String,
    pub size: u64,
    pub content_type: String,
    pub etag: String,
    pub last_modified: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(key: &str) -> ObjectInfo {
        ObjectInfo {
            key: key.to_string(),
            last_modified: String::new(),
            etag: String::new(),
            size: 1,
            storage_class: "STANDARD".to_string(),
        }
    }

    fn keys(objects: &[ObjectInfo]) -> Vec<&str> {
        objects.iter().map(|o| o.key.as_str()).collect()
    }

    #[test]
    fn a_delimiter_groups_deeper_keys_into_folders() {
        let all = vec![
            object("a.txt"),
            object("data/"),
            object("data/x.csv"),
            object("data/deep/y.csv"),
            object("models/m.bin"),
        ];
        let (files, folders) = group_by_delimiter(all, "", Some("/"));
        assert_eq!(keys(&files), vec!["a.txt"]);
        assert_eq!(folders, vec!["data/", "models/"]);
    }

    #[test]
    fn inside_a_folder_subfolders_are_grouped() {
        let all = vec![
            object("data/"),
            object("data/x.csv"),
            object("data/deep/y.csv"),
        ];
        let (files, folders) = group_by_delimiter(all, "data/", Some("/"));
        // The marker "data/" has nothing after the prefix: it is listed as the folder's own (empty) key.
        assert_eq!(keys(&files), vec!["data/", "data/x.csv"]);
        assert_eq!(folders, vec!["data/deep/"]);
    }

    #[test]
    fn without_a_delimiter_everything_is_listed() {
        let all = vec![object("a.txt"), object("data/x.csv")];
        let (files, folders) = group_by_delimiter(all, "", None);
        assert_eq!(keys(&files), vec!["a.txt", "data/x.csv"]);
        assert!(folders.is_empty());
        let (files, _) = group_by_delimiter(vec![object("data/x.csv")], "", Some(""));
        assert_eq!(keys(&files), vec!["data/x.csv"]);
    }

    #[test]
    fn test_parse_range_header() {
        // Full range
        assert_eq!(parse_range_header("bytes=0-499", 1000), Some((0, 499)));

        // Open-ended range
        assert_eq!(parse_range_header("bytes=500-", 1000), Some((500, 999)));

        // Suffix range
        assert_eq!(parse_range_header("bytes=-500", 1000), Some((500, 999)));

        // Invalid range
        assert_eq!(parse_range_header("bytes=500-100", 1000), None);

        // Out of bounds
        assert_eq!(parse_range_header("bytes=1500-", 1000), None);
    }

    #[test]
    fn test_list_objects_response_xml() {
        let response = ListObjectsV2Response {
            name: "test-bucket".to_string(),
            prefix: Some("prefix/".to_string()),
            max_keys: 1000,
            is_truncated: false,
            key_count: 1,
            contents: vec![ObjectInfo {
                key: "prefix/file.txt".to_string(),
                last_modified: "2024-01-01T00:00:00Z".to_string(),
                etag: "abc123".to_string(),
                size: 1024,
                storage_class: "STANDARD".to_string(),
            }],
            common_prefixes: Vec::new(),
            continuation_token: None,
            next_continuation_token: None,
        };

        let xml = response.to_xml();
        assert!(xml.contains("<Name>test-bucket</Name>"));
        assert!(xml.contains("<Key>prefix/file.txt</Key>"));
        assert!(xml.contains("<Size>1024</Size>"));
    }

    mod sign_in {
        use super::super::*;
        use crate::auth::TokenType;
        use axum::http::Request as HttpRequest;
        use tower::ServiceExt;

        fn app() -> (Router, Arc<AppState>) {
            let state = Arc::new(AppState::new());
            let router = routes(state.clone()).with_state(state.clone());
            (router, state)
        }

        fn token(state: &AppState, user: &str) -> String {
            state
                .auth_service()
                .generate_token(user, TokenType::Access, vec![])
                .expect("token")
        }

        async fn status(
            router: &Router,
            method: &str,
            path: &str,
            token: Option<&str>,
        ) -> StatusCode {
            let mut req = HttpRequest::builder().method(method).uri(path);
            if let Some(t) = token {
                req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
            }
            router
                .clone()
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status()
        }

        #[tokio::test]
        async fn no_token_is_refused() {
            let (router, _) = app();
            assert_eq!(
                status(&router, "PUT", "/user-u1", None).await,
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                status(&router, "GET", "/user-u1/a.txt", None).await,
                StatusCode::UNAUTHORIZED
            );
        }

        #[tokio::test]
        async fn a_bad_token_is_refused() {
            let (router, _) = app();
            assert_eq!(
                status(&router, "GET", "/user-u1", Some("not-a-jwt")).await,
                StatusCode::UNAUTHORIZED
            );
        }

        #[tokio::test]
        async fn a_user_reaches_only_their_bucket() {
            let (router, state) = app();
            let mine = token(&state, "u1");
            assert_eq!(
                status(&router, "PUT", "/user-u1", Some(&mine)).await,
                StatusCode::OK
            );
            assert_eq!(
                status(&router, "GET", "/user-u1", Some(&mine)).await,
                StatusCode::OK
            );
            let theirs = token(&state, "u2");
            assert_eq!(
                status(&router, "GET", "/user-u1", Some(&theirs)).await,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                status(&router, "GET", "/user-u1/a.txt", Some(&theirs)).await,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                status(&router, "PUT", "/other", Some(&mine)).await,
                StatusCode::FORBIDDEN
            );
        }
    }
}

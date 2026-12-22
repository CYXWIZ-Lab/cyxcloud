//! Authentication REST API endpoints
//!
//! Provides endpoints for:
//! - API key management
//! - Logout (token revocation)
//! - The signed-in user's info
//!
//! Users sign in at the CyxWiz API; the gateway accepts that sign-in token.

#![allow(unused_imports)]

use crate::auth::{
    AuthService, AuthUser, Claims, CreateApiKeyRequest, TokenType, API_KEY_MAX_DAYS,
    API_KEY_PERMISSIONS,
};
use crate::rate_limit::{self, RateLimit};
use crate::AppState;
use axum::{
    extract::{ConnectInfo, Json, State},
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Router,
};
use serde::Serialize;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::{debug, error, info, warn};

const RATE_LIMIT_API_KEY: RateLimit = RateLimit {
    key: "auth:api_key",
    max_requests: 5,
    window_secs: 60,
};

/// Check an auth rate limit. Fails open when the count cannot be read: a
/// Redis outage must not lock everyone out of signing in.
async fn check_rate_limit(
    state: &AppState,
    limit: &RateLimit,
    client_ip: &str,
) -> Result<(), (StatusCode, Json<ApiError>)> {
    if rate_limit::allowed(state, limit, client_ip).await == Some(false) {
        warn!(key = %limit.key, ip = %client_ip, "Rate limit exceeded");
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(ApiError::new("Rate limit exceeded", "RATE_LIMITED")),
        ));
    }
    Ok(())
}

/// The client's address for the limits: the connection's peer, or what our
/// own proxy put in X-Forwarded-For (never the client's own entries).
fn extract_client_ip(headers: &HeaderMap, peer: Option<ConnectInfo<SocketAddr>>) -> String {
    crate::client_ip::client_key(
        headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()),
        peer.map(|ConnectInfo(addr)| addr.ip()),
    )
}

/// API error response
#[derive(Debug, Serialize)]
pub struct ApiError {
    pub error: String,
    pub code: String,
}

impl ApiError {
    pub fn new(error: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            code: code.into(),
        }
    }
}

/// Create authentication routes
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // API keys
        .route("/api-keys", post(create_api_key))
        // Logout (revoke token)
        .route("/logout", post(logout))
        // Get current user info
        .route("/me", get(get_me))
}

/// Allowed permissions for API keys
/// Create an API key
async fn create_api_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    Json(req): Json<CreateApiKeyRequest>,
) -> Result<Json<ApiKeyResponse>, (StatusCode, Json<ApiError>)> {
    let client_ip = extract_client_ip(&headers, peer);
    check_rate_limit(&state, &RATE_LIMIT_API_KEY, &client_ip).await?;

    let auth = state.auth_service();

    // Validate input
    if req.name.is_empty() || req.name.len() > 64 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(
                "API key name must be 1-64 characters",
                "INVALID_NAME",
            )),
        ));
    }
    if !req
        .name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(
                "API key name must contain only alphanumeric, dash, or underscore characters",
                "INVALID_NAME",
            )),
        ));
    }
    let expires_days = req.expires_in_days.unwrap_or(90);
    if !(1..=API_KEY_MAX_DAYS).contains(&expires_days) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(
                format!("expires_in_days must be between 1 and {API_KEY_MAX_DAYS}"),
                "INVALID_EXPIRY",
            )),
        ));
    }
    // A key says what it may do: at least one of API_KEY_PERMISSIONS.
    if req.permissions.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiError::new(
                format!("permissions must name at least one of {API_KEY_PERMISSIONS:?}"),
                "INVALID_PERMISSION",
            )),
        ));
    }
    for perm in &req.permissions {
        if !API_KEY_PERMISSIONS.contains(&perm.as_str()) {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ApiError::new(
                    format!("Unknown permission: {}", perm),
                    "INVALID_PERMISSION",
                )),
            ));
        }
    }

    // Authenticate the request: only a user's access token (a gateway access
    // token or a CyxWiz API sign-in token) may create an API key, not an
    // API key or a node token.
    let claims = extract_and_validate_token(&headers, auth).await?;
    if !matches!(claims.typ.as_deref(), Some("access") | None) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ApiError::new(
                "API keys are created with a signed-in user's access token",
                "WRONG_TOKEN_TYPE",
            )),
        ));
    }

    // Generate API key token
    let permissions = req.permissions;

    let api_key = auth
        .generate_token_for(
            &claims.sub,
            TokenType::ApiKey,
            permissions,
            expires_days * 24 * 3600,
        )
        .map_err(|e| {
            error!(error = %e, "Failed to generate API key");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError::new("API key generation failed", "TOKEN_ERROR")),
            )
        })?;

    info!(user_id = %claims.sub, name = %req.name, "API key created");

    Ok(Json(ApiKeyResponse {
        name: req.name,
        api_key,
        expires_in_days: expires_days,
    }))
}

/// Response for API key creation
#[derive(Debug, Serialize)]
pub struct ApiKeyResponse {
    pub name: String,
    pub api_key: String,
    pub expires_in_days: i64,
}

/// Logout: revoke the access token in `Authorization`.
async fn logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, Json<ApiError>)> {
    let auth = state.auth_service();

    // Get and validate token
    let claims = extract_and_validate_token(&headers, auth).await?;

    // A CyxWiz API sign-in token has no jti: nothing to revoke here (it
    // expires within 24 h).
    if !claims.jti.is_empty() {
        auth.revoke_token(&claims.jti, claims.exp).await;
    }
    info!(user_id = %claims.sub, "User logged out");
    Ok(StatusCode::NO_CONTENT)
}

/// Get current user info
async fn get_me(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<UserInfoResponse>, (StatusCode, Json<ApiError>)> {
    let auth = state.auth_service();

    // Get and validate token
    let claims = extract_and_validate_token(&headers, auth).await?;

    Ok(Json(UserInfoResponse {
        user_id: claims.sub,
        user_type: claims.user_type,
        permissions: claims.permissions,
    }))
}

/// Response for user info
#[derive(Debug, Serialize)]
pub struct UserInfoResponse {
    pub user_id: String,
    pub user_type: String,
    pub permissions: Vec<String>,
}

/// Extract and validate JWT from Authorization header
async fn extract_and_validate_token(
    headers: &HeaderMap,
    auth: &AuthService,
) -> Result<Claims, (StatusCode, Json<ApiError>)> {
    // Get Authorization header
    let auth_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(ApiError::new(
                    "Missing Authorization header",
                    "MISSING_AUTH",
                )),
            )
        })?;

    // Check Bearer prefix
    if !auth_header.starts_with("Bearer ") {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(ApiError::new(
                "Invalid Authorization format",
                "INVALID_AUTH_FORMAT",
            )),
        ));
    }

    let token = &auth_header[7..];

    // Validate token
    auth.validate_token(token).await.map_err(|e| {
        warn!(error = %e, "Token validation failed");
        (
            StatusCode::UNAUTHORIZED,
            Json(ApiError::new(format!("{}", e), "INVALID_TOKEN")),
        )
    })
}

/// Axum extractor for authenticated user
pub struct AuthenticatedUser(pub AuthUser);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_api_error() {
        let error = ApiError::new("Test error", "TEST_CODE");
        assert_eq!(error.error, "Test error");
        assert_eq!(error.code, "TEST_CODE");
    }
}

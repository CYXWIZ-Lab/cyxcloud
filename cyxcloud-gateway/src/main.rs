//! CyxCloud API Gateway
//!
//! Provides:
//! - S3-compatible REST API (HTTP/HTTPS)
//! - gRPC API for ecosystem integration (NodeService, DataService)
//! - WebSocket for real-time sync
//! - Authentication (JWT, wallet signatures)
//! - mTLS support for secure node communication

#![allow(clippy::double_ended_iterator_last)]
#![allow(clippy::useless_conversion)]
#![allow(clippy::result_large_err)]
#![allow(clippy::too_many_arguments)]
#![allow(clippy::type_complexity)]
// TODO(audit): Remove blanket allow once data_access, public_registry, verification modules
// are fully integrated. Currently 40 dead_code items in partially-implemented modules.
#![allow(dead_code)]

mod admin_api;
mod audit;
pub mod auth;
mod auth_api;
mod client_ip;
mod data_access;
mod dataset_api;
mod datastream;
mod grpc_api;
mod grpc_auth;
mod metrics;
mod node_client;
mod node_monitor;
mod node_registration;
mod payment_daemon;
mod public_registry;
mod rate_limit;
mod rebalancer_daemon;
mod s3_api;
mod state;
mod storage_key;
mod storage_ops;
mod verification;
mod websocket;

pub use auth::{AuthConfig, AuthService};
pub use state::{AppState, GatewayConfig};

use axum::{extract::DefaultBodyLimit, routing::get, Router};
use clap::Parser;
use cyxcloud_core::tls::{create_tonic_server_tls, TlsServerConfig};
use cyxcloud_protocol::data::data_service_server::DataServiceServer;
use cyxcloud_protocol::datastream::data_stream_service_server::DataStreamServiceServer;
use cyxcloud_protocol::node::node_service_server::NodeServiceServer;
use datastream::DataStreamServiceImpl;
use grpc_api::{DataServiceImpl, NodeServiceImpl};
use grpc_auth::AuthLayer;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::signal;
use tonic::transport::Server as TonicServer;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn, Level};

#[derive(Parser)]
#[command(name = "cyxcloud-gateway")]
#[command(about = "CyxCloud API gateway")]
struct Cli {
    /// HTTP listen address
    #[arg(long, default_value = "0.0.0.0:8180")]
    http_addr: String,

    /// gRPC listen address
    #[arg(long, default_value = "0.0.0.0:50052")]
    grpc_addr: String,

    /// Enable CORS for all origins (development only)
    #[arg(long, default_value = "false")]
    cors_permissive: bool,

    /// PostgreSQL database URL (enables persistent storage)
    #[arg(long, env = "DATABASE_URL")]
    database_url: Option<String>,

    /// Redis URL for caching
    #[arg(long, env = "REDIS_URL")]
    redis_url: Option<String>,

    /// Force in-memory storage even if database is configured
    #[arg(long, default_value = "false")]
    memory_only: bool,

    /// Enable gRPC authentication (requires JWT). Enabled by default for security.
    /// Use --no-grpc-auth to disable (development only).
    #[arg(long, default_value = "true")]
    grpc_auth: bool,

    // ===== TLS Configuration =====
    /// Path to server TLS certificate (PEM format)
    #[arg(long, env = "TLS_CERT")]
    tls_cert: Option<PathBuf>,

    /// Path to server TLS private key (PEM format)
    #[arg(long, env = "TLS_KEY")]
    tls_key: Option<PathBuf>,

    /// Path to CA certificate for client verification (mTLS)
    #[arg(long, env = "TLS_CA_CERT")]
    tls_ca_cert: Option<PathBuf>,

    /// Require client certificates for mTLS (node authentication)
    #[arg(long, default_value = "false", env = "TLS_REQUIRE_CLIENT_CERT")]
    tls_require_client_cert: bool,

    // ===== Storage encryption =====
    /// The storage master key file: every file is sealed with its own key
    /// before it reaches the storage nodes (make it once with
    /// `storage-key new`; required when CYXCLOUD_ENV=production or
    /// --require-storage-key)
    #[arg(long, env = "CYXCLOUD_STORAGE_KEY_FILE", global = true)]
    storage_key: Option<PathBuf>,

    /// Refuse to start without --storage-key. Always so when
    /// CYXCLOUD_ENV=production; set it wherever real data is stored, also
    /// when TLS ends at a proxy in front of the gateway
    #[arg(long, default_value = "false", env = "CYXCLOUD_REQUIRE_STORAGE_KEY")]
    require_storage_key: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// The storage master key: make it, check a copy, move to a new one
    StorageKey {
        #[command(subcommand)]
        command: StorageKeyCommand,
    },
    /// Seal the files the storage nodes still hold plain (needs --storage-key,
    /// DATABASE_URL and the nodes online); safe to stop and run again
    Reencrypt {
        /// Stop after this many files
        #[arg(long)]
        limit: Option<u64>,
    },
}

#[derive(clap::Subcommand)]
enum StorageKeyCommand {
    /// Make a new random key file, readable by its owner only (never replaces a file)
    New { path: PathBuf },
    /// Print a key file's id (never the key) and, with DATABASE_URL, whether
    /// the stored files use it: the check for a backup
    Check { path: PathBuf },
    /// Re-seal every file's data key from one master key under another (gateway stopped)
    Rewrap {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        to: PathBuf,
    },
}

/// Storage-key and re-encryption commands; they do not start the gateway.
async fn run_command(command: Command, cli: &Cli) -> anyhow::Result<()> {
    let connect = || async {
        let url = cli
            .database_url
            .clone()
            .ok_or_else(|| anyhow::anyhow!("this command needs the database: set DATABASE_URL"))?;
        let storage_key = match &cli.storage_key {
            Some(path) => Some(storage_key::MasterKey::load(path)?),
            None => None,
        };
        let config = GatewayConfig {
            database_url: Some(url),
            redis_url: cli.redis_url.clone(),
            use_memory_storage: false,
            database_connect_wait: std::time::Duration::from_secs(10),
            storage_key,
        };
        anyhow::Ok(AppState::with_config(config).await?)
    };
    match command {
        Command::StorageKey { command } => match command {
            StorageKeyCommand::New { path } => {
                let key = storage_key::MasterKey::create(&path)?;
                println!("Storage key {} written to {}", key.id(), path.display());
                println!("Back it up now (see docs/usage/storage_key.md): without it, no encrypted file can be read.");
            }
            StorageKeyCommand::Check { path } => {
                let key = storage_key::MasterKey::load(&path)?;
                println!("key id {}", key.id());
                if cli.database_url.is_some() {
                    let state = connect().await?;
                    let db = state
                        .metadata_service()
                        .ok_or_else(|| anyhow::anyhow!("no metadata database"))?
                        .database();
                    let ids = db.sealed_file_key_ids().await?;
                    let mine = ids.iter().find(|(id, _)| id == key.id()).map(|(_, n)| *n);
                    match (mine, ids.len()) {
                        (_, 0) => println!("no stored file is encrypted yet"),
                        (Some(n), 1) => {
                            println!("this is the key: all {} encrypted file(s) use it", n)
                        }
                        (Some(n), _) => println!(
                            "{} encrypted file(s) use this key; others use: {}",
                            n,
                            ids.iter()
                                .filter(|(id, _)| id != key.id())
                                .map(|(id, n)| format!("{} ({})", id, n))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        (None, _) => anyhow::bail!(
                            "this is NOT the key of the stored files (they use {})",
                            ids.iter()
                                .map(|(id, n)| format!("{} ({} file(s))", id, n))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    }
                }
            }
            StorageKeyCommand::Rewrap { from, to } => {
                let from = storage_key::MasterKey::load(&from)?;
                let to = storage_key::MasterKey::load(&to)?;
                let state = connect().await?;
                let db = state
                    .metadata_service()
                    .ok_or_else(|| anyhow::anyhow!("no metadata database"))?
                    .database();
                let changed = storage_ops::rewrap_all(db, &from, &to)
                    .await
                    .map_err(anyhow::Error::msg)?;
                println!(
                    "{} file key(s) now sealed under {} (none left under {}); start the gateway with the new key file",
                    changed,
                    to.id(),
                    from.id()
                );
            }
        },
        Command::Reencrypt { limit } => {
            let state = connect().await?;
            let master = state.storage_key().cloned().ok_or_else(|| {
                anyhow::anyhow!("re-encryption needs the storage key: --storage-key FILE")
            })?;
            let db = state
                .metadata_service()
                .ok_or_else(|| anyhow::anyhow!("no metadata database"))?
                .database();
            storage_ops::check_storage_key(db, Some(&master), false)
                .await
                .map_err(anyhow::Error::msg)?;
            state.load_node_secrets().await;
            let (done, skipped, failed) =
                storage_ops::reencrypt_all(&state, &master, limit, |file, outcome| match outcome {
                    Ok(storage_ops::Reencrypted::Done) => println!("sealed   {}", file.path),
                    Ok(storage_ops::Reencrypted::Skipped) => {
                        println!("skipped  {} (changed meanwhile)", file.path)
                    }
                    Err(e) => println!(
                        "FAILED   {}: {} (it stays plain and readable)",
                        file.path, e
                    ),
                })
                .await
                .map_err(anyhow::Error::msg)?;
            println!("{} sealed, {} skipped, {} failed", done, skipped, failed);
            if failed > 0 {
                anyhow::bail!(
                    "{} file(s) were not re-encrypted; run again after fixing the cause",
                    failed
                );
            }
        }
    }
    Ok(())
}

async fn health() -> &'static str {
    "OK"
}

async fn version() -> &'static str {
    concat!("cyxcloud-gateway/", env!("CARGO_PKG_VERSION"))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Install rustls crypto provider (required for rustls 0.23+)
    // This must be done before any TLS operations
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");

    // Initialize tracing
    tracing_subscriber::fmt()
        .with_max_level(Level::DEBUG)
        .with_target(true)
        .init();

    let mut cli = Cli::parse();
    if let Some(command) = cli.command.take() {
        return run_command(command, &cli).await;
    }

    // The storage key is read and checked before anything starts: a gateway
    // that would fail to read its files, or write them plain where a key is
    // required, does not start.
    let is_production = std::env::var("CYXCLOUD_ENV")
        .map(|v| v.to_lowercase() == "production")
        .unwrap_or(false);
    let storage_key = match &cli.storage_key {
        Some(path) => Some(storage_key::MasterKey::load(path)?),
        None => None,
    };
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let aes_hardware = std::arch::is_x86_feature_detected!("aes");
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let aes_hardware = false;
    match &storage_key {
        Some(key) => info!(
            key_id = key.id(),
            aes_hardware, "Files are sealed before they reach the storage nodes"
        ),
        None => warn!("No storage key (--storage-key): files reach the storage nodes unencrypted"),
    }

    // Check TLS configuration
    let tls_enabled = cli.tls_cert.is_some() && cli.tls_key.is_some();
    if cli.tls_cert.is_some() != cli.tls_key.is_some() {
        anyhow::bail!("Both --tls-cert and --tls-key must be provided for TLS");
    }
    if cli.tls_require_client_cert && cli.tls_ca_cert.is_none() {
        anyhow::bail!("--tls-ca-cert is required when --tls-require-client-cert is enabled");
    }

    info!(
        http = %cli.http_addr,
        grpc = %cli.grpc_addr,
        database = ?cli.database_url.as_deref().map(redact_url_password),
        tls = tls_enabled,
        "Starting CyxCloud gateway"
    );

    // Create gateway configuration
    let config = GatewayConfig {
        database_url: cli.database_url,
        redis_url: cli.redis_url,
        use_memory_storage: cli.memory_only,
        database_connect_wait: GatewayConfig::default().database_connect_wait,
        storage_key,
    };

    // Create shared application state
    let state = Arc::new(
        AppState::with_config(config)
            .await
            .expect("Failed to initialize application state"),
    );
    if let Some(meta) = state.metadata_service() {
        let key_required = is_production || cli.require_storage_key;
        storage_ops::check_storage_key(meta.database(), state.storage_key(), key_required)
            .await
            .map_err(anyhow::Error::msg)?;
    }
    state.load_node_secrets().await;

    // Start node lifecycle monitor (background task)
    if state.metadata_service().is_some() {
        let monitor_config = node_monitor::NodeMonitorConfig::from_env();
        let monitor = Arc::new(node_monitor::NodeMonitor::new(monitor_config));
        let _monitor_handle = monitor.start(state.clone());
        info!("Node lifecycle monitor started");

        // Start payment daemon (background task)
        let payment_config = payment_daemon::PaymentDaemonConfig::from_env();
        let payment_daemon = Arc::new(payment_daemon::PaymentDaemon::new(payment_config));
        let _payment_handle = payment_daemon.start(state.clone());
        info!("Payment daemon started");

        // Start rebalancer daemon (background task)
        let rebalancer_config = rebalancer_daemon::RebalancerDaemonConfig::from_env();
        let rebalancer = Arc::new(rebalancer_daemon::RebalancerDaemon::new(rebalancer_config));
        let _rebalancer_handle = rebalancer.start(state.clone());
        info!("Rebalancer daemon started");
    } else {
        info!("Metadata service not configured, node monitor, payment daemon, and rebalancer disabled");
    }

    // Build CORS layer
    let cors = if cli.cors_permissive {
        warn!("CORS permissive mode enabled - do NOT use in production");
        CorsLayer::permissive()
    } else {
        // Read allowed origins from environment, default to localhost for development
        let allowed_origins = std::env::var("CORS_ALLOWED_ORIGINS")
            .unwrap_or_else(|_| "http://localhost:3000".to_string());
        let origins: Vec<_> = allowed_origins
            .split(',')
            .filter_map(|s| s.trim().parse::<axum::http::HeaderValue>().ok())
            .collect();
        info!(origins = ?allowed_origins, "CORS configured with specific origins");
        CorsLayer::new()
            .allow_origin(origins)
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::POST,
                axum::http::Method::PUT,
                axum::http::Method::DELETE,
                axum::http::Method::HEAD,
                axum::http::Method::OPTIONS,
            ])
            .allow_headers([
                axum::http::header::AUTHORIZATION,
                axum::http::header::CONTENT_TYPE,
                axum::http::header::ACCEPT,
            ])
    };

    // Initialize Prometheus metrics
    let metrics_handle = metrics::init_metrics();
    info!("Prometheus metrics initialized (GET /metrics)");

    // Build HTTP router
    let app = Router::new()
        // Health and version endpoints
        .route("/health", get(health))
        .route("/version", get(version))
        // Prometheus metrics endpoint
        .merge(metrics::routes(metrics_handle))
        // Authentication API
        .nest("/api/v1/auth", auth_api::routes())
        // The admin site's storage view (admin token, ADMIN_JWT_SECRET)
        .nest(
            "/api/v1/admin",
            admin_api::routes(std::env::var("ADMIN_JWT_SECRET").ok()),
        )
        // Dataset API
        .nest("/api/datasets", dataset_api::routes())
        // S3-compatible API
        .nest("/s3", s3_api::routes(state.clone()))
        // WebSocket endpoint
        .merge(websocket::routes())
        // Add middleware
        .layer(DefaultBodyLimit::max(256 * 1024 * 1024))
        .layer(TraceLayer::new_for_http())
        .layer(cors)
        .with_state(state.clone());

    // Parse addresses
    let http_addr: SocketAddr = cli.http_addr.parse()?;
    let grpc_addr: SocketAddr = cli.grpc_addr.parse()?;

    // Build TLS config if enabled
    let tls_server_config = if tls_enabled {
        Some(TlsServerConfig {
            cert_path: cli.tls_cert.clone().expect("tls_cert checked above"),
            key_path: cli.tls_key.clone().expect("tls_key checked above"),
            ca_cert_path: cli.tls_ca_cert.clone(),
            require_client_cert: cli.tls_require_client_cert,
        })
    } else {
        None
    };

    // Start gRPC server in separate task
    let grpc_state = state.clone();
    let enable_grpc_auth = cli.grpc_auth;
    let grpc_tls_config = tls_server_config.clone();
    tokio::spawn(async move {
        // Node service for node registration and heartbeat
        let node_service = NodeServiceImpl::new(grpc_state.clone());

        // Data service for ML training data streaming
        let data_service = DataServiceImpl::new(grpc_state.clone());

        // DataStream service for zero-copy ML training data with verification
        let datastream_service = DataStreamServiceImpl::new(grpc_state.clone());

        let tls_status = if grpc_tls_config.is_some() {
            "enabled"
        } else {
            "disabled"
        };
        info!(
            "gRPC server listening on {} (auth: {}, TLS: {})",
            grpc_addr,
            if enable_grpc_auth {
                "enabled"
            } else {
                "disabled"
            },
            tls_status
        );

        let mut builder = TonicServer::builder();

        // Configure TLS if enabled
        if let Some(ref tls_cfg) = grpc_tls_config {
            match create_tonic_server_tls(tls_cfg) {
                Ok(tls) => {
                    builder = builder
                        .tls_config(tls)
                        .expect("Failed to configure gRPC TLS");
                    info!("gRPC TLS configured successfully");
                }
                Err(e) => {
                    error!(error = %e, "Failed to load gRPC TLS config");
                    return;
                }
            }
        }

        if enable_grpc_auth {
            // One auth layer over all services: it decides by the request
            // path which methods run without a JWT (grpc_auth.rs).
            let auth_layer = AuthLayer::new(grpc_state.auth_service_arc());

            if let Err(e) = builder
                .layer(auth_layer)
                .add_service(NodeServiceServer::new(node_service))
                .add_service(DataServiceServer::new(data_service))
                .add_service(DataStreamServiceServer::new(datastream_service))
                .serve(grpc_addr)
                .await
            {
                error!(error = %e, "gRPC server error");
            }
        } else {
            // No authentication
            let node_server = NodeServiceServer::new(node_service);
            let data_server = DataServiceServer::new(data_service);
            let datastream_server = DataStreamServiceServer::new(datastream_service);

            if let Err(e) = builder
                .add_service(node_server)
                .add_service(data_server)
                .add_service(datastream_server)
                .serve(grpc_addr)
                .await
            {
                error!(error = %e, "gRPC server error");
            }
        }
    });

    // Start HTTP/HTTPS server based on TLS configuration
    if let Some(ref tls_cfg) = tls_server_config {
        // HTTPS mode with axum-server
        use axum_server::tls_rustls::RustlsConfig;

        let rustls_config = RustlsConfig::from_pem_file(&tls_cfg.cert_path, &tls_cfg.key_path)
            .await
            .expect("Failed to load TLS certificates for HTTPS");

        info!("HTTPS server listening on {} (TLS enabled)", http_addr);

        axum_server::bind_rustls(http_addr, rustls_config)
            .serve(app.into_make_service_with_connect_info::<std::net::SocketAddr>())
            .await?;
    } else {
        // Plain HTTP mode
        // In production, refuse to start without TLS
        if is_production {
            anyhow::bail!(
                "TLS is required in production. Provide --tls-cert and --tls-key, \
                 or set CYXCLOUD_ENV=development for testing without TLS."
            );
        }

        let http_listener = tokio::net::TcpListener::bind(http_addr).await?;
        info!("HTTP server listening on {} (TLS disabled)", http_addr);
        warn!("Running without TLS - use --tls-cert and --tls-key for production");

        // The peer address feeds the per-client limits (client_ip.rs)
        axum::serve(
            http_listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    }

    info!("Gateway shutdown complete");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("Failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            info!("Received Ctrl+C, shutting down");
        },
        _ = terminate => {
            info!("Received terminate signal, shutting down");
        },
    }
}

/// `postgres://user:secret@host/db` -> `postgres://user:***@host/db`, for logs.
fn redact_url_password(url: &str) -> String {
    match (url.find("://"), url.rfind('@')) {
        (Some(scheme), Some(at)) if at > scheme => {
            let credentials = &url[scheme + 3..at];
            match credentials.find(':') {
                Some(colon) => format!(
                    "{}{}:***{}",
                    &url[..scheme + 3],
                    &credentials[..colon],
                    &url[at..]
                ),
                None => url.to_string(),
            }
        }
        _ => url.to_string(),
    }
}

#[cfg(test)]
mod redact_tests {
    use super::redact_url_password;

    #[test]
    fn hides_only_the_password() {
        assert_eq!(
            redact_url_password("postgres://cyxcloud:s3cret@localhost:5433/cyxcloud"),
            "postgres://cyxcloud:***@localhost:5433/cyxcloud"
        );
        assert_eq!(
            redact_url_password("redis://localhost:6380"),
            "redis://localhost:6380"
        );
        assert_eq!(
            redact_url_password("postgres://user@host/db"),
            "postgres://user@host/db"
        );
    }
}

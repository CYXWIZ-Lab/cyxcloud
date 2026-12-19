//! CyxCloud Storage Node Daemon
//!
//! Runs a storage node that:
//! - Stores chunk data locally using RocksDB
//! - Serves chunk requests via gRPC
//! - Reports health metrics via Prometheus endpoint

use clap::Parser;
use cyxcloud_node::{
    init_metrics, HealthChecker, HealthState, HeartbeatService, MachineService, MetricsServer,
    NodeConfig, NodeMetrics,
};
use cyxcloud_storage::RocksDbBackend;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{error, info, warn};

#[derive(Parser)]
#[command(name = "cyxcloud-node")]
#[command(about = "CyxCloud storage node daemon")]
#[command(version)]
struct Cli {
    /// Configuration file path
    #[arg(short, long, default_value = "config.toml")]
    config: PathBuf,

    /// Storage directory (overrides config file)
    #[arg(short, long)]
    data_dir: Option<PathBuf>,

    /// gRPC listen port (overrides config file)
    #[arg(short, long)]
    port: Option<u16>,

    /// Metrics HTTP port (overrides config file)
    #[arg(short, long)]
    metrics_port: Option<u16>,

    /// Enable verbose logging
    #[arg(short, long)]
    verbose: bool,

    /// Logout and clear saved credentials
    #[arg(long)]
    logout: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Install rustls crypto provider (required for rustls 0.23+)
    // This must be done before any TLS operations
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");

    // Parse CLI arguments
    let cli = Cli::parse();

    // Handle logout command
    if cli.logout {
        let creds_path = cyxcloud_node::config::node_credentials_path();
        if creds_path.exists() {
            std::fs::remove_file(&creds_path)?;
            println!(
                "Logged out successfully. Credentials removed from {:?}",
                creds_path
            );
        } else {
            println!("No saved credentials found.");
        }
        return Ok(());
    }

    // Initialize tracing
    if cli.verbose {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .init();
    }

    info!("CyxCloud Storage Node starting...");

    // Load configuration
    // Priority: CLI args > node config.toml > shared config (~/.cyxcloud/config.toml) > defaults
    let mut config = NodeConfig::load_or_default(&cli.config)
        .with_shared_config() // Apply shared config from ~/.cyxcloud/config.toml
        .with_overrides(cli.data_dir, cli.port)
        .with_env_overrides();

    // Check if storage capacity is configured
    if config.storage.max_capacity_gb == 0 {
        // Check if running in interactive mode (TTY)
        if atty::is(atty::Stream::Stdin) {
            use cyxcloud_node::symbols;
            use std::io::{self, Write};

            println!();
            println!("{}", symbols::BOX_TOP);
            println!(
                "{}  Storage Capacity Not Configured                        {}",
                symbols::BOX_SIDE,
                symbols::BOX_SIDE
            );
            println!("{}", symbols::BOX_BOTTOM);
            println!();
            println!("Your storage capacity (max_capacity_gb) is not set in config.toml.");
            println!("This determines how much disk space you're offering to the network.");
            println!();
            println!("Please enter the storage capacity you want to allocate:");
            println!();

            loop {
                print!("Storage capacity in GB (e.g., 100): ");
                io::stdout().flush()?;

                let mut input = String::new();
                io::stdin().read_line(&mut input)?;
                let input = input.trim();

                match input.parse::<u64>() {
                    Ok(gb) if gb >= 1 => {
                        config.storage.max_capacity_gb = gb;
                        println!();
                        println!("{} Storage capacity set to {} GB", symbols::CHECK, gb);

                        // Calculate reserved and available
                        let reserved_gb = 2;
                        let available_gb = gb.saturating_sub(reserved_gb);
                        println!("  System reserved: {} GB", reserved_gb);
                        println!("  Available for storage: {} GB", available_gb);
                        println!();

                        // Suggest saving to config
                        println!("TIP: Add this to your config.toml to skip this prompt:");
                        println!();
                        println!("  [storage]");
                        println!("  max_capacity_gb = {}", gb);
                        println!();
                        break;
                    }
                    Ok(_) => {
                        println!("{} Please enter at least 1 GB", symbols::CROSS);
                    }
                    Err(_) => {
                        println!(
                            "{} Invalid input. Please enter a number (e.g., 100)",
                            symbols::CROSS
                        );
                    }
                }
            }
        } else {
            // Non-interactive mode, warn but continue with 0 (unlimited)
            warn!("Storage capacity not configured (max_capacity_gb = 0)");
            warn!("Set max_capacity_gb in config.toml or run interactively to configure");
        }
    }

    info!(
        node_id = %config.node.id,
        node_name = %config.node.name,
        grpc_port = config.network.grpc_port,
        data_dir = ?config.storage.data_dir,
        max_capacity_gb = config.storage.max_capacity_gb,
        "Configuration loaded"
    );

    // Validate configuration
    if let Err(e) = config.validate() {
        error!(error = %e, "Configuration validation failed");
        return Err(e.into());
    }
    for url in [&config.central.address, &config.cyxwiz_api.base_url] {
        let plain_to_another_machine = !url.starts_with("https://")
            && cyxcloud_core::plain_http::url_host(url)
                .is_some_and(|host| !cyxcloud_core::plain_http::is_loopback(&host));
        if plain_to_another_machine {
            warn!(url = %url, "Plain http:// to another machine: unencrypted, for a private network only");
        }
    }

    // Initialize Prometheus metrics
    init_metrics();

    // Initialize storage backend
    info!("Initializing storage backend...");
    let storage_config = config.storage.to_storage_config();
    let storage = match RocksDbBackend::open(storage_config) {
        Ok(backend) => Arc::new(backend),
        Err(e) => {
            error!(error = %e, "Failed to initialize storage backend");
            return Err(anyhow::anyhow!("Storage initialization failed: {}", e));
        }
    };
    info!("Storage backend initialized");

    // Create shared state
    let health_state = Arc::new(RwLock::new(HealthState::default()));
    {
        use cyxcloud_storage::backend::StorageBackendSync;
        let stats = storage.stats().unwrap_or_default();
        let (disk_free, disk_total) =
            cyxcloud_node::status::disk_space_for(&config.storage.data_dir);
        let mut state = health_state.write().await;
        state.report = cyxcloud_node::status::NodeStatusReport {
            version: env!("CARGO_PKG_VERSION").to_string(),
            node_id: config.node.id.clone(),
            name: config.node.name.clone(),
            listen_addr: format!(
                "{}:{}",
                config
                    .network
                    .public_address
                    .clone()
                    .unwrap_or_else(|| config.network.bind_address.clone()),
                config.network.grpc_port
            ),
            started_unix: chrono::Utc::now().timestamp(),
            machine: cyxcloud_node::status::detect_machine(),
            storage: cyxcloud_node::status::StorageFacts {
                data_dir: config.storage.data_dir.display().to_string(),
                offered_bytes: stats.bytes_capacity,
                used_bytes: stats.bytes_used,
                chunks: stats.chunk_count,
                disk_free_bytes: disk_free,
                disk_total_bytes: disk_total,
            },
            server: cyxcloud_node::status::ServerFacts {
                address: config.central.address.clone(),
                ..Default::default()
            },
        };
    }
    let node_metrics = NodeMetrics::new(&config.node.id);

    // Start metrics HTTP server
    let metrics_port = cli.metrics_port.unwrap_or(config.metrics.port);
    if config.metrics.enabled {
        let metrics_server = MetricsServer::new(metrics_port)
            .map_err(|e| anyhow::anyhow!("Failed to create metrics server: {}", e))?;
        let health_path = config.metrics.health_path.clone();
        let metrics_path = config.metrics.metrics_path.clone();
        let health_state_clone = health_state.clone();

        tokio::spawn(async move {
            if let Err(e) = metrics_server
                .start(health_path, metrics_path, health_state_clone)
                .await
            {
                error!(error = %e, "Metrics server failed");
            }
        });

        info!(port = metrics_port, "Metrics server started");
    }

    // Start health checker
    let health_checker = HealthChecker::new(
        config.node.id.clone(),
        storage.clone(),
        node_metrics.clone(),
        health_state.clone(),
        &config.central,
    );

    tokio::spawn(async move {
        health_checker.run().await;
    });
    info!("Health checker started");

    // Deleted shards leave their bytes in the store's files until a purge
    tokio::spawn(cyxcloud_node::purge::run(
        storage.clone(),
        cyxcloud_node::purge::PURGE_INTERVAL,
    ));

    // ========================================
    // Sign-in:
    // - CyxWiz API: the account sign-in registers the machine once; the
    //   machine's api_key carries its heartbeats from then on.
    // - Gateway: the node key signs RegisterNode; the gateway's node token
    //   carries Heartbeat and ReportMetrics. No account sign-in is involved.
    // ========================================

    // Create machine service for CyxWiz API authentication
    let machine_service = Arc::new(
        MachineService::new(config.clone(), node_metrics.clone())
            .map_err(|e| anyhow::anyhow!("Failed to create machine service: {}", e))?,
    );

    // Login to CyxWiz API first (blocks until successful login)
    let already_registered = if config.cyxwiz_api.register {
        info!(api_url = %config.cyxwiz_api.base_url, "Authenticating with CyxWiz API...");
        match machine_service.ensure_logged_in().await {
            Ok(registered) => {
                info!("CyxWiz API authentication successful");
                registered
            }
            Err(e) => {
                error!(error = %e, "Failed to authenticate with CyxWiz API");
                return Err(anyhow::anyhow!("Authentication failed: {}", e));
            }
        }
    } else {
        info!("CyxWiz API registration disabled");
        false
    };

    // Create heartbeat service for Gateway registration
    let heartbeat_service = Arc::new(
        HeartbeatService::new(config.clone(), node_metrics.clone(), storage.clone())
            .map_err(|e| anyhow::anyhow!("Node identity: {}", e))?
            .with_health_state(health_state.clone()),
    );

    // Set wallet address for Gateway registration (from CyxWiz login)
    if let Some(wallet) = machine_service.get_credentials_wallet().await {
        heartbeat_service.set_credentials_wallet(wallet).await;
    }

    // Start Gateway heartbeat service
    if config.central.register {
        let heartbeat_clone = heartbeat_service.clone();
        tokio::spawn(async move {
            heartbeat_clone.run().await;
        });
        info!(
            central_addr = %config.central.address,
            "Gateway heartbeat service started"
        );
    }

    // Start CyxWiz API machine service (for heartbeats to CyxWiz API)
    if config.cyxwiz_api.register {
        let machine_service_clone = machine_service.clone();
        tokio::spawn(async move {
            machine_service_clone.run(already_registered).await;
        });
        info!(
            api_url = %config.cyxwiz_api.base_url,
            "CyxWiz API machine service started"
        );
    }

    // Start gRPC server for chunk operations
    let grpc_addr = config.network.grpc_addr();
    info!(addr = %grpc_addr, "Starting gRPC server...");

    let access_secret = cyxcloud_core::load_or_generate_access_secret(
        &cyxcloud_node::config::node_access_secret_path(),
    )
    .map_err(|e| anyhow::anyhow!("Node access secret: {}", e))?;
    let grpc_server = start_grpc_server(
        grpc_addr,
        storage.clone(),
        config.node.id.clone(),
        access_secret,
    );

    // Print startup summary
    info!("========================================");
    info!("  CyxCloud Storage Node Running");
    info!("========================================");
    info!("  Node ID:     {}", config.node.id);
    info!("  Node Name:   {}", config.node.name);
    info!("  gRPC:        {}", grpc_addr);
    if config.metrics.enabled {
        info!(
            "  Metrics:     http://{}:{}{}",
            config.network.bind_address, metrics_port, config.metrics.metrics_path
        );
        info!(
            "  Health:      http://{}:{}{}",
            config.network.bind_address, metrics_port, config.metrics.health_path
        );
    }
    if let Some(ref region) = config.node.region {
        info!("  Region:      {}", region);
    }
    if let Some(ref wallet) = config.node.wallet_address {
        info!("  Wallet:      {}...", &wallet[..wallet.len().min(16)]);
    }
    if config.cyxwiz_api.register {
        info!("  CyxWiz API:  {}", config.cyxwiz_api.base_url);
        if let Some(ref owner_id) = config.cyxwiz_api.owner_id {
            info!("  Owner ID:    {}...", &owner_id[..owner_id.len().min(16)]);
        }
    }
    info!("========================================");
    info!("Press Ctrl+C to shut down");

    // Wait for shutdown signal
    tokio::select! {
        result = grpc_server => {
            if let Err(e) = result {
                error!(error = %e, "gRPC server error");
            }
        }
        _ = tokio::signal::ctrl_c() => {
            info!("Received shutdown signal");
        }
    }

    // Graceful shutdown
    info!("Shutting down...");

    // Give services time to finish
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    info!("CyxCloud node stopped");
    Ok(())
}

/// Start the gRPC server for chunk operations
async fn start_grpc_server(
    addr: std::net::SocketAddr,
    storage: Arc<RocksDbBackend>,
    node_id: String,
    access_secret: String,
) -> anyhow::Result<()> {
    use cyxcloud_network::grpc_server::ChunkServiceImpl;
    use cyxcloud_protocol::ChunkServiceServer;
    use tonic::transport::Server;

    // Only the gateway this node registered with knows the secret (TOFIX176 P2)
    let chunk_service = ChunkServiceImpl::new(storage, node_id).with_access_secret(access_secret);

    Server::builder()
        .add_service(ChunkServiceServer::new(chunk_service))
        .serve(addr)
        .await?;

    Ok(())
}

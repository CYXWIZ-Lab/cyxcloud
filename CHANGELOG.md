# Changelog

All notable changes to CyxCloud will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Removed

CyxCloud has no token, staking, wallets or on-chain payments. Everything left of
the blockchain is gone:

- **Gateway**: the payment daemon (per-epoch node uptime, slashing records,
  dry-run reward shares) and its settings `PAYMENT_ACCUMULATE_INTERVAL_SECS`
  and `EXTENDED_DOWNTIME_THRESHOLD_SECS`; wallet sign-in
  (`GET /api/v1/auth/challenge`, `POST /api/v1/auth/wallet`) with
  `REQUIRE_WALLET_VERIFICATION`; gateway refresh tokens and
  `POST /api/v1/auth/refresh` (only wallet sign-in issued them); the `wallet`
  JWT claim and the `wallet` field of `GET /api/v1/auth/me`. Users sign in
  with their CyxWiz account; `POST /api/v1/auth/logout` revokes the token it
  is called with and ignores a body.
- **Storage node**: the `[node] wallet_address` setting, the wallet taken from
  the CyxWiz profile and saved with the node's credentials, and the wallet
  balance call.
- **Protocol**: `NodeInfo.wallet_address` (field 3 is reserved).
- **Metadata**: wallet and payment models and queries. Migration
  `013_drop_wallets_and_payments.sql` drops `node_epoch_uptime`,
  `node_slashing_events`, `payment_epochs`, the `node_uptime_summary` view and
  the `wallet_address` columns of `nodes` and `users`.
- **CLI**: the wallet line of `cyxcloud whoami`.
- **Docs**: token, staking, rewards, plans priced in tokens and Solana setup.

## [0.2.0] - 2025-12-31

### Added

#### Mutual TLS (mTLS) Support
Complete end-to-end TLS encryption for all CyxCloud components:

- **Gateway HTTPS/gRPC TLS**
  - HTTPS server with TLS 1.3 support (port 8443 in Docker)
  - gRPC server with TLS for node registration and data services
  - Optional client certificate verification for mTLS
  - Uses `TLS13_AES_256_GCM_SHA384` cipher suite

- **Storage Node TLS Client**
  - TLS client connections to gateway (https://)
  - Client certificate authentication (mTLS)
  - Configurable via environment variables or config file

- **CLI TLS Support**
  - HTTPS connections with custom CA certificate
  - Client certificate authentication for secure operations
  - `--ca-cert`, `--client-cert`, `--client-key` CLI options

- **Shared TLS Module** (`cyxcloud-core/src/tls.rs`)
  - `TlsServerConfig` - Server TLS configuration
  - `TlsClientConfig` - Client TLS configuration
  - `create_tonic_server_tls()` - gRPC server TLS setup
  - `create_tonic_client_tls()` - gRPC client TLS setup

- **Certificate Generation Script** (`scripts/generate-dev-certs.sh`)
  - Generates self-signed CA and certificates for development
  - Creates gateway, node, and CLI certificates
  - Outputs to `certs/` directory

- **Docker TLS Overlay** (`docker-compose.tls.yml`)
  - TLS configuration overlay for Docker Compose
  - Mounts certificates into containers
  - Configures TLS environment variables

### Changed

- Updated `rustls` to 0.23 with explicit `ring` crypto provider
- Gateway and node now require crypto provider initialization at startup
- Node registration uses HTTPS (`https://gateway:50052`) when TLS enabled

### Fixed

- Fixed rustls 0.23+ panic: "Could not automatically determine CryptoProvider"
  - Added explicit `rustls::crypto::ring::default_provider().install_default()` call

### Environment Variables

| Variable | Component | Description |
|----------|-----------|-------------|
| `TLS_CERT` | Gateway | Server certificate path |
| `TLS_KEY` | Gateway | Server private key path |
| `TLS_CA_CERT` | All | CA certificate for verification |
| `TLS_CLIENT_CERT` | Node, CLI | Client certificate for mTLS |
| `TLS_CLIENT_KEY` | Node, CLI | Client private key |
| `TLS_ENABLED` | Node | Enable TLS connections |
| `TLS_REQUIRE_CLIENT_CERT` | Gateway | Require client certificates |

### Docker Usage

```bash
# Generate development certificates
./scripts/generate-dev-certs.sh

# Start with TLS enabled
docker compose -f docker-compose.yml -f docker-compose.tls.yml up -d

# Test HTTPS gateway
curl -k https://localhost:8443/health
```

---

## [0.1.0] - 2025-12-29

### Added

- Initial release of CyxCloud distributed storage system
- Gateway with S3-compatible REST API
- Storage nodes with erasure coding (Reed-Solomon)
- gRPC-based node registration and heartbeat
- PostgreSQL metadata storage
- Redis caching layer
- Rebalancer daemon for chunk distribution
- Payment daemon for node compensation
- Node lifecycle monitor
- Docker Compose deployment
- CLI tool for file operations
- JWT authentication
- Wallet-based node identity

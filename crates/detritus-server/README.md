# detritus-server

[![Crates.io](https://img.shields.io/crates/v/detritus-server.svg)](https://crates.io/crates/detritus-server)
[![Documentation](https://docs.rs/detritus-server/badge.svg)](https://docs.rs/detritus-server)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](https://github.com/caniko/rs-detritus/blob/trunk/LICENSE)

`detritus-server` ships the `detritusd` receiver and a small library for
embedding it in tests, local tools, or custom orchestration. It accepts
OTLP/gRPC log exports and HTTP/2 multipart crash uploads.

## Quick start

Install and run the receiver binary:

```sh
cargo install detritus-server
detritusd --bind 127.0.0.1:4317 --data-dir ./detritus-data --tokens-config ./tokens.toml
```

Embed the server when a test or harness needs its own listener:

```rust,no_run
use detritus_server::{
    RateLimitConfig, RetentionConfig, ServerConfig, TestToken, TokenStore, serve_with_shutdown,
};
use tokio::net::TcpListener;

# async fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
let listener = TcpListener::bind("127.0.0.1:0").await?;
let bind = listener.local_addr()?;
let config = ServerConfig {
    bind,
    data_dir: std::env::temp_dir().join("detritus"),
    max_dump_bytes: 100 * 1024 * 1024,
    token_store: TokenStore::for_tests(Vec::<TestToken>::new()),
    rate_limit: RateLimitConfig::default(),
    retention: RetentionConfig::default(),
};

serve_with_shutdown(listener, config, async {}).await?;
# Ok(())
# }
```

In production, use `load_security_config` instead of a test token store.

## Examples

[`embed_server`](examples/embed_server.rs) starts a receiver on a kernel-assigned local port and shuts it down:

```sh
cargo run --example embed_server -p detritus-server
```

## Feature flags

There are no optional Cargo features. The package includes the library and
`detritusd`. The 0.2.0 receiver includes compression, decompression, HTTP/2,
Prometheus metrics, authentication, rate limiting, and a retention janitor.

## Authentication

Ingestion requests require a bearer token except at `/healthz` and `/metrics`.
`load_security_config` reads TOML entries with Argon2 encoded hashes, project
names, and canonical source prefixes. Each token scopes writes to its matching
project and canonical source prefix.

## Storage

The server writes append-only daily NDJSON files under the configured data
directory. It stores dumps and attachments by SHA-256 hash so duplicate
uploads can share blobs. Source-indexed JSON crash metadata points to those
blobs. See the storage layout documentation for exact paths.

## Operations

`detritusd` exposes `/healthz` for liveness and `/metrics` for OpenMetrics text.
The janitor follows `RetentionConfig` when deleting old logs, expired crash
indexes, and unreferenced blobs. See `docs/src/deployment/operations.md` for
deployment, token-file format, and runtime behavior.

## Compatibility

- Detritus protocol version: `PROTOCOL_VERSION == 1`.
- Client compatibility: `detritus-client` 0.1 and 0.2; gzip/zstd log compression
  is available with the 0.2 client.
- Existing Argon2 0.5 token hashes and persisted data remain supported.
- MSRV: Rust 1.88.
- Edition: Rust 2024.
- Binary: `detritusd`.

## Related crates

- [detritus-client](https://crates.io/crates/detritus-client) - client SDK for tracing and crash capture.
- [detritus-protocol](https://crates.io/crates/detritus-protocol) - shared wire types and OTLP log facade.
- [detritus-server](https://crates.io/crates/detritus-server) - this receiver binary and embeddable server.

## Documentation

- [API docs](https://docs.rs/detritus-server)
- [Workspace](https://github.com/caniko/rs-detritus)
- [Documentation book](https://detritus.tartanoglu.com/docs/)
- [Architecture](https://github.com/caniko/rs-detritus/blob/trunk/docs/src/concepts/architecture.md)
- [Operations](https://github.com/caniko/rs-detritus/blob/trunk/docs/src/deployment/operations.md)
- [Storage layout](https://github.com/caniko/rs-detritus/blob/trunk/docs/src/concepts/storage.md)

## License

Licensed under the [Apache License, Version 2.0](https://github.com/caniko/rs-detritus/blob/trunk/LICENSE).

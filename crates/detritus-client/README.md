# detritus-client

[![Crates.io](https://img.shields.io/crates/v/detritus-client.svg)](https://crates.io/crates/detritus-client)
[![Documentation](https://docs.rs/detritus-client/badge.svg)](https://docs.rs/detritus-client)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](https://github.com/caniko/rs-detritus/blob/trunk/LICENSE)

`detritus-client` sends tracing events and panic artifacts to a Detritus receiver.
The Rust SDK pairs a `tracing-subscriber` layer for OTLP export with a
process-wide panic hook and an offline shipper for uploads on a later launch.
Its small API keeps applications independent of receiver internals.

## Quick start

Use a Tokio runtime and a Detritus 0.2 receiver for zstd-compressed logs:

```rust,no_run
use std::{path::PathBuf, time::Duration};
use detritus::{CompressionEncoding, Layer, SourceId};
use secrecy::SecretString;
use tracing_subscriber::{Registry, layer::SubscriberExt};
use url::Url;
use uuid::Uuid;

let source = SourceId {
    project: "detritus".to_owned(),
    platform: "linux".to_owned(),
    version: "0.1.0".to_owned(),
    install_id: Uuid::nil(),
};

let layer = Layer::builder()
    .endpoint(Url::parse("http://127.0.0.1:4317").unwrap())
    .compression(CompressionEncoding::Zstd)
    .token(SecretString::from("secret-token"))
    .source(source)
    .queue_dir(PathBuf::from("observability-spool/logs"))
    .flush_interval(Duration::from_secs(5))
    .build()
    .unwrap();

let subscriber = Registry::default().with(layer);
tracing::subscriber::set_global_default(subscriber).unwrap();
```

For panic artifacts, install crash capture separately:

```rust,no_run
use detritus::{BuildInfo, PanicHookConfig, PanicKind, SourceId, install_panic_hook};
use secrecy::SecretString;
use serde_json::json;
use url::Url;
use uuid::Uuid;

let source = SourceId {
    project: "detritus".to_owned(),
    platform: "linux".to_owned(),
    version: "0.1.0".to_owned(),
    install_id: Uuid::nil(),
};

install_panic_hook(PanicHookConfig {
    endpoint: Url::parse("http://127.0.0.1:4317").unwrap(),
    token: SecretString::from("secret-token"),
    source,
    spool_dir: "observability-spool/crashes".into(),
    kind: PanicKind::PanicTarball,
    build: BuildInfo {
        git_sha: "unknown".to_owned(),
        profile: "release".to_owned(),
        target_triple: "x86_64-unknown-linux-gnu".to_owned(),
    },
    context: json!({}),
    context_files: Vec::new(),
    sent_retention_days: 90,
}).unwrap();
```

## Examples

[`install_layer`](examples/install_layer.rs) installs the tracing layer and emits events:

```sh
cargo run --example install_layer -p detritus-client
```

## Feature flags

| Feature    | Default | Effect                                                                             |
| ---------- | ------- | ---------------------------------------------------------------------------------- |
| `minidump` | yes     | Enables native minidump support on non-Android targets through `minidumper-child`. |

Without default features, the tracing layer, panic tarball capture, and offline
shipper still work. Android does not use native minidumps; use `PanicKind::PanicTarball`.

## Offline spooling

The tracing layer queues failed OTLP batches in the configured directory.
The panic hook writes crash entries to `pending/` and never performs network I/O
while handling a panic. Call `ship_pending_crashes` at startup to upload them
and move successes to `sent/`. A filesystem lock per spool directory prevents
concurrent scans by two processes.

## Transport options

The log exporter reuses its HTTP/2 connection for batches and offline replay.
HTTPS uses system trust roots. For a private CA or mutual TLS, use
`LayerBuilder::tls_config` with `ClientTlsConfig`, `Certificate`, and `Identity`
(re-exported by `detritus`).

Log export requests are uncompressed by default. On the layer builder, opt in with
`.compression(CompressionEncoding::Gzip)` or `.compression(CompressionEncoding::Zstd)`.
Upgraded receivers accept both algorithms and negotiate compressed responses.

`CrashShipper::new(token)` sets connect/read/total timeouts of 10/30/60 seconds.
`ship_pending` and `ship_using_stored_config` reuse its connection pool across
scans. For custom timeouts, TLS, or proxy settings, pass a Reqwest client to
`CrashShipper::with_client`.
See [Offline Shipping](https://detritus.tartanoglu.com/docs/guides/offline-shipping.html)
for examples.

Native minidump reporters re-execute the application with its original
arguments, preserving command-line configuration.

## Compatibility

- Detritus protocol version: `PROTOCOL_VERSION == 1`.
- Receiver compatibility: `detritus-server` 0.1 and 0.2 with default uncompressed logs;
  opt-in log compression requires a 0.2 receiver.
- Public OTLP types use Tonic/Prost 0.14; custom HTTP clients use Reqwest 0.13.
- MSRV: Rust 1.88.
- Edition: Rust 2024.

## Related crates

- [detritus-client](https://crates.io/crates/detritus-client) - this client SDK.
- [detritus-protocol](https://crates.io/crates/detritus-protocol) - shared wire types and OTLP log facade.
- [detritus-server](https://crates.io/crates/detritus-server) - receiver binary and embeddable server.

## Documentation

- [API docs](https://docs.rs/detritus-client)
- [Workspace](https://github.com/caniko/rs-detritus)
- [Documentation book](https://detritus.tartanoglu.com/docs/)
- [Architecture](https://github.com/caniko/rs-detritus/blob/trunk/docs/src/concepts/architecture.md)
- [Operations](https://github.com/caniko/rs-detritus/blob/trunk/docs/src/deployment/operations.md)

## License

Licensed under the [Apache License, Version 2.0](https://github.com/caniko/rs-detritus/blob/trunk/LICENSE).

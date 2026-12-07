# detritus

<!-- simit:badges:start -->

[![CI](https://img.shields.io/badge/CI-managed+extra-2088ff)](.github/workflows/ci.yaml) [![Nix](https://img.shields.io/badge/Nix-drift-5277c3)](flake.nix) [![docs](https://img.shields.io/badge/docs-enabled-6f42c1)](docs) [![crates.io](https://img.shields.io/badge/crates.io-publishable-f46623)](https://crates.io/crates/detritus-client)

<!-- simit:badges:end -->

detritus is a lightweight crash and log receiver for small Rust projects.

The v1 endpoints:

- `/opentelemetry.proto.collector.logs.v1.LogsService/Export`: OTLP/gRPC log export.
- `/v1/crashes`: HTTP/2 multipart upload with JSON metadata and a binary crash artifact.
- `POST /v1/admin/purge-source` deletes one installation's data with a
  [scoped, purge-enabled bearer token](docs/src/deployment/operations.md#purging-a-source).

## Crates

- [`detritus-protocol`](crates/detritus-protocol) - shared wire types, crash schema, and curated OTLP log bindings.
- [`detritus-client`](crates/detritus-client) - tracing layer, panic hook, and offline crash shipper for Rust applications.
- [`detritus-server`](crates/detritus-server) - `detritusd` receiver binary and embeddable server entry points.

## Install

Releases can ship prebuilt `detritusd` archives alongside crates.io packages:
static musl for x86_64/aarch64 Linux and native for Apple Silicon macOS. Use
`cargo binstall` to skip compilation when the matching release has a prebuilt
archive:

```sh
cargo binstall detritus-server   # prebuilt archive from the matching release
cargo install detritus-server    # build from crates.io
```

## Documentation

- [Documentation book](https://detritus.tartanoglu.com/docs/)
- [Architecture](docs/src/concepts/architecture.md)
- [Operations](docs/src/deployment/operations.md)
- [Storage layout](docs/src/concepts/storage.md)

## CI

- [CI status](https://github.com/caniko/rs-detritus/actions/workflows/ci.yaml)
- Every branch push and PR triggers the `CI` workflow; its path classifier runs
  aggregate checks when code, Cargo/Nix files, or `README.md` change (changes
  limited to other root Markdown files can skip the aggregate `CI` jobs). Full
  `CI` runs check formatting, Nix flake checks, all-feature and
  no-default-feature tests/Clippy, warning-free docs, Rust 1.88 compatibility,
  dependency policy, and enforce per-crate coverage through `gate-coverage`.
  The separate [coverage workflow](.github/workflows/coverage.yaml) repeats the
  per-crate coverage gate independently of the path classifier, tests isolated
  features, and uploads HTML/JSON reports.
- Signed `X.Y.Z` tags publish to crates.io in dependency order using the
  `CRATES_IO_API_TOKEN` secret in the `simit-crates-io` GitHub Actions
  environment (restricted to the protected `trunk` branch). CI verifies and dry-runs each
  archive before upload.
- Release procedure: [RELEASING.md](RELEASING.md)

## Testing and coverage

Run all tests, including doctests:

```sh
nix develop -c cargo test --workspace --all-features --locked -j 4
```

The [coverage workflow](.github/workflows/coverage.yaml) requires **90% line coverage**
or more per crate. Run the same gate locally:

```sh
nix develop -c bash scripts/coverage.sh
```

Reports: `target/coverage/<crate>.json` (JSON) and
`target/coverage/<crate>/html/index.html` (HTML). Coverage includes handwritten
production code (`detritusd` too), not generated protobuf bindings, build
scripts, examples, or tests. Mark inline unit-test functions with
`#[cfg_attr(coverage_nightly, coverage(off))]` and put new test modules in
`src/<module>/tests.rs` or `tests/` to keep them out of coverage. The script
starts with a clean coverage build to avoid stale instrumentation.

Tests cover offline replay and upload failures, panic artifacts, native Linux
minidumps in subprocesses, authentication against legacy Argon2 hashes, malformed
multipart requests, schema validation, concurrent deduplication, rate limits,
retention, and server startup/shutdown. CI checks isolated features:

```sh
nix develop -c cargo test -p detritus-client --no-default-features --locked -j 4
nix develop -c cargo test -p detritus-protocol --no-default-features --locked -j 4
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).

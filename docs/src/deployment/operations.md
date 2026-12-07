# Operations Overview

## Token Configuration

Start `detritusd` with a token file:

```sh
detritusd --tokens-config /etc/detritus/tokens.toml
```

Store Argon2 PHC hashes in the token file. Distribute bearer tokens out of
band; never store the literal tokens in the config.

Generate a hash from one line on stdin:

```sh
detritusd hash-token < /run/secrets/receiver-token
```

The command needs no server config. It strips the line ending but keeps token
spaces, rejects empty input, and prints a randomly salted Argon2id PHC string,
not the secret. Hashes from older Argon2 versions still authenticate.

```toml
[[token]]
id = "my-app-prod"
secret = "$argon2id$v=19$m=19456,t=2,p=1$..."
project = "my-app"
source_prefix = "my-app/"

[[token]]
id = "my-app-purge"
secret = "$argon2id$v=19$m=19456,t=2,p=1$..."
project = "my-app"
source_prefix = "my-app/"
can_purge = true

[[token]]
id = "rs-modde-prod"
secret = "$argon2id$v=19$m=19456,t=2,p=1$..."
project = "rs-modde"
source_prefix = "rs-modde/"

[rate_limit]
logs_per_minute = 1000
logs_burst = 200
crashes_per_minute = 30
crashes_burst = 5
```

Every request except `/healthz` and `/metrics` requires `Authorization: Bearer <token>`.

## Request correlation and shutdown

Every HTTP and gRPC response includes `x-request-id`: the supplied ID or a new
UUID. The server attaches it to the request's tracing span and marks
authorization headers sensitive before tracing the request.

Ctrl-C and Unix SIGTERM trigger graceful shutdown: the server stops the
retention worker and drains log writers before exiting.
`detritusd --version` prints the installed crate version.

## Request Limits

Default limits are per `(token, source-id)`:

```text
logs:    1000 batches/minute, burst 200
crashes:   30 dumps/minute, burst 5
```

An empty bucket yields gRPC `ResourceExhausted` for logs or HTTP `429` for crashes.

## Retention

Defaults:

```text
logs TTL:    14 days
crashes TTL: 90 days
janitor:      1 hour interval
```

Relevant CLI flags:

```sh
detritusd \
  --logs-ttl-days 14 \
  --crashes-ttl-days 90 \
  --janitor-interval-secs 3600
```

The janitor deletes expired log files and expired crash source indexes, then
content-addressed blobs no surviving index references. If a surviving crash index is corrupt,
the janitor logs an error with its path and still removes expired logs and
indexes. It skips blob deletion that cycle because the index may reference live blobs.
Blob cleanup resumes once the index is repaired, removed, or expires.

## Purging a source

Enable deletion with `can_purge = true` on a dedicated `[[token]]` entry
(default: `false`). The token's `project` and `source_prefix` still limit its scope.

Block `/v1/admin/*` at public ingress (including Caddy). Expose purge only
through a private operator path.

Send `POST /v1/admin/purge-source` with a dedicated purge-enabled token scoped to
that project (`Authorization: Bearer <token>`, e.g. `my-app-purge` above),
`Content-Type: application/json`, and a body such as:

```json
{ "project": "my-app", "install_id": "11111111-1111-1111-1111-111111111111" }
```

Before deleting files, the server closes the source's log writer and checks
crash references. An unreadable or unparseable index needed for that check
returns `500` without deleting the source's files. Repair or remove the index
before retrying. Logs-only purges skip other sources' indexes. The server
deletes only dumps and attachments that the target source references and no
surviving index references. Success returns `200 OK` with `logs_deleted`,
`indexes_deleted`, `blobs_deleted`, and `bytes_freed`, all zero for unknown or
already deleted sources. The periodic janitor can clean up orphans after an
interrupted purge.

A missing or invalid bearer returns `401`. Without purge permission, the
server returns `403` before parsing the body. With permission, an invalid
body or path component returns `400`, an out-of-scope source `403`, and a storage
failure `500`. Ingest rate limits don't apply. Purging doesn't block future
uploads for that source; stop them upstream if the source must stay deleted.

Each call emits a structured `purge_source` event at `detritus::audit`: token ID
(not the bearer), project, source ID, deletion counts, and `ok` or `error`.
Unavailable identifiers stay empty. `/metrics` exposes
`detritus_purge_total{project,result}` with the authenticated token's project,
or `unknown` for authentication failures.

## Health And Metrics

`/healthz` is unauthenticated and returns `204 No Content`.

Scrape `/metrics` over loopback without authentication. Its OpenMetrics-style
text lists counters and histograms for request status, ingest volume, dedup
hits, writer queue depth, janitor activity, and validation failures.

## Ingress Topologies

- [Caddy Reverse Proxy](./caddy-reverse-proxy.md): self-hosted ingress.
- [Cloudflare Ingress](./cloudflare-ingress.md): hosted edge, body-size limits, and TLS tradeoffs.

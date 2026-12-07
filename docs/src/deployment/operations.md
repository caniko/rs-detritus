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

[rate_limit]
logs_per_minute = 1000
logs_burst = 200
crashes_per_minute = 30
crashes_burst = 5
```

Every request except `/healthz` and `/metrics` requires `Authorization: Bearer <token>`.

## Storage requirements

Run only one `detritusd` instance per `--data-dir`. Startup requires a Unix
filesystem that supports directory `fsync` (both Linux filesystems and standard
macOS APFS volumes are supported). The server holds an exclusive advisory lock
on the data directory itself until shutdown finishes. Every checked storage
directory (`logs/`, `crashes/`, `crashes/by-hash/`, `crashes/by-source/`,
`purged-sources/`, `tmp/`, and existing project and source subdirectories) must
be a real non-symlink directory on the same filesystem as `--data-dir`; a
symlink or a mount on a different filesystem (such as mounting `logs/` on
another volume) fails startup. Both `project` and `source_id` path components must be lowercase
ASCII; UUID source IDs must be lowercase and hyphenated. Startup rejects
existing uppercase or non-ASCII project or non-UUID source directories under
`logs/` or `crashes/by-source/`; rename or remove them offline before upgrading
(legacy uppercase or unhyphenated UUID source directories are accepted so
purging the canonical lowercase UUID can delete them).

Renaming directories on disk does not rewrite producer configurations, token
scopes, `[[schema]]` registrations, or pending client crash spools. Before
upgrading an uppercase or non-ASCII project or non-UUID source, drain or
migrate affected client spools (clients treat `400 Bad Request` as a
scan-aborting error), update producer `project` / `source.install_id` values
together with token `project` / `source_prefix` scopes, update any
`[[schema]].project` entries (a mismatch fails startup with
`SchemaProjectMismatch`), and update any in-file JSON schema constraints on
those identifiers (stale constraints reject ingest).

To create `--data-dir` at startup, the server needs a readable, writable,
searchable parent directory that already exists. A pre-provisioned data
directory also works under a traverse-only parent.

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
content-addressed blobs no surviving index references. If a surviving crash
index is corrupt, the janitor logs an error with its path and still removes
expired logs and indexes. It skips blob deletion that cycle because the index
may reference live blobs. Blob cleanup resumes once the index is repaired,
removed, or expires. Corrupt crash indexes belonging to a purged source do not
expire; repair the index and retry the purge so blob cleanup can resume. If an
expired index is unlinked but syncing its directory fails, the janitor skips
blob deletion until the index directories can be synced.

## Purging a source

Enable deletion with `can_purge = true` on a dedicated `[[token]]` entry
(default: `false`). The token's `project` and `source_prefix` still limit its scope.

Block `/v1/admin/*` at public ingress (including Caddy). Expose purge only
through a private operator path.

Send `POST /v1/admin/purge-source` with the bearer secret associated with a
dedicated purge-enabled token ID scoped to that project (`Authorization: Bearer
<secret>` for the `my-app-purge` entry above; generate distinct bearer secrets
for ingestion and purge), `Content-Type: application/json`, and a body such as:

```json
{ "project": "my-app", "install_id": "11111111-1111-1111-1111-111111111111" }
```

The server permanently fences the exact `(project, install_id)` before draining
its log writer or deleting data. The fence survives restarts and retention
sweeps. Later log exports return gRPC `FailedPrecondition`; crash uploads that
have not yet been published when the fence is set return HTTP `410 Gone` with
`x-detritus-error: source_purged`, even if they started before the purge. Do
not roll back to a pre-fence `detritusd` release while purged producers or
spooled logs/crashes can still replay: older binaries ignore `purged-sources/`
markers and will re-ingest purged sources; stop affected producers and prevent
replay before any rollback.

Stop or reconfigure producers that use the fenced source. The server purge
does not clear the SDK's local log spool: the SDK saves rejected OTLP exports
locally and retries saved batches at startup.

To clear a mistaken fence, stop the server, remove its empty
`purged-sources/<sha256>/` directory, then restart. The digest is the lowercase
hexadecimal SHA-256 of `<project>\0<source-id>`, where `\0` is one NUL byte.
Removing the marker allows new writes; it does not restore deleted data.
Preserve empty directories when backing up and restoring the data directory.

Before deleting files, the server closes the source's log writer and checks
crash references. An unreadable or unparseable index needed for that check
returns `500` without deleting the source's files. If a storage failure occurs
mid-deletion (returning `500` after some files or blobs were already removed),
the fence stays in place and retention keeps any remaining crash indexes for
recovery; fix the storage error or repair the unreadable index and retry the
exact same `POST /v1/admin/purge-source` request. Logs-only purges skip other
sources' indexes. Dumps and attachments referenced only by the target source
are removed before its crash indexes. Purging a UUID also removes logs and
crash indexes filed under older spellings of that UUID in the same project.

Purge does not sweep staging files left in `tmp/` by an abrupt crash.

Success returns `200 OK` with `logs_deleted`, `indexes_deleted`,
`blobs_deleted`, and `bytes_freed`, all zero for unknown or already deleted
sources, while leaving the source fenced.

A missing or invalid bearer returns `401`. Without purge permission, the
server returns `403` before parsing the body. With permission, an invalid
body or path component returns `400`, an out-of-scope source `403`, and a storage
failure `500`. Ingest rate limits don't apply.

Each call emits a structured `purge_source` event at `detritus::audit`: token ID
(not the bearer), project, source ID, deletion counts, and `ok` or `error`.
Unavailable identifiers stay empty. `/metrics` exposes
`detritus_purge_total{project,result}` with the authenticated token's project,
or `unknown` for authentication failures.

## Health And Metrics

`/healthz` is unauthenticated and returns `204 No Content`.

Scrape `/metrics` over loopback without authentication. Its OpenMetrics-style
text lists counters, gauges, and histograms for request status, ingest volume,
dedup hits, writer queue depth, janitor activity, and validation failures.

## Ingress Topologies

- [Caddy Reverse Proxy](./caddy-reverse-proxy.md): self-hosted ingress.
- [Cloudflare Ingress](./cloudflare-ingress.md): hosted edge, body-size limits, and TLS tradeoffs.

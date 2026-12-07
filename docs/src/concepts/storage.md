# Storage Layout

`detritusd --data-dir <path>` stores all ingest artifacts under that root (the
parent directory of `<path>` must already exist before startup):

```text
<data-dir>/
  logs/<project>/<source-id>/YYYY-MM-DD.ndjson
  crashes/by-hash/<2-hex-prefix>/<sha256>.bin
  crashes/by-source/<project>/<source-id>/<timestamp>-<sha256>.json
  purged-sources/<project>/<source-id>/
  tmp/
```

`<source-id>` is the `SourceId.install_id` UUID. Project, platform, version, and install ID are still preserved inside crash metadata and the required OTLP resource attributes.

## Logs

Logs are append-only NDJSON.

Each accepted OTLP `LogRecord` produces one JSON line in the current UTC day file for its source.

## Crash Blobs

Crash dumps and attachments are content-addressed by SHA-256.

The server writes uploaded bytes into `<data-dir>/tmp/`, fsyncs the temporary file, links it into `crashes/by-hash/<2-hex-prefix>/<sha256>.bin`, and then removes the temporary file.

If the hash already exists, the upload is treated as a deduplicated blob and the temporary file is removed.

## Crash Indexes

Each accepted crash upload also writes a per-source JSON index under:

```text
crashes/by-source/<project>/<source-id>/
```

The index contains:

- the submitted `CrashMetadata`
- the dump blob pointer
- attachment blob pointers
- `content_encoding` for any part uploaded with an encoding such as `zstd`

## Purge Fences

Completed or in-progress source purges persist an empty marker directory under:

```text
purged-sources/<project>/<source-id>/
```

These markers permanently reject subsequent log and crash writes for the fenced
source and are exempt from retention sweeps. Backups and restores of `<data-dir>`
must preserve empty directories; file-only copies omit the markers and would
restore storage without its purge fences.

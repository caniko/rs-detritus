# Storage Layout

`detritusd --data-dir <path>` stores all ingest artifacts under that root:

```text
<data-dir>/
  logs/<project>/<source-id>/YYYY-MM-DD.ndjson
  crashes/by-hash/<2-hex-prefix>/<sha256>.bin
  crashes/by-source/<project>/<source-id>/<timestamp>-<sha256>.json
  purged-sources/<sha256>/
  tmp/
```

`<source-id>` is the `SourceId.install_id` UUID. Project, platform, version, and install ID are still preserved inside crash metadata and the required OTLP resource attributes.

Each `--data-dir` belongs to one running server. `detritusd` requires a
case-sensitive Unix filesystem that supports directory `fsync`. On macOS, use
a case-sensitive APFS volume. At startup, the server verifies case sensitivity
and takes an exclusive advisory lock on the data directory itself. The parent
must already exist.

`project` and `source_id` path components must be ASCII. Use lowercase,
hyphenated spelling for UUIDs. These rules prevent distinct sources from
sharing a path through case folding, Unicode normalization, or UUID aliases.

## Logs

Logs are append-only NDJSON.

Each accepted OTLP `LogRecord` produces one JSON line in the current UTC day file for its source.

## Crash Blobs

Crash dumps and attachments are content-addressed by SHA-256.

The server writes uploaded bytes into `<data-dir>/tmp/`, fsyncs the temporary file, links it into `crashes/by-hash/<2-hex-prefix>/<sha256>.bin`, and then removes the temporary file.

If the hash already exists, the upload is treated as a deduplicated blob and the temporary file is removed.

An abrupt crash can leave staged files in `tmp/`. Purging a source does not
remove that residue.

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
purged-sources/<sha256>/
```

The name is the lowercase hexadecimal SHA-256 of the project bytes, one NUL
byte (`\0`), and the source ID bytes, with no trailing newline. The marker
rejects later log and crash writes for the exact source and is exempt from
retention sweeps.

To clear a mistaken fence, stop the server, remove the source's empty
`purged-sources/<sha256>/` directory, then restart. This permits writes again;
it does not recover deleted data. Backups and restores must preserve empty
directories. File-only copies lose the fences.

# Schema Validation

Detritus can validate crash metadata and OTLP log attributes against per-project JSON Schemas.

## Schema Kinds

Register schemas by `(project, kind)`. Supported kinds:

- `crash_metadata`
- `log_attributes`

## Token File Extension

Register schemas in the bearer-token TOML file:

```toml
[[schema]]
project = "acme"
kind = "crash_metadata"
path = "schemas/crash.schema.json"

[[schema]]
project = "acme"
kind = "log_attributes"
path = "schemas/log.schema.json"
```

Relative schema paths resolve against the token file's directory (not the
working directory); absolute paths are used unchanged.

## Validation Behavior

At startup, the server loads and compiles all declared schemas into a
process-wide registry. Schemas validate normalized shapes rather than raw wire
payloads:

- crash uploads validate the parsed, reserialized `metadata` JSON against the
  project's `crash_metadata` schema
- each OTLP `ResourceLogs` entry validates a normalized
  `{ "resource": ..., "scopes": [{ "name": ..., "attributes": ... }] }` object
  (without individual log records) against the project's `log_attributes` schema

Without a schema for the `(project, kind)` pair, schema validation is skipped
(other authentication, size, and parsing checks still apply).

## Shared references and format policy

Use local resource documents to share definitions across tenant schemas:

```toml
[schema_validation]
validate_formats = true
ignore_unknown_formats = false

[[schema_validation.resources]]
uri = "urn:detritus:common"
path = "schemas/common.json"
```

A schema can reference `{"$ref": "urn:detritus:common#/$defs/build"}`.
Like tenant schema paths, relative resource paths resolve against the token
file's directory and absolute paths are used unchanged. Resource URIs must be
unique. The server prepares all resources at startup; no network or implicit
filesystem retrieval is enabled.

Omit `validate_formats` to use the schema draft's default. Set it to `true` to
enforce formats such as `email`, `uuid`, and `date-time`, including in Draft
2020-12 schemas where formats are normally
annotations. `ignore_unknown_formats = false` makes unknown format names a
startup error when format validation is enabled. Omitted options keep library
defaults.

For the same behavior when embedding, use `SchemaRegistry::load_with_options`,
`SchemaOptions`, and `SchemaResourceEntry`. The implementation uses
[jsonschema's prepared reference registry](https://docs.rs/jsonschema/0.58.3/jsonschema/struct.Registry.html)
and [validation options](https://docs.rs/jsonschema/0.58.3/jsonschema/struct.ValidationOptions.html).

## Failure Modes

The server rejects invalid crashes on the HTTP path and invalid logs on the
OTLP/gRPC path. It increments validation-failure metrics to distinguish
malformed payloads from transport or auth failures.

Diagnostics identify failures by instance JSON Pointer and schema keyword path.
The validator's `masked` errors omit rejected values rather than echoing data.

## Deployment Note

The NixOS module exposes `schemaDir`. When set, the module mounts it read-only
for the service to hold JSON Schema files referenced by `tokensConfig`.

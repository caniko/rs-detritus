# NixOS Module

Run `detritusd` with the flake's NixOS module using single-instance shorthand
or explicit instances.

## Flake Outputs

```text
packages.<system>.detritus
packages.<system>.docs
packages.<system>.site
nixosModules.default
nixosConfigurations.detritus-test-vm
nixosConfigurations.detritus-multi-test-vm
```

## Single-Instance Shorthand

```nix
services.detritus = {
  enable = true;
  bind = "127.0.0.1:4317";
  tokensConfig = config.age.secrets.detritus-tokens.path;
  logsTtlDays = 14;
  crashesTtlDays = 90;
};
```

The shorthand creates one `detritus.service` unit and keeps the
`detritus:detritus` runtime identity.

## Multi-Instance Mode

Explicit instances use `services.detritus.instances`:

```nix
services.detritus.instances = {
  acme = {
    bind = "0.0.0.0:4317";
    dataDir = "/var/lib/detritus-acme";
    tokensConfig = "/run/secrets/detritus-acme.toml";
    user = "detritus-acme";
    group = "detritus-acme";
    openFirewall = true;
  };

  beta = {
    bind = "0.0.0.0:4318";
    dataDir = "/var/lib/detritus-beta";
    tokensConfig = "/run/secrets/detritus-beta.toml";
  };
};
```

Each explicit instance produces its own:

- `detritus-<name>.service`
- system user and group
- token preflight script
- firewall opening when `openFirewall = true`

## Important Guards

To prevent silent data orphaning and port collisions during upgrades, evaluation
enforces these rules:

- you cannot mix the top-level shorthand with `services.detritus.instances`
- `dataDir` must be listed in `knownDataDirs`
- explicit instances may not share the same `dataDir`
- explicit instances may not bind the same TCP port

## Schema Files

If you set an instance's `schemaDir`, the module grants the service read-only
access to it and expects schema references in `tokensConfig` to resolve inside
that tree.

## Runtime Contract

The systemd unit starts only if `tokensConfig` has mode `0400` and the
configured service user and group own it.

Persistent data defaults to `/var/lib/detritus` in shorthand mode and
`/var/lib/detritus-<name>` for explicit instances.

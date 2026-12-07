# Caddy Reverse Proxy

Use Caddy for self-hosted Detritus ingress on canix hosts.

## Topology

Caddy terminates public TLS and forwards cleartext loopback traffic to `detritusd`.

```text
client
  |
  | HTTPS
  v
Caddy :443
  |
  | plain HTTP / h2c on loopback
  v
detritusd 127.0.0.1:4317
```

One upstream listener handles OTLP/gRPC logs and multipart crash uploads.

## Receiver Bind

Bind to loopback behind Caddy:

```sh
detritusd --bind 127.0.0.1:4317 --tokens-config /etc/detritus/tokens.toml
```

Do not bind `0.0.0.0:4317` just to make the proxy work.

## canix Route Shape

Use `canix.presets.services.caddy.mkReverseProxyRoute` from the canix Caddy preset:

```nix
{
  config,
  inputs,
  lib,
  ...
}: let
  hostname = "detritus.example.com";
  bindAddr = "127.0.0.1";
  bindPort = 4317;
in {
  imports = [
    inputs.detritus.nixosModules.default
  ];

  services.detritus = {
    enable = true;
    bind = "${bindAddr}:${toString bindPort}";
    tokensConfig = config.age.secrets.detritus-tokens.path;
  };

  canix.presets.services.caddy.routes = [
    {
      match = [
        {
          host = [ hostname ];
          path = [ "/v1/admin/*" ];
        }
      ];
      handle = [
        {
          handler = "static_response";
          status_code = "403";
        }
      ];
    }
    (lib.recursiveUpdate
      (config.canix.presets.services.caddy.mkReverseProxyRoute {
        inherit hostname;
        port = bindPort;
        host = bindAddr;
      })
      {
        handle = [
          {
            handler = "reverse_proxy";
            transport = {
              protocol = "http";
              versions = [ "h2c" "2" ];
            };
            upstreams = [
              { dial = "${bindAddr}:${toString bindPort}"; }
            ];
          }
        ];
      })
  ];
}
```

Block `/v1/admin/*` on the public reverse proxy before forwarding traffic, and
use private operator ingress for source purges as described in
[Operations](operations.md#purging-a-source). Use `h2c` upstream so `tonic` can
serve gRPC over cleartext loopback.

## Body Size And Timeouts

The server accepts up to `100 * 1024 * 1024` bytes for each dump or attachment part and applies a request-wide `150 MiB` body limit.

If you set a Caddy body limit, match the server's request limit:

```text
request_body {
  max_size 150MiB
}
```

## Client Configuration

Point clients at the public HTTPS origin, not the loopback listener.

`detritus-client` calls `detritus::install_default_crypto_provider()` before
building its HTTPS crash shipper. If you build your own `reqwest` client
earlier at startup, call it yourself before the first TLS handshake.

## Health Check

The receiver exposes `GET /healthz`, not `/health`. Check it through Caddy:

```sh
curl -i https://detritus.example.com/healthz
```

# Caddy Reverse Proxy

Use Caddy for self-hosted Detritus ingress.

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

## Caddyfile Configuration

Configure Caddy to deny `/v1/admin/*` and `/metrics` (keeping `/healthz` public)
before forwarding remaining requests over `h2c` to the loopback receiver:

```caddyfile
detritus.example.com {
  @private path /v1/admin/* /metrics
  handle @private {
    respond 403
  }

  handle {
    reverse_proxy 127.0.0.1:4317 {
      transport http {
        versions h2c 2
      }
    }
  }
}
```

On NixOS, enable `services.detritus` on loopback and embed the same handler
block inside `services.caddy.virtualHosts."detritus.example.com".extraConfig`
(or your host's Caddy virtual host module).

Block `/v1/admin/*` and `/metrics` on the public reverse proxy before forwarding
traffic, scrape `/metrics` over loopback, and use private operator ingress for
source purges as described in [Operations](operations.md#purging-a-source). Use
`h2c` upstream so `tonic` can serve gRPC over cleartext loopback.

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
earlier at startup, call `detritus::install_default_crypto_provider()` before
constructing that client (with `rustls-no-provider`, building a `reqwest` client
without a provider installed can panic).

## Health Check

The receiver exposes `GET /healthz`, not `/health`. Check it through Caddy:

```sh
curl -i https://detritus.example.com/healthz
```

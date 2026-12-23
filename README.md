# rust-https-bridge

An HTTPS reverse proxy and gateway built with [Pingora](https://github.com/cloudflare/pingora).

It exposes a TLS endpoint to clients and forwards requests to backend HTTP services. It supports both **path-based routing** to multiple backends and a **header-based device gateway** for IoT devices.

## Features

- **HTTPS ingress** using TLS certificates (HTTP/1.1 and HTTP/2).
- **Path-based reverse proxy** with longest-prefix matching:
  - `/auth` → `http://client_1:8000`
  - `/person` → `http://client_2:9090`
  - Prefix stripping is enabled by default (`/auth/users` → `/users`).
  - Query strings, methods, headers, and request bodies are preserved.
- **Header-based device routing** using `X-Client-Token` and `X-Device-ID` to forward to a configured `local_ip:local_port`.
- **HTTP → HTTPS egress proxy** with a domain allowlist and optional per-device API key injection.
- **Configurable timeouts** for upstream connections.
- **Single binary, JSON configuration.**

## Build and run

```bash
cargo build --release
./target/release/rust-https-bridge
```

The binary reads `config.json` from the current working directory. TLS certificate and key must be PEM files.

## Configuration

```json
{
  "ingress_https_addr": "0.0.0.0:3000",
  "tls_cert_path": "/etc/pingora/cert.pem",
  "tls_key_path": "/etc/pingora/key.pem",
  "client_token": "super-secret-client-token",
  "egress_http_addr": "0.0.0.0:8080",
  "timeout_secs": 60,
  "allowed_egress_domains": ["api.cerebras.ai"],
  "devices": {
    "sensor-living-room": {
      "local_ip": "192.168.1.101",
      "local_port": 80,
      "api_key": "csk-your-cerebras-key"
    }
  },
  "routes": {
    "/auth": {
      "upstream": "http://client_1:8000",
      "strip_prefix": true
    },
    "/person": {
      "upstream": "http://client_2:9090",
      "strip_prefix": true
    }
  }
}
```

### Fields

| Field | Description |
|---|---|
| `ingress_https_addr` | Address and port for the HTTPS reverse proxy listener. |
| `tls_cert_path` / `tls_key_path` | Paths to the TLS certificate and private key. |
| `client_token` | Expected value of `X-Client-Token` for device-gateway requests. |
| `egress_http_addr` | Address and port for the HTTP → HTTPS egress proxy listener. |
| `timeout_secs` | Upstream read/write timeout in seconds. |
| `allowed_egress_domains` | Domains the egress proxy may connect to. |
| `devices` | Header-routed devices keyed by `X-Device-ID`. Each has `local_ip`, `local_port`, and optional `api_key`. |
| `routes` | Optional path-prefix routes. Keys are URL prefixes; values have `upstream` (`http://host:port` or `https://host:port`) and `strip_prefix` (default `true`). |

## Usage

### Path-based reverse proxy

No gateway headers are required for matched routes:

```bash
# -> http://client_1:8000/
curl -k https://server_ip:3000/auth

# -> http://client_1:8000/users?active=1
curl -k "https://server_ip:3000/auth/users?active=1"

# -> http://client_2:9090/
curl -k -X POST https://server_ip:3000/person -d '{"name":"Alice"}'
```

### Device gateway routing

Requests that do not match a path route use `X-Client-Token` and `X-Device-ID`:

```bash
curl -k -X POST https://server_ip:3000/api/prompt \
  -H "Content-Type: application/json" \
  -H "X-Client-Token: super-secret-client-token" \
  -H "X-Device-ID: sensor-living-room" \
  -d '{"prompt": "Summarize current room status"}'
```

This forwards the original path to the configured device (`http://192.168.1.101:80/api/prompt`) and strips the gateway headers.

### Egress proxy

Devices send HTTP requests to `egress_http_addr`; the proxy attaches the device's API key and forwards over HTTPS to an allowed domain. Set the target with `X-Target-Host` or `Host`:

```bash
curl -H "Host: api.cerebras.ai" http://server_ip:8080/v1/chat/completions
```

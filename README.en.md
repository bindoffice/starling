# Starling

[简体中文](README.md) | [English](README.en.md)

Starling is an Nginx-compatible server written in Rust, covering web serving,
Layer 4 (stream) reverse proxying, and mail proxying. It reads Nginx-style
configuration directly and preserves `nginx`-style command-line flags, PID
files, signals, and configuration reload behavior.

> Current version: `0.2.3`, under active development. Starling does not aim to
> cover every Nginx module; before production use, validate your actual
> configuration with `-t` and run integration tests.

The goal is not to reimplement the interface verbatim, but to build a
maintainable, verifiable server core on the Rust/Tokio async runtime that is
compatible with common Nginx configurations. See [FEATURES.md](FEATURES.md)
for the complete feature set and compatibility boundaries.

## Table of Contents

- [Features](#features)
- [Quick Start](#quick-start)
- [Automatic HTTPS](#automatic-https)
- [Documentation](#documentation)
- [Compatibility and Limitations](#compatibility-and-limitations)
- [Performance Baseline](#performance-baseline)
- [Development and Testing](#development-and-testing)
- [License](#license)

## Features

- **Nginx-style configuration**: quotes, variables, nested blocks, `include`,
  `map`, `geo`, `split_clients`, `location`, `rewrite`, `if`, and multi-level
  scope inheritance; preserves `nginx`-style CLI, PID, signals, and reload.
- **Modern HTTP and TLS**: HTTP/1.0, HTTP/1.1, HTTP/2, HTTP/3/QUIC, TLS ALPN,
  keep-alive, chunked, trailer, PROXY protocol v1/v2, `Expect: 100-continue`.
- **Static and content handling**: static files, Range, autoindex, gzip/gunzip,
  `try_files`, `error_page`, SSI, response substitution, WebDAV, user IDs.
- **Reverse proxy and gateways**: HTTP/HTTPS upstream, gRPC, FastCGI, uWSGI,
  SCGI, Memcached, load balancing, retries, connection reuse, dynamic upstream
  variables.
- **Caching and streaming**: proxy/CGI disk cache, stale/background update,
  request/response buffering, temp files, Range, backpressure-aware streaming
  body forwarding.
- **Access and security**: Basic Auth, subrequest auth, allow/deny, rate
  limiting, hotlink protection, URL signing, client TLS certificates, CRL,
  OCSP Stapling.
- **Stream and mail proxying**: TCP/UDP/UNIX sockets, TLS termination, SNI
  routing, PROXY protocol, connection limiting and half-close control;
  SMTP/POP3/IMAP `mail {}` configuration, `auth_http` authentication,
  STARTTLS/implicit TLS.
- **Automatic HTTPS**: enabled by default; generates local development
  certificates automatically; public domains use ACME for issuance and renewal,
  with HTTP-01 and generic DNS-01 hooks; wildcard domains use DNS-01.
- **Extensible content handlers**: built-in WASM, JavaScript (Boa), and Rhai;
  currently focused on content handlers, while filter/streaming/process
  isolation modes remain limited. See [docs/wasm.md](docs/wasm.md) and
  [docs/script.md](docs/script.md).

## Quick Start

### Requirements

- A Rust toolchain supporting Rust 2024 Edition.
- Optional musl static targets for Linux release builds, with no glibc or
  OpenSSL dependency.

### Build

```bash
cargo build --release --locked
```

The binary is produced at:

```text
target/release/starling
```

TLS, certificate loading and verification, OCSP, and automatic HTTPS/ACME are
all implemented in pure Rust. Release binaries do not depend on OpenSSL,
`libssl`, or `libcrypto`.

Optional musl static build:

```bash
rustup target add x86_64-unknown-linux-musl
sudo apt-get install musl-tools  # Debian/Ubuntu
CC_x86_64_unknown_linux_musl=musl-gcc \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc \
cargo build --release --locked --target x86_64-unknown-linux-musl
scripts/package-release.sh --version 0.2.3 --target x86_64-unknown-linux-musl
```

Run tests:

```bash
cargo test --all-targets
```

### Minimal Configuration

```bash
mkdir -p conf
```

Create `conf/nginx.conf`:

```nginx
auto_https off;   # Starling extension; not a native Nginx directive
events {}
http {
    server {
        listen 127.0.0.1:8080;
        server_name localhost;
        location / {
            return 200 "hello from Starling\n";
        }
    }
}
```

> Except for `auto_https`, the configuration follows Nginx syntax and can be
> cross-referenced with Nginx documentation.

### Validate and Start

```bash
./target/release/starling -t -p "$PWD" -c conf/nginx.conf
./target/release/starling -p "$PWD" -c conf/nginx.conf -g 'daemon off;'
```

Verify from another terminal:

```bash
curl http://127.0.0.1:8080/
```

## Automatic HTTPS

`auto_https` is a Starling extension and is enabled by default. When a server
listens on the default `http_port=80`, the directive can be omitted; Starling
adds an HTTPS listener automatically and uses HTTP-01 for public non-wildcard
domains.

### HTTP-01 (regular domains)

Prerequisites: the domain's DNS points to this host, ports 80/443 are reachable
from the public internet, and binding to 80/443 requires root or
`CAP_NET_BIND_SERVICE`.

```nginx
auto_https on
    email=admin@your-domain.com
    challenge=http-01;
events {}
http {
    server {
        listen 80;
        server_name your-domain.com www.your-domain.com;
        location / {
            return 200 "automatic HTTPS\n";
        }
    }
}
```

### DNS-01 (wildcard domains)

```nginx
auto_https on
    email=admin@your-domain.com
    challenge=dns-01
    dns_hook=/usr/local/libexec/starling-dns-hook
    dns_propagation_delay=30s;
events {}
http {
    server {
        listen 80;
        server_name your-domain.com *.your-domain.com;
    }
}
```

For the full DNS hook contract, configuration options, and troubleshooting,
see [docs/auto-https.md](docs/auto-https.md).

## Documentation

- [FEATURES.md](FEATURES.md): implemented features, build and run instructions,
  configuration examples, compatibility boundaries, and full code structure.
- [docs/module-overview.md](docs/module-overview.md): module responsibilities,
  request-processing pipeline, and runtime configuration switching.
- [docs/auto-https.md](docs/auto-https.md): automatic HTTPS, local CA, HTTP-01,
  DNS-01 hook, certificate renewal, and troubleshooting.
- [docs/wasm.md](docs/wasm.md): WASM content handler configuration, resource
  limits, core module ABI v1, and minimal examples.
- [docs/script.md](docs/script.md): built-in JavaScript (Boa) and Rhai content
  handlers, scripting interface, limits, and multi-language extension.
- [docs/mail.md](docs/mail.md): SMTP/POP3/IMAP mail proxying, `auth_http`
  contract, TLS/STARTTLS, PROXY protocol, and configuration examples.

## Compatibility and Limitations

Starling primarily references Nginx 1.31.9 for configuration and runtime
behavior.

Notable compatible items:

- HTTP/3 (`quinn` + `h3`): `listen ... quic`, TLSv1.3/ALPN `h3`, request/
  response mapping, streaming request bodies, trailers, HTTP 103, client
  certificates, `ssl_ocsp`, automatic Alt-Svc injection, and hot reload of QUIC
  server config on reload/ACME renewal.
- QUIC-only listeners can be added, removed, or rebound on reload; `http3 off`
  disables the corresponding listener, and it can be re-enabled later.
- With `listen ... quic reuseport`, each worker shard opens its own endpoint and
  receive path; without `reuseport`, a single shard drives all packets. 0-RTT
  remains disabled.
- Nginx 1.31.5+ predicate locations and `open_file_cache` `min_uses` /
  `open_file_cache_errors` long-tail semantics are supported;
  `open_file_cache_events` falls back to periodic `open_file_cache_valid`
  checks on platforms where the Nginx vnode path is unavailable.
- WASM and script content handlers are supported; filter/streaming/process
  isolation modes remain limited.
- Automatic HTTPS supports HTTP-01 and DNS-01; TLS-ALPN-01 is not yet
  implemented.

Explicitly deferred or ignored:

- Native multi-worker master model and C ABI dynamic modules are deferred;
  `load_module` is accepted with a warning and ignored.
- Configurations that cannot be safely mapped fail at `-t`; migration-only
  compatibility entries may be accepted and ignored, some with `[warn]`.

See [FEATURES.md](FEATURES.md#兼容性边界) for the complete
classification and per-item boundaries.

## Performance Baseline

All results below come from same-host loopback comparisons, not cross-machine
or public-network benchmarks. Test environment: AMD Ryzen 7 9700X (16 logical
CPUs), Linux `7.0.0-44-generic`, 16 GiB RAM. Both sides disable access logs and
serve the same static files. Nginx is a local source build of
`1.31.9 + OpenSSL 3.5.5` with `--with-http_v2_module` and
`--with-http_v3_module` enabled. HTTP/1.1 and HTTP/2 results were rerun on
2026-11-30; HTTP/3 results come from a separate QUIC transport-stack test.

Reproduce with:

```bash
scripts/bench-compare.sh
```

HTTP/3 client example: [examples/h3load.rs](examples/h3load.rs)

```bash
cargo build --release --example h3load
target/release/examples/h3load \
  --addr 127.0.0.1:18443 \
  --sni localhost \
  --ca tests/fixtures/ca.crt \
  --path /small \
  --connections 8 \
  --streams 16 \
  --warmup 1 \
  --duration 5 \
  --rounds 3
```

<details>
<summary>HTTP/1.1 and HTTP/2 (h2c) full results</summary>

This group uses plaintext TCP to isolate HTTP stack overhead; HTTP/2 uses
prior-knowledge `h2c`. HTTP/1.1 small responses use 128 connections and large
responses use 16 connections, with 3 rounds of 5 seconds each. HTTP/2 small
responses use 64 connections with 16 streams per connection and 500k requests
per round; 8 MiB downloads use 64 connections with 4 streams per connection
and 1024 requests per round. HTTP/2 p50/p99 come from `h2load` single-request
logs. HTTP/1.1 warms up for 1 second per group; HTTP/2 warm-up rounds use 10%
of each round's request count. Results are the median of 3 rounds.

| Scenario | Implementation | Throughput (req/s) | Relative to Nginx | p50 (ms) | p99 (ms) | Failures |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| HTTP/1.1 small | Starling | 1,187,949.93 | 87.38% | 0.083 | 0.410 | 0 |
| HTTP/1.1 small | Nginx 1.31.9 | 1,359,580.52 | 100.00% | 0.047 | 0.128 | 0 |
| HTTP/1.1 proxy small (keepalive) | Starling | 521,964.17 | 66.44% | 0.206 | 0.738 | 0 |
| HTTP/1.1 proxy small (keepalive) | Nginx 1.31.9 | 785,654.36 | 100.00% | 0.107 | 1.880 | 0 |
| HTTP/1.1 8 MiB download | Starling | 6,640.22 | 99.95% | 1.750 | 5.740 | 0 |
| HTTP/1.1 8 MiB download | Nginx 1.31.9 | 6,643.43 | 100.00% | 1.700 | 6.000 | 0 |
| HTTP/2 small | Starling | 927,225.76 | 103.87% | 0.834 | 2.661 | 0 |
| HTTP/2 small | Nginx 1.31.9 | 892,684.98 | 100.00% | 0.919 | 1.512 | 0 |
| HTTP/2 proxy small (keepalive) | Starling | 324,496.22 | 303.52% | 2.621 | 9.047 | 0 |
| HTTP/2 proxy small (keepalive) | Nginx 1.31.9 | 106,912.45 | 100.00% | 2.494 | 61.399 | 0 |
| HTTP/2 8 MiB download | Starling | 5,623.90 | 176.69% | 35.907 | 91.844 | 0 |
| HTTP/2 8 MiB download | Nginx 1.31.9 | 3,182.87 | 100.00% | 48.777 | 136.304 | 0 |

On Linux over plaintext TCP with `sendfile on`, h2 sends DATA directly through
the kernel `sendfile`, coalescing frame headers and body with `MSG_MORE` +
`TCP_CORK`; TLS, UNIX sockets, non-Linux platforms, or `sendfile off` fall back
to the in-memory read path. H1/H2 and H3 use different transport stacks, so
speedups from one protocol should not be extrapolated to another.

</details>

<details>
<summary>HTTP/3/QUIC full results</summary>

Starling uses `quinn` + `h3`; Nginx is built with `--with-http_v3_module`. Both
use TLSv1.3 and ALPN `h3`. Small responses are 5-byte static files with 8 QUIC
connections and 16 concurrent requests per connection; large responses are
8 MiB static files with 8 QUIC connections and 4 concurrent requests per
connection. Each group warms up for 1 second, then runs 3 independent rounds of
5 seconds; results are the median. Client connections are re-established each
round to avoid mixing connection-level keepalive limits into throughput.

| Scenario | Implementation | Throughput (req/s) | Relative to Nginx | p50 (ms) | p99 (ms) | Failures |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| HTTP/3 small | Starling `quinn` + `h3` | 122,647 | 73.63% | 1.054 | 1.231 | 0 |
| HTTP/3 small | Nginx 1.31.9 | 166,581 | 100.00% | 0.622 | 2.105 | 0 |
| HTTP/3 8 MiB download | Starling `quinn` + `h3` | 190.82 | 176.42% | 167.483 | 171.169 | 0 |
| HTTP/3 8 MiB download | Nginx 1.31.9 | 108.16 | 100.00% | 244.966 | 790.959 | 0 |

These results reflect two different implementation paths: for small responses,
Nginx's single-core throughput is about 1.36x Starling's, while Starling has
lower p99; for 8 MiB downloads, Starling's throughput is about 1.76x Nginx's
with clearly lower p99. Starling currently opens a separate QUIC receive path
per worker shard only when `reuseport` is explicitly enabled; this table is
deliberately fixed to a single shard and does not yet cover multi-shard UDP
distribution. 0-RTT and long-lived connection reuse still need dedicated
testing.

</details>

The results above should not be extrapolated to public networks, multi-worker
configurations, or lossy links.

## Development and Testing

```bash
cargo test --all-targets
scripts/bench-compare.sh   # optional performance comparison
```

## License

Starling is licensed under the Apache License 2.0. See [LICENSE](LICENSE) for
the full text.

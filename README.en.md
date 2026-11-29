# Starling

[简体中文](README.md) | [English](README.en.md)

Starling is an Nginx-compatible web server and Layer 4 reverse proxy written in
Rust. It reads Nginx-style configuration directly and preserves the familiar
`nginx` command line, PID file, signal, and configuration reload behavior.

The goal is not merely to reproduce an interface, but to build a maintainable,
testable server core on the Rust/Tokio asynchronous runtime that is compatible
with common Nginx configurations. This includes HTTP/1.1, HTTP/2, HTTP/3, TLS,
static files, upstream proxying, caching, compression, FastCGI, uWSGI, SCGI,
gRPC, and TCP/UDP stream proxying.

> The current version is `0.2.1` and remains under active development. Starling
> does not claim full Nginx module coverage. Before production use, validate
> your actual configuration with `-t` and run integration tests.

## Highlights

- **Automatic HTTPS**: enabled by default with automatic local development
  certificates; public domains are issued and renewed through ACME, with
  HTTP-01 and a generic DNS-01 hook. Wildcard domains can use DNS-01.
- **Nginx-style configuration**: quotes, variables, nested blocks, `include`,
  `map`, `geo`, `split_clients`, locations, rewrites, `if`, and multi-level
  scope inheritance.
- **Modern HTTP**: HTTP/1.0, HTTP/1.1, HTTP/2, HTTP/3/QUIC, TLS ALPN,
  keep-alive, chunked transfer encoding, trailers, PROXY protocol v1/v2, and
  `Expect: 100-continue`.
- **Static and content handling**: static files, Range requests, autoindex,
  gzip/gunzip, `try_files`, `error_page`, SSI, response substitution, WebDAV,
  and user IDs.
- **Reverse proxy and gateways**: HTTP/HTTPS upstreams, gRPC, FastCGI, uWSGI,
  SCGI, Memcached, load balancing, retries, connection reuse, and dynamic
  upstream variables.
- **Caching and streaming**: proxy/CGI disk caching, stale responses and
  background updates, request and response buffering, temporary files, Range
  requests, and backpressured streaming body forwarding.
- **Access control and security**: Basic Auth, subrequest authorization,
  allow/deny, rate limiting, hotlink protection, URL signing, client TLS
  certificates, CRL checks, and OCSP Stapling.
- **Stream proxying**: TCP, UDP, UNIX sockets, TLS termination, SNI routing,
  PROXY protocol, connection limits, and half-close control.


## Quick Start

### Build

A Rust toolchain with Rust 2024 Edition support is required.

```bash
cargo build --release
```

The executable is written to:

```text
target/release/starling
```

TLS, certificate loading and verification, OCSP, and automatic HTTPS/ACME are
implemented in pure Rust. Release binaries do not depend on OpenSSL, `libssl`,
or `libcrypto`. Linux release binaries target `x86_64-unknown-linux-musl` or
`aarch64-unknown-linux-musl`, which also avoids requiring the glibc version of
the machine that built the package:

```bash
rustup target add x86_64-unknown-linux-musl
sudo apt-get install musl-tools  # Debian/Ubuntu
CC_x86_64_unknown_linux_musl=musl-gcc \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc \
cargo build --release --locked --target x86_64-unknown-linux-musl
scripts/package-release.sh --version 0.2.1 --target x86_64-unknown-linux-musl
```

Run the tests:

```bash
cargo test --all-targets
```

### Minimal configuration

Create `conf/nginx.conf`:

```nginx
auto_https off;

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

### Validate and start

```bash
./target/release/starling -t -p "$PWD" -c conf/nginx.conf
./target/release/starling -p "$PWD" -c conf/nginx.conf -g 'daemon off;'
```

From another terminal:

```bash
curl http://127.0.0.1:8080/
```

### Enable automatic HTTPS

When a server listens on the default `http_port=80`, the `auto_https` directive
can be omitted. Starling adds an HTTPS listener by default and uses HTTP-01 for
ordinary public domains:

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

Use DNS-01 when a public wildcard certificate is required:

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

See [docs/auto-https.en.md](docs/auto-https.en.md) for the complete DNS hook
contract, configuration options, and troubleshooting guidance.

## Module Overview

The main path from configuration loading to request processing is:

```text
main.rs
  +- runtime        CLI, config loading, daemon/PID/signals
     +- config      Nginx configuration -> AST -> RuntimeConfig
     +- logging     error log / access log
     +- server      listeners, protocols, request lifecycle, upstreams
        +- http        HTTP message/body types and upstream parsing
        +- request     routing, access control, rewrites, bodies, connections
        +- response    static files, error pages, filters, ranges, headers
        +- upstream    proxy, cache, FastCGI/uWSGI/SCGI, gRPC, retries
        +- stream      TCP/UDP/UNIX stream proxying
        +- tls/http2/http3/auto_https/variables/limits
```

| Module | Responsibility |
| --- | --- |
| `src/runtime.rs` | Nginx-style command line, `-t` validation, daemon, PID, signals, and reload flow. |
| `src/config/` | `parser/` handles lexing, syntax, and include/glob loading; `compile/` validates directives, resolves scope inheritance, and produces `RuntimeConfig`. |
| `src/http/` | Runtime-independent HTTP types, including request headers/bodies, response bodies, buffering/temp files, and upstream HTTP response parsing. |
| `src/server/` | Async server orchestration: listen sockets, connection acceptance, protocol dispatch, request lifecycle, shared state, graceful shutdown, and reload snapshots. |
| `src/server/request/` | HTTP/1 connection loops, keep-alive, routing and location matching, access control, rewrite phases, request bodies, mirroring, and internal redirects. |
| `src/server/response/` | Static files, autoindex, error pages, conditional requests, ranges, gzip/gunzip, response headers/filters, WebDAV, and userid. |
| `src/server/upstream/` | HTTP/HTTPS reverse proxying, connection pools, retries and load balancing, disk caching, streaming, FastCGI/uWSGI/SCGI, gRPC, and Memcached. |
| `src/server/stream/` | Layer 4 TCP/UDP/UNIX socket proxying, SNI preread, PROXY protocol, TLS termination, retries, and half-close handling. |
| `src/server/http2.rs`, `src/server/http3.rs` | HTTP/2 frame/stream handling and HTTP/3/QUIC request, body, and trailer mapping. |
| `src/server/tls/`, `src/server/auto_https/` | TLS certificate and client verification, SNI/ALPN, ACME, local CA, and certificate renewal. |
| `src/server/variables/`, `src/server/limits.rs`, `src/server/resolver/` | Nginx variable evaluation, map/geo lookup, connection limits, DNS resolution, and caching. |
| `src/logging/` | Multi-target error logging plus access-log formatting, file caching, rotation/reopen, gzip, and syslog. |
| `src/auth.rs` | Basic Auth parsing and `{PLAIN}`, `{SHA}`, `{SSHA}`, apr1, and crypt password verification. |
| `src/script/` | Boa/Rhai adapters, shared request/response model, resource limits, and script content handler. |
| `src/wasm/` | Wasmtime engine, module cache, resource limits, and core module ABI v1. |

Configuration and runtime are decoupled through `RuntimeConfig`: `runtime`
rebuilds a runtime snapshot on startup or reload, while `server` switches
snapshots atomically with `ArcSwap`. In-flight requests continue using the old
snapshot until they complete. Production code is split by configuration
context, protocol, and request phase; entry files only orchestrate modules, and
new directive families, filters, or protocol capabilities belong in their
corresponding submodules.

## Documentation

- [FEATURES.en.md](FEATURES.en.md): implemented features, build and run
  instructions, configuration examples, compatibility boundaries, and the full
  code layout.
- [docs/auto-https.en.md](docs/auto-https.en.md): automatic HTTPS, local CA,
  HTTP-01, DNS-01 hooks, certificate renewal, and troubleshooting.
- [docs/wasm.en.md](docs/wasm.en.md): WASM content handler configuration,
  resource limits, core module ABI v1, and a minimal example.
- [docs/script.en.md](docs/script.en.md): built-in JavaScript (Boa) and Rhai
  content handlers, handler contract, limits, and adding languages.

## CI and Releases

The repository provides the following automation:

- `.github/workflows/ci.yml`: runs `cargo fmt`, Clippy, the full test suite, and
  a release packaging check on pushes to `main`, pull requests, and manual
  dispatches.
- `.github/workflows/release.yml`: on a `v*` tag push or manual dispatch,
  builds Linux, macOS, and Windows binaries, creates platform-specific
  `tar.gz` or `zip` release archives plus `SHA256SUMS`, and creates or updates
  a GitHub Release.
- `scripts/ci.sh`: runs the same formatting, lint, test, and release build
  checks locally.
- `scripts/package-release.sh`: creates a platform archive containing the
  binary, default configuration, static pages, log directory, and
  documentation. Windows targets produce a `zip` containing `starling.exe`;
  macOS/Linux targets produce `tar.gz` by default.

The release tag must match the version in `Cargo.toml`:

```bash
git tag v0.2.1
git push origin v0.2.1
```

Build a package locally:

```bash
cargo build --release --locked
scripts/package-release.sh --version 0.2.1
```

The target platform and archive format can also be selected explicitly:

```bash
scripts/package-release.sh \
  --version 0.2.1 \
  --target aarch64-apple-darwin \
  --archive-format tar.gz

scripts/package-release.sh \
  --version 0.2.1 \
  --target x86_64-pc-windows-msvc \
  --archive-format zip
```

## Compatibility Notes

Starling primarily targets the configuration and runtime behavior of Nginx
1.31.9. HTTP/3 has an initial `quinn` + `h3` implementation covering
`listen ... quic`, TLSv1.3 with ALPN `h3`, request/response mapping, streaming
request bodies, request/response trailers, HTTP 103, HTTP/3 client
certificates and `ssl_ocsp`, automatic Alt-Svc injection, and QUIC
server-config hot reload during reload/ACME renewal; explicit `http3 off`
closes the corresponding QUIC listener. It does not yet support 0-RTT or
multi-endpoint UDP distribution. All QUIC datagrams in the single-process
runtime go through one quinn endpoint driver; adding Tokio threads does not
create independent receive paths. Other explicit boundaries include dynamic
modules, the mail module, the native multi-worker master model, and some
advanced Nginx module details.

When a configuration contains an unimplemented directive, Starling reports a
clear error during configuration validation whenever possible instead of
silently ignoring it and producing hard-to-diagnose runtime behavior. See
[FEATURES.en.md](FEATURES.en.md#compatibility-boundaries) for details.

## HTTP Performance Baseline

The following results come from loopback comparisons on the same host; they are
not cross-machine or public-network benchmarks. The test system used an AMD
Ryzen 7 9700X (16 logical CPUs), Linux `7.0.0-44-generic`, and 16 GiB of memory.
Except for protocol differences, both sides disabled access logging and served
the same set of static files. Nginx was built from local source as `1.31.9`
with `OpenSSL 3.5.5`, with both `--with-http_v2_module` and
`--with-http_v3_module` enabled.

### HTTP/1.1 and HTTP/2 (h2c)

This group uses cleartext TCP to isolate HTTP stack overhead; HTTP/2 uses
prior-knowledge `h2c`. Small HTTP/1.1 responses use 128 connections and large
responses use 16 connections, with 3 rounds of 5 seconds each. Small HTTP/2
responses use 64 connections with 16 streams per connection and 500,000
requests per round; 8 MiB downloads use 64 connections with 4 streams per
connection and 1024 requests per round. HTTP/2 p50/p99 values come from
per-request `h2load` logs. HTTP/1.1 warms up for 1 second per group; HTTP/2
warmup rounds use 10% of the requests per round. Results are the median of 3
rounds.

| Scenario | Implementation | Request throughput (req/s) | Transfer throughput (GiB/s) | p50 (ms) | p99 (ms) | Failures |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| HTTP/1.1 small response | Starling | 1,217,725.45 | - | 0.080 | 0.327 | 0 |
| HTTP/1.1 small response | Nginx 1.31.9 | 1,378,789.48 | - | 0.046 | 0.107 | 0 |
| HTTP/1.1 proxy small (keepalive) | Starling | 495,711.25 | - | 0.221 | 0.764 | 0 |
| HTTP/1.1 proxy small (keepalive) | Nginx 1.31.9 | 840,255.64 | - | 0.096 | 2.310 | 0 |
| HTTP/1.1 8 MiB download | Starling | 6,771.99 | 52.91 | 1.650 | 5.880 | 0 |
| HTTP/1.1 8 MiB download | Nginx 1.31.9 | 6,743.30 | 52.68 | 1.680 | 5.850 | 0 |
| HTTP/2 small response | Starling | 870,690.30 | - | 0.912 | 2.696 | 0 |
| HTTP/2 small response | Nginx 1.31.9 | 854,548.93 | - | 0.884 | 1.485 | 0 |
| HTTP/2 proxy small (keepalive) | Starling | 186,592.02 | - | 3.456 | 23.608 | 0 |
| HTTP/2 proxy small (keepalive) | Nginx 1.31.9 | 109,673.82 | - | 2.669 | 62.719 | 0 |
| HTTP/2 8 MiB download | Starling | 5,788.97 | 45.25 | 32.708 | 84.690 | 0 |
| HTTP/2 8 MiB download | Nginx 1.31.9 | 3,216.39 | 25.16 | 46.519 | 113.122 | 0 |

On Linux cleartext TCP with `sendfile on`, this path sends DATA directly
through the kernel `sendfile` from h2 and combines frame headers with the body
using `MSG_MORE` + `TCP_CORK`. TLS, UNIX sockets, non-Linux platforms, or
`sendfile off` automatically fall back to the memory read path. H1/H2 and H3
use different transport stacks, so ratios from one protocol should not be
extrapolated to another.

Reproduction command:

```bash
scripts/bench-compare.sh
```

### HTTP/3/QUIC

Starling uses `quinn` + `h3`; Nginx enables `--with-http_v3_module`. Both use
TLSv1.3 and ALPN `h3`. Small responses use a 5-byte static file with 8 QUIC
connections and 16 concurrent requests per connection. Large responses use an
8 MiB static file with 8 QUIC connections and 4 concurrent requests per
connection. Each group warms up for 1 second, then runs 3 independent rounds of
5 seconds and takes the median. Client connections are re-established for each
round so connection-level keep-alive limits do not distort throughput.

| Scenario | Implementation | Request throughput (req/s) | Transfer throughput (GiB/s) | p50 (ms) | p99 (ms) | Failures |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| HTTP/3 small response | Starling `quinn` + `h3` | 122,647 | - | 1.054 | 1.231 | 0 |
| HTTP/3 small response | Nginx 1.31.9 | 166,581 | - | 0.622 | 2.105 | 0 |
| HTTP/3 8 MiB download | Starling `quinn` + `h3` | 190.82 | 1.491 | 167.483 | 171.169 | 0 |
| HTTP/3 8 MiB download | Nginx 1.31.9 | 108.16 | 0.845 | 244.966 | 790.959 | 0 |

These results show different path characteristics. For small responses, Nginx
single-core request throughput is about 1.36x Starling, but Starling has lower
p99 latency. For 8 MiB downloads, Starling throughput is about 1.76x Nginx and
p99 is also substantially lower. The results do not generalize to public
networks, multiple processes, or lossy links. The current Starling QUIC
endpoint uses one receive driver in the single-process runtime, so
multi-endpoint UDP distribution, 0-RTT, and long-lived connection reuse still
need dedicated testing.

The reproducible client is in [examples/h3load.rs](examples/h3load.rs). Example
command:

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

## License

Starling is licensed under the Apache License, Version 2.0. See
[LICENSE](LICENSE) for the full license text.

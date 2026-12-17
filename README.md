# Starling

[简体中文](README.md) | [English](README.en.md)

Starling 是一个使用 Rust 编写的 Nginx 兼容服务器，覆盖 Web 服务、四层（Stream）
反向代理和邮件代理。它直接读取 Nginx 风格配置，并保留 `nginx` 风格的命令行、
PID、信号与配置重载方式。

Starling 仍在持续开发，不声称覆盖 Nginx 全部模块；生产使用前请用实际配置执行
`-t` 并完成集成验证。

项目目标不是简单复刻接口，而是在 Rust/Tokio 异步运行时上实现一套可维护、
可验证、兼容常见 Nginx 配置的服务器核心。完整功能与兼容性边界见
[FEATURES.md](FEATURES.md)。

## 目录

- [核心特性](#核心特性)
- [快速开始](#快速开始)
- [自动 HTTPS](#自动-https)
- [文档](#文档)
- [兼容性与限制](#兼容性与限制)
- [性能基线](#性能基线)
- [开发与测试](#开发与测试)
- [许可证](#许可证)

## 核心特性

- **Nginx 风格配置**：支持引号、变量、嵌套块、`include`、`map`、`geo`、
  `split_clients`、`location`、`rewrite`、`if` 与多级作用域继承；保留
  `nginx` 风格的 CLI、PID、信号和 reload。
- **现代 HTTP 与 TLS**：HTTP/1.0、HTTP/1.1、HTTP/2、HTTP/3/QUIC、TLS ALPN、
  keep-alive、chunked、trailer、PROXY protocol v1/v2、`Expect: 100-continue`。
- **静态与内容处理**：静态文件、Range、autoindex、gzip/gunzip、`try_files`、
  `error_page`、SSI、响应替换、WebDAV、用户 ID。
- **反向代理与网关**：HTTP/HTTPS upstream、gRPC、FastCGI、uWSGI、SCGI、
  Memcached、负载均衡、重试、连接复用、动态上游变量。
- **缓存与流式处理**：代理/CGI 磁盘缓存、stale/background update、请求/响应
  缓冲、临时文件、Range、背压式流式正文转发。
- **访问与安全**：Basic Auth、子请求鉴权、allow/deny、限流、防盗链、URL 签名、
  客户端 TLS 证书、CRL、OCSP Stapling。
- **Stream 与邮件代理**：TCP/UDP/UNIX socket、TLS 终止、SNI 路由、PROXY
  protocol、连接限流与半关闭控制；SMTP/POP3/IMAP `mail {}` 配置、`auth_http`
  认证、STARTTLS/隐式 TLS。
- **自动 HTTPS**：默认开启，自动生成本地开发证书；公网域名通过 ACME 自动申请
  与续期，支持 HTTP-01 和通用 DNS-01 hook，通配符域名使用 DNS-01。
- **可扩展 content handler**：内置 WASM、JavaScript（Boa）与 Rhai；当前主要
  支持 content handler，过滤/流式/进程隔离模式仍受限，见
  [docs/wasm.md](docs/wasm.md) 与 [docs/script.md](docs/script.md)。

## 快速开始

### 环境要求

- 支持 Rust 2024 Edition 的 Rust 工具链。
- Linux 发布构建可选 musl 静态目标，不依赖 glibc 与 OpenSSL。

### 构建

```bash
cargo build --release --locked
```

生成的可执行文件：

```text
target/release/starling
```

TLS、证书加载与验证、OCSP 以及自动 HTTPS/ACME 均使用纯 Rust 实现，发布二进制
不依赖 OpenSSL、`libssl` 或 `libcrypto`。

可选 musl 静态构建：

```bash
rustup target add x86_64-unknown-linux-musl
sudo apt-get install musl-tools  # Debian/Ubuntu
CC_x86_64_unknown_linux_musl=musl-gcc \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc \
cargo build --release --locked --target x86_64-unknown-linux-musl
scripts/package-release.sh --version "$VERSION" --target x86_64-unknown-linux-musl
```

运行测试：

```bash
cargo test --all-targets
```

### Docker 镜像

仓库根目录的 `Dockerfile` 使用 Rust 多阶段构建，生成只包含运行时的 Debian
精简镜像：

```bash
docker build \
    --build-arg STARLING_VERSION="$VERSION" \
    -t "bindoffice/starling:$VERSION" \
    .
```

镜像内置 `/usr/local/bin/starling-entrypoint`。挂载
`/etc/starling/templates/starling.conf` 和 `/etc/starling/templates/conf.d/*.conf`
后，启动时会用环境变量替换模板中的 `${DOMAIN}` 和 `${ACME_EMAIL}`，再执行
Starling。自动证书目录应持久化到 `/var/lib/starling/auto_https`。

### 最小配置

```bash
mkdir -p conf
```

创建 `conf/starling.conf`：

```nginx
auto_https off;   # Starling 扩展指令；Nginx 原生无此指令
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

> 除 `auto_https` 外，其余配置保持 Nginx 风格，可直接参考 Nginx 文档。

### 校验并启动

```bash
./target/release/starling -t -p "$PWD" -c conf/starling.conf
./target/release/starling -p "$PWD" -c conf/starling.conf -g 'daemon off;'
```

另一个终端验证：

```bash
curl http://127.0.0.1:8080/
```

## 自动 HTTPS

`auto_https` 是 Starling 扩展指令，默认开启。当 server 监听默认 `http_port=80`
时可以省略该指令；Starling 会默认增加 HTTPS 监听，并为公网普通域名使用 HTTP-01。

### HTTP-01（普通域名）

前置条件：域名 DNS 已指向本机，80/443 可从公网访问，监听 80/443 需要 root 或
`CAP_NET_BIND_SERVICE`。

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

### DNS-01（通配符域名）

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

完整 DNS hook 契约、配置项与排障说明见 [docs/auto-https.md](docs/auto-https.md)。

## 文档

- [FEATURES.md](FEATURES.md)：已实现功能、构建运行、配置示例、兼容性边界与
  完整代码结构。
- [docs/module-overview.md](docs/module-overview.md)：模块职责、请求处理主链路
  与运行时配置切换机制。
- [docs/auto-https.md](docs/auto-https.md)：自动 HTTPS、本地 CA、HTTP-01、
  DNS-01 hook、证书续期与排障。
- [docs/wasm.md](docs/wasm.md)：WASM content handler 配置、资源限制、
  core module ABI v1 与最小示例。
- [docs/script.md](docs/script.md)：内置 JavaScript（Boa）与 Rhai content
  handler、脚本接口、限制与多语言扩展方式。
- [docs/mail.md](docs/mail.md)：SMTP/POP3/IMAP 邮件代理、`auth_http` 契约、
  TLS/STARTTLS、PROXY protocol 与配置示例。

## 兼容性与限制

Starling 以 Nginx 1.31.9 的配置与运行行为作为主要参考。

已支持的重点兼容项：

- HTTP/3（`quinn` + `h3`）：`listen ... quic`、TLSv1.3/ALPN `h3`、请求/响应
  映射、流式请求正文、trailers、HTTP 103、客户端证书、`ssl_ocsp`、自动
  Alt-Svc 注入，以及 reload/ACME 续期时的 QUIC server config 热更新。
- QUIC 监听可在 reload 中新增、移除、重绑定 QUIC-only listener；`http3 off`
  可关闭对应 listener，之后可重新启用。
- `listen ... quic reuseport` 时每个 worker shard 建立独立 endpoint 与收包路径；
  未启用 `reuseport` 时由单个 shard 驱动。0-RTT 仍保持关闭。
- Nginx 1.31.5+ predicate locations、`open_file_cache` 的 `min_uses`、
  `open_file_cache_errors` 长尾语义已支持；`open_file_cache_events` 在不可用
  平台回退到 `open_file_cache_valid` 周期检查。
- WASM 与脚本 content handler 已支持；过滤/流式/进程隔离模式仍受限。
- 自动 HTTPS 已支持 HTTP-01 与 DNS-01；TLS-ALPN-01 尚未实现。

明确暂缓或忽略：

- 原生多 worker master 模型与 C ABI 动态模块暂缓；`load_module` 会接受并
  告警忽略。
- 无法安全等价实现的配置会在 `-t` 阶段明确失败；仅为迁移保留的兼容入口可能
  被接受但忽略，部分输出 `[warn]`。

完整分类与逐项边界见 [FEATURES.md](FEATURES.md#兼容性边界)。

## 性能基线

以下结果均来自同宿主机 loopback 对照，不是跨机器或公网基准。测试环境：
AMD Ryzen 7 9700X（16 逻辑 CPU）、Linux `7.0.0-44-generic`、16 GiB 内存；
两边均关闭 access log 并服务同一组静态文件。Nginx 使用本机源码构建的
`1.31.9 + OpenSSL 3.5.5`，同时启用 `--with-http_v2_module` 与
`--with-http_v3_module`。HTTP/1.1 与 HTTP/2 数据于 2026-12-07 重跑，gzip
场景于 2026-12-08 压测；HTTP/3 数据来自独立的 QUIC 传输栈测试。

可复现命令：

```bash
scripts/bench-compare.sh
```

HTTP/3 客户端示例位于 [examples/h3load.rs](examples/h3load.rs)：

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
<summary>HTTP/1.1 与 HTTP/2（h2c）完整数据</summary>

本组使用明文 TCP，以隔离 HTTP 协议栈开销；HTTP/2 采用 prior-knowledge `h2c`。
HTTP/1.1 小响应使用 128 个连接，大响应使用 16 个连接，每组 3 轮、每轮 5 秒。
HTTP/2 小响应使用 64 个连接、每连接 16 个 stream、每轮 50 万请求；8 MiB 下载
使用 64 个连接、每连接 4 个 stream、每轮 1024 请求。HTTP/2 的 p50/p99 来自
`h2load` 单请求日志。HTTP/1.1 每组预热 1 秒，HTTP/2 预热轮使用每轮请求数的
10%，结果取 3 轮中位数。

| 场景 | 实现 | 请求吞吐 (req/s) | 相对 Nginx | p50 (ms) | p99 (ms) | 失败 |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| HTTP/1.1 小响应 | Starling | 1,270,181.49 | 91.85% | 0.047 | 0.259 | 0 |
| HTTP/1.1 小响应 | Nginx 1.31.9 | 1,382,862.19 | 100.00% | 0.047 | 0.108 | 0 |
| HTTP/1.1 proxy small（keepalive） | Starling | 686,129.41 | 82.50% | 0.129 | 1.400 | 0 |
| HTTP/1.1 proxy small（keepalive） | Nginx 1.31.9 | 831,664.80 | 100.00% | 0.101 | 1.660 | 0 |
| HTTP/1.1 8 MiB 下载 | Starling | 7,104.07 | 108.23% | 1.650 | 4.880 | 0 |
| HTTP/1.1 8 MiB 下载 | Nginx 1.31.9 | 6,563.83 | 100.00% | 1.700 | 6.530 | 0 |
| HTTP/2 小响应 | Starling | 943,282.32 | 113.39% | 0.730 | 1.987 | 0 |
| HTTP/2 小响应 | Nginx 1.31.9 | 831,923.22 | 100.00% | 0.908 | 1.542 | 0 |
| HTTP/2 proxy small（keepalive） | Starling | 311,942.01 | 322.07% | 1.744 | 7.901 | 0 |
| HTTP/2 proxy small（keepalive） | Nginx 1.31.9 | 96,855.98 | 100.00% | 2.312 | 78.008 | 0 |
| HTTP/2 8 MiB 下载 | Starling | 5,750.29 | 176.63% | 27.557 | 94.204 | 0 |
| HTTP/2 8 MiB 下载 | Nginx 1.31.9 | 3,255.50 | 100.00% | 44.646 | 115.661 | 0 |

该路径在 Linux 明文 TCP 且 `sendfile on` 时由 h2 直接通过内核 `sendfile` 发送
DATA，并用 `MSG_MORE` + `TCP_CORK` 合并帧头与正文；TLS、UNIX socket、非 Linux
平台或 `sendfile off` 会自动回退到内存读取路径。H1/H2 与 H3 使用不同传输栈，
不能把某一协议的倍率直接外推到其他协议。

</details>

<details>
<summary>gzip HTTP/1.1 与 HTTP/2（h2c）数据</summary>

为覆盖压缩热路径，对照脚本增加 `h1-gzip` 与 `h2-gzip` 场景。两侧均显式启用
`gzip on`、`gzip_comp_level 5`、`gzip_min_length 1024`、`gzip_types text/plain`
和 `gzip_vary on`；请求为 16 KiB 可压缩文本，并携带 `Accept-Encoding: gzip`。
启动压测前会用 `curl` 检查 `Content-Encoding: gzip`，解压响应后与源文件逐字节
比对。HTTP/1.1 使用 128 个连接、3 轮、每轮 5 秒；HTTP/2 每轮 10 万请求，使用
64 个连接、每连接 16 个 stream，取 3 轮中位数。测试体压缩后为 52 字节，因此该组
主要比较压缩 CPU 与 HTTP 发送路径开销，压缩比不代表真实业务内容。

| 场景 | 实现 | 请求吞吐 (req/s) | 相对 Nginx | p50 (ms) | p99 (ms) | 失败 |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| HTTP/1.1 gzip 16 KiB | Starling | 419,590.99 | 130.36% | 0.190 | 2.040 | 0 |
| HTTP/1.1 gzip 16 KiB | Nginx 1.31.9 | 321,859.06 | 100.00% | 0.420 | 0.802 | 0 |
| HTTP/2 gzip 16 KiB | Starling | 534,219.43 | 323.92% | 1.435 | 4.302 | 0 |
| HTTP/2 gzip 16 KiB | Nginx 1.31.9 | 164,920.98 | 100.00% | 5.425 | 8.096 | 0 |

开启 gzip 后两种实现的小响应吞吐都会明显下降，说明压缩本身是独立的热路径成本。
本轮中 Starling 在 HTTP/1.1 的请求吞吐更高但 p99 高于 Nginx，在 HTTP/2 的吞吐和
p99 都更优；该结论只适用于上述固定测试体和压缩参数。

</details>

<details>
<summary>HTTP/3/QUIC 完整数据</summary>

Starling 使用 `quinn` + `h3`，Nginx 启用 `--with-http_v3_module`；两边均使用
TLSv1.3 和 ALPN `h3`。小响应为 5 字节静态文件，使用 8 个 QUIC 连接、每连接
16 个并发请求；大响应为 8 MiB 静态文件，使用 8 个 QUIC 连接、每连接 4 个并发
请求。每组先预热 1 秒，再独立运行 3 轮、每轮 5 秒，取中位数；每轮重新建立
客户端连接，避免把连接级保活限制混入吞吐结果。

| 场景 | 实现 | 请求吞吐 (req/s) | 相对 Nginx | p50 (ms) | p99 (ms) | 失败 |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| HTTP/3 小响应 | Starling `quinn` + `h3` | 168,330.06 | 104.50% | 0.758 | 0.866 | 0 |
| HTTP/3 小响应 | Nginx 1.31.9 | 161,078.68 | 100.00% | 0.634 | 2.173 | 0 |
| HTTP/3 8 MiB 下载 | Starling `quinn` + `h3` | 190.57 | 177.46% | 167.532 | 194.332 | 0 |
| HTTP/3 8 MiB 下载 | Nginx 1.31.9 | 107.39 | 100.00% | 234.848 | 961.276 | 0 |

这组数据体现的是两个实现不同的路径特征：小响应下 Starling 的请求吞吐约为
Nginx 的 1.04 倍，且 p99 更低；8 MiB 下载下 Starling 的吞吐约为 Nginx 的
1.77 倍，p99 也明显更低。当前 Starling 只有显式启用 `reuseport`
时才为每个 worker shard 建立独立 QUIC 收包路径；本表仍刻意固定为单 shard，
尚未覆盖多 shard UDP 分发。0-RTT 和长时间连接复用仍需后续专项测试。

</details>

以上结果不能外推为公网、多 worker 或带丢包网络下的普遍结论。

## 开发与测试

```bash
cargo test --all-targets
scripts/bench-compare.sh   # 性能对照，可选
```

启用提交前 CI 检查：

```bash
git config core.hooksPath .githooks
```

启用后，每次提交都会运行 `scripts/ci.sh`，任一检查失败都会阻止提交。

## 许可证

Starling 使用 Apache License 2.0 授权，完整条款见 [LICENSE](LICENSE)。

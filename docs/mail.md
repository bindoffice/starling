# Mail 代理

[English](mail.en.md)

Starling 支持 Nginx 风格的 `mail {}` 上下文，可作为 SMTP、POP3 和 IMAP
认证代理：它先接收客户端会话，通过 `auth_http` 请求应用鉴权，再根据认证响应
连接真实邮件后端，并双向转发原始协议会话。

## 支持范围

- SMTP、POP3、IMAP 独立 server，支持 TCP 和 UNIX domain socket 监听。
- `listen ... ssl` 隐式 TLS，以及 SMTP/IMAP `STARTTLS`、POP3 `STLS`。
- `starttls off|on|only`；`only` 会在 TLS 建立前禁用明文认证。
- `plain`、`login`、`apop`、`cram-md5`、`external` 和 `none` 认证方式。
  `apop` 仅用于 POP3，`none` 仅用于 SMTP。
- 明文 HTTP 或 UNIX socket 的 `auth_http`；支持 `auth_http_header`、
  `auth_http_timeout`、`auth_http_pass_client_cert` 和 `Auth-Wait` 重试。
- 多证书、私钥口令、TLS 协议/密码套件、客户端证书与 CRL、
  `ssl_verify_client`、`ssl_verify_depth`、TLS session cache/tickets。
- `resolver` 反向 DNS、`set_real_ip_from`、监听级和上游级 PROXY protocol。
- SMTP `XCLIENT`/`proxy_smtp_auth`、协议 capabilities、客户端缓冲区、
  SMTP greeting delay、连接/代理超时、`max_errors` 和独立 `error_log`。
- 配置 reload 后新连接使用新配置；已有邮件会话继续使用旧快照。

## 配置示例

下面的示例同时提供 SMTP、IMAP 和 POP3 入口。证书路径、认证服务和邮件后端
地址需要替换为实际值。

```nginx
auto_https off;

events {}

mail {
    auth_http http://127.0.0.1:8080/mail/auth;
    auth_http_header X-Application starling-mail;
    auth_http_timeout 5s;

    server_name mail.example.com;
    timeout 60s;
    proxy_timeout 1h;
    resolver 127.0.0.1 valid=30s;

    server {
        listen 25;
        protocol smtp;
        smtp_auth plain login;
        smtp_greeting_delay 500ms;
    }

    server {
        listen 143;
        protocol imap;
        imap_auth plain login;
        starttls on;
        ssl_certificate conf/certs/mail.crt;
        ssl_certificate_key conf/certs/mail.key;
    }

    server {
        listen 110;
        protocol pop3;
        pop3_auth plain apop;
        starttls only;
        ssl_certificate conf/certs/mail.crt;
        ssl_certificate_key conf/certs/mail.key;
    }
}

http {
    server {
        listen 8080;

        location = /mail/auth {
            # 生产环境应由应用或 auth_request 后端实现。
            add_header Auth-Status OK;
            add_header Auth-Server 127.0.0.1;
            add_header Auth-Port 993;
            return 204;
        }
    }
}
```

该示例中的 `http` 认证端点是占位实现，所有协议都会返回同一个后端端口。
实际部署时应根据 `Auth-Protocol`、`Auth-User` 和其他请求头选择对应后端，
并在失败时返回明确的 `Auth-Status`。

隐式 TLS 使用 `listen 465 ssl`、`listen 993 ssl` 或 `listen 995 ssl`。
SMTP、IMAP 的 STARTTLS 和 POP3 的 STLS 复用同一组 TLS 指令。

## auth_http 契约

Starling 对 `auth_http` 地址发起 `GET <uri> HTTP/1.0` 请求，并发送以下
请求头：

| 请求头 | 含义 |
| --- | --- |
| `Auth-Method` | `plain`、`login`、`apop`、`cram-md5`、`external` 或 `none` |
| `Auth-User`、`Auth-Pass` | 客户端用户名和密码；`external` 可能不包含密码 |
| `Auth-Salt` | APOP/CRAM-MD5 使用的 challenge |
| `Auth-Protocol` | `smtp`、`pop3` 或 `imap` |
| `Auth-Login-Attempt` | 当前认证尝试次数，`Auth-Wait` 后会递增 |
| `Client-IP`、`Client-Host` | 客户端地址；`Client-Host` 在配置 `resolver` 后用于 SMTP |
| `Proxy-Protocol-*` | 上游 PROXY protocol 解析出的地址和端口 |
| `Auth-SMTP-Helo`、`Auth-SMTP-From`、`Auth-SMTP-To` | SMTP `none` 认证会话信息 |
| `Auth-SSL*` | TLS 协议、密码套件、客户端证书验证结果和证书信息 |

`Auth-SSL-Cert` 仅在启用 `auth_http_pass_client_cert on` 时发送。用户名、
密码和控制字符会按 Nginx mail auth 请求格式转义。

成功响应至少需要：

```http
HTTP/1.1 204 No Content
Auth-Status: OK
Auth-Server: 127.0.0.1
Auth-Port: 143
```

`Auth-Server` 和 `Auth-Port` 是建立后端连接的目标。认证服务还可以返回
`Auth-User`、`Auth-Pass` 替换客户端凭据。需要延迟重试时返回：

```http
HTTP/1.1 200 OK
Auth-Status: WAIT
Auth-Wait: 1
```

认证失败时返回非 `OK`、非 `WAIT` 的 `Auth-Status`，并可通过
`Auth-Error-Message` 和 `Auth-Error-Code` 提供客户端错误文本及 SMTP 状态码：

```http
HTTP/1.1 200 OK
Auth-Status: Invalid login
Auth-Error-Code: 535 5.7.8
Auth-Error-Message: Invalid credentials
```

Starling 以 `Auth-Status` 响应头判断认证结果，不依赖 HTTP 状态码本身。

## PROXY protocol 与真实客户端地址

监听级 `listen ... proxy_protocol` 接收来自前置负载均衡器的 PROXY protocol
头。只有对端地址匹配 `set_real_ip_from` 时，解析出的客户端地址才会用于
`Client-IP`、日志和上游 PROXY protocol；否则保留实际传输对端地址。

向邮件后端发送 PROXY protocol 使用：

```nginx
mail {
    proxy_protocol v2;
    # ...
}
```

`proxy_protocol off|on|v2` 可配置在 mail 或 server 作用域。

## 兼容性边界

- `auth_http` 只支持明文 `http://` 或 `unix:` 地址，不支持 HTTPS 认证服务。
- UNIX domain socket 上的 mail 监听不能与 `ssl` 同时使用。
- 邮件后端由 `Auth-Server`/`Auth-Port` 指定并通过 TCP 连接；认证结果和
  原始邮件协议会话分别处理。
- 与全局 TLS 边界一致，rustls 不支持的旧协议、遗留密码套件和
  `ssl_conf_command` 会在配置期告警或明确报错。
- 未实现的 mail 指令会在 `-t` 阶段报错，不会被静默忽略。

完整的 Nginx 配置兼容范围以 [FEATURES.md](../FEATURES.md) 为准。

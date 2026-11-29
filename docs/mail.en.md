# Mail Proxying

[简体中文](mail.md)

Starling supports an Nginx-style `mail {}` context and can act as an SMTP,
POP3, and IMAP authentication proxy. It accepts the client session, asks an
application for authorization through `auth_http`, connects to the real mail
backend from the response, and forwards the original protocol session in both
directions.

## Supported Features

- Independent SMTP, POP3, and IMAP servers over TCP and UNIX domain sockets.
- Implicit TLS with `listen ... ssl`, plus SMTP/IMAP `STARTTLS` and POP3
  `STLS`.
- `starttls off|on|only`; `only` disables cleartext authentication before TLS.
- `plain`, `login`, `apop`, `cram-md5`, `external`, and `none`
  authentication. `apop` is POP3-only and `none` is SMTP-only.
- `auth_http` over plaintext HTTP or a UNIX socket, with `auth_http_header`,
  `auth_http_timeout`, `auth_http_pass_client_cert`, and `Auth-Wait` retries.
- Multiple certificates, encrypted private-key passwords, TLS
  protocols/ciphers, client certificates and CRLs, `ssl_verify_client`,
  `ssl_verify_depth`, and TLS session cache/tickets.
- Reverse DNS through `resolver`, `set_real_ip_from`, and listener/upstream
  PROXY protocol.
- SMTP `XCLIENT`/`proxy_smtp_auth`, protocol capabilities, client buffers,
  SMTP greeting delay, connection/proxy timeouts, `max_errors`, and per-server
  `error_log`.
- New connections use the new configuration after a reload; existing mail
  sessions keep using the previous snapshot.

## Configuration Example

The following example exposes SMTP, IMAP, and POP3. Replace the certificate
paths, authentication service, and mail backend addresses with real values.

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
            # Production deployments should use an application or auth backend.
            add_header Auth-Status OK;
            add_header Auth-Server 127.0.0.1;
            add_header Auth-Port 993;
            return 204;
        }
    }
}
```

The HTTP authentication endpoint above is a placeholder and returns the same
backend port for every protocol. A real deployment should select the backend
from `Auth-Protocol`, `Auth-User`, and the other request headers, and return an
explicit `Auth-Status` on failure.

Implicit TLS uses `listen 465 ssl`, `listen 993 ssl`, or `listen 995 ssl`.
SMTP and IMAP STARTTLS and POP3 STLS use the same TLS directives.

## auth_http Contract

Starling sends `GET <uri> HTTP/1.0` to the `auth_http` address with these
request headers:

| Request header | Meaning |
| --- | --- |
| `Auth-Method` | `plain`, `login`, `apop`, `cram-md5`, `external`, or `none` |
| `Auth-User`, `Auth-Pass` | Client user name and password; `external` may omit the password |
| `Auth-Salt` | APOP/CRAM-MD5 challenge |
| `Auth-Protocol` | `smtp`, `pop3`, or `imap` |
| `Auth-Login-Attempt` | Current attempt number; incremented after `Auth-Wait` |
| `Client-IP`, `Client-Host` | Client address; `Client-Host` is used for SMTP when `resolver` is configured |
| `Proxy-Protocol-*` | Addresses and ports parsed from upstream PROXY protocol |
| `Auth-SMTP-Helo`, `Auth-SMTP-From`, `Auth-SMTP-To` | SMTP session data for `none` authentication |
| `Auth-SSL*` | TLS protocol, cipher, client-certificate verification result, and certificate information |

`Auth-SSL-Cert` is sent only when `auth_http_pass_client_cert on` is enabled.
User names, passwords, and control characters are escaped according to the
Nginx mail auth request format.

A successful response must contain at least:

```http
HTTP/1.1 204 No Content
Auth-Status: OK
Auth-Server: 127.0.0.1
Auth-Port: 143
```

`Auth-Server` and `Auth-Port` identify the backend connection. The
authentication service may also return `Auth-User` and `Auth-Pass` to replace
the client credentials. To delay and retry, return:

```http
HTTP/1.1 200 OK
Auth-Status: WAIT
Auth-Wait: 1
```

For failure, return an `Auth-Status` other than `OK` or `WAIT`. Optional
`Auth-Error-Message` and `Auth-Error-Code` headers provide the client error text
and SMTP status code:

```http
HTTP/1.1 200 OK
Auth-Status: Invalid login
Auth-Error-Code: 535 5.7.8
Auth-Error-Message: Invalid credentials
```

Starling uses the `Auth-Status` header to determine the result; the HTTP status
code itself is not used for authentication success.

## PROXY Protocol and Real Client Addresses

Listener-level `listen ... proxy_protocol` accepts a PROXY protocol header from
a fronting load balancer. The parsed client address is used for `Client-IP`,
logs, and the upstream PROXY protocol only when the transport peer matches
`set_real_ip_from`; otherwise Starling keeps the actual transport peer address.

To send PROXY protocol to mail backends:

```nginx
mail {
    proxy_protocol v2;
    # ...
}
```

`proxy_protocol off|on|v2` can be set in the mail or server scope.

## Compatibility Boundaries

- `auth_http` supports only plaintext `http://` or `unix:` endpoints, not HTTPS
  authentication services.
- A UNIX domain mail listener cannot be combined with `ssl`.
- The mail backend is selected by `Auth-Server`/`Auth-Port` and connected over
  TCP; authentication and the original mail protocol session are handled
  separately.
- Consistent with the global TLS boundary, legacy protocols, legacy cipher
  suites, and `ssl_conf_command` that rustls cannot support are warned about
  or rejected during configuration validation.
- Unimplemented mail directives fail during `-t` validation instead of being
  silently ignored.

See [FEATURES.en.md](../FEATURES.en.md) for the complete Nginx configuration
compatibility scope.

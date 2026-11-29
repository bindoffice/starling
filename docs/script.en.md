# Script content handler

[简体中文](script.md) | [English](script.en.md)

Starling can run JavaScript or Rhai scripts directly as a location-scoped
content handler without Node.js, Deno, or an external CGI process.

Built-in runtimes:

| Extension | Language | Runtime |
| --- | --- | --- |
| `.js`, `.mjs`, `.cjs` | JavaScript | [Boa](https://github.com/boa-dev/boa) |
| `.rhai` | Rhai | [Rhai](https://github.com/rhaiscript/rhai) |

## Design

Scripts use the same request boundary as the WASM content handler, but they run
through language-specific adapters:

```text
nginx configuration
  -> ScriptConfig (path, handler, phase, limits, instance pool)
  -> ScriptModule (source, SHA-1, language adapter)
  -> ScriptRequest (shared JSON data model)
  -> Boa / Rhai adapter
  -> ScriptResponse (shared validation and HTTP mapping)
```

The configuration model, request object, response validation, logging, and
resource limits are engine-independent. A new language only needs syntax
validation, execution, and value conversion adapters. Scripts cannot set
framing headers directly, and every call runs in `spawn_blocking` with a
location-scoped concurrency semaphore. Rhai is compiled and Boa is syntax
checked while loading configuration, so syntax errors reject `starling -t` and
reloads. Reloads use the existing atomic snapshot model.

## Configuration

```nginx
http {
    script_engine on;

    server {
        listen 8080;

        location /api/js {
            script_module /srv/starling/scripts/api.js;
            script_handler handle;
            script_timeout 100ms;
            script_operation_limit 1000000;
            script_request_body_max 1m;
            script_response_body_max 8m;
            script_max_instances 16;
        }

        location /api/rhai {
            script_module /srv/starling/scripts/api.rhai;
            script_timeout 50ms;
        }
    }
}
```

`script_module`, `script_handler`, and resource directives are inherited by
nested locations. `script_engine` is valid only in `http` context.

| Directive | Default |
| --- | --- |
| `script_engine` | `off` |
| `script_handler` | `handle` |
| `script_phase` | `content` |
| `script_timeout` | `100ms` |
| `script_operation_limit` | `1000000` |
| `script_request_body_max` | `1m` |
| `script_response_body_max` | `8m` |
| `script_max_instances` | `16` |
| `script_isolation` | `in-process` |

Only `script_phase content` and `script_isolation in-process` are implemented.
Request/response filters, streaming bodies, and the process-isolated backend
fail explicitly during configuration validation. `script_module` conflicts
with other content handlers such as `proxy_pass`, gRPC, FastCGI, uWSGI, SCGI,
Memcached, tunnel, WASM, `stub_status`, WebDAV, `empty_gif`, and `flv`.

## Handler contract

The script must define the function named by `script_handler` (`handle` by
default). JavaScript:

```js
function handle(request) {
    return {
        status: 200,
        headers: [
            { name: "Content-Type", value: "text/plain; charset=utf-8" },
        ],
        body: `hello ${request.method} ${request.uri}\n`,
    };
}
```

Rhai:

```rhai
fn handle(request) {
    #{
        status: 200,
        headers: [
            #{ name: "Content-Type", value: "text/plain; charset=utf-8" },
        ],
        body: "hello " + request.method + " " + request.uri + "\n",
    }
}
```

The request object contains `method`, `target`, `uri`, `args`, `version`,
`scheme`, `host`, `remote_addr`, `local_addr`, `headers`, `body`, and
`body_base64`. Headers are ordered `{ name, value }` objects so duplicate
headers are preserved. `body` is a string when the body is valid UTF-8 and
`null` otherwise; `body_base64` is always present.

The returned object requires an integer `status` in `200..=599` (an integral
JavaScript `Number` is also accepted), with optional `headers`, `body`, or
`body_base64`. `body` and `body_base64` are mutually exclusive. Results deeper
than 32 levels or containing cyclic references return a host-generated `500`.
Headers can be an ordered array of `{ name, value }` objects or an object whose
array values represent duplicate headers. The host rejects framing/hop-by-hop
headers and enforces a 64 KiB header limit, 256 header maximum, valid HTTP
token names, and bodyless framing for `204`, `205`, and `304`.

## Runtime limits

- `script_timeout` bounds both instance-slot waiting and one execution.
- `script_operation_limit` drives Boa loop/recursion/stack limits and Rhai
  operation, call-depth, expression-depth, and data-size limits.
- `script_request_body_max` returns `413`; the stricter of this and
  `client_max_body_size` wins.
- `script_response_body_max` rejects oversized responses with a host `500`.
- `script_max_instances` bounds concurrent executions for that configuration.
- Invalid responses, runtime errors, timeouts, and limit failures return a
  predictable `500` and never terminate the worker process.

Boa has no portable per-instruction interruption hook. The host-side timeout
releases the waiting request, but a CPU-bound blocking thread keeps its instance
slot until Boa reaches the configured loop or recursion limit. Do not configure
an unbounded operation limit. Boa heap allocation is also not as precisely
limitable as Wasmtime linear memory. Rhai can check wall-clock time in its
progress callback and can enforce string, array, and map size limits.

In-process script execution is not a hard multi-tenant security boundary. Run
only reviewed scripts until the `script_isolation process` backend exists.

Examples:

- [examples/script/hello.js](../examples/script/hello.js)
- [examples/script/hello.rhai](../examples/script/hello.rhai)

To add another language, extend `ScriptLanguage` and extension inference, add
syntax validation, convert the request JSON to the language value model, call
the configured handler, convert the result to JSON, and map timeout/limit
errors. HTTP mapping, body limits, concurrency, response validation, logging,
and reload behavior remain in the shared script layer.

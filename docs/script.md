# 脚本内容处理器

[简体中文](script.md) | [English](script.en.md)

Starling 可以把 JavaScript 或 Rhai 脚本作为 location 级 content handler
直接运行，不需要 Node.js、Deno 或外部 CGI 进程。

当前内置运行时：

| 文件扩展名 | 语言 | 运行时 |
| --- | --- | --- |
| `.js`、`.mjs`、`.cjs` | JavaScript | [Boa](https://github.com/boa-dev/boa) |
| `.rhai` | Rhai | [Rhai](https://github.com/rhaiscript/rhai) |

## 设计

脚本支持和 WASM 支持共享同一条请求处理边界，但运行模型不同：

```text
nginx 配置
  -> ScriptConfig（路径、handler、阶段、限制、实例池）
  -> ScriptModule（源码、SHA-1、语言适配器）
  -> ScriptRequest（统一 JSON 数据模型）
  -> Boa / Rhai 适配器
  -> ScriptResponse（统一校验和 HTTP 映射）
```

关键设计点：

- 语言由模块扩展名确定，并封装在 `ScriptLanguage` 中。配置、请求模型、
  响应校验、日志和资源限制不绑定具体引擎。
- 每种语言只实现 `validate`、`execute` 和值转换适配器。新增语言不需要
  修改 content handler、HTTP response 映射或配置继承逻辑。
- 脚本返回数据先转换为统一 JSON 模型，再由宿主执行状态码、头部、正文和
  分帧校验。脚本不能直接设置 `Content-Length`、`Transfer-Encoding` 等
  分帧头。
- 每次请求在 `spawn_blocking` 执行，避免阻塞 Tokio worker；并发实例数由
  location 级 semaphore 限制。
- 配置文件加载时编译 Rhai，语法检查 Boa；语法错误会拒绝 `starling -t`
  和 reload，而不是等到首个请求。
- 配置 reload 使用现有快照切换机制。进行中的请求继续使用旧脚本快照，
  新请求使用新快照。

## 配置

脚本必须先在 `http` 上下文启用：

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

`script_module`、`script_handler` 和资源限制指令可由嵌套 location 继承并
覆盖。`script_engine` 只能用于 `http` 上下文。

默认值：

| 指令 | 默认值 |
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

目前只实现 `script_phase content` 和 `script_isolation in-process`。过滤器、
流式正文和进程隔离后端尚未实现，对应配置会在 `starling -t` 时明确失败。

`script_module` 与 `proxy_pass`、`grpc_pass`、FastCGI、uWSGI、SCGI、
Memcached、tunnel、WASM、`stub_status`、WebDAV、`empty_gif` 和 `flv`
等 content handler 冲突。

## 脚本接口

脚本必须定义 `script_handler` 指定的函数，默认名为 `handle`。宿主每次请求
调用一次函数，并传入一个请求对象。

JavaScript：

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

Rhai：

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

### 请求对象

两种语言收到相同字段：

```text
method        HTTP method
target        raw request target
uri           normalized URI/path
args          query string without '?'
version       HTTP version
scheme        http or https
host          request host
remote_addr   remote socket address
local_addr    local socket address
headers       [{ name, value }, ...]，保持顺序并保留重复头
body          请求正文为有效 UTF-8 时的字符串，否则为 null
body_base64   请求正文的 base64，始终存在
```

`headers` 使用数组而不是 map，以保留重复的 `Cookie`、`Set-Cookie` 等头部
和原始顺序。

### 响应对象

脚本返回一个 map/object：

```text
status        必填，整数 200..599（JavaScript 的整数值 Number 也可）
headers       可选
body          可选，UTF-8 字符串
body_base64   可选，二进制正文的 base64
```

`body` 和 `body_base64` 不能同时返回。`headers` 支持两种形式：

返回对象的最大嵌套深度为 32 层，超过限制或出现循环引用会返回宿主侧 `500`。

```js
// 数组形式，可保留重复头
headers: [
    { name: "Set-Cookie", value: "a=1" },
    { name: "Set-Cookie", value: "b=2" },
]

// 对象形式；数组值表示重复头
headers: {
    "Content-Type": "text/plain",
    "Set-Cookie": ["a=1", "b=2"]
}
```

响应头部总大小限制为 64 KiB，最多 256 个头部。头部名称必须是 HTTP token，
值不能包含 CR、LF 和其他非法控制字符。脚本不能设置 `Connection`、
`Content-Length`、`Keep-Alive`、`Proxy-Connection`、`TE`、`Trailer`、
`Transfer-Encoding` 或 `Upgrade`。状态 `204`、`205`、`304` 不能携带正文。

## 资源限制

- `script_timeout` 同时限制等待脚本实例槽位和单次脚本执行时间。
- `script_operation_limit` 是引擎级执行预算。Boa 使用循环迭代/递归/栈限制；
  Rhai 使用 operations、调用深度、表达式深度和数据大小限制。
- `script_request_body_max` 超限返回 `413`。`client_max_body_size` 仍是独立
  上限，更严格的值生效。
- `script_response_body_max` 超限返回宿主侧 `500`。
- `script_max_instances` 限制同一 location 配置下并发执行的脚本数。
- 无效响应、脚本异常、超时或资源限制失败都会返回可预测的 `500`，不会终止
  worker 进程。

### Boa 与 Rhai 的差异

Boa 没有可移植的逐指令中断钩子。`script_timeout` 负责将客户端请求从等待中
释放，`script_operation_limit` 负责让 CPU 密集循环最终退出。超时后阻塞线程
会继续持有实例槽位，直到 Boa 命中循环/递归限制；因此不应把
`script_operation_limit` 设为无界值。Boa 内部堆内存也不像 Wasmtime 线性内存
那样可精确限制。

Rhai 支持 operations 计数和 `on_progress` 回调，宿主可在回调中检查墙钟时间
并真正终止脚本。Rhai 还支持字符串、数组和 map 大小限制。

进程内脚本运行时不是严格的多租户安全边界。应只运行经过审查的脚本；需要
隔离不可信第三方代码时，等待 `script_isolation process` 后端。

## 示例

- [examples/script/hello.js](../examples/script/hello.js)
- [examples/script/hello.rhai](../examples/script/hello.rhai)

## 增加新语言

新增语言适配器的最小步骤：

1. 扩展 `ScriptLanguage` 和扩展名推断。
2. 增加模块编译和语法校验。
3. 把请求 JSON 转换为该语言的值。
4. 调用约定函数名，并把返回值转换为 JSON。
5. 在适配器中映射超时、操作预算和运行时错误。

HTTP 映射、请求正文读取、实例并发、响应头校验、日志和 reload 行为由公共
脚本层负责，不应在语言适配器中重复实现。

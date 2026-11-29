use super::support::*;
use crate::server::run::reload;

const HELLO_JS: &str = include_str!("../../../examples/script/hello.js");
const HELLO_RHAI: &str = include_str!("../../../examples/script/hello.rhai");

fn script_config(module: &str, limits: &str) -> String {
    format!(
        r#"
            worker_processes 1;
            error_log logs/error.log error;
            events {{ worker_connections 64; }}
            http {{
                script_engine on;
                server {{
                    listen 127.0.0.1:18097;
                    location / {{
                        script_module {module};
                        {limits}
                    }}
                }}
            }}
        "#
    )
}

#[tokio::test]
async fn javascript_and_rhai_content_handlers_run_in_the_same_server() {
    let source = r#"
        worker_processes 1;
        events { worker_connections 64; }
        http {
            script_engine on;
            server {
                listen 127.0.0.1:18097;
                location /js { script_module script/hello.js; }
                location /rhai { script_module script/hello.rhai; }
            }
        }
    "#;
    let (prefix, config) = test_config(
        source,
        &[
            ("script/hello.js", HELLO_JS),
            ("script/hello.rhai", HELLO_RHAI),
        ],
    );

    let js = request_body(
        &config,
        "GET /js HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(js.starts_with("HTTP/1.1 200 OK\r\n"), "{js}");
    assert!(js.contains("X-Script-Language: javascript\r\n"), "{js}");
    assert!(js.ends_with("hello GET /js\n"), "{js}");

    let rhai = request_body(
        &config,
        "GET /rhai HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(rhai.starts_with("HTTP/1.1 200 OK\r\n"), "{rhai}");
    assert!(rhai.contains("X-Script-Language: rhai\r\n"), "{rhai}");
    assert!(rhai.ends_with("hello GET /rhai\n"), "{rhai}");
    let _ = std::fs::remove_dir_all(prefix);
}

#[tokio::test]
async fn script_receives_ordered_headers_and_text_body() {
    let source = script_config("script/request.js", "");
    let module = r#"
        function handle(request) {
            const headers = request.headers
                .filter((header) => header.name.toLowerCase() === "x-test")
                .map((header) => header.value)
                .join(",");
            return {
                status: 200,
                headers: { "Content-Type": "text/plain" },
                body: `${request.method}|${headers}|${request.body_base64}|${request.body}`,
            };
        }
    "#;
    let (prefix, config) = test_config(&source, &[("script/request.js", module)]);
    let response = request_body(
        &config,
        "POST / HTTP/1.1\r\nHost: localhost\r\nX-Test: one\r\nX-Test: two\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    let (_, body) = split_http_response(response.as_bytes());
    assert_eq!(body, b"POST|one,two|aGk=|hi");
    let _ = std::fs::remove_dir_all(prefix);
}

#[tokio::test]
async fn script_supports_custom_handler_names_and_base64_responses() {
    let source = script_config(
        "script/custom.rhai",
        "script_handler respond; script_operation_limit 10000;",
    );
    let module = r#"
        fn respond(request) {
            #{ status: 202, headers: #{ "X-Custom": "yes" }, body_base64: "AAEC" }
        }
    "#;
    let (prefix, config) = test_config(&source, &[("script/custom.rhai", module)]);
    let response = request_body(
        &config,
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        response.starts_with("HTTP/1.1 202 Accepted\r\n"),
        "{response}"
    );
    assert!(response.contains("X-Custom: yes\r\n"), "{response}");
    let (_, body) = split_http_response(response.as_bytes());
    assert_eq!(body, &[0, 1, 2]);
    let _ = std::fs::remove_dir_all(prefix);
}

#[tokio::test]
async fn script_request_body_limit_returns_413() {
    let source = script_config("script/hello.js", "script_request_body_max 4;");
    let (prefix, config) = test_config(&source, &[("script/hello.js", HELLO_JS)]);
    let response = request_body(
        &config,
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    let _ = std::fs::remove_dir_all(prefix);
}

#[tokio::test]
async fn script_operation_limits_stop_runaway_handlers() {
    let js_source = script_config(
        "script/loop.js",
        "script_operation_limit 1000; script_timeout 1s;",
    );
    let js_module = "function handle(request) { while (true) {} }";
    let (prefix, config) = test_config(&js_source, &[("script/loop.js", js_module)]);
    let response = request_body(
        &config,
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 500"), "{response}");
    let _ = std::fs::remove_dir_all(prefix);

    let rhai_source = script_config(
        "script/loop.rhai",
        "script_operation_limit 1000; script_timeout 1s;",
    );
    let rhai_module = "fn handle(request) { loop {} }";
    let (prefix, config) = test_config(&rhai_source, &[("script/loop.rhai", rhai_module)]);
    let response = request_body(
        &config,
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 500"), "{response}");
    let _ = std::fs::remove_dir_all(prefix);
}

#[tokio::test]
async fn invalid_script_responses_return_predictable_500() {
    let cases = [
        (
            "script/bad-status.js",
            "function handle(request) { return { status: 99, body: 'x' }; }",
        ),
        (
            "script/bad-header.js",
            "function handle(request) { return { status: 200, headers: { 'Content-Length': '1' }, body: 'x' }; }",
        ),
        ("script/no-handler.js", "const answer = 42;"),
    ];
    for (path, module) in cases {
        let source = script_config(path, "");
        let (prefix, config) = test_config(&source, &[(path, module)]);
        let response = request_body(
            &config,
            "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 500"), "{path}: {response}");
        let _ = std::fs::remove_dir_all(prefix);
    }
}

#[tokio::test]
async fn script_bodyless_statuses_and_head_requests_have_correct_framing() {
    let source = script_config("script/status.js", "");
    let module = r#"
        function handle(request) {
            if (request.method === "HEAD") {
                return {
                    status: 200,
                    headers: { "Content-Type": "text/plain" },
                    body: "head-body",
                };
            }
            return { status: Number(request.uri.slice(1)) };
        }
    "#;
    let (prefix, config) = test_config(&source, &[("script/status.js", module)]);

    let head = request_body(
        &config,
        "HEAD / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(head.contains("Content-Length: 9\r\n"), "{head}");
    let (_, body) = split_http_response(head.as_bytes());
    assert!(body.is_empty(), "{head}");

    for (status, reason) in [
        (204, "No Content"),
        (205, "Reset Content"),
        (304, "Not Modified"),
    ] {
        let response = request_body(
            &config,
            &format!("GET /{status} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} {reason}\r\n")),
            "{response}"
        );
        if status == 205 {
            assert!(response.contains("Content-Length: 0\r\n"), "{response}");
        } else {
            assert!(!response.contains("Content-Length:"), "{response}");
        }
        let (_, body) = split_http_response(response.as_bytes());
        assert!(body.is_empty(), "{response}");
    }
    let _ = std::fs::remove_dir_all(prefix);
}

#[tokio::test]
async fn script_reload_swaps_the_compiled_module_snapshot() {
    let source = script_config("script/reload.js", "");
    let first_module = r#"
        function handle(request) {
            return { status: 200, body: "first" };
        }
    "#;
    let (prefix, config) = test_config(&source, &[("script/reload.js", first_module)]);
    let state = test_state(&config);
    let request = "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    let first = request_body_with_state(&config, state.clone(), request).await;
    assert!(first.ends_with("first"), "{first}");

    let second_module = r#"
        function handle(request) {
            return { status: 200, body: "second" };
        }
    "#;
    std::fs::write(prefix.join("script/reload.js"), second_module).unwrap();
    reload(&state, &config.config_path, &prefix).await;
    let reloaded = state.current_config();
    let second = request_body_with_state(&reloaded, state, request).await;
    assert!(second.ends_with("second"), "{second}");
    let _ = std::fs::remove_dir_all(prefix);
}

#[test]
fn script_configuration_rejects_missing_engine_and_invalid_modules() {
    let without_engine = test_config_error_with_files(
        r#"
            worker_processes 1;
            events { worker_connections 64; }
            http {
                server {
                    location / { script_module script/hello.js; }
                }
            }
        "#,
        &[("script/hello.js", HELLO_JS)],
    );
    assert!(
        without_engine.contains("requires \"script_engine on\""),
        "{without_engine}"
    );

    let unknown_language = test_config_error_with_files(
        r#"
            worker_processes 1;
            events { worker_connections 64; }
            http {
                script_engine on;
                server {
                    location / { script_module script/hello.lua; }
                }
            }
        "#,
        &[("script/hello.lua", "return 42")],
    );
    assert!(
        unknown_language.contains("cannot infer script language"),
        "{unknown_language}"
    );

    let compile_error = test_config_error_with_files(
        r#"
            worker_processes 1;
            events { worker_connections 64; }
            http {
                script_engine on;
                server {
                    location / { script_module script/broken.rhai; }
                }
            }
        "#,
        &[("script/broken.rhai", "fn handle( {")],
    );
    assert!(
        compile_error.contains("cannot compile Rhai script"),
        "{compile_error}"
    );
}

#[test]
fn script_configuration_rejects_content_handler_conflicts() {
    let conflict = test_config_error_with_files(
        r#"
            worker_processes 1;
            events { worker_connections 64; }
            http {
                script_engine on;
                server {
                    location / {
                        proxy_pass http://127.0.0.1:18099;
                        script_module script/hello.js;
                    }
                }
            }
        "#,
        &[("script/hello.js", HELLO_JS)],
    );
    assert!(
        conflict.contains("conflicts with \"proxy_pass\""),
        "{conflict}"
    );

    let process_isolation = test_config_error_with_files(
        r#"
            worker_processes 1;
            events { worker_connections 64; }
            http {
                script_engine on;
                server {
                    location / {
                        script_module script/hello.js;
                        script_isolation process;
                    }
                }
            }
        "#,
        &[("script/hello.js", HELLO_JS)],
    );
    assert!(
        process_isolation.contains("not implemented yet"),
        "{process_isolation}"
    );
}

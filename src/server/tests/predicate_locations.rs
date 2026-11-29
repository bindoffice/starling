use super::support::*;

fn response_header(response: &str, name: &str) -> Option<String> {
    let (headers, _) = split_http_response(response.as_bytes());
    headers.lines().find_map(|line| {
        let (header_name, value) = line.split_once(':')?;
        header_name
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

#[tokio::test]
async fn matches_predicate_locations_with_nginx_priority() {
    let (prefix, config) = test_config(
        r#"
            worker_processes 1;
            events { worker_connections 64; }
            http {
                map $uri $mapped {
                    /mapped 1;
                }
                map $uri $volatile {
                    volatile;
                    /volatile 1;
                }
                server {
                    listen 127.0.0.1:18572;

                    error_page 418 = @named;

                    location $arg_a {
                        add_header X-Location "a";
                        return 204;
                    }
                    location = /exact {
                        add_header X-Location "exact";
                        return 204;
                    }
                    location /prefix {
                        add_header X-Location "prefix";
                        return 204;
                    }
                    location ^~ /noregex {
                        add_header X-Location "noregex";
                        return 204;
                        location $arg_b {
                            add_header X-Location "noregex b";
                            return 204;
                        }
                    }
                    location ~ ^/regex {
                        add_header X-Location "regex";
                        return 204;
                        location $arg_b {
                            add_header X-Location "regex b";
                            return 204;
                        }
                    }
                    location /nested {
                        add_header X-Location "nested";
                        return 204;
                        location $arg_b {
                            add_header X-Location "nested b";
                            return 204;
                        }
                    }
                    location = /named {
                        return 418;
                    }
                    location @named {
                        add_header X-Location "named";
                        return 204;
                    }
                    location $arg_c {
                        location = /c/exact {
                            add_header X-Location "c exact";
                            return 204;
                        }
                        location /c/prefix {
                            add_header X-Location "c prefix";
                            return 204;
                        }
                        location ~ ^/c/regex {
                            add_header X-Location "c regex";
                            return 204;
                        }
                        location $arg_d {
                            add_header X-Location "c d";
                            return 204;
                        }
                        add_header X-Location "c";
                        return 204;
                    }
                    location /redirect {
                        rewrite ^ /x?a=1? last;
                    }
                    location /redirect/mapped {
                        rewrite ^ /mapped last;
                    }
                    location /redirect/volatile {
                        rewrite ^ /volatile last;
                    }
                    location $arg_file {
                        root html;
                    }
                    location $arg_alias {
                        alias html$uri;
                    }
                    location $arg_alias_try {
                        alias html/;
                        try_files $uri =404;
                    }
                    location $arg_dir {
                        location /dir/ {
                            proxy_pass http://127.0.0.1:9;
                        }
                    }
                    location $mapped {
                        add_header X-Location "mapped";
                        return 204;
                    }
                    location $volatile {
                        add_header X-Location "volatile";
                        return 204;
                    }
                }
            }
        "#,
        &[("html/t.txt", "SEE-THIS")],
    );

    for (target, expected) in [
        ("/x?a=1", Some("a")),
        ("/x", None),
        ("/x?a=", None),
        ("/x?a=0", None),
        ("/x?a=00", Some("a")),
        ("/prefix", Some("prefix")),
        ("/prefix?a=1", Some("a")),
        ("/exact", Some("exact")),
        ("/exact?a=1", Some("exact")),
        ("/noregex", Some("noregex")),
        ("/noregex?a=1", Some("noregex")),
        ("/regex", Some("regex")),
        ("/regex?a=1", Some("regex")),
        ("/x?c=1", Some("c")),
        ("/x?a=1&c=1", Some("a")),
        ("/nested", Some("nested")),
        ("/nested?b=1", Some("nested b")),
        ("/nested?a=1&b=1", Some("nested b")),
        ("/noregex?b=1", Some("noregex b")),
        ("/regex?b=1", Some("regex b")),
        ("/named?a=1", Some("named")),
        ("/c/exact?c=1&d=1", Some("c exact")),
        ("/c/prefix?c=1", Some("c prefix")),
        ("/c/prefix?c=1&d=1", Some("c d")),
        ("/c/regex?c=1&d=1", Some("c regex")),
        ("/x?c=1&d=1", Some("c d")),
        ("/redirect", Some("a")),
        ("/mapped", Some("mapped")),
        ("/volatile", Some("volatile")),
        ("/redirect/mapped", None),
        ("/redirect/volatile", Some("volatile")),
    ] {
        let response = request_body(
            &config,
            &format!("GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert_eq!(
            response_header(&response, "X-Location").as_deref(),
            expected,
            "{target}: {response}"
        );
    }

    for target in ["/t.txt?file=1", "/t.txt?alias=1", "/t.txt?alias_try=1"] {
        let response = request_body(
            &config,
            &format!("GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(response.ends_with("SEE-THIS"), "{target}: {response}");
    }
    let redirect = request_body(
        &config,
        "GET /dir?dir=1 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(redirect.starts_with("HTTP/1.1 301"), "{redirect}");
    assert!(redirect.contains("/dir/?dir=1\r\n"), "{redirect}");

    let _ = std::fs::remove_dir_all(prefix);
}

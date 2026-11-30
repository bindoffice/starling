use super::*;

pub(super) async fn proxy_attempt(
    proxy: &ProxyPassConfig,
    request: &Request,
    env: &RequestEnv,
    location: Option<&LocationConfig>,
    context: &EffectiveConfig,
    variables: &Variables,
    target: ProxyAttemptTarget<'_>,
) -> Result<ProxyAttemptResult, ProxyFailure> {
    let ProxyAttemptTarget {
        host,
        port,
        started: attempt_started,
        keepalive,
        revalidation,
        streaming_allowed,
        strip_cache_headers,
    } = target;
    let limit_rate = complex_size(context.proxy_limit_rate.as_deref(), variables);
    let version = context.proxy_http_version.as_str();
    let can_fast_http1 = version != "2"
        && revalidation.is_none()
        && !strip_cache_headers
        && context.proxy_set_body.is_none()
        && context.proxy_method.is_none()
        && request.body.is_empty()
        && request.body_stream.is_none()
        && request.body_file().is_none()
        && request.header("content-length").is_none();
    let (
        upstream_response,
        reusable,
        deferred_connection,
        upgrade_connection,
        connect,
        exchange_header_time,
    ) = if can_fast_http1 {
        let skip_fresh_probe = !matches!(request.method.as_str(), "POST" | "LOCK" | "PATCH");
        let pool_key = keepalive
            .map(|_| proxy_upstream_pool_key_ref(proxy, host, port, version, context, variables));
        let mut connection = match (keepalive, pool_key.as_ref()) {
            (Some(keepalive), Some(key)) => {
                variables.upstream_keepalive().take_for_matching_with_probe(
                    variables.upstream_keepalive_worker,
                    keepalive.upstream_id,
                    &keepalive.config,
                    skip_fresh_probe,
                    |entry| key.matches(entry),
                )
            }
            _ => None,
        };
        let from_pool = connection.is_some();
        if connection.is_none() {
            let key = proxy_upstream_pool_key(proxy, host, port, version, context, variables);
            connection =
                Some(open_proxy_upstream(proxy, host, port, context, variables, key).await?);
        }
        let mut connection = connection.expect("connection");
        let mut connect = attempt_started.elapsed();
        let request_disables_keepalive = write_fast_http1_proxy_request_head_into(
            proxy,
            request,
            env,
            location,
            context,
            variables,
            version,
            &mut connection.head_scratch,
        );
        let needs_flush = proxy.scheme == "https";
        let exchange = match timed_fast_http1_proxy_exchange(
            connection,
            &request.method,
            request_disables_keepalive,
            version,
            needs_flush,
            context,
            limit_rate,
            streaming_allowed,
            keepalive.is_some(),
        )
        .await
        {
            Ok(exchange) => exchange,
            Err(ProxyFailure::Failure) if from_pool && skip_fresh_probe => {
                let reconnect_started = Instant::now();
                let key = proxy_upstream_pool_key(proxy, host, port, version, context, variables);
                let mut fresh =
                    open_proxy_upstream(proxy, host, port, context, variables, key).await?;
                connect = reconnect_started.elapsed();
                let _ = write_fast_http1_proxy_request_head_into(
                    proxy,
                    request,
                    env,
                    location,
                    context,
                    variables,
                    version,
                    &mut fresh.head_scratch,
                );
                timed_fast_http1_proxy_exchange(
                    fresh,
                    &request.method,
                    request_disables_keepalive,
                    version,
                    needs_flush,
                    context,
                    limit_rate,
                    streaming_allowed,
                    keepalive.is_some(),
                )
                .await?
            }
            Err(error) => return Err(error),
        };
        let response = exchange.response;
        let reusable_connection = exchange.reusable;
        let deferred_connection = exchange.deferred;
        let upgrade_connection = exchange.upgrade;
        let reusable = match (keepalive, reusable_connection) {
            (Some(keepalive), Some(connection))
                if can_reuse_proxy_connection_flags(
                    &response,
                    request_disables_keepalive,
                    version,
                ) =>
            {
                Some(ReusableUpstreamConnection::Http1 {
                    upstream_id: keepalive.upstream_id,
                    config: keepalive.config.clone(),
                    connection,
                })
            }
            _ => None,
        };
        (
            response,
            reusable,
            deferred_connection,
            upgrade_connection,
            connect,
            exchange.header_time,
        )
    } else {
        let mut outgoing = build_proxy_request(proxy, request, env, location, context, variables);
        if let Some(revalidation) = revalidation {
            revalidation.apply(&mut outgoing);
        }
        if strip_cache_headers {
            outgoing.headers.retain(|(name, _)| {
                !name.eq_ignore_ascii_case("range") && !name.eq_ignore_ascii_case("if-range")
            });
        }
        if version == "2" {
            let pool_key = keepalive.map(|_| {
                proxy_upstream_pool_key_ref(proxy, host, port, version, context, variables)
            });
            let mut connection = match (keepalive, pool_key.as_ref()) {
                (Some(keepalive), Some(key)) => {
                    variables.upstream_keepalive().take_http2_for_matching(
                        variables.upstream_keepalive_worker,
                        keepalive.upstream_id,
                        &keepalive.config,
                        |entry| key.matches(entry),
                    )
                }
                _ => None,
            };
            if connection.is_none() {
                let key = proxy_upstream_pool_key(proxy, host, port, version, context, variables);
                let io = open_proxy_upstream_io(
                    proxy,
                    host,
                    port,
                    context,
                    variables,
                    &[b"h2".to_vec()],
                )
                .await?;
                connection =
                    Some(ProxyV2Connection::connect(io, key, context.proxy_send_timeout).await?);
            }
            let mut connection = connection.expect("HTTP/2 connection");
            let connect = attempt_started.elapsed();
            let (response, header_time) = timed_proxy_v2_exchange(
                &mut connection,
                &outgoing,
                proxy,
                context,
                limit_rate,
                streaming_allowed,
            )
            .await?;
            let reusable = match keepalive {
                Some(keepalive) if connection.idle_is_open() => {
                    Some(ReusableUpstreamConnection::Http2 {
                        upstream_id: keepalive.upstream_id,
                        config: keepalive.config.clone(),
                        connection,
                    })
                }
                _ => None,
            };
            (response, reusable, None, None, connect, header_time)
        } else {
            let skip_fresh_probe = outgoing.body_stream.is_none()
                && !matches!(outgoing.method.as_str(), "POST" | "LOCK" | "PATCH");
            let pool_key = keepalive.map(|_| {
                proxy_upstream_pool_key_ref(proxy, host, port, version, context, variables)
            });
            let mut connection = match (keepalive, pool_key.as_ref()) {
                (Some(keepalive), Some(key)) => {
                    variables.upstream_keepalive().take_for_matching_with_probe(
                        variables.upstream_keepalive_worker,
                        keepalive.upstream_id,
                        &keepalive.config,
                        skip_fresh_probe,
                        |entry| key.matches(entry),
                    )
                }
                _ => None,
            };
            let from_pool = connection.is_some();
            if connection.is_none() {
                let key = proxy_upstream_pool_key(proxy, host, port, version, context, variables);
                connection =
                    Some(open_proxy_upstream(proxy, host, port, context, variables, key).await?);
            }
            let mut connect = attempt_started.elapsed();
            let exchange = match timed_connection_proxy_exchange(
                connection.expect("connection"),
                &outgoing,
                version,
                context,
                limit_rate,
                streaming_allowed,
                keepalive.is_some(),
            )
            .await
            {
                Ok(exchange) => exchange,
                Err(ProxyFailure::Failure) if from_pool && skip_fresh_probe => {
                    // If an idle pooled connection closed within the fresh skip-probe
                    // window, transparently reconnect once for safe idempotent requests.
                    let reconnect_started = Instant::now();
                    let key =
                        proxy_upstream_pool_key(proxy, host, port, version, context, variables);
                    let fresh =
                        open_proxy_upstream(proxy, host, port, context, variables, key).await?;
                    connect = reconnect_started.elapsed();
                    timed_connection_proxy_exchange(
                        fresh,
                        &outgoing,
                        version,
                        context,
                        limit_rate,
                        streaming_allowed,
                        keepalive.is_some(),
                    )
                    .await?
                }
                Err(error) => return Err(error),
            };
            let response = exchange.response;
            let reusable_connection = exchange.reusable;
            let deferred_connection = exchange.deferred;
            let upgrade_connection = exchange.upgrade;
            let reusable = match (keepalive, reusable_connection) {
                (Some(keepalive), Some(connection))
                    if can_reuse_proxy_connection(&response, &outgoing, version) =>
                {
                    Some(ReusableUpstreamConnection::Http1 {
                        upstream_id: keepalive.upstream_id,
                        config: keepalive.config.clone(),
                        connection,
                    })
                }
                _ => None,
            };
            (
                response,
                reusable,
                deferred_connection,
                upgrade_connection,
                connect,
                exchange.header_time,
            )
        }
    };
    if let (Some(keepalive), Some(receiver)) = (keepalive, deferred_connection) {
        spawn_stream_connection_reuse(
            receiver,
            variables.upstream_keepalive_worker,
            variables.upstream_keepalive().clone(),
            keepalive.upstream_id,
            keepalive.config.clone(),
        );
    }
    let header = connect.saturating_add(exchange_header_time);
    let timing = UpstreamAttemptTiming {
        connect,
        first_byte: Some(header),
        header,
        response: attempt_started.elapsed(),
    };
    let response =
        finalize_proxy_response(upstream_response, proxy, env, location, context, variables).await;
    let upgrade = upgrade_connection
        .filter(|_| {
            response.status == 101
                && version == "1.1"
                && request.version == "HTTP/1.1"
                && request.header("upgrade").is_some()
        })
        .map(|connection| ProxyUpgrade {
            connection,
            read_timeout: context.proxy_read_timeout,
            write_timeout: context.proxy_send_timeout,
            buffer_size: context.proxy_buffering.buffer_size,
        });
    Ok(ProxyAttemptResult {
        response,
        reusable,
        upgrade,
        timing,
    })
}

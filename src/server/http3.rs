use super::*;
use h3::error::Code;
use h3_quinn::{BidiStream, RecvStream, SendStream};
use std::io;
use std::net::{IpAddr, SocketAddr};

mod body;
mod config;
mod control;
mod request;
mod send;

use body::H3BodyTask;
pub(in crate::server) use config::{
    build_http3_server_config, install_http3_server_configs, server_uses_http3,
};
pub(in crate::server) use control::{Http3Control, http3_control_loop};
use request::{request_from_h3_parts, request_may_have_body};
use send::{send_h3_response, send_h3_response_prepared};

type H3RequestStream = h3::server::RequestStream<BidiStream<Bytes>, Bytes>;
type H3SendStream = h3::server::RequestStream<SendStream<Bytes>, Bytes>;
type H3RecvStream = h3::server::RequestStream<RecvStream, Bytes>;

const H3_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const H3_BODY_TIMEOUT_GRACE: Duration = Duration::from_millis(10);
const H3_MAX_INLINE_REQUESTS: usize = 32;

pub(in crate::server) async fn http3_accept_loop(
    endpoint: quinn::Endpoint,
    group: ListenerGroup,
    state: SharedState,
    mut shutdown: watch::Receiver<ShutdownMode>,
) {
    const H3_SHUTDOWN_SHARDS: usize = 16;
    let initial_shutdown = *shutdown.borrow_and_update();
    let mut connection_shutdowns = ShutdownFanout::new(initial_shutdown, H3_SHUTDOWN_SHARDS);
    let mut connections = JoinSet::new();
    let shutdown_mode = if initial_shutdown.requested() {
        initial_shutdown
    } else {
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    let mode = if changed.is_err() {
                        ShutdownMode::Fast
                    } else {
                        *shutdown.borrow_and_update()
                    };
                    connection_shutdowns.send(mode);
                    if mode.requested() {
                        break mode;
                    }
                }
                joined = connections.join_next(), if !connections.is_empty() => {
                    if let Some(Err(err)) = joined {
                        state.logger.log(
                            LogLevel::Error,
                            format!("HTTP/3 connection task failed: {err}"),
                        );
                    }
                }
                incoming = endpoint.accept() => {
                    let Some(incoming) = incoming else {
                        break ShutdownMode::Fast;
                    };
                    let remote = incoming.remote_address();
                    let state = state.clone();
                    let group = group.clone();
                    let conn_shutdown = connection_shutdowns.subscribe();
                    connections.spawn(async move {
                        let connection = match incoming.await {
                            Ok(connection) => connection,
                            Err(err) => {
                                state.logger.log(
                                    LogLevel::Info,
                                    format!("HTTP/3 handshake from {remote} failed: {err}"),
                                );
                                return;
                            }
                        };
                        if let Err(err) = handle_http3_connection(
                            connection,
                            group,
                            state.clone(),
                            conn_shutdown,
                        )
                        .await
                        {
                            state.logger.log(
                                LogLevel::Info,
                                format!("HTTP/3 connection from {remote} failed: {err}"),
                            );
                        }
                    });
                    tokio::task::yield_now().await;
                }
            }
        }
    };
    connection_shutdowns.send(shutdown_mode);

    match shutdown_mode {
        ShutdownMode::Graceful => {
            let wait = async {
                while let Some(result) = connections.join_next().await {
                    if let Err(err) = result {
                        state.logger.log(
                            LogLevel::Error,
                            format!("HTTP/3 connection task failed: {err}"),
                        );
                    }
                }
            };
            let _ = tokio::time::timeout(H3_SHUTDOWN_GRACE, wait).await;
            endpoint.close(quinn::VarInt::from_u32(0), b"shutdown");
        }
        ShutdownMode::Fast => {
            endpoint.close(quinn::VarInt::from_u32(0), b"shutdown");
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        }
        ShutdownMode::Running => {}
    }
}

async fn handle_http3_connection(
    connection: quinn::Connection,
    group: ListenerGroup,
    state: SharedState,
    shutdown: ShutdownSignal,
) -> io::Result<()> {
    let remote = connection.remote_address();
    let local = SocketAddr::new(
        connection
            .local_ip()
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)),
        group.address.port(),
    );
    let mut addresses =
        ConnectionAddresses::direct(ListenAddress::Inet(remote), ListenAddress::Inet(local));
    let tls = h3_tls_connection_info(&connection);
    if let Err(error) = validate_http3_client_ocsp(&connection, &group, &state, &tls).await {
        connection.close(quinn::VarInt::from_u32(0), b"client certificate rejected");
        return Err(error);
    }
    let max_field_section_size = {
        let snapshot = state.config_snapshot();
        let active_group = current_listener_group(&snapshot.listener_groups, &group);
        request_server_context_in_group(&snapshot.config, active_group, &tls.server_name)
            .map(|(_, server)| {
                server
                    .context
                    .large_client_header_buffers
                    .number
                    .saturating_mul(server.context.large_client_header_buffers.size)
                    as u64
            })
            .unwrap_or(64 * 1024)
    };
    addresses.tls = Some(Arc::new(tls));

    let mut builder = h3::server::builder();
    builder.max_field_section_size(max_field_section_size);
    let mut h3_connection = builder
        .build(h3_quinn::Connection::new(connection.clone()))
        .await
        .map_err(|error| io::Error::other(error.to_string()))?;
    let mut connection_stats = state.stats.connection_started();
    let connection_id = connection_stats.id();
    let started = Instant::now();
    let mut inline_requests: Vec<
        Pin<Box<dyn std::future::Future<Output = io::Result<()>> + Send + '_>>,
    > = Vec::with_capacity(H3_MAX_INLINE_REQUESTS);
    let mut overflow_requests = JoinSet::new();
    let mut cached_snapshot: Option<Arc<RuntimeSnapshot>> = None;
    let mut served_requests = 0_u64;
    let mut in_flight = 0_usize;
    let mut fast_shutdown = false;
    let (shutdown_mode_reader, mut shutdown_wait_rx) = shutdown.into_parts();
    let shutdown_wait = wait_for_shutdown(&mut shutdown_wait_rx);
    tokio::pin!(shutdown_wait);

    loop {
        while let Some(joined) = overflow_requests.try_join_next() {
            if let Err(err) = joined {
                state.logger.log(
                    LogLevel::Error,
                    format!("HTTP/3 request task failed: {err}"),
                );
            }
            in_flight = in_flight.saturating_sub(1);
            if in_flight == 0 {
                connection_stats.set_waiting();
            }
        }
        match shutdown_mode_reader.load() {
            ShutdownMode::Fast => {
                connection.close(quinn::VarInt::from_u32(0), b"shutdown");
                fast_shutdown = true;
                break;
            }
            ShutdownMode::Graceful => {
                let _ = h3_connection.shutdown(served_requests as usize).await;
                break;
            }
            ShutdownMode::Running => {}
        }

        tokio::select! {
            biased;
            completed = poll_inline_h3_requests(&mut inline_requests, &state.logger), if !inline_requests.is_empty() => {
                in_flight = in_flight.saturating_sub(completed);
                if in_flight == 0 {
                    connection_stats.set_waiting();
                }
            }
            accepted = h3_connection.accept() => {
                let resolver = match accepted {
                    Ok(Some(resolver)) => resolver,
                    Ok(None) => break,
                    Err(err) => {
                        state.logger.log(
                            LogLevel::Info,
                            format!("HTTP/3 connection error: {err}"),
                        );
                        break;
                    }
                };
                state.stats.inc_requests();
                served_requests = served_requests.saturating_add(1);
                if in_flight == 0 {
                    connection_stats.set_writing();
                }
                in_flight = in_flight.saturating_add(1);
                let refreshed = {
                    let current = state.config.load();
                    if cached_snapshot
                        .as_ref()
                        .is_none_or(|cached| !Arc::ptr_eq(cached, &current))
                    {
                        Some(Arc::clone(&current))
                    } else {
                        None
                    }
                };
                if let Some(snapshot) = refreshed {
                    cached_snapshot = Some(snapshot);
                }
                let snapshot = Arc::clone(
                    cached_snapshot
                        .as_ref()
                        .expect("cached runtime snapshot initialized"),
                );
                let request_state = ConnectionRequestState::new(connection_id, started, served_requests);
                if inline_requests.len() < H3_MAX_INLINE_REQUESTS {
                    let group = &group;
                    let addresses = &addresses;
                    let state = &state;
                    inline_requests.push(Box::pin(async move {
                        let (request, stream) = resolver
                            .resolve_request()
                            .await
                            .map_err(|error| io::Error::other(error.to_string()))?;
                        handle_http3_request(
                            request,
                            stream,
                            group,
                            addresses.clone(),
                            &snapshot,
                            state,
                            request_state,
                        )
                        .await
                    }));
                } else {
                    let state = state.clone();
                    let group = group.clone();
                    let addresses = addresses.clone();
                    overflow_requests.spawn(async move {
                        let result = async {
                            let (request, stream) = resolver
                                .resolve_request()
                                .await
                                .map_err(|error| io::Error::other(error.to_string()))?;
                            handle_http3_request(
                                request,
                                stream,
                                &group,
                                addresses,
                                &snapshot,
                                &state,
                                request_state,
                            )
                            .await
                        }
                        .await;
                        if let Err(err) = result {
                            state.logger.log(
                                LogLevel::Info,
                                format!("HTTP/3 request failed: {err}"),
                            );
                        }
                    });
                }
            }
            joined = overflow_requests.join_next(), if !overflow_requests.is_empty() => {
                if let Some(Err(err)) = joined {
                    state.logger.log(
                        LogLevel::Error,
                        format!("HTTP/3 request task failed: {err}"),
                    );
                }
                in_flight = in_flight.saturating_sub(1);
                if in_flight == 0 {
                    connection_stats.set_waiting();
                }
            }
            mode = shutdown_wait.as_mut() => {
                match mode {
                    ShutdownMode::Graceful => {
                        let _ = h3_connection.shutdown(served_requests as usize).await;
                        break;
                    }
                    ShutdownMode::Fast => {
                        connection.close(quinn::VarInt::from_u32(0), b"shutdown");
                        fast_shutdown = true;
                        break;
                    }
                    ShutdownMode::Running => {}
                }
            }
        }
    }

    if fast_shutdown {
        inline_requests.clear();
        overflow_requests.abort_all();
        while overflow_requests.join_next().await.is_some() {}
    } else {
        while !inline_requests.is_empty() {
            let completed = poll_inline_h3_requests(&mut inline_requests, &state.logger).await;
            in_flight = in_flight.saturating_sub(completed);
        }
        while let Some(result) = overflow_requests.join_next().await {
            if let Err(err) = result {
                state.logger.log(
                    LogLevel::Error,
                    format!("HTTP/3 request task failed: {err}"),
                );
            }
            in_flight = in_flight.saturating_sub(1);
        }
    }
    if in_flight == 0 {
        connection_stats.set_waiting();
    }
    Ok(())
}

async fn poll_inline_h3_requests<F>(requests: &mut Vec<Pin<Box<F>>>, logger: &Logger) -> usize
where
    F: std::future::Future<Output = io::Result<()>> + ?Sized,
{
    std::future::poll_fn(|cx| {
        let mut completed = 0_usize;
        let mut index = 0;
        while index < requests.len() {
            match requests[index].as_mut().poll(cx) {
                Poll::Ready(result) => {
                    requests.swap_remove(index);
                    if let Err(err) = result {
                        logger.log(LogLevel::Info, format!("HTTP/3 request failed: {err}"));
                    }
                    completed += 1;
                }
                Poll::Pending => {
                    index += 1;
                }
            }
        }
        if completed > 0 {
            Poll::Ready(completed)
        } else {
            Poll::Pending
        }
    })
    .await
}

async fn handle_http3_request(
    request: HttpRequest<()>,
    stream: H3RequestStream,
    group: &ListenerGroup,
    connection: ConnectionAddresses,
    snapshot: &RuntimeSnapshot,
    state: &SharedState,
    connection_request: ConnectionRequestState,
) -> io::Result<()> {
    let (parts, ()) = request.into_parts();
    let method = parts.method.as_str().to_string();
    let (mut respond, body) = stream.split();

    let config = &snapshot.config;
    let active_group = current_listener_group(&snapshot.listener_groups, group);
    let request_host = parts
        .uri
        .authority()
        .map(|authority| authority.host().to_ascii_lowercase())
        .unwrap_or_default();
    let request_server = request_server_context_in_group(config, active_group, &request_host);
    let request_server_id = request_server.map(|(server_id, _)| server_id);
    let server_context = request_server.map(|(_, server)| server);
    let server_tokens = server_context
        .map(|server| server.context.server_tokens)
        .unwrap_or(ServerTokens::On);
    let header_field_limit = server_context
        .map(|server| server.context.large_client_header_buffers.size)
        .unwrap_or(8 * 1024);
    let header_list_limit = server_context
        .map(|server| {
            server
                .context
                .large_client_header_buffers
                .number
                .saturating_mul(server.context.large_client_header_buffers.size)
        })
        .unwrap_or(64 * 1024);
    let body_timeout = server_context
        .map(|server| server.context.client_body_timeout)
        .unwrap_or_else(|| Duration::from_secs(60));
    let body_timeout = if body_timeout.is_zero() {
        body_timeout
    } else {
        body_timeout.saturating_add(H3_BODY_TIMEOUT_GRACE)
    };

    if h2_header_field_too_large(&parts, header_field_limit)
        || h2_header_list_too_large(&parts, header_list_limit)
    {
        send_h3_response(&mut respond, error_response(431), &method, ServerTokens::On).await?;
        return Ok(());
    }
    let invalid_request_headers = invalid_h2_request_headers(&parts);
    let content_length = match h2_content_length(&parts.headers) {
        Ok(length) => length,
        Err(_) => {
            send_h3_response(&mut respond, error_response(400), &method, ServerTokens::On).await?;
            return Ok(());
        }
    };
    if parts.headers.len() as u64
        > server_context
            .map(|server| server.context.max_headers)
            .unwrap_or(1000)
    {
        send_h3_response(&mut respond, error_response(400), &method, server_tokens).await?;
        return Ok(());
    }

    let _http_request_budget = state.http2_budget.acquire_request().await;
    let may_have_body = request_may_have_body(&method, content_length);
    let _http_body_budget = if may_have_body {
        Some(state.http2_budget.acquire_body().await)
    } else {
        None
    };
    let mut request = request_from_h3_parts(
        parts,
        connection.remote_addr_text.clone(),
        connection.local_addr_text.clone(),
    );
    let request_host = request.host_without_port().into_owned();
    let body_task = may_have_body.then(|| H3BodyTask::spawn(body, body_timeout, 0, content_length));
    if let Some(task) = &body_task {
        request.body_stream = Some(task.stream());
    }

    let action = dispatch_http_request(
        snapshot,
        group,
        DispatchRequestContext {
            request: &mut request,
            host: request_host,
            server_id: request_server_id,
            connection,
            connection_request,
            invalid_host: invalid_request_headers,
            client_abort: None,
            request_length: None,
        },
        state,
    )
    .await;

    let Some(action) = action else {
        if let Some(task) = body_task {
            let _ = finish_or_detach_body_task(task).await;
        }
        respond.stop_stream(Code::H3_REQUEST_CANCELLED);
        return Ok(());
    };
    let outcome = match action {
        DispatchAction::Response(outcome) => outcome,
        DispatchAction::Tunnel(_) => {
            if let Some(task) = body_task {
                let _ = finish_or_detach_body_task(task).await;
            }
            send_h3_response(&mut respond, error_response(405), &method, server_tokens).await?;
            return Ok(());
        }
    };
    let body_task_outcome = if let Some(task) = body_task {
        finish_or_detach_body_task(task).await
    } else {
        BodyTaskOutcome::Finished(Ok(()))
    };
    if let BodyTaskOutcome::Finished(Err(error)) = &body_task_outcome {
        let status = crate::http::request_body_error_status(error).unwrap_or(500);
        send_h3_response(&mut respond, error_response(status), &method, server_tokens).await?;
        return Ok(());
    }
    let send_timeout = outcome.send_timeout;
    let deferred_access_log = outcome.deferred_access_log;
    let result = timeout_io(
        send_timeout,
        send_h3_response_prepared(
            &mut respond,
            outcome.response,
            &request.method,
            outcome.server_tokens,
            outcome.response_prepared,
        ),
    )
    .await;
    if let Some(log) = deferred_access_log {
        log.write();
    }
    result
}

enum BodyTaskOutcome {
    Finished(io::Result<()>),
    Detached,
}

async fn finish_or_detach_body_task(task: H3BodyTask) -> BodyTaskOutcome {
    task.close().await;
    for _ in 0..4 {
        if task.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }
    if task.is_finished() {
        BodyTaskOutcome::Finished(task.finish().await)
    } else {
        task.detach();
        BodyTaskOutcome::Detached
    }
}

fn h3_tls_connection_info(connection: &quinn::Connection) -> TlsConnectionInfo {
    let handshake = connection
        .handshake_data()
        .and_then(|data| data.downcast::<quinn::crypto::rustls::HandshakeData>().ok());
    let server_name = handshake
        .as_ref()
        .and_then(|data| data.server_name.as_deref())
        .unwrap_or_default()
        .to_string();
    let alpn_protocol = handshake
        .as_ref()
        .and_then(|data| data.protocol.as_deref())
        .map(|protocol| String::from_utf8_lossy(protocol).into_owned())
        .unwrap_or_else(|| "h3".to_string());
    let client_certificate = h3_peer_certificates(connection)
        .first()
        .and_then(crate::server::tls::client_certificate_info);
    TlsConnectionInfo {
        protocol: "TLSv1.3".to_string(),
        cipher: String::new(),
        server_name,
        alpn_protocol,
        client_certificate_verified: client_certificate.is_some(),
        client_certificate,
        client_certificate_error: None,
        session_reused: false,
    }
}

fn h3_peer_certificates(
    connection: &quinn::Connection,
) -> Vec<tokio_rustls::rustls::pki_types::CertificateDer<'static>> {
    connection
        .peer_identity()
        .and_then(|identity| {
            identity
                .downcast::<Vec<tokio_rustls::rustls::pki_types::CertificateDer<'static>>>()
                .ok()
        })
        .map(|certificates| *certificates)
        .unwrap_or_default()
}

async fn validate_http3_client_ocsp(
    connection: &quinn::Connection,
    group: &ListenerGroup,
    state: &SharedState,
    tls: &TlsConnectionInfo,
) -> io::Result<()> {
    let configs = { state.tls_configs.read().await.get(&group.address).cloned() };
    let Some(configs) = configs else {
        return Ok(());
    };
    let entry =
        configs.select_name((!tls.server_name.is_empty()).then_some(tls.server_name.as_str()));
    let Some(verifier) = entry.client_ocsp.as_ref() else {
        return Ok(());
    };
    verifier
        .validate(&h3_peer_certificates(connection))
        .await
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("client certificate OCSP validation failed: {error}"),
            )
        })
}

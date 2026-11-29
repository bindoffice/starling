use super::*;
use std::collections::HashMap;
use std::net::UdpSocket as StdUdpSocket;

pub(in crate::server) enum Http3Control {
    Add {
        socket: StdUdpSocket,
        group: ListenerGroup,
        config: Arc<RuntimeConfig>,
        tls_configs: Arc<HttpTlsConfigs>,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    Update {
        group: ListenerGroup,
        config: Arc<RuntimeConfig>,
        tls_configs: Arc<HttpTlsConfigs>,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    Remove {
        address: ListenAddress,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
}

pub(in crate::server) async fn http3_control_loop(
    mut control: mpsc::UnboundedReceiver<Http3Control>,
    initial: Vec<(StdUdpSocket, ListenerGroup)>,
    state: SharedState,
    mut shutdown: watch::Receiver<ShutdownMode>,
) {
    let mut tasks = JoinSet::new();
    let mut endpoints = HashMap::new();
    for (socket, group) in initial {
        let result = start_endpoint(
            socket,
            group.clone(),
            state.current_config(),
            state.tls_configs.read().await.get(&group.address).cloned(),
            &state,
            &mut endpoints,
            &mut tasks,
            &shutdown,
        );
        if let Err(error) = result {
            state.logger.log(
                LogLevel::Error,
                format!("cannot start HTTP/3 listener {}: {error}", group.address),
            );
        }
    }

    let mut control_open = true;
    let shutdown_mode = loop {
        tokio::select! {
            changed = shutdown.changed() => {
                break if changed.is_err() {
                    ShutdownMode::Fast
                } else {
                    *shutdown.borrow_and_update()
                };
            }
            joined = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error)) = joined {
                    state.logger.log(
                        LogLevel::Error,
                        format!("HTTP/3 listener task failed: {error}"),
                    );
                }
            }
            command = control.recv(), if control_open => {
                let Some(command) = command else {
                    control_open = false;
                    continue;
                };
                handle_control(
                    command,
                    &state,
                    &mut endpoints,
                    &mut tasks,
                    &shutdown,
                );
            }
        }
    };

    drop(control);
    while let Some(joined) = tasks.join_next().await {
        if let Err(error) = joined {
            state.logger.log(
                LogLevel::Error,
                format!("HTTP/3 listener task failed: {error}"),
            );
        }
    }
    unregister_endpoints(&state, &endpoints);
    if shutdown_mode != ShutdownMode::Running {
        state
            .logger
            .log(LogLevel::Debug, "HTTP/3 listener control loop stopped");
    }
}

fn handle_control(
    command: Http3Control,
    state: &SharedState,
    endpoints: &mut HashMap<ListenAddress, (u64, quinn::Endpoint)>,
    tasks: &mut JoinSet<()>,
    shutdown: &watch::Receiver<ShutdownMode>,
) {
    match command {
        Http3Control::Add {
            socket,
            group,
            config,
            tls_configs,
            reply,
        } => {
            let address = group.address.clone();
            let result = start_endpoint(
                socket,
                group,
                config,
                Some(tls_configs),
                state,
                endpoints,
                tasks,
                shutdown,
            );
            if let Err(error) = &result {
                state.logger.log(
                    LogLevel::Error,
                    format!("cannot add HTTP/3 listener {address}: {error}"),
                );
            }
            let _ = reply.send(result);
        }
        Http3Control::Update {
            group,
            config,
            tls_configs,
            reply,
        } => {
            let result = endpoints
                .get(&group.address)
                .map(|(_, endpoint)| {
                    build_http3_server_config(&config, &group, tls_configs)
                        .map_err(|error| error.to_string())
                        .map(|server_config| {
                            endpoint.set_server_config(Some(server_config));
                        })
                })
                .unwrap_or(Ok(()));
            if let Err(error) = &result {
                state.logger.log(
                    LogLevel::Error,
                    format!("cannot update HTTP/3 listener {}: {error}", group.address),
                );
            }
            let _ = reply.send(result);
        }
        Http3Control::Remove { address, reply } => {
            let result = if let Some((id, endpoint)) = endpoints.remove(&address) {
                unregister_endpoint(state, &address, id);
                endpoint.close(quinn::VarInt::from_u32(0), b"HTTP/3 listener removed");
                Ok(())
            } else {
                Ok(())
            };
            let _ = reply.send(result);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn start_endpoint(
    socket: StdUdpSocket,
    group: ListenerGroup,
    config: Arc<RuntimeConfig>,
    tls_configs: Option<Arc<HttpTlsConfigs>>,
    state: &SharedState,
    endpoints: &mut HashMap<ListenAddress, (u64, quinn::Endpoint)>,
    tasks: &mut JoinSet<()>,
    shutdown: &watch::Receiver<ShutdownMode>,
) -> Result<(), String> {
    if endpoints.contains_key(&group.address) {
        return Err(format!("HTTP/3 listener {} already exists", group.address));
    }
    let tls_configs = tls_configs
        .ok_or_else(|| format!("no QUIC TLS configuration for listener {}", group.address))?;
    let server_config = build_http3_server_config(&config, &group, tls_configs)
        .map_err(|error| error.to_string())?;
    let endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(server_config),
        socket,
        Arc::new(quinn::TokioRuntime),
    )
    .map_err(|error| error.to_string())?;
    let id = state.next_http3_endpoint_id.fetch_add(1, Ordering::Relaxed);
    state
        .http3_endpoints
        .lock()
        .map_err(|_| "HTTP/3 endpoint registry lock was poisoned".to_string())?
        .entry(group.address.clone())
        .or_default()
        .push((id, endpoint.clone()));
    endpoints.insert(group.address.clone(), (id, endpoint.clone()));
    tasks.spawn(http3_accept_loop(
        endpoint,
        group,
        state.clone(),
        shutdown.clone(),
    ));
    Ok(())
}

fn unregister_endpoints(
    state: &SharedState,
    endpoints: &HashMap<ListenAddress, (u64, quinn::Endpoint)>,
) {
    for (address, (id, _)) in endpoints {
        unregister_endpoint(state, address, *id);
    }
}

fn unregister_endpoint(state: &SharedState, address: &ListenAddress, id: u64) {
    let Ok(mut endpoints) = state.http3_endpoints.lock() else {
        return;
    };
    if let Some(shards) = endpoints.get_mut(address) {
        shards.retain(|(endpoint_id, _)| *endpoint_id != id);
        if shards.is_empty() {
            endpoints.remove(address);
        }
    }
}

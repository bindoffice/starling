use super::*;

pub(in crate::server) fn server_uses_http3(server: &ServerConfig, address: &ListenAddress) -> bool {
    server.http3
        || server.listens.iter().any(|listen| {
            &listen.address == address && listen.quic && (!server.http3_explicit || server.http3)
        })
}

struct Http3CertificateResolver {
    configs: Arc<HttpTlsConfigs>,
}

impl std::fmt::Debug for Http3CertificateResolver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Http3CertificateResolver")
            .finish_non_exhaustive()
    }
}

impl ResolvesServerCert for Http3CertificateResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let entry = self.configs.select_name(client_hello.server_name());
        entry.config.cert_resolver.resolve(client_hello)
    }
}

pub(in crate::server) fn build_http3_server_config(
    config: &RuntimeConfig,
    group: &ListenerGroup,
    tls_configs: Arc<HttpTlsConfigs>,
) -> io::Result<quinn::ServerConfig> {
    let Some(http) = &config.http else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HTTP/3 listener has no http context",
        ));
    };
    let server = &http.servers[group.default_server_id];
    if !server_uses_http3(server, &group.address) && !group.quic {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("HTTP/3 is not enabled for {}", group.address),
        ));
    }
    if !server.context.ssl_protocols.tls13 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HTTP/3 requires TLSv1.3",
        ));
    }

    let mut crypto = (*tls_configs.default.config).clone();
    crypto.alpn_protocols = vec![b"h3".to_vec()];
    // 0-RTT remains opt-in. QUIC only permits an early-data limit of 0 or u32::MAX.
    crypto.max_early_data_size = 0;
    crypto.cert_resolver = Arc::new(Http3CertificateResolver {
        configs: tls_configs,
    });
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(Arc::new(crypto))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let mut quic_config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(server.context.http2_limits.max_concurrent_streams.into());
    // Drain each small stream contiguously rather than interleaving tiny
    // responses across concurrent streams, improving packet packing and p50.
    transport.send_fairness(false);
    let mut ack_frequency = quinn::AckFrequencyConfig::default();
    ack_frequency
        .ack_eliciting_threshold(quinn::VarInt::from_u32(10))
        .max_ack_delay(Some(Duration::from_millis(2)));
    transport.ack_frequency_config(Some(ack_frequency));
    if !server.context.keepalive_timeout.is_zero() {
        transport.max_idle_timeout(Some(
            server
                .context
                .keepalive_timeout
                .try_into()
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?,
        ));
    }
    quic_config.transport = Arc::new(transport);
    Ok(quic_config)
}

pub(in crate::server) async fn install_http3_server_configs(
    state: &SharedState,
    config: &Arc<RuntimeConfig>,
    old_groups: &[ListenerGroup],
    groups: &[ListenerGroup],
    tls_configs: &HashMap<ListenAddress, Arc<HttpTlsConfigs>>,
) -> io::Result<()> {
    let mut desired = HashMap::new();
    for group in groups.iter().filter(|group| group.quic) {
        if !tls_configs.contains_key(&group.address) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("no QUIC TLS configuration for listener {}", group.address),
            ));
        }
        desired.insert(group.address.clone(), group.clone());
    }

    let controls = state
        .http3_control
        .lock()
        .map_err(|_| io::Error::other("HTTP/3 worker control registry lock was poisoned"))?
        .clone();
    let existing = state
        .http3_endpoints
        .lock()
        .map_err(|_| io::Error::other("HTTP/3 endpoint registry lock was poisoned"))?
        .keys()
        .cloned()
        .collect::<Vec<_>>();

    if controls.is_empty() {
        install_without_control_channels(state, config, &desired, &existing, tls_configs)?;
        return Ok(());
    }

    let existing = existing
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    let added = desired
        .iter()
        .filter(|(address, _)| !existing.contains(*address))
        .map(|(address, group)| (address.clone(), group.clone()))
        .collect::<Vec<_>>();
    let removed = existing
        .iter()
        .filter(|address| !desired.contains_key(*address))
        .cloned()
        .collect::<Vec<_>>();
    let rebound = desired
        .iter()
        .filter_map(|(address, group)| {
            let old = old_groups
                .iter()
                .find(|candidate| candidate.address == *address)?;
            (existing.contains(address) && old.quic && old.socket_options != group.socket_options)
                .then(|| (address.clone(), group.clone()))
        })
        .collect::<Vec<_>>();

    for (address, group) in &added {
        if let Err(error) =
            add_http3_listeners(state, &controls, address, group, config, tls_configs).await
        {
            let _ = remove_http3_listeners(state, &controls, address).await;
            return Err(error);
        }
    }

    for (address, _) in &rebound {
        remove_http3_listeners(state, &controls, address).await?;
        let group = desired
            .get(address)
            .expect("rebound listeners are present in the desired set");
        add_http3_listeners(state, &controls, address, group, config, tls_configs).await?;
    }

    for address in &removed {
        remove_http3_listeners(state, &controls, address).await?;
    }

    let rebound = rebound
        .into_iter()
        .map(|(address, _)| address)
        .collect::<std::collections::HashSet<_>>();
    for (address, group) in &desired {
        if !existing.contains(address) || rebound.contains(address) {
            continue;
        }
        let tls_config = tls_configs.get(address).cloned().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("no QUIC TLS configuration for listener {address}"),
            )
        })?;
        update_http3_listeners(
            &controls,
            address,
            group.clone(),
            config.clone(),
            tls_config,
        )
        .await?;
    }
    Ok(())
}

fn install_without_control_channels(
    state: &SharedState,
    config: &RuntimeConfig,
    desired: &HashMap<ListenAddress, ListenerGroup>,
    existing: &[ListenAddress],
    tls_configs: &HashMap<ListenAddress, Arc<HttpTlsConfigs>>,
) -> io::Result<()> {
    let missing = desired
        .keys()
        .filter(|address| !existing.contains(*address))
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "adding QUIC listener {} requires a running worker control channel",
                missing[0]
            ),
        ));
    }
    let mut endpoints = state
        .http3_endpoints
        .lock()
        .map_err(|_| io::Error::other("HTTP/3 endpoint registry lock was poisoned"))?;
    let removed = endpoints
        .keys()
        .filter(|address| !desired.contains_key(*address))
        .cloned()
        .collect::<Vec<_>>();
    for address in removed {
        if let Some(shards) = endpoints.remove(&address) {
            for (_, endpoint) in shards {
                endpoint.close(quinn::VarInt::from_u32(0), b"HTTP/3 disabled");
            }
        }
    }
    for (address, group) in desired {
        let Some(tls_config) = tls_configs.get(address).cloned() else {
            continue;
        };
        if let Some(shards) = endpoints.get_mut(address) {
            for (_, endpoint) in shards {
                let server_config = build_http3_server_config(config, group, tls_config.clone())?;
                endpoint.set_server_config(Some(server_config));
            }
        }
    }
    Ok(())
}

async fn add_http3_listeners(
    state: &SharedState,
    controls: &[mpsc::UnboundedSender<Http3Control>],
    address: &ListenAddress,
    group: &ListenerGroup,
    config: &Arc<RuntimeConfig>,
    tls_configs: &HashMap<ListenAddress, Arc<HttpTlsConfigs>>,
) -> io::Result<()> {
    let ListenAddress::Inet(socket_address) = address else {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("QUIC bind() to {address} is unsupported"),
        ));
    };
    let tls_config = tls_configs.get(address).cloned().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("no QUIC TLS configuration for listener {address}"),
        )
    })?;
    let shards = if group.socket_options.reuseport {
        controls.len()
    } else {
        1
    };
    for sender in controls.iter().take(shards) {
        let socket = bind_udp_socket(*socket_address, &group.socket_options)
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("bind() to udp:{socket_address} failed: {error}"),
                )
            })?
            .into_std()?;
        let (reply, response) = tokio::sync::oneshot::channel();
        sender
            .send(Http3Control::Add {
                socket,
                group: group.clone(),
                config: config.clone(),
                tls_configs: tls_config.clone(),
                reply,
            })
            .map_err(|_| io::Error::other(format!("HTTP/3 worker for {address} is unavailable")))?;
        let result = tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .map_err(|_| io::Error::other(format!("adding QUIC listener {address} timed out")))?
            .map_err(|_| io::Error::other(format!("adding QUIC listener {address} was cancelled")))?
            .map_err(io::Error::other);
        if let Err(error) = result {
            let _ = remove_http3_listeners(state, controls, address).await;
            return Err(error);
        }
    }
    Ok(())
}

async fn update_http3_listeners(
    controls: &[mpsc::UnboundedSender<Http3Control>],
    address: &ListenAddress,
    group: ListenerGroup,
    config: Arc<RuntimeConfig>,
    tls_config: Arc<HttpTlsConfigs>,
) -> io::Result<()> {
    for sender in controls {
        let (reply, response) = tokio::sync::oneshot::channel();
        sender
            .send(Http3Control::Update {
                group: group.clone(),
                config: config.clone(),
                tls_configs: tls_config.clone(),
                reply,
            })
            .map_err(|_| io::Error::other(format!("HTTP/3 worker for {address} is unavailable")))?;
        tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .map_err(|_| io::Error::other(format!("updating QUIC listener {address} timed out")))?
            .map_err(|_| {
                io::Error::other(format!("updating QUIC listener {address} was cancelled"))
            })?
            .map_err(io::Error::other)?;
    }
    Ok(())
}

async fn remove_http3_listeners(
    state: &SharedState,
    controls: &[mpsc::UnboundedSender<Http3Control>],
    address: &ListenAddress,
) -> io::Result<()> {
    for sender in controls {
        let (reply, response) = tokio::sync::oneshot::channel();
        sender
            .send(Http3Control::Remove {
                address: address.clone(),
                reply,
            })
            .map_err(|_| io::Error::other(format!("HTTP/3 worker for {address} is unavailable")))?;
        tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .map_err(|_| io::Error::other(format!("removing QUIC listener {address} timed out")))?
            .map_err(|_| {
                io::Error::other(format!("removing QUIC listener {address} was cancelled"))
            })?
            .map_err(io::Error::other)?;
    }
    if let Ok(mut endpoints) = state.http3_endpoints.lock()
        && let Some(shards) = endpoints.remove(address)
    {
        for (_, endpoint) in shards {
            endpoint.close(quinn::VarInt::from_u32(0), b"HTTP/3 disabled");
        }
    }
    Ok(())
}

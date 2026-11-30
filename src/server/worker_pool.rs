use std::net::{TcpListener as StdTcpListener, UdpSocket as StdUdpSocket};
use std::thread;

#[cfg(unix)]
use std::os::unix::net::UnixListener as StdUnixListener;

use super::*;

pub(in crate::server) struct WorkerPool {
    exits: mpsc::UnboundedReceiver<()>,
    handles: Vec<thread::JoinHandle<()>>,
    runtimes: Vec<tokio::runtime::Runtime>,
    logger: Arc<Logger>,
    unix_socket_paths: UnixSocketCleanup,
}

pub(in crate::server) struct WorkerPoolConfig {
    pub(in crate::server) groups: Vec<ListenerGroup>,
    pub(in crate::server) stream_routes: Vec<StreamRoute>,
    pub(in crate::server) mail_routes: Vec<MailRoute>,
    pub(in crate::server) state: SharedState,
    pub(in crate::server) shutdown: watch::Receiver<ShutdownMode>,
    pub(in crate::server) shutdown_tx: watch::Sender<ShutdownMode>,
    pub(in crate::server) worker_layout: Vec<usize>,
    pub(in crate::server) blocking_thread_limit: usize,
}

impl WorkerPool {
    pub(in crate::server) async fn start(config: WorkerPoolConfig) -> io::Result<Self> {
        let WorkerPoolConfig {
            groups,
            stream_routes,
            mail_routes,
            state,
            shutdown,
            shutdown_tx,
            worker_layout,
            blocking_thread_limit,
        } = config;
        let worker_layout = if worker_layout.is_empty() {
            vec![1]
        } else {
            worker_layout
        };
        let workers = worker_layout.len();
        state.upstream_keepalive.set_worker_slots(&worker_layout);
        state.register_shard_reloads(workers);
        let blocking_threads = (blocking_thread_limit / workers).max(1);
        let mut specs: Vec<WorkerSpec> = (0..workers)
            .map(|id| {
                let (control_tx, control_rx) = mpsc::unbounded_channel();
                WorkerSpec::new(id, control_tx, control_rx)
            })
            .collect();
        if let Ok(mut controls) = state.http3_control.lock() {
            controls.extend(specs.iter().map(|spec| spec.http3_control_tx.clone()));
        } else {
            return Err(io::Error::other(
                "HTTP/3 worker control registry lock was poisoned",
            ));
        }
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut unix_socket_paths = UnixSocketCleanup::default();
        let worker_loads = WorkerLoads::new(workers);

        for group in groups {
            if group.tcp {
                match group.address.clone() {
                    ListenAddress::Inet(address) => {
                        let listener =
                            bind_tcp_listener(address, &group.socket_options).map_err(|err| {
                                io::Error::new(
                                    err.kind(),
                                    format!("bind() to {address} failed: {err}"),
                                )
                            })?;
                        let listeners = clone_tcp_listener(listener.into_std()?, workers)?;
                        let balancers = accept_balancers(&worker_loads, workers);
                        for ((spec, listener), balancer) in
                            specs.iter_mut().zip(listeners).zip(balancers)
                        {
                            spec.http_tcp.push((listener, group.clone(), balancer));
                        }
                    }
                    ListenAddress::Unix(path) => {
                        #[cfg(unix)]
                        {
                            let listener = bind_unix_listener(&path, &group.socket_options)
                                .map_err(|err| {
                                    io::Error::new(
                                        err.kind(),
                                        format!("bind() to unix:{} failed: {err}", path.display()),
                                    )
                                })?;
                            unix_socket_paths.paths.push(path);
                            let listeners = clone_unix_listener(listener.into_std()?, workers)?;
                            for (spec, listener) in specs.iter_mut().zip(listeners) {
                                spec.http_unix.push((listener, group.clone()));
                            }
                        }
                        #[cfg(not(unix))]
                        {
                            let _ = path;
                            return Err(io::Error::new(
                                io::ErrorKind::Unsupported,
                                "UNIX domain listen sockets are unsupported on this platform",
                            ));
                        }
                    }
                }
            }
            if group.quic {
                let ListenAddress::Inet(address) = group.address.clone() else {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!("QUIC bind() to {} is unsupported", group.address),
                    ));
                };
                let shards = if group.socket_options.reuseport && workers > 1 {
                    workers
                } else {
                    1
                };
                for spec in specs.iter_mut().take(shards) {
                    let socket =
                        bind_udp_socket(address, &group.socket_options).map_err(|err| {
                            io::Error::new(
                                err.kind(),
                                format!("bind() to udp:{address} failed: {err}"),
                            )
                        })?;
                    spec.http_quic.push((socket.into_std()?, group.clone()));
                }
            }
        }

        for route in stream_routes {
            if route.udp {
                let ListenAddress::Inet(address) = route.address.clone() else {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!("UDP bind() to {} is unsupported", route.address),
                    ));
                };
                let listener = bind_udp_socket(address, &route.socket_options).map_err(|err| {
                    io::Error::new(err.kind(), format!("bind() to udp:{address} failed: {err}"))
                })?;
                // UDP sessions own per-peer upstream state, so keep each socket
                // on one worker instead of distributing datagrams across maps.
                specs[0].stream_udp.push((listener.into_std()?, route));
                continue;
            }
            match route.address.clone() {
                ListenAddress::Inet(address) => {
                    let listener =
                        bind_tcp_listener(address, &route.socket_options).map_err(|err| {
                            io::Error::new(err.kind(), format!("bind() to {address} failed: {err}"))
                        })?;
                    let listeners = clone_tcp_listener(listener.into_std()?, workers)?;
                    let balancers = accept_balancers(&worker_loads, workers);
                    for ((spec, listener), balancer) in
                        specs.iter_mut().zip(listeners).zip(balancers)
                    {
                        spec.stream_tcp.push((listener, route.clone(), balancer));
                    }
                }
                ListenAddress::Unix(path) => {
                    #[cfg(unix)]
                    {
                        let listener =
                            bind_unix_listener(&path, &route.socket_options).map_err(|err| {
                                io::Error::new(
                                    err.kind(),
                                    format!("bind() to unix:{} failed: {err}", path.display()),
                                )
                            })?;
                        unix_socket_paths.paths.push(path);
                        let listeners = clone_unix_listener(listener.into_std()?, workers)?;
                        for (spec, listener) in specs.iter_mut().zip(listeners) {
                            spec.stream_unix.push((listener, route.clone()));
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = path;
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "UNIX domain stream listen sockets are unsupported on this platform",
                        ));
                    }
                }
            }
        }

        for route in mail_routes {
            match route.address.clone() {
                ListenAddress::Inet(address) => {
                    let listener =
                        bind_tcp_listener(address, &route.socket_options).map_err(|err| {
                            io::Error::new(err.kind(), format!("bind() to {address} failed: {err}"))
                        })?;
                    let listeners = clone_tcp_listener(listener.into_std()?, workers)?;
                    for (spec, listener) in specs.iter_mut().zip(listeners) {
                        spec.mail_tcp.push((listener, route.clone()));
                    }
                }
                ListenAddress::Unix(path) => {
                    #[cfg(unix)]
                    {
                        let listener =
                            bind_unix_listener(&path, &route.socket_options).map_err(|err| {
                                io::Error::new(
                                    err.kind(),
                                    format!("bind() to unix:{} failed: {err}", path.display()),
                                )
                            })?;
                        unix_socket_paths.paths.push(path);
                        let listeners = clone_unix_listener(listener.into_std()?, workers)?;
                        for (spec, listener) in specs.iter_mut().zip(listeners) {
                            spec.mail_unix.push((listener, route.clone()));
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = path;
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "UNIX domain mail listen sockets are unsupported on this platform",
                        ));
                    }
                }
            }
        }

        let mut prepared = Vec::with_capacity(workers);
        for (spec, worker_threads) in specs.into_iter().zip(worker_layout) {
            let runtime = match build_worker_runtime(worker_threads, blocking_threads) {
                Ok(runtime) => runtime,
                Err(err) => {
                    let runtimes = prepared
                        .into_iter()
                        .map(|(runtime, _, _)| runtime)
                        .collect();
                    shutdown_runtimes_off_context(runtimes).await;
                    return Err(err);
                }
            };
            let worker = {
                let _guard = runtime.enter();
                match spec.prepare() {
                    Ok(worker) => worker,
                    Err(err) => {
                        let mut runtimes = prepared
                            .into_iter()
                            .map(|(runtime, _, _)| runtime)
                            .collect::<Vec<_>>();
                        runtimes.push(runtime);
                        shutdown_runtimes_off_context(runtimes).await;
                        return Err(err);
                    }
                }
            };
            prepared.push((runtime, worker, worker_threads));
        }

        let (exit_tx, exits) = mpsc::unbounded_channel();
        let mut handles = Vec::with_capacity(workers);
        let mut runtimes = Vec::with_capacity(workers);
        for (runtime, worker, worker_threads) in prepared {
            let mut state = state.clone();
            // Match nginx's per-worker keepalive cache even though workers share
            // one process and one backing pool.
            state.upstream_keepalive_worker = worker.id;
            let shutdown = shutdown.clone();
            let exit_tx = exit_tx.clone();
            let worker_id = worker.id;
            if worker_threads > 1 {
                runtime.handle().spawn(async move {
                    let mut notice = ExitNotice::new(exit_tx);
                    worker_main(worker, state, shutdown).await;
                    notice.notify();
                });
                runtimes.push(runtime);
                continue;
            }
            let runtime_slot = Arc::new(std::sync::Mutex::new(Some(runtime)));
            let worker_runtime = runtime_slot.clone();
            let spawn = thread::Builder::new()
                .name(format!("starling-worker-{worker_id}"))
                .stack_size(crate::runtime::WORKER_THREAD_STACK_SIZE)
                .spawn(move || {
                    let runtime = worker_runtime
                        .lock()
                        .expect("worker runtime slot poisoned")
                        .take()
                        .expect("worker runtime was already taken");
                    let mut notice = ExitNotice::new(exit_tx);
                    runtime.block_on(worker_main(worker, state, shutdown));
                    notice.notify();
                });
            match spawn {
                Ok(handle) => {
                    handles.push(handle);
                    drop(runtime_slot);
                }
                Err(err) => {
                    let failed_runtime = runtime_slot
                        .lock()
                        .expect("worker runtime slot poisoned")
                        .take();
                    let _ = shutdown_tx.send(ShutdownMode::Fast);
                    for handle in handles {
                        let _ = handle.join();
                    }
                    if let Some(runtime) = failed_runtime {
                        runtimes.push(runtime);
                    }
                    shutdown_runtimes_off_context(runtimes).await;
                    return Err(io::Error::other(format!(
                        "failed to create worker thread: {err}"
                    )));
                }
            }
        }

        Ok(Self {
            exits,
            handles,
            runtimes,
            logger: state.logger.clone(),
            unix_socket_paths,
        })
    }

    pub(in crate::server) async fn wait(mut self) {
        let worker_count = self.handles.len() + self.runtimes.len();
        for _ in 0..worker_count {
            if self.exits.recv().await.is_none() {
                break;
            }
        }
        for (worker_id, handle) in self.handles.drain(..).enumerate() {
            if handle.join().is_err() {
                self.logger
                    .log(LogLevel::Error, format!("worker {worker_id} thread failed"));
            }
        }
        let runtimes = std::mem::take(&mut self.runtimes);
        shutdown_runtimes_off_context(runtimes).await;
        drop(self.unix_socket_paths);
    }
}

async fn shutdown_runtimes_off_context(runtimes: Vec<tokio::runtime::Runtime>) {
    if runtimes.is_empty() {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || {
        for runtime in runtimes {
            runtime.shutdown_timeout(Duration::from_millis(100));
        }
    })
    .await;
}

fn build_worker_runtime(
    threads: usize,
    blocking_threads: usize,
) -> io::Result<tokio::runtime::Runtime> {
    let mut builder = if threads > 1 {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(threads);
        builder
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    builder
        .enable_all()
        .max_blocking_threads(blocking_threads.max(1))
        .thread_name("starling-worker")
        .thread_stack_size(crate::runtime::WORKER_THREAD_STACK_SIZE)
        .build()
        .map_err(|err| io::Error::other(format!("failed to create worker async runtime: {err}")))
}

struct WorkerSpec {
    id: usize,
    http3_control_tx: mpsc::UnboundedSender<Http3Control>,
    http3_control: mpsc::UnboundedReceiver<Http3Control>,
    http_tcp: Vec<(StdTcpListener, ListenerGroup, Option<AcceptBalancer>)>,
    http_quic: Vec<(StdUdpSocket, ListenerGroup)>,
    stream_tcp: Vec<(StdTcpListener, StreamRoute, Option<AcceptBalancer>)>,
    stream_udp: Vec<(StdUdpSocket, StreamRoute)>,
    mail_tcp: Vec<(StdTcpListener, MailRoute)>,
    #[cfg(unix)]
    http_unix: Vec<(StdUnixListener, ListenerGroup)>,
    #[cfg(unix)]
    stream_unix: Vec<(StdUnixListener, StreamRoute)>,
    #[cfg(unix)]
    mail_unix: Vec<(StdUnixListener, MailRoute)>,
}

impl WorkerSpec {
    fn new(
        id: usize,
        http3_control_tx: mpsc::UnboundedSender<Http3Control>,
        http3_control: mpsc::UnboundedReceiver<Http3Control>,
    ) -> Self {
        Self {
            id,
            http3_control_tx,
            http3_control,
            http_tcp: Vec::new(),
            http_quic: Vec::new(),
            stream_tcp: Vec::new(),
            stream_udp: Vec::new(),
            mail_tcp: Vec::new(),
            #[cfg(unix)]
            http_unix: Vec::new(),
            #[cfg(unix)]
            stream_unix: Vec::new(),
            #[cfg(unix)]
            mail_unix: Vec::new(),
        }
    }

    fn prepare(self) -> io::Result<PreparedWorker> {
        let mut http_tcp = Vec::with_capacity(self.http_tcp.len());
        for (listener, group, balancer) in self.http_tcp {
            http_tcp.push((TcpListener::from_std(listener)?, group, balancer));
        }
        let http_quic = self.http_quic;
        let mut stream_tcp = Vec::with_capacity(self.stream_tcp.len());
        for (listener, route, balancer) in self.stream_tcp {
            stream_tcp.push((TcpListener::from_std(listener)?, route, balancer));
        }
        let mut stream_udp = Vec::with_capacity(self.stream_udp.len());
        for (socket, route) in self.stream_udp {
            stream_udp.push((UdpSocket::from_std(socket)?, route));
        }
        let mut mail_tcp = Vec::with_capacity(self.mail_tcp.len());
        for (listener, route) in self.mail_tcp {
            mail_tcp.push((TcpListener::from_std(listener)?, route));
        }
        #[cfg(unix)]
        let mut http_unix = Vec::with_capacity(self.http_unix.len());
        #[cfg(unix)]
        for (listener, group) in self.http_unix {
            http_unix.push((UnixListener::from_std(listener)?, group));
        }
        #[cfg(unix)]
        let mut stream_unix = Vec::with_capacity(self.stream_unix.len());
        #[cfg(unix)]
        for (listener, route) in self.stream_unix {
            stream_unix.push((UnixListener::from_std(listener)?, route));
        }
        #[cfg(unix)]
        let mut mail_unix = Vec::with_capacity(self.mail_unix.len());
        #[cfg(unix)]
        for (listener, route) in self.mail_unix {
            mail_unix.push((UnixListener::from_std(listener)?, route));
        }
        Ok(PreparedWorker {
            id: self.id,
            http3_control: self.http3_control,
            http_tcp,
            http_quic,
            stream_tcp,
            stream_udp,
            mail_tcp,
            #[cfg(unix)]
            http_unix,
            #[cfg(unix)]
            stream_unix,
            #[cfg(unix)]
            mail_unix,
        })
    }
}

struct PreparedWorker {
    id: usize,
    http3_control: mpsc::UnboundedReceiver<Http3Control>,
    http_tcp: Vec<(TcpListener, ListenerGroup, Option<AcceptBalancer>)>,
    http_quic: Vec<(StdUdpSocket, ListenerGroup)>,
    stream_tcp: Vec<(TcpListener, StreamRoute, Option<AcceptBalancer>)>,
    stream_udp: Vec<(UdpSocket, StreamRoute)>,
    mail_tcp: Vec<(TcpListener, MailRoute)>,
    #[cfg(unix)]
    http_unix: Vec<(UnixListener, ListenerGroup)>,
    #[cfg(unix)]
    stream_unix: Vec<(UnixListener, StreamRoute)>,
    #[cfg(unix)]
    mail_unix: Vec<(UnixListener, MailRoute)>,
}

async fn worker_main(
    worker: PreparedWorker,
    state: SharedState,
    global_shutdown: watch::Receiver<ShutdownMode>,
) {
    // Isolate per-shard shutdown watch contention so connections across worker
    // runtimes never contend on a single process-wide watch Notify mutex.
    let (shutdown, relay) = spawn_worker_shutdown_relay(global_shutdown);
    let mut tasks = JoinSet::new();
    for (listener, group, balancer) in worker.http_tcp {
        tasks.spawn(accept_loop(
            listener,
            group,
            state.clone(),
            shutdown.clone(),
            balancer,
        ));
    }
    tasks.spawn(http3_control_loop(
        worker.http3_control,
        worker.http_quic,
        state.clone(),
        shutdown.clone(),
    ));
    #[cfg(unix)]
    for (listener, group) in worker.http_unix {
        tasks.spawn(accept_unix_loop(
            listener,
            group,
            state.clone(),
            shutdown.clone(),
        ));
    }
    for (listener, route, balancer) in worker.stream_tcp {
        tasks.spawn(stream_accept_loop(
            listener,
            route,
            state.clone(),
            shutdown.clone(),
            balancer,
        ));
    }
    #[cfg(unix)]
    for (listener, route) in worker.stream_unix {
        tasks.spawn(stream_unix_accept_loop(
            listener,
            route,
            state.clone(),
            shutdown.clone(),
        ));
    }
    for (listener, route) in worker.stream_udp {
        tasks.spawn(stream_udp_loop(
            listener,
            route,
            state.clone(),
            shutdown.clone(),
        ));
    }
    for (listener, route) in worker.mail_tcp {
        tasks.spawn(mail_accept_loop(
            listener,
            route,
            state.clone(),
            shutdown.clone(),
        ));
    }
    #[cfg(unix)]
    for (listener, route) in worker.mail_unix {
        tasks.spawn(mail_unix_accept_loop(
            listener,
            route,
            state.clone(),
            shutdown.clone(),
        ));
    }

    while !tasks.is_empty() {
        if let Some(Err(err)) = tasks.join_next().await {
            state.logger.log(
                LogLevel::Error,
                format!("worker {} listener task failed: {err}", worker.id),
            );
        }
    }
    let mut shutdown = shutdown;
    let _ = wait_for_shutdown(&mut shutdown).await;
    relay.abort();
}

struct ExitNotice {
    sender: Option<mpsc::UnboundedSender<()>>,
}

impl ExitNotice {
    fn new(sender: mpsc::UnboundedSender<()>) -> Self {
        Self {
            sender: Some(sender),
        }
    }

    fn notify(&mut self) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(());
        }
    }
}

impl Drop for ExitNotice {
    fn drop(&mut self) {
        self.notify();
    }
}

fn clone_tcp_listener(listener: StdTcpListener, workers: usize) -> io::Result<Vec<StdTcpListener>> {
    let mut listeners = Vec::with_capacity(workers);
    for _ in 1..workers {
        listeners.push(listener.try_clone()?);
    }
    listeners.push(listener);
    Ok(listeners)
}

#[cfg(unix)]
fn clone_unix_listener(
    listener: StdUnixListener,
    workers: usize,
) -> io::Result<Vec<StdUnixListener>> {
    let mut listeners = Vec::with_capacity(workers);
    for _ in 1..workers {
        listeners.push(listener.try_clone()?);
    }
    listeners.push(listener);
    Ok(listeners)
}

#[derive(Default)]
pub(in crate::server) struct UnixSocketCleanup {
    paths: Vec<PathBuf>,
}

impl Drop for UnixSocketCleanup {
    fn drop(&mut self) {
        for path in self.paths.drain(..) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn spawn_worker_shutdown_relay(
    mut global_shutdown: watch::Receiver<ShutdownMode>,
) -> (watch::Receiver<ShutdownMode>, tokio::task::JoinHandle<()>) {
    let initial_mode = *global_shutdown.borrow_and_update();
    let (local_shutdown_tx, shutdown) = watch::channel(initial_mode);
    let relay = tokio::spawn(async move {
        if initial_mode == ShutdownMode::Fast {
            return;
        }
        loop {
            match global_shutdown.changed().await {
                Ok(()) => {
                    let mode = *global_shutdown.borrow_and_update();
                    let _ = local_shutdown_tx.send(mode);
                    if mode == ShutdownMode::Fast {
                        break;
                    }
                }
                Err(_) => {
                    let _ = local_shutdown_tx.send(ShutdownMode::Fast);
                    break;
                }
            }
        }
    });
    (shutdown, relay)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn worker_shutdown_relay_keeps_sender_alive_through_graceful_until_fast() {
        let (global_tx, global_rx) = watch::channel(ShutdownMode::Running);
        let (mut local_rx, relay) = spawn_worker_shutdown_relay(global_rx);

        global_tx.send(ShutdownMode::Graceful).unwrap();
        local_rx.changed().await.unwrap();
        assert_eq!(*local_rx.borrow_and_update(), ShutdownMode::Graceful);

        // Sender must remain alive during Graceful drain so receivers do not
        // observe a closed channel and misinterpret it as Fast shutdown.
        tokio::task::yield_now().await;
        assert!(
            !relay.is_finished(),
            "relay must stay alive during Graceful shutdown to forward Fast"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), local_rx.changed())
                .await
                .is_err(),
            "local shutdown channel must not spuriously close after Graceful"
        );

        global_tx.send(ShutdownMode::Fast).unwrap();
        local_rx.changed().await.unwrap();
        assert_eq!(*local_rx.borrow_and_update(), ShutdownMode::Fast);
        relay.await.unwrap();
    }
}

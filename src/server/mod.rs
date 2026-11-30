use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io;
use std::io::BufReader as StdBufReader;
use std::net::{IpAddr, SocketAddr};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use base64::Engine as _;
use bytes::Bytes;
use h2::RecvStream;
use h2::server::{self as h2_server, SendResponse};
use http::{Request as HttpRequest, Response as HttpResponse, StatusCode};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
    ReadBuf,
};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{RwLock, mpsc, watch};
use tokio::task::JoinSet;
#[cfg(test)]
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::{
    CertificateDer, CertificateRevocationListDer, PrivateKeyDer,
};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;
use tokio_rustls::{LazyConfigAcceptor, TlsConnector};

use crate::auth::{find_user_password, parse_authorization_header, verify_password};
#[cfg(test)]
use crate::config::match_location;
use crate::config::{
    AccessLogDestination, AccessLogPath, AccessLogTarget, AccessRule, AutoindexFormat,
    ClientCertificateVerify, Condition, ConditionalConfig, ContentHandlerKind, DavMethod,
    DisableSymlinksMode, EffectiveConfig, ErrorPage, ErrorPageOverwrite, ExpiresOffset,
    ExpiresValue, FastCgiPassConfig, FileTest, GeoVariable, GrpcPassConfig, GzipDisableConfig,
    GzipProxiedConfig, GzipStatic, Http2Limits, HttpConfig, IfModifiedSince, LimitExcept,
    LimitReqLimit, LingeringClose, ListenAddress, ListenKeepalive, ListenSocketOptions,
    LocationConfig, LocationMatcher, LogEscapeMode, LogLevel, MailAuthHttpAddress,
    MailAuthHttpConfig, MailAuthMethod, MailConfig, MailProtocol, MailProxyProtocol, MailServer,
    MailSessionCache, MailStartTls, MapVariable, MemcachedPassConfig, NextUpstreamConfig,
    OpenLogFileCacheConfig, ProxyCookieFlagsRule, ProxyPassConfig, ProxyRedirectConfig,
    ProxyRedirectRule, RewriteAction, RewriteFlag, RuntimeConfig, STREAM_PROXY_RESPONSES_UNLIMITED,
    ScgiPassConfig, ServerConfig, ServerName, ServerTokens, SetVariable, SplitClientsVariable,
    StoreConfig, StreamHandler, TlsCipherConfig, TlsCipherSuite, TlsProtocols,
    UpstreamAttemptTiming, UpstreamConfig, UpstreamKeepaliveConfig, UpstreamPeerGuard,
    UpstreamServer, UserIdConfig, UserIdEnable, UserIdExpires, UwsgiPassConfig, normalize_uri,
    normalize_uri_with_merge, parse_size_value,
};
#[cfg(test)]
use crate::http::read_upstream_response_timed_with_rate;
use crate::http::{
    AccelBuffering, BodyBuffer, Header, MAX_BODY_BYTES, ReadRate, Request, RequestBodyFile,
    RequestHeadLimits, RequestHeadParseBuffers, Response, ResponseBody, ResponseRate,
    ResponseStream, ResponseStreamItem, ResponseWriteOptions, TempFileGuard,
    UpstreamBodyBufferOptions, UpstreamBodyBufferPolicy, UpstreamBodyKind, UpstreamResponse,
    UpstreamResponseHead, error_response, parse_accel_buffering, prepare_response_for_write,
    prepare_response_headers, read_request_head_with_limits_and_buffers,
    read_upstream_response_body_with_options, read_upstream_response_head_with_scratch,
    reason_phrase, response_head_length, sanitize_header_value, store_request_body,
    try_parse_buffered_request_head, write_prepared_response_head,
    write_prepared_response_with_scratch, write_response,
};
use crate::logging::{
    Logger, append_access_log, flush_access_logs, log_filter_allows, nginx_access_timestamp,
    render_log_format, render_log_format_bytes, reopen_access_logs, send_syslog,
};

mod auto_https;
mod early_hints;
mod tls;
mod user_agent;
use auto_https::*;
use early_hints::*;
#[cfg(test)]
use tls::{
    CertificateResolver, build_client_cert_verifier, build_client_tls_config,
    client_certificate_info, load_certificate_paths, load_certificates, load_revocation_lists,
    load_root_certificates,
};
use tls::{
    ClientTlsConfigCache, ClientTlsOptions, HttpTlsConfigs, ServerCertificateEntry,
    ServerCertificateResolver, StreamTlsConfigs, TlsConnectionInfo, accept_http_tls,
    accept_stream_tls, build_mail_client_cert_verifier, build_mail_client_certificate_verifier,
    build_stream_tls_configs, build_tls_configs, client_certificate_verify_failure,
    install_crypto_provider, load_certificate_entries, rustls_protocol_versions,
    tls_connection_info, tls_crypto_provider,
};
mod upstream;
use upstream::*;
mod variables;
use variables::*;
mod http2;
mod http2_budget;
mod http3;
mod http_error_log;
mod listener_socket;
mod prefixed;
mod request;
mod resolver;
mod response;
mod socket_control;
mod temp_cleanup;
use http_error_log::*;
use http2::*;
use http2_budget::Http2Budget;
use http3::*;
use listener_socket::*;
use prefixed::*;
use request::*;
use response::*;
use socket_control::*;
use temp_cleanup::cleanup_stale_temp_files;
mod worker_pool;
use worker_pool::*;
mod limits;
use limits::*;
mod mail;
#[cfg(unix)]
use mail::mail_unix_accept_loop;
use mail::{
    MailRoute, MailTlsRuntimeConfig, build_mail_loggers, build_mail_resolvers, build_mail_routes,
    build_mail_tls_configs, mail_accept_loop, reopen_mail_loggers,
};
mod stream;
use stream::{
    StreamRoute, build_stream_loggers, build_stream_routes, stream_accept_loop, stream_udp_loop,
};
#[cfg(test)]
use stream::{handle_stream_connection, handle_stream_udp_session};
#[cfg(unix)]
use stream::{reopen_stream_loggers, stream_unix_accept_loop};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::server) enum ShutdownMode {
    Running = 0,
    Graceful = 1,
    Fast = 2,
}

impl ShutdownMode {
    #[inline]
    pub(in crate::server) fn requested(self) -> bool {
        self != Self::Running
    }

    #[inline]
    pub(in crate::server) fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Running,
            1 => Self::Graceful,
            _ => Self::Fast,
        }
    }
}

#[repr(align(64))]
pub(in crate::server) struct AtomicShutdownMode {
    mode: AtomicU8,
}

impl AtomicShutdownMode {
    pub(in crate::server) fn new(mode: ShutdownMode) -> Self {
        Self {
            mode: AtomicU8::new(mode as u8),
        }
    }

    #[inline]
    pub(in crate::server) fn load(&self) -> ShutdownMode {
        ShutdownMode::from_u8(self.mode.load(Ordering::Relaxed))
    }

    #[inline]
    pub(in crate::server) fn store(&self, mode: ShutdownMode) {
        self.mode.store(mode as u8, Ordering::Release);
    }
}

#[derive(Clone)]
pub(in crate::server) struct ShutdownSignal {
    mode: Arc<AtomicShutdownMode>,
    rx: watch::Receiver<ShutdownMode>,
}

impl ShutdownSignal {
    #[inline]
    pub(in crate::server) fn mode(&self) -> ShutdownMode {
        self.mode.load()
    }

    pub(in crate::server) fn into_parts(
        self,
    ) -> (Arc<AtomicShutdownMode>, watch::Receiver<ShutdownMode>) {
        (self.mode, self.rx)
    }
}

pub(in crate::server) struct ShutdownFanout {
    mode: Arc<AtomicShutdownMode>,
    shards: Box<[watch::Sender<ShutdownMode>]>,
    next: usize,
}

impl ShutdownFanout {
    pub(in crate::server) fn new(initial: ShutdownMode, shards: usize) -> Self {
        let shard_count = shards.max(1);
        Self {
            mode: Arc::new(AtomicShutdownMode::new(initial)),
            shards: (0..shard_count)
                .map(|_| watch::channel(initial).0)
                .collect(),
            next: 0,
        }
    }

    pub(in crate::server) fn subscribe(&mut self) -> ShutdownSignal {
        let index = self.next % self.shards.len();
        self.next = self.next.wrapping_add(1);
        ShutdownSignal {
            mode: Arc::clone(&self.mode),
            rx: self.shards[index].subscribe(),
        }
    }

    pub(in crate::server) fn send(&self, mode: ShutdownMode) {
        self.mode.store(mode);
        for sender in self.shards.iter() {
            let _ = sender.send(mode);
        }
    }
}

impl Drop for ShutdownFanout {
    fn drop(&mut self) {
        self.mode.store(ShutdownMode::Fast);
    }
}

#[cfg(test)]
pub(in crate::server) struct ShutdownTestSender {
    mode: Arc<AtomicShutdownMode>,
    tx: watch::Sender<ShutdownMode>,
}

#[cfg(test)]
impl ShutdownTestSender {
    pub(in crate::server) fn send(&self, mode: ShutdownMode) {
        self.mode.store(mode);
        let _ = self.tx.send(mode);
    }
}

#[cfg(test)]
impl Drop for ShutdownTestSender {
    fn drop(&mut self) {
        self.mode.store(ShutdownMode::Fast);
    }
}

#[cfg(test)]
pub(in crate::server) fn shutdown_signal_channel(
    initial: ShutdownMode,
) -> (ShutdownTestSender, ShutdownSignal) {
    let mode = Arc::new(AtomicShutdownMode::new(initial));
    let (tx, rx) = watch::channel(initial);
    (
        ShutdownTestSender {
            mode: Arc::clone(&mode),
            tx,
        },
        ShutdownSignal { mode, rx },
    )
}

pub(in crate::server) async fn wait_for_shutdown(
    shutdown: &mut watch::Receiver<ShutdownMode>,
) -> ShutdownMode {
    let current = *shutdown.borrow_and_update();
    if current.requested() {
        return current;
    }
    loop {
        match shutdown.changed().await {
            Ok(()) => {
                let mode = *shutdown.borrow_and_update();
                if mode.requested() {
                    return mode;
                }
            }
            // A dropped sender is treated as an immediate shutdown request.
            Err(_) => return ShutdownMode::Fast,
        }
    }
}

pub(in crate::server) async fn wait_for_optional_shutdown(
    shutdown: &mut Option<watch::Receiver<ShutdownMode>>,
) -> ShutdownMode {
    match shutdown {
        Some(shutdown) => wait_for_shutdown(shutdown).await,
        None => std::future::pending().await,
    }
}

pub(in crate::server) async fn wait_for_optional_shutdown_signal(
    shutdown: &mut Option<ShutdownSignal>,
) -> ShutdownMode {
    match shutdown {
        Some(signal) => {
            let current = signal.mode();
            if current.requested() {
                return current;
            }
            wait_for_shutdown(&mut signal.rx).await
        }
        None => std::future::pending().await,
    }
}

const RELOAD_SUBSHARDS_PER_WORKER: usize = 16;

#[repr(align(64))]
struct AtomicReloadGeneration {
    generation: AtomicU64,
}

#[repr(align(64))]
struct ReloadWorkerShards {
    senders: Box<[watch::Sender<u64>]>,
    next: AtomicUsize,
}

impl ReloadWorkerShards {
    fn new(current: u64, subshards: usize) -> Self {
        Self {
            senders: (0..subshards.max(1))
                .map(|_| watch::channel(current).0)
                .collect(),
            next: AtomicUsize::new(0),
        }
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        let index = self.next.fetch_add(1, Ordering::Relaxed) % self.senders.len();
        self.senders[index].subscribe()
    }

    fn notify(&self, generation: u64) {
        for sender in self.senders.iter() {
            let _ = sender.send(generation);
        }
    }
}

pub(in crate::server) struct ReloadNotifier {
    generation: AtomicReloadGeneration,
    fallback: watch::Sender<u64>,
    workers: ArcSwap<Vec<ReloadWorkerShards>>,
}

impl ReloadNotifier {
    pub(in crate::server) fn new() -> Self {
        let (fallback, _) = watch::channel(0_u64);
        Self {
            generation: AtomicReloadGeneration {
                generation: AtomicU64::new(0),
            },
            fallback,
            workers: ArcSwap::from_pointee(Vec::new()),
        }
    }

    #[inline]
    pub(in crate::server) fn generation(&self) -> u64 {
        self.generation.generation.load(Ordering::Relaxed)
    }

    pub(in crate::server) fn register_workers(&self, workers: usize) {
        let current = self.generation.generation.load(Ordering::Acquire);
        let shards: Vec<ReloadWorkerShards> = (0..workers)
            .map(|_| ReloadWorkerShards::new(current, RELOAD_SUBSHARDS_PER_WORKER))
            .collect();
        self.workers.store(Arc::new(shards));
    }

    pub(in crate::server) fn subscribe(&self, worker: usize) -> watch::Receiver<u64> {
        let workers = self.workers.load();
        if let Some(shard) = workers.get(worker) {
            return shard.subscribe();
        }
        self.fallback.subscribe()
    }

    pub(in crate::server) fn notify(&self) {
        let next_generation = self
            .generation
            .generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let _ = self.fallback.send(next_generation);
        let workers = self.workers.load();
        for shard in workers.iter() {
            shard.notify(next_generation);
        }
    }
}

type Http3EndpointRegistry = HashMap<ListenAddress, Vec<(u64, quinn::Endpoint)>>;

#[derive(Clone)]
pub struct SharedState {
    inner: Arc<SharedStateInner>,
    upstream_keepalive_worker: usize,
}

impl std::ops::Deref for SharedState {
    type Target = SharedStateInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

pub struct SharedStateInner {
    config: Arc<ArcSwap<RuntimeSnapshot>>,
    reload: ReloadNotifier,
    tls_configs: Arc<RwLock<HashMap<ListenAddress, Arc<HttpTlsConfigs>>>>,
    http3_endpoints: Arc<Mutex<Http3EndpointRegistry>>,
    http3_control: Arc<Mutex<Vec<mpsc::UnboundedSender<Http3Control>>>>,
    next_http3_endpoint_id: Arc<AtomicU64>,
    tls_reload_lock: Arc<tokio::sync::Mutex<()>>,
    stream_tls_configs: Arc<RwLock<HashMap<ListenAddress, Arc<StreamTlsConfigs>>>>,
    mail_tls_configs: Arc<RwLock<HashMap<ListenAddress, Arc<MailTlsRuntimeConfig>>>>,
    logger: Arc<Logger>,
    stream_loggers: Arc<RwLock<HashMap<usize, Arc<Logger>>>>,
    mail_loggers: Arc<RwLock<HashMap<usize, Arc<Logger>>>>,
    mail_resolvers: Arc<RwLock<HashMap<usize, resolver::Resolver>>>,
    limits: Arc<Mutex<LimitState>>,
    stats: Arc<ConnectionStats>,
    upstream_keepalive: Arc<UpstreamKeepalivePool>,
    proxy_cache: Arc<ProxyCacheRegistry>,
    client_tls_cache: Arc<ClientTlsConfigCache>,
    http2_budget: Arc<Http2Budget>,
    auto_https: Arc<AutoHttpsState>,
}

#[derive(Clone)]
pub(in crate::server) struct RuntimeSnapshot {
    pub(in crate::server) config: Arc<RuntimeConfig>,
    pub(in crate::server) listener_groups: Arc<[ListenerGroup]>,
    pub(in crate::server) http_error_loggers: HttpErrorLoggers,
    pub(in crate::server) upstream_keepalive_generation: u64,
}

impl SharedState {
    pub(in crate::server) fn from_inner(inner: SharedStateInner) -> Self {
        Self {
            inner: Arc::new(inner),
            upstream_keepalive_worker: 0,
        }
    }

    pub(in crate::server) fn register_shard_reloads(&self, workers: usize) {
        self.reload.register_workers(workers);
    }

    #[inline]
    pub(in crate::server) fn reload_generation(&self) -> u64 {
        self.reload.generation()
    }

    /// Pair a request config with its keepalive generation in one atomic load.
    pub(in crate::server) fn config_snapshot(&self) -> Arc<RuntimeSnapshot> {
        self.config.load_full()
    }

    pub(in crate::server) fn current_config(&self) -> Arc<RuntimeConfig> {
        self.config.load().config.clone()
    }

    pub(in crate::server) fn reload_receiver(&self) -> watch::Receiver<u64> {
        self.reload.subscribe(self.upstream_keepalive_worker)
    }

    pub(in crate::server) fn notify_reload(&self) {
        self.reload.notify();
    }
}

const CONNECTION_STATS_SHARDS: usize = 64;
static NEXT_STATS_SHARD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
thread_local! {
    static STATS_THREAD_SHARD: usize =
        NEXT_STATS_SHARD.fetch_add(1, Ordering::Relaxed) & (CONNECTION_STATS_SHARDS - 1);
}

#[repr(align(64))]
#[derive(Default)]
struct ConnectionStatsShard {
    accepted: AtomicU64,
    handled: AtomicU64,
    requests: AtomicU64,
    active: AtomicU64,
    reading: AtomicU64,
    writing: AtomicU64,
    waiting: AtomicU64,
}

#[repr(align(64))]
struct ConnectionStats {
    next_id: AtomicU64,
    shards: Box<[ConnectionStatsShard]>,
}

impl Default for ConnectionStats {
    fn default() -> Self {
        Self {
            next_id: AtomicU64::new(0),
            shards: (0..CONNECTION_STATS_SHARDS)
                .map(|_| ConnectionStatsShard::default())
                .collect(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnectionPhase {
    Idle,
    Reading,
    Waiting,
    Writing,
}

struct ConnectionStatsGuard {
    stats: Arc<ConnectionStats>,
    shard: usize,
    phase: Option<ConnectionPhase>,
    id: u64,
}

impl ConnectionStats {
    fn connection_started(self: &Arc<Self>) -> ConnectionStatsGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let shard = STATS_THREAD_SHARD.with(|slot| *slot);
        let counters = &self.shards[shard];
        counters.accepted.fetch_add(1, Ordering::Relaxed);
        counters.handled.fetch_add(1, Ordering::Relaxed);
        counters.active.fetch_add(1, Ordering::Relaxed);
        ConnectionStatsGuard {
            stats: self.clone(),
            shard,
            phase: Some(ConnectionPhase::Idle),
            id,
        }
    }

    fn inc_requests(&self) {
        let shard = STATS_THREAD_SHARD.with(|slot| *slot);
        self.shards[shard].requests.fetch_add(1, Ordering::Relaxed);
    }

    fn accepted(&self) -> u64 {
        self.shards
            .iter()
            .map(|shard| shard.accepted.load(Ordering::Relaxed))
            .sum()
    }

    fn handled(&self) -> u64 {
        self.shards
            .iter()
            .map(|shard| shard.handled.load(Ordering::Relaxed))
            .sum()
    }

    fn requests(&self) -> u64 {
        self.shards
            .iter()
            .map(|shard| shard.requests.load(Ordering::Relaxed))
            .sum()
    }

    fn active(&self) -> u64 {
        self.shards
            .iter()
            .map(|shard| shard.active.load(Ordering::Relaxed))
            .sum()
    }

    fn reading(&self) -> u64 {
        self.shards
            .iter()
            .map(|shard| shard.reading.load(Ordering::Relaxed))
            .sum()
    }

    fn writing(&self) -> u64 {
        self.shards
            .iter()
            .map(|shard| shard.writing.load(Ordering::Relaxed))
            .sum()
    }

    fn waiting(&self) -> u64 {
        self.shards
            .iter()
            .map(|shard| shard.waiting.load(Ordering::Relaxed))
            .sum()
    }
}

impl ConnectionStatsGuard {
    fn id(&self) -> u64 {
        self.id
    }

    fn set_idle(&mut self) {
        self.transition(ConnectionPhase::Idle);
    }

    fn set_reading(&mut self) {
        self.transition(ConnectionPhase::Reading);
    }

    fn set_writing(&mut self) {
        self.transition(ConnectionPhase::Writing);
    }

    fn set_waiting(&mut self) {
        self.transition(ConnectionPhase::Waiting);
    }

    fn transition(&mut self, next: ConnectionPhase) {
        if self.phase == Some(next) {
            return;
        }
        let counters = &self.stats.shards[self.shard];
        match self.phase {
            Some(ConnectionPhase::Reading) => {
                counters.reading.fetch_sub(1, Ordering::Relaxed);
            }
            Some(ConnectionPhase::Waiting) => {
                counters.waiting.fetch_sub(1, Ordering::Relaxed);
            }
            Some(ConnectionPhase::Writing) => {
                counters.writing.fetch_sub(1, Ordering::Relaxed);
            }
            Some(ConnectionPhase::Idle) | None => {}
        }
        match next {
            ConnectionPhase::Reading => {
                counters.reading.fetch_add(1, Ordering::Relaxed);
            }
            ConnectionPhase::Waiting => {
                counters.waiting.fetch_add(1, Ordering::Relaxed);
            }
            ConnectionPhase::Writing => {
                counters.writing.fetch_add(1, Ordering::Relaxed);
            }
            ConnectionPhase::Idle => {}
        }
        self.phase = Some(next);
    }
}

impl Drop for ConnectionStatsGuard {
    fn drop(&mut self) {
        let counters = &self.stats.shards[self.shard];
        match self.phase.take() {
            Some(ConnectionPhase::Reading) => {
                counters.reading.fetch_sub(1, Ordering::Relaxed);
            }
            Some(ConnectionPhase::Waiting) => {
                counters.waiting.fetch_sub(1, Ordering::Relaxed);
            }
            Some(ConnectionPhase::Writing) => {
                counters.writing.fetch_sub(1, Ordering::Relaxed);
            }
            Some(ConnectionPhase::Idle) => {}
            None => {}
        }
        counters.active.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug)]
struct ListenerGroupInner {
    address: ListenAddress,
    server_ids: Arc<[usize]>,
    default_server_id: usize,
    ssl: bool,
    http2: bool,
    http3: bool,
    tcp: bool,
    quic: bool,
    proxy_protocol: bool,
    socket_options: ListenSocketOptions,
}

#[derive(Debug, Clone)]
struct ListenerGroup(Arc<ListenerGroupInner>);

impl Deref for ListenerGroup {
    type Target = ListenerGroupInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Clone)]
struct ConnectionAddresses {
    remote: ListenAddress,
    local: ListenAddress,
    remote_addr_text: Arc<str>,
    remote_port_text: Arc<str>,
    local_addr_text: Arc<str>,
    local_port_text: Arc<str>,
    proxy_protocol_addr: Option<IpAddr>,
    proxy_protocol_port: Option<u16>,
    proxy_protocol_server_addr: Option<IpAddr>,
    proxy_protocol_server_port: Option<u16>,
    proxy_protocol_tlvs: Option<Arc<[u8]>>,
    tls: Option<Arc<TlsConnectionInfo>>,
}

impl ConnectionAddresses {
    fn direct(remote: ListenAddress, local: ListenAddress) -> Self {
        let (remote_addr_text, remote_port_text) = address_variable_text(&remote);
        let (local_addr_text, local_port_text) = address_variable_text(&local);
        Self {
            remote,
            local,
            remote_addr_text,
            remote_port_text,
            local_addr_text,
            local_port_text,
            proxy_protocol_addr: None,
            proxy_protocol_port: None,
            proxy_protocol_server_addr: None,
            proxy_protocol_server_port: None,
            proxy_protocol_tlvs: None,
            tls: None,
        }
    }
}

fn address_variable_text(address: &ListenAddress) -> (Arc<str>, Arc<str>) {
    (
        Arc::from(address.variable_address()),
        Arc::from(address.variable_port()),
    )
}

type ListenerSignature = (
    Vec<(
        ListenAddress,
        bool,
        bool,
        bool,
        bool,
        bool,
        bool,
        ListenSocketOptions,
    )>,
    Vec<(ListenAddress, bool, bool, bool, ListenSocketOptions)>,
    Vec<(ListenAddress, bool, bool, ListenSocketOptions)>,
);

const PROXY_PATH_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

mod accept;
mod accept_balance;
mod helpers;
mod listeners;
mod run;
mod shutdown;

use accept::*;
use accept_balance::*;
use helpers::*;
use listeners::*;
pub use run::run;
use shutdown::*;

#[cfg(test)]
mod tests;

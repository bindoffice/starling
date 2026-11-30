use super::*;
use std::sync::atomic::AtomicUsize;

mod accel;
mod body_copy;
mod body_window;
mod cache;
mod file_ops;
mod socket;
mod store_stream;
mod streaming;
mod streaming_prefetch;
mod tee;
pub(super) use body_copy::copy_response_body;
pub(super) use cache::*;
pub(super) use file_ops::*;
use socket::*;
pub(in crate::server) use socket::{UpstreamSocketOptions, evaluate_upstream_bind};
pub(super) use store_stream::*;
pub(super) use streaming::*;
pub(super) use tee::*;

pub(in crate::server) use accel::*;

#[derive(Debug)]
pub(super) enum ProxyFailure {
    Failure,
    Timeout,
    InvalidHeader,
    RequestBody(u16),
}

pub(super) trait UpstreamIo: AsyncRead + AsyncWrite + Unpin + Send {
    fn idle_is_open(&mut self) -> bool;

    #[cfg(target_os = "linux")]
    fn as_tcp_stream(&mut self) -> Option<&mut TcpStream> {
        None
    }
}

pub(super) fn tcp_idle_is_open(stream: &TcpStream) -> bool {
    let mut byte = [0_u8; 1];
    matches!(stream.try_read(&mut byte), Err(err) if err.kind() == io::ErrorKind::WouldBlock)
}

impl UpstreamIo for TcpStream {
    fn idle_is_open(&mut self) -> bool {
        tcp_idle_is_open(self)
    }

    #[cfg(target_os = "linux")]
    fn as_tcp_stream(&mut self) -> Option<&mut TcpStream> {
        Some(self)
    }
}

impl UpstreamIo for Box<dyn UpstreamIo> {
    fn idle_is_open(&mut self) -> bool {
        self.as_mut().idle_is_open()
    }

    #[cfg(target_os = "linux")]
    fn as_tcp_stream(&mut self) -> Option<&mut TcpStream> {
        self.as_mut().as_tcp_stream()
    }
}

impl<T> UpstreamIo for tokio_rustls::client::TlsStream<T>
where
    T: UpstreamIo,
{
    fn idle_is_open(&mut self) -> bool {
        self.get_mut().0.idle_is_open()
    }
}

#[cfg(unix)]
pub(super) fn unix_idle_is_open(stream: &tokio::net::UnixStream) -> bool {
    let mut byte = [0_u8; 1];
    matches!(stream.try_read(&mut byte), Err(err) if err.kind() == io::ErrorKind::WouldBlock)
}

#[cfg(unix)]
impl UpstreamIo for tokio::net::UnixStream {
    fn idle_is_open(&mut self) -> bool {
        unix_idle_is_open(self)
    }
}

#[cfg(test)]
impl UpstreamIo for tokio::io::DuplexStream {
    fn idle_is_open(&mut self) -> bool {
        true
    }
}

pub(super) type BoxedUpstreamIo = Box<dyn UpstreamIo>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UpstreamPoolKey {
    pub(super) generation: u64,
    pub(super) scheme: String,
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) tls_name: Option<String>,
    pub(super) tls_verify: bool,
    pub(super) tls_trusted_certificate: Option<PathBuf>,
    pub(super) tls_verify_depth: Option<u32>,
    pub(super) tls_crl: Option<PathBuf>,
    pub(super) tls_client_certificate: Option<PathBuf>,
    pub(super) tls_client_certificate_key: Option<PathBuf>,
    pub(super) tls_protocols: Option<TlsProtocols>,
    pub(super) tls_ciphers: Option<TlsCipherConfig>,
    pub(super) proxy_bind: Option<String>,
    pub(super) socket_keepalive: bool,
    pub(super) socket_rcvbuf: usize,
    pub(super) socket_sndbuf: usize,
    pub(super) http_version: String,
}

pub(super) struct UpstreamConnection {
    pub(super) reader: BufReader<BoxedUpstreamIo>,
    pub(super) key: UpstreamPoolKey,
    pub(super) created: Instant,
    pub(super) idle_since: Instant,
    pub(super) requests: u64,
    pub(super) read_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
    pub(super) head_scratch: Vec<u8>,
    pub(super) response_line_scratch: String,
}

impl UpstreamConnection {
    pub(super) fn new(io: BoxedUpstreamIo, key: UpstreamPoolKey) -> Self {
        let now = Instant::now();
        Self {
            reader: BufReader::new(io),
            key,
            created: now,
            idle_since: now,
            requests: 0,
            read_sleep: None,
            head_scratch: Vec::new(),
            response_line_scratch: String::new(),
        }
    }

    pub(super) fn idle_is_open(&mut self) -> bool {
        self.reader.buffer().is_empty() && self.reader.get_mut().idle_is_open()
    }
}

pub(super) enum PooledUpstreamConnection {
    Http1(UpstreamConnection),
    Http2(ProxyV2Connection),
}

impl PooledUpstreamConnection {
    fn key(&self) -> &UpstreamPoolKey {
        match self {
            Self::Http1(connection) => &connection.key,
            Self::Http2(connection) => connection.key(),
        }
    }

    fn created(&self) -> Instant {
        match self {
            Self::Http1(connection) => connection.created,
            Self::Http2(connection) => connection.created(),
        }
    }

    fn idle_since(&self) -> Instant {
        match self {
            Self::Http1(connection) => connection.idle_since,
            Self::Http2(connection) => connection.idle_since(),
        }
    }

    fn requests(&self) -> u64 {
        match self {
            Self::Http1(connection) => connection.requests,
            Self::Http2(connection) => connection.requests(),
        }
    }

    fn idle_is_open(&mut self) -> bool {
        match self {
            Self::Http1(connection) => connection.idle_is_open(),
            Self::Http2(connection) => connection.idle_is_open(),
        }
    }

    fn can_pool_on_return(&mut self) -> bool {
        match self {
            // Avoid an extra nonblocking read(2) syscall immediately after
            // reading a framed response; take_pooled_matching verifies liveness
            // before handing a pooled connection back out.
            Self::Http1(connection) => connection.reader.buffer().is_empty(),
            Self::Http2(connection) => connection.idle_is_open(),
        }
    }

    fn mark_idle(&mut self, idle_since: Instant) {
        match self {
            Self::Http1(connection) => connection.idle_since = idle_since,
            Self::Http2(connection) => connection.mark_idle(idle_since),
        }
    }
}

impl From<UpstreamConnection> for PooledUpstreamConnection {
    fn from(connection: UpstreamConnection) -> Self {
        Self::Http1(connection)
    }
}

pub(super) struct UpstreamKeepalivePool {
    pub(super) generation: AtomicU64,
    shards: Box<[UpstreamKeepaliveShard]>,
    worker_slots: Box<[AtomicUsize]>,
}

const UPSTREAM_KEEPALIVE_SHARDS: usize = 64;
const MAX_TRACKED_WORKERS: usize = 64;
const SMALL_BUCKET_LIMIT: usize = 8;
const FRESH_HTTP1_SKIP_IDLE_PROBE: Duration = Duration::from_millis(50);

static NEXT_KEEPALIVE_THREAD_SLOT: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static KEEPALIVE_THREAD_SLOT: usize =
        NEXT_KEEPALIVE_THREAD_SLOT.fetch_add(1, Ordering::Relaxed);
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct BucketKey {
    worker: usize,
    slot: usize,
    upstream: Arc<str>,
}

enum ShardEntries {
    Small(Vec<(BucketKey, VecDeque<PooledUpstreamConnection>)>),
    Map(HashMap<BucketKey, VecDeque<PooledUpstreamConnection>>),
}

impl Default for ShardEntries {
    fn default() -> Self {
        Self::Small(Vec::new())
    }
}

impl ShardEntries {
    fn get_mut(
        &mut self,
        worker: usize,
        slot: usize,
        upstream: &str,
    ) -> Option<&mut VecDeque<PooledUpstreamConnection>> {
        match self {
            Self::Small(entries) => entries
                .iter_mut()
                .find(|(key, _)| {
                    key.worker == worker && key.slot == slot && key.upstream.as_ref() == upstream
                })
                .map(|(_, queue)| queue),
            Self::Map(map) => {
                // Only reached when a single shard hosts > SMALL_BUCKET_LIMIT distinct buckets.
                let lookup = BucketKey {
                    worker,
                    slot,
                    upstream: Arc::from(upstream),
                };
                map.get_mut(&lookup)
            }
        }
    }

    fn get_or_insert(
        &mut self,
        worker: usize,
        slot: usize,
        upstream: &str,
    ) -> &mut VecDeque<PooledUpstreamConnection> {
        let should_upgrade = matches!(
            self,
            Self::Small(entries)
                if entries.len() >= SMALL_BUCKET_LIMIT
                    && !entries.iter().any(|(key, _)| {
                        key.worker == worker && key.slot == slot && key.upstream.as_ref() == upstream
                    })
        );
        if should_upgrade {
            let mut map = HashMap::with_capacity(SMALL_BUCKET_LIMIT + 1);
            if let Self::Small(entries) = self {
                for (existing_key, queue) in entries.drain(..) {
                    map.insert(existing_key, queue);
                }
            }
            *self = Self::Map(map);
        }
        match self {
            Self::Small(entries) => {
                if let Some(position) = entries.iter().position(|(key, _)| {
                    key.worker == worker && key.slot == slot && key.upstream.as_ref() == upstream
                }) {
                    return &mut entries[position].1;
                }
                let key = BucketKey {
                    worker,
                    slot,
                    upstream: Arc::from(upstream),
                };
                entries.push((key, VecDeque::new()));
                &mut entries.last_mut().expect("pushed entry").1
            }
            Self::Map(map) => {
                let key = BucketKey {
                    worker,
                    slot,
                    upstream: Arc::from(upstream),
                };
                map.entry(key).or_default()
            }
        }
    }

    #[cfg(test)]
    fn count_for_upstream(&self, upstream: &str) -> usize {
        match self {
            Self::Small(entries) => entries
                .iter()
                .filter(|(key, _)| key.upstream.as_ref() == upstream)
                .map(|(_, queue)| queue.len())
                .sum(),
            Self::Map(map) => map
                .iter()
                .filter(|(key, _)| key.upstream.as_ref() == upstream)
                .map(|(_, queue)| queue.len())
                .sum(),
        }
    }
}

#[repr(align(64))]
struct UpstreamKeepaliveShard(std::sync::Mutex<ShardEntries>);

impl Default for UpstreamKeepalivePool {
    fn default() -> Self {
        Self {
            generation: AtomicU64::new(0),
            shards: (0..UPSTREAM_KEEPALIVE_SHARDS)
                .map(|_| UpstreamKeepaliveShard(std::sync::Mutex::new(ShardEntries::default())))
                .collect(),
            worker_slots: (0..MAX_TRACKED_WORKERS)
                .map(|_| AtomicUsize::new(1))
                .collect(),
        }
    }
}

fn upstream_keepalive_shard(upstream: &str, worker: usize, slot: usize) -> usize {
    // FNV-1a keeps the hot path independent from HashMap's randomized hasher
    // while distributing named upstream blocks, worker runtimes, and intra-worker
    // thread slots across independent cache-line-aligned locks.
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in upstream.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mixed = (hash as usize) ^ worker.wrapping_mul(0x9e37_79b9) ^ slot.wrapping_mul(0x517c_c1b7);
    mixed & (UPSTREAM_KEEPALIVE_SHARDS - 1)
}

fn lock_upstream_shard(shard: &UpstreamKeepaliveShard) -> std::sync::MutexGuard<'_, ShardEntries> {
    shard
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl UpstreamKeepalivePool {
    pub(super) fn set_worker_slots(&self, worker_layout: &[usize]) {
        for (worker, &threads) in worker_layout.iter().enumerate() {
            if let Some(slot) = self.worker_slots.get(worker) {
                slot.store(threads.max(1), Ordering::Relaxed);
            }
        }
    }

    fn slots_for_worker(&self, worker: usize) -> usize {
        self.worker_slots
            .get(worker)
            .map_or(1, |slots| slots.load(Ordering::Relaxed).max(1))
    }

    fn current_slot(&self, slots: usize) -> usize {
        if slots <= 1 {
            0
        } else {
            KEEPALIVE_THREAD_SLOT.with(|slot| *slot % slots)
        }
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn take(
        &self,
        upstream: &str,
        key: &UpstreamPoolKey,
        config: &UpstreamKeepaliveConfig,
    ) -> Option<UpstreamConnection> {
        self.take_for(0, upstream, key, config)
    }

    pub(super) fn take_for(
        &self,
        worker: usize,
        upstream: &str,
        key: &UpstreamPoolKey,
        config: &UpstreamKeepaliveConfig,
    ) -> Option<UpstreamConnection> {
        self.take_for_matching(worker, upstream, config, |entry| entry == key)
    }

    pub(super) fn take_for_matching<F>(
        &self,
        worker: usize,
        upstream: &str,
        config: &UpstreamKeepaliveConfig,
        matches: F,
    ) -> Option<UpstreamConnection>
    where
        F: Fn(&UpstreamPoolKey) -> bool,
    {
        self.take_for_matching_with_probe(worker, upstream, config, false, matches)
    }

    pub(super) fn take_for_matching_with_probe<F>(
        &self,
        worker: usize,
        upstream: &str,
        config: &UpstreamKeepaliveConfig,
        skip_fresh_probe: bool,
        matches: F,
    ) -> Option<UpstreamConnection>
    where
        F: Fn(&UpstreamPoolKey) -> bool,
    {
        match self.take_pooled_matching(worker, upstream, config, skip_fresh_probe, matches)? {
            PooledUpstreamConnection::Http1(connection) => Some(connection),
            PooledUpstreamConnection::Http2(_) => None,
        }
    }

    #[cfg(test)]
    pub(super) fn take_http2(
        &self,
        upstream: &str,
        key: &UpstreamPoolKey,
        config: &UpstreamKeepaliveConfig,
    ) -> Option<ProxyV2Connection> {
        self.take_http2_for(0, upstream, key, config)
    }

    pub(super) fn take_http2_for(
        &self,
        worker: usize,
        upstream: &str,
        key: &UpstreamPoolKey,
        config: &UpstreamKeepaliveConfig,
    ) -> Option<ProxyV2Connection> {
        self.take_http2_for_matching(worker, upstream, config, |entry| entry == key)
    }

    pub(super) fn take_http2_for_matching<F>(
        &self,
        worker: usize,
        upstream: &str,
        config: &UpstreamKeepaliveConfig,
        matches: F,
    ) -> Option<ProxyV2Connection>
    where
        F: Fn(&UpstreamPoolKey) -> bool,
    {
        match self.take_pooled_matching(worker, upstream, config, false, matches)? {
            PooledUpstreamConnection::Http2(connection) => Some(connection),
            PooledUpstreamConnection::Http1(_) => None,
        }
    }

    fn take_pooled_matching<F>(
        &self,
        worker: usize,
        upstream: &str,
        config: &UpstreamKeepaliveConfig,
        skip_fresh_probe: bool,
        matches: F,
    ) -> Option<PooledUpstreamConnection>
    where
        F: Fn(&UpstreamPoolKey) -> bool,
    {
        if config.max_cached == 0 {
            return None;
        }
        let slots = self.slots_for_worker(worker);
        let start_slot = self.current_slot(slots);
        let generation = self.generation();
        for offset in 0..slots {
            let slot = if slots <= 1 {
                0
            } else {
                (start_slot + offset) % slots
            };
            let shard_index = upstream_keepalive_shard(upstream, worker, slot);
            loop {
                let (candidate, fresh_http1, retired) = {
                    let mut pools = lock_upstream_shard(&self.shards[shard_index]);
                    let Some(entries) = pools.get_mut(worker, slot, upstream) else {
                        break;
                    };
                    if entries.is_empty() {
                        break;
                    }
                    let now = Instant::now();
                    let mut index = 0;
                    let mut found = None;
                    let mut fresh_http1 = false;
                    let mut retired = None;
                    while index < entries.len() {
                        let idle_for = now.saturating_duration_since(entries[index].idle_since());
                        let remove = {
                            let entry = &entries[index];
                            idle_for >= config.timeout
                                || entry.requests() >= config.requests
                                || entry.key().generation != generation
                        };
                        if remove {
                            let entry = entries.remove(index);
                            retired.get_or_insert_with(Vec::new).push(entry);
                            continue;
                        }
                        if matches(entries[index].key()) {
                            fresh_http1 =
                                matches!(entries[index], PooledUpstreamConnection::Http1(_))
                                    && idle_for < FRESH_HTTP1_SKIP_IDLE_PROBE;
                            found = entries.remove(index);
                            break;
                        }
                        index += 1;
                    }
                    (found, fresh_http1, retired)
                };
                // H2 connection drops abort their driver task; never do that while
                // holding the shard lock.
                drop(retired);
                let Some(mut connection) = candidate else {
                    break;
                };
                if !(skip_fresh_probe && fresh_http1) && !connection.idle_is_open() {
                    continue;
                }
                return Some(connection);
            }
        }
        None
    }

    #[cfg(test)]
    pub(super) fn put(
        &self,
        upstream: &str,
        config: &UpstreamKeepaliveConfig,
        connection: UpstreamConnection,
    ) {
        self.put_for(0, upstream, config, connection);
    }

    pub(super) fn put_for(
        &self,
        worker: usize,
        upstream: &str,
        config: &UpstreamKeepaliveConfig,
        connection: UpstreamConnection,
    ) {
        self.put_pooled(worker, upstream, config, connection.into());
    }

    #[cfg(test)]
    pub(super) fn put_http2(
        &self,
        upstream: &str,
        config: &UpstreamKeepaliveConfig,
        connection: ProxyV2Connection,
    ) {
        self.put_http2_for(0, upstream, config, connection);
    }

    pub(super) fn put_http2_for(
        &self,
        worker: usize,
        upstream: &str,
        config: &UpstreamKeepaliveConfig,
        connection: ProxyV2Connection,
    ) {
        self.put_pooled(
            worker,
            upstream,
            config,
            PooledUpstreamConnection::Http2(connection),
        );
    }

    fn put_pooled(
        &self,
        worker: usize,
        upstream: &str,
        config: &UpstreamKeepaliveConfig,
        mut connection: PooledUpstreamConnection,
    ) {
        if config.max_cached == 0
            || config.requests == 0
            || connection.key().generation != self.generation()
            || connection.requests() >= config.requests
            || !connection.can_pool_on_return()
        {
            return;
        }
        let now = Instant::now();
        if now.saturating_duration_since(connection.created()) >= config.time {
            return;
        }
        let slots = self.slots_for_worker(worker);
        let slot = self.current_slot(slots);
        let shard_index = upstream_keepalive_shard(upstream, worker, slot);
        let retired = {
            let mut pools = lock_upstream_shard(&self.shards[shard_index]);
            if connection.key().generation != self.generation() {
                return;
            }
            let entries = pools.get_or_insert(worker, slot, upstream);
            let mut retired = None;
            while entries.back().is_some_and(|entry| {
                now.saturating_duration_since(entry.idle_since()) >= config.timeout
            }) {
                let entry = entries.pop_back().expect("expired connection");
                retired.get_or_insert_with(Vec::new).push(entry);
            }
            while entries.len() >= config.max_cached {
                let entry = entries.pop_back().expect("over-limit connection");
                retired.get_or_insert_with(Vec::new).push(entry);
            }
            connection.mark_idle(now);
            entries.push_front(connection);
            retired
        };
        // Avoid running H2 driver cancellation and socket teardown under the
        // shard lock.
        drop(retired);
    }

    pub(super) fn clear(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        for shard in &self.shards {
            let entries = std::mem::take(&mut *lock_upstream_shard(shard));
            drop(entries);
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self, upstream: &str) -> usize {
        self.shards
            .iter()
            .map(|shard| lock_upstream_shard(shard).count_for_upstream(upstream))
            .sum()
    }

    #[cfg(test)]
    pub(super) fn push_for_test(&self, upstream: &str, connection: PooledUpstreamConnection) {
        lock_upstream_shard(&self.shards[upstream_keepalive_shard(upstream, 0, 0)])
            .get_or_insert(0, 0, upstream)
            .push_front(connection);
    }
}

pub(super) fn proxy_failure_from_io(err: io::Error) -> ProxyFailure {
    if let Some(status) = crate::http::request_body_error_status(&err) {
        return ProxyFailure::RequestBody(status);
    }
    match err.kind() {
        io::ErrorKind::TimedOut => ProxyFailure::Timeout,
        io::ErrorKind::InvalidData => ProxyFailure::InvalidHeader,
        _ => ProxyFailure::Failure,
    }
}

pub(super) struct NextUpstreamState<'a> {
    config: &'a NextUpstreamConfig,
    started: Option<Instant>,
    attempts: usize,
}

impl<'a> NextUpstreamState<'a> {
    pub(super) fn new(config: &'a NextUpstreamConfig) -> Self {
        Self {
            config,
            started: (config.timeout != Duration::ZERO).then(Instant::now),
            attempts: 0,
        }
    }

    pub(super) fn start_attempt(&mut self) -> bool {
        if self.config.tries != 0 && self.attempts >= self.config.tries {
            return false;
        }
        self.attempts += 1;
        true
    }

    pub(super) fn can_retry_failure(&self, request: &Request, failure: &ProxyFailure) -> bool {
        if !self.has_attempt_capacity() || !self.within_timeout() || !self.allows_method(request) {
            return false;
        }
        match failure {
            ProxyFailure::Failure => self.config.retry_error(),
            ProxyFailure::Timeout => self.config.retry_timeout(),
            ProxyFailure::InvalidHeader => self.config.retry_invalid_header(),
            ProxyFailure::RequestBody(_) => false,
        }
    }

    pub(super) fn can_retry_status(&self, request: &Request, status: u16) -> bool {
        self.has_attempt_capacity()
            && self.within_timeout()
            && self.allows_method(request)
            && self.config.retry_status(status)
    }

    fn has_attempt_capacity(&self) -> bool {
        self.config.tries == 0 || self.attempts < self.config.tries
    }

    fn allows_method(&self, request: &Request) -> bool {
        !matches!(request.method.as_str(), "POST" | "LOCK" | "PATCH")
            || self.config.retry_non_idempotent()
    }

    fn within_timeout(&self) -> bool {
        self.started
            .is_none_or(|started| started.elapsed() < self.config.timeout)
    }
}

#[derive(Debug)]
pub(super) struct ResolvedUpstreamTarget {
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) peer: Option<UpstreamServer>,
    pub(super) check_health: bool,
    pub(super) record_timing: bool,
}

#[derive(Debug, Clone)]
pub(super) struct UpstreamKeepaliveContext {
    pub(super) name: Arc<str>,
    pub(super) config: UpstreamKeepaliveConfig,
}

impl ResolvedUpstreamTarget {
    pub(super) fn try_acquire(&self) -> Result<Option<UpstreamPeerGuard>, ()> {
        match &self.peer {
            Some(peer) => peer
                .try_acquire_with_options(self.check_health, self.record_timing)
                .map(Some)
                .ok_or(()),
            None => Ok(None),
        }
    }
}

mod gateway;
mod grpc;
mod memcached;
mod proxy;
mod proxy_cookie_flags;
mod proxy_io;
mod proxy_request;
mod proxy_rewrite;
mod proxy_v2;
mod store;

pub(super) use gateway::*;
pub(super) use grpc::*;
pub(super) use memcached::*;
pub(super) use proxy::*;
pub(super) use proxy_cookie_flags::*;
pub(super) use proxy_io::*;
pub(super) use proxy_request::*;
pub(super) use proxy_rewrite::*;
pub(super) use proxy_v2::*;
pub(super) use store::*;

#[cfg(test)]
mod pool_shard_tests {
    use super::*;

    fn test_pool_key(generation: u64) -> UpstreamPoolKey {
        UpstreamPoolKey {
            generation,
            scheme: "http".to_string(),
            host: "127.0.0.1".to_string(),
            port: 8080,
            tls_name: None,
            tls_verify: false,
            tls_trusted_certificate: None,
            tls_verify_depth: None,
            tls_crl: None,
            tls_client_certificate: None,
            tls_client_certificate_key: None,
            tls_protocols: None,
            tls_ciphers: None,
            proxy_bind: None,
            socket_keepalive: false,
            socket_rcvbuf: 0,
            socket_sndbuf: 0,
            http_version: "1.1".to_string(),
        }
    }

    #[test]
    fn sharded_connection_stats_aggregate_across_threads() {
        let stats = Arc::new(ConnectionStats::default());
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let stats = Arc::clone(&stats);
                std::thread::spawn(move || {
                    let mut guard = stats.connection_started();
                    guard.set_reading();
                    stats.inc_requests();
                    guard.set_writing();
                    stats.inc_requests();
                    guard.set_waiting();
                    assert!(stats.active() >= 1);
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(stats.accepted(), 4);
        assert_eq!(stats.handled(), 4);
        assert_eq!(stats.requests(), 8);
        assert_eq!(stats.active(), 0);
        assert_eq!(stats.reading(), 0);
        assert_eq!(stats.writing(), 0);
        assert_eq!(stats.waiting(), 0);
    }

    #[test]
    fn worker_slot_pool_isolates_workers_and_reuses_sibling_slots() {
        let pool = Arc::new(UpstreamKeepalivePool::default());
        pool.set_worker_slots(&[2, 2]);
        let key = test_pool_key(pool.generation());
        let config = UpstreamKeepaliveConfig {
            max_cached: 2,
            timeout: Duration::from_secs(60),
            requests: 100,
            time: Duration::from_secs(3600),
            local: false,
        };

        let (a1, _p1) = tokio::io::duplex(64);
        let (a2, _p2) = tokio::io::duplex(64);
        let conn1 = UpstreamConnection::new(Box::new(a1), key.clone());
        let conn2 = UpstreamConnection::new(Box::new(a2), key.clone());

        // Put two connections into worker 0 from two separate threads (distinct slots).
        let pool_w0 = Arc::clone(&pool);
        let cfg_w0 = config.clone();
        std::thread::spawn(move || {
            pool_w0.put_for(0, "backend", &cfg_w0, conn1);
        })
        .join()
        .unwrap();

        let pool_w0b = Arc::clone(&pool);
        let cfg_w0b = config.clone();
        std::thread::spawn(move || {
            pool_w0b.put_for(0, "backend", &cfg_w0b, conn2);
        })
        .join()
        .unwrap();

        assert_eq!(pool.len("backend"), 2);

        // Worker 1 must NOT see worker 0's cached connections.
        assert!(
            pool.take_for(1, "backend", &key, &config).is_none(),
            "worker 1 must remain isolated from worker 0"
        );

        // Worker 0 can drain both connections even from a single thread via sibling-slot stealing.
        let mut taken = 0;
        while pool.take_for(0, "backend", &key, &config).is_some() {
            taken += 1;
        }
        assert_eq!(taken, 2);
        assert_eq!(pool.len("backend"), 0);
    }
}

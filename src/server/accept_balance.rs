use std::net::TcpStream as StdTcpStream;
use std::sync::atomic::AtomicUsize;

use super::*;

#[derive(Default)]
#[repr(align(64))]
struct WorkerLoad(AtomicUsize);

/// Live balanced TCP connections per worker, shared by every balanced listener.
#[derive(Clone)]
pub(in crate::server) struct WorkerLoads(Arc<[WorkerLoad]>);

impl WorkerLoads {
    pub(in crate::server) fn new(workers: usize) -> Self {
        Self((0..workers).map(|_| WorkerLoad::default()).collect())
    }

    fn load(&self, worker: usize) -> usize {
        self.0[worker].0.load(Ordering::Relaxed)
    }

    fn acquire(&self, worker: usize) -> WorkerLoadGuard {
        self.0[worker].0.fetch_add(1, Ordering::Relaxed);
        WorkerLoadGuard {
            loads: self.clone(),
            worker,
        }
    }
}

pub(in crate::server) struct WorkerLoadGuard {
    loads: WorkerLoads,
    worker: usize,
}

impl Drop for WorkerLoadGuard {
    fn drop(&mut self) {
        self.loads.0[self.worker].0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(in crate::server) struct HandedOffConnection {
    pub(in crate::server) stream: StdTcpStream,
    pub(in crate::server) remote: SocketAddr,
    pub(in crate::server) load: WorkerLoadGuard,
}

/// Spreads connections accepted from a shared listener FD across worker
/// runtimes. Whichever worker wakes first wins `accept()`, so without this a
/// few single-threaded workers end up owning most connections.
pub(in crate::server) struct AcceptBalancer {
    worker: usize,
    loads: WorkerLoads,
    peers: Arc<[mpsc::UnboundedSender<HandedOffConnection>]>,
    inbox: mpsc::UnboundedReceiver<HandedOffConnection>,
}

/// Returns one balancer per worker for a single listener, or `None` entries
/// when there is nothing to balance.
pub(in crate::server) fn accept_balancers(
    loads: &WorkerLoads,
    workers: usize,
) -> Vec<Option<AcceptBalancer>> {
    if workers <= 1 {
        return (0..workers).map(|_| None).collect();
    }
    let (peers, inboxes): (Vec<_>, Vec<_>) =
        (0..workers).map(|_| mpsc::unbounded_channel()).unzip();
    let peers: Arc<[_]> = peers.into();
    inboxes
        .into_iter()
        .enumerate()
        .map(|(worker, inbox)| {
            Some(AcceptBalancer {
                worker,
                loads: loads.clone(),
                peers: peers.clone(),
                inbox,
            })
        })
        .collect()
}

impl AcceptBalancer {
    /// Keeps `stream` on this worker unless another worker is clearly less
    /// loaded, in which case it is handed off and `None` is returned.
    pub(in crate::server) fn route(
        &self,
        stream: TcpStream,
        remote: SocketAddr,
    ) -> io::Result<Option<(TcpStream, WorkerLoadGuard)>> {
        let local = self.loads.load(self.worker);
        let workers = self.peers.len();
        let (target, least) = (1..workers)
            .map(|offset| (self.worker + offset) % workers)
            .map(|worker| (worker, self.loads.load(worker)))
            .min_by_key(|&(_, load)| load)
            .unwrap_or((self.worker, local));
        if local <= least + 1 + least / 8 {
            return Ok(Some((stream, self.loads.acquire(self.worker))));
        }
        let handed = HandedOffConnection {
            stream: stream.into_std()?,
            remote,
            load: self.loads.acquire(target),
        };
        match self.peers[target].send(handed) {
            Ok(()) => Ok(None),
            Err(mpsc::error::SendError(handed)) => {
                let HandedOffConnection { stream, .. } = handed;
                let stream = TcpStream::from_std(stream)?;
                Ok(Some((stream, self.loads.acquire(self.worker))))
            }
        }
    }

    pub(in crate::server) async fn recv(&mut self) -> Option<HandedOffConnection> {
        self.inbox.recv().await
    }
}

/// Waits for a connection handed off by another worker; never resolves when
/// balancing is disabled.
pub(in crate::server) async fn recv_handed_off(
    balancer: Option<&mut AcceptBalancer>,
) -> Option<HandedOffConnection> {
    match balancer {
        Some(balancer) => balancer.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hands_off_to_least_loaded_worker_and_releases_load() {
        let loads = WorkerLoads::new(2);
        let mut balancers = accept_balancers(&loads, 2);
        let mut second = balancers.pop().flatten().expect("second balancer");
        let first = balancers.pop().flatten().expect("first balancer");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("local addr");
        let mut clients = Vec::new();
        let mut kept = Vec::new();
        for _ in 0..2 {
            clients.push(TcpStream::connect(address).await.expect("connect"));
            let (stream, remote) = listener.accept().await.expect("accept");
            kept.push(
                first
                    .route(stream, remote)
                    .expect("route")
                    .expect("kept locally while balanced"),
            );
        }
        assert_eq!(loads.load(0), 2);

        clients.push(TcpStream::connect(address).await.expect("connect"));
        let (stream, remote) = listener.accept().await.expect("accept");
        assert!(first.route(stream, remote).expect("route").is_none());
        assert_eq!(loads.load(1), 1);

        let handed = second.recv().await.expect("handed off connection");
        assert_eq!(handed.remote, remote);
        TcpStream::from_std(handed.stream).expect("register on receiving runtime");
        drop(handed.load);
        drop(kept);
        assert_eq!(loads.load(0), 0);
        assert_eq!(loads.load(1), 0);
    }

    #[test]
    fn single_worker_has_no_balancer() {
        let loads = WorkerLoads::new(1);
        let balancers = accept_balancers(&loads, 1);
        assert_eq!(balancers.len(), 1);
        assert!(balancers[0].is_none());
    }
}

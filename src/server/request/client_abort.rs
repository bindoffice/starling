use super::*;
use std::sync::atomic::AtomicBool;
use tokio::sync::Notify;

#[derive(Clone, Debug, Default)]
pub(in crate::server) struct ClientAbortState {
    inner: Arc<ClientAbortInner>,
}

#[derive(Debug, Default)]
struct ClientAbortInner {
    preserve: AtomicBool,
    upstream_active: AtomicBool,
    upstream_waiter_armed: AtomicBool,
    client_eof: AtomicBool,
    has_connection_limit: AtomicBool,
    upstream_active_notify: Notify,
    client_eof_notify: Notify,
    connection_limit: std::sync::Mutex<Option<ConnectionLimitGuardHandle>>,
    socket: std::sync::Mutex<Option<ClientSocketControl>>,
}

impl ClientAbortState {
    pub(in crate::server) fn with_socket(socket: Option<ClientSocketControl>) -> Self {
        let state = Self::default();
        if let (Some(socket), Ok(mut current)) = (socket, state.inner.socket.lock()) {
            *current = Some(socket);
        }
        state
    }

    pub(in crate::server) fn reset_for_request(&self) {
        self.inner.preserve.store(false, Ordering::Release);
        self.inner.upstream_active.store(false, Ordering::Release);
        self.inner
            .upstream_waiter_armed
            .store(false, Ordering::Release);
        self.inner.client_eof.store(false, Ordering::Release);
        if self
            .inner
            .has_connection_limit
            .swap(false, Ordering::AcqRel)
            && let Ok(mut guard) = self.inner.connection_limit.lock()
        {
            guard.take();
        }
    }

    pub(in crate::server) fn mark_client_eof(&self) {
        self.inner.client_eof.store(true, Ordering::Release);
        self.inner.client_eof_notify.notify_one();
    }

    pub(in crate::server) async fn wait_for_client_eof(&self) {
        loop {
            let notified = self.inner.client_eof_notify.notified();
            if self.inner.client_eof.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    pub(in crate::server) fn mark_preserve(&self) {
        self.inner.preserve.store(true, Ordering::Release);
    }

    pub(in crate::server) fn preserve(&self) -> bool {
        self.inner.preserve.load(Ordering::Acquire)
    }

    pub(in crate::server) fn mark_upstream_active(&self) {
        self.inner.upstream_active.store(true, Ordering::Release);
        if self.inner.upstream_waiter_armed.load(Ordering::Acquire) {
            self.inner.upstream_active_notify.notify_one();
        }
    }

    pub(in crate::server) fn upstream_active(&self) -> bool {
        self.inner.upstream_active.load(Ordering::Acquire)
    }

    pub(in crate::server) async fn wait_for_upstream_active(&self) {
        self.inner
            .upstream_waiter_armed
            .store(true, Ordering::Release);
        loop {
            let notified = self.inner.upstream_active_notify.notified();
            if self.upstream_active() {
                return;
            }
            notified.await;
        }
    }

    pub(in crate::server) fn socket(&self) -> Option<ClientSocketControl> {
        self.inner
            .socket
            .lock()
            .ok()
            .and_then(|socket| socket.clone())
    }

    pub(in crate::server) fn set_connection_limit(&self, guard: ConnectionLimitGuardHandle) {
        if let Ok(mut connection_limit) = self.inner.connection_limit.lock() {
            *connection_limit = Some(guard);
            self.inner
                .has_connection_limit
                .store(true, Ordering::Release);
        }
    }

    pub(in crate::server) fn release_connection_limit(&self) {
        if !self
            .inner
            .has_connection_limit
            .swap(false, Ordering::AcqRel)
        {
            return;
        }
        let guard = self
            .inner
            .connection_limit
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(guard) = guard {
            guard.release_all();
        }
    }
}

/// Keep an upstream response producer alive after the downstream connection
/// has failed when the response is cacheable/store-backed or the active
/// upstream module was configured with `*_ignore_client_abort on`.
pub(in crate::server) fn drain_after_client_abort(
    response: &mut Response,
) -> Option<tokio::task::JoinHandle<()>> {
    if !response.preserve_on_client_abort() {
        return None;
    }
    let body = std::mem::replace(&mut response.body, ResponseBody::Empty);
    let body_temp_file = response.body_temp_file.take();
    Some(tokio::spawn(async move {
        // The response body may still reference this backing file.
        let _body_temp_file = body_temp_file;
        body.drain_stream().await;
    }))
}

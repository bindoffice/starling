use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const FRAME_DATA: u8 = 0x0;
const FRAME_HEADERS: u8 = 0x1;
const FRAME_CONTINUATION: u8 = 0x9;

pub(super) struct ExpiredFrame {
    pub(super) stream_id: u32,
    pub(super) headers: bool,
    pub(super) connection: bool,
}

#[derive(Clone)]
pub(super) struct FrameTimeoutTracker {
    has_state: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
    changed: mpsc::UnboundedSender<()>,
}

pub(super) struct FrameTimeoutEvents {
    changed: mpsc::UnboundedReceiver<()>,
}

struct State {
    header_timeout: Duration,
    body_timeout: Duration,
    pending: Option<PendingFrame>,
    discard_remaining: usize,
}

struct PendingFrame {
    stream_id: u32,
    kind: u8,
    remaining: usize,
    deadline: Instant,
    frame_header: bool,
}

impl FrameTimeoutTracker {
    pub(super) fn new(
        header_timeout: Duration,
        body_timeout: Duration,
    ) -> (Self, FrameTimeoutEvents) {
        let (changed, events) = mpsc::unbounded_channel();
        (
            Self {
                has_state: Arc::new(AtomicBool::new(false)),
                state: Arc::new(Mutex::new(State {
                    header_timeout,
                    body_timeout,
                    pending: None,
                    discard_remaining: 0,
                })),
                changed,
            },
            FrameTimeoutEvents { changed: events },
        )
    }

    pub(super) fn frame_incomplete(
        &self,
        stream_id: u32,
        kind: u8,
        remaining: usize,
        now: Instant,
    ) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let timeout = if kind == FRAME_DATA {
            state.body_timeout
        } else {
            state.header_timeout
        };
        state.pending = (!timeout.is_zero() && remaining != 0).then(|| PendingFrame {
            stream_id,
            kind,
            remaining,
            deadline: now + timeout,
            frame_header: false,
        });
        let active = state.pending.is_some() || state.discard_remaining != 0;
        self.has_state.store(active, Ordering::Release);
        let _ = self.changed.send(());
    }

    pub(super) fn frame_header_incomplete(&self, now: Instant) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.pending = (!state.header_timeout.is_zero()).then(|| PendingFrame {
            stream_id: 0,
            kind: FRAME_HEADERS,
            remaining: 0,
            deadline: now + state.header_timeout,
            frame_header: true,
        });
        let active = state.pending.is_some() || state.discard_remaining != 0;
        self.has_state.store(active, Ordering::Release);
        let _ = self.changed.send(());
    }

    pub(super) fn frame_complete(&self) {
        if !self.has_state.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let took = state.pending.take().is_some();
        let active = state.discard_remaining != 0;
        self.has_state.store(active, Ordering::Release);
        if took {
            let _ = self.changed.send(());
        }
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        if !self.has_state.load(Ordering::Acquire) {
            return None;
        }
        self.state
            .lock()
            .ok()
            .and_then(|state| state.pending.as_ref().map(|frame| frame.deadline))
    }

    pub(super) fn take_expired(&self, now: Instant) -> Option<ExpiredFrame> {
        if !self.has_state.load(Ordering::Acquire) {
            return None;
        }
        let Ok(mut state) = self.state.lock() else {
            return None;
        };
        let frame = state.pending.as_ref()?;
        if frame.deadline > now {
            return None;
        }
        let stream_id = frame.stream_id;
        let headers = matches!(frame.kind, FRAME_HEADERS | FRAME_CONTINUATION);
        let connection = frame.frame_header;
        let remaining = frame.remaining;
        state.pending = None;
        state.discard_remaining = remaining;
        self.has_state.store(remaining != 0, Ordering::Release);
        let _ = self.changed.send(());
        Some(ExpiredFrame {
            stream_id,
            headers,
            connection,
        })
    }

    pub(super) fn discard_remaining(&self) -> usize {
        if !self.has_state.load(Ordering::Acquire) {
            return 0;
        }
        self.state
            .lock()
            .map(|state| state.discard_remaining)
            .unwrap_or(0)
    }

    pub(super) fn has_pending(&self) -> bool {
        self.has_state.load(Ordering::Acquire)
    }

    pub(super) fn consume_discard(&self, bytes: usize) {
        if let Ok(mut state) = self.state.lock() {
            state.discard_remaining = state.discard_remaining.saturating_sub(bytes);
            let active = state.pending.is_some() || state.discard_remaining != 0;
            self.has_state.store(active, Ordering::Release);
        }
    }
}

impl FrameTimeoutEvents {
    pub(super) async fn changed(&mut self) -> Option<()> {
        self.changed.recv().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_timeout_tracker_fast_path_and_expiry_lifecycle() {
        let (tracker, mut events) =
            FrameTimeoutTracker::new(Duration::from_millis(50), Duration::from_millis(100));
        let now = Instant::now();

        assert!(!tracker.has_pending());
        assert!(tracker.next_deadline().is_none());
        assert_eq!(tracker.discard_remaining(), 0);
        assert!(tracker.take_expired(now).is_none());
        tracker.frame_complete();
        assert!(events.changed.try_recv().is_err());

        tracker.frame_incomplete(3, FRAME_HEADERS, 24, now);
        assert!(tracker.has_pending());
        assert!(tracker.next_deadline().is_some());
        assert!(events.changed.try_recv().is_ok());

        tracker.frame_complete();
        assert!(!tracker.has_pending());
        assert!(tracker.next_deadline().is_none());
        assert!(events.changed.try_recv().is_ok());

        tracker.frame_incomplete(5, FRAME_DATA, 16, now);
        assert!(
            tracker
                .take_expired(now + Duration::from_millis(50))
                .is_none()
        );
        let expired = tracker
            .take_expired(now + Duration::from_millis(120))
            .expect("frame should expire after body_timeout");
        assert_eq!(expired.stream_id, 5);
        assert!(!expired.headers);
        assert_eq!(tracker.discard_remaining(), 16);
        assert!(tracker.has_pending());

        tracker.consume_discard(16);
        assert_eq!(tracker.discard_remaining(), 0);
        assert!(!tracker.has_pending());
    }

    #[test]
    fn incomplete_frame_header_expires_the_connection() {
        let (tracker, mut events) =
            FrameTimeoutTracker::new(Duration::from_millis(50), Duration::from_millis(100));
        let now = Instant::now();

        tracker.frame_header_incomplete(now);
        assert!(tracker.has_pending());
        assert!(events.changed.try_recv().is_ok());
        assert!(
            tracker
                .take_expired(now + Duration::from_millis(49))
                .is_none()
        );

        let expired = tracker
            .take_expired(now + Duration::from_millis(50))
            .expect("partial frame headers must expire");
        assert!(expired.connection);
        assert_eq!(tracker.discard_remaining(), 0);
        assert!(!tracker.has_pending());
    }
}

use super::*;
use std::future::Future;
use std::pin::Pin;

pub(in crate::server) enum DispatchWait<T> {
    Completed { output: T, client_closed: bool },
    Cancelled,
}

const CLIENT_ABORT_ARM_DELAY: Duration = Duration::from_millis(10);

pub(in crate::server) async fn wait_for_dispatch<F>(
    mut dispatch: Pin<&mut F>,
    control: Option<&ClientSocketControl>,
    client_abort: &ClientAbortState,
    has_request_body: bool,
    abort_sleep: &mut Option<Pin<Box<tokio::time::Sleep>>>,
) -> DispatchWait<F::Output>
where
    F: Future,
{
    let Some(control) = control else {
        return DispatchWait::Completed {
            output: dispatch.await,
            client_closed: false,
        };
    };
    let mut close_seen = false;
    let mut preserve_seen = false;
    let mut client_closed = false;
    loop {
        tokio::select! {
            biased;
            output = dispatch.as_mut() => {
                if close_seen && client_abort.upstream_active() && !client_abort.preserve() {
                    client_abort.release_connection_limit();
                    return DispatchWait::Cancelled;
                }
                return DispatchWait::Completed { output, client_closed };
            }
            _ = wait_for_client_close_lazy(control, client_abort, has_request_body, abort_sleep), if !close_seen => {
                close_seen = true;
                if client_abort.preserve() {
                    preserve_seen = true;
                    client_closed = control.reset_detected();
                    continue;
                }
                client_abort.release_connection_limit();
                if client_abort.upstream_active() {
                    return DispatchWait::Cancelled;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(10)),
                if close_seen && !preserve_seen && !client_closed =>
            {
                if client_abort.preserve() {
                    preserve_seen = true;
                    client_closed = control.reset_detected();
                } else if client_abort.upstream_active() {
                    client_abort.release_connection_limit();
                    return DispatchWait::Cancelled;
                }
            }
        }
    }
}

async fn wait_coarse_arm_delay(sleep_slot: &mut Option<Pin<Box<tokio::time::Sleep>>>) {
    // Wait across two coarse ticks (10..20ms) while reusing one connection-level
    // Sleep without calling Instant::now() or mutating the timer wheel per request.
    let mut seen_tick = false;
    std::future::poll_fn(|cx| {
        loop {
            let sleep = sleep_slot
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(CLIENT_ABORT_ARM_DELAY)));
            if std::future::Future::poll(sleep.as_mut(), cx).is_pending() {
                return std::task::Poll::Pending;
            }
            sleep
                .as_mut()
                .reset(tokio::time::Instant::now() + CLIENT_ABORT_ARM_DELAY);
            if seen_tick {
                return std::task::Poll::Ready(());
            }
            seen_tick = true;
        }
    })
    .await;
}

async fn wait_for_client_close_lazy(
    control: &ClientSocketControl,
    client_abort: &ClientAbortState,
    has_request_body: bool,
    abort_sleep: &mut Option<Pin<Box<tokio::time::Sleep>>>,
) {
    if has_request_body {
        let eof_first = tokio::select! {
            biased;
            _ = async {
                client_abort.wait_for_upstream_active().await;
                client_abort.wait_for_client_eof().await;
            } => true,
            _ = wait_coarse_arm_delay(abort_sleep) => false,
        };
        if eof_first {
            return;
        }
    } else {
        wait_coarse_arm_delay(abort_sleep).await;
    }
    wait_for_client_close(control, client_abort).await;
}

pub(in crate::server) async fn wait_for_client_close(
    control: &ClientSocketControl,
    client_abort: &ClientAbortState,
) {
    client_abort.wait_for_upstream_active().await;
    #[cfg(unix)]
    {
        tokio::select! {
            biased;
            _ = client_abort.wait_for_client_eof() => {}
            _ = control.wait_for_close_event() => {}
        }
    }
    #[cfg(not(unix))]
    loop {
        if control.close_detected() {
            return;
        }
        tokio::select! {
            biased;
            _ = client_abort.wait_for_client_eof() => return,
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

pub(in crate::server) async fn wait_for_client_reset(control: &ClientSocketControl) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut interval = tokio::time::interval(Duration::from_millis(50));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if control.reset_detected() {
            return;
        }
    }
}

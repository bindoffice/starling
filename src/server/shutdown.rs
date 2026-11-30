use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::server) enum TaskDrain {
    Completed,
    TimedOut,
}

pub(in crate::server) async fn drain_tasks(
    tasks: &mut JoinSet<()>,
    timeout: Option<Duration>,
    mut on_error: impl FnMut(tokio::task::JoinError),
) -> TaskDrain {
    async fn drain_all<F>(tasks: &mut JoinSet<()>, on_error: &mut F)
    where
        F: FnMut(tokio::task::JoinError),
    {
        while let Some(result) = tasks.join_next().await {
            if let Err(err) = result {
                on_error(err);
            }
        }
    }

    match timeout {
        Some(timeout) => {
            tokio::select! {
                _ = drain_all(tasks, &mut on_error) => TaskDrain::Completed,
                _ = tokio::time::sleep(timeout) => TaskDrain::TimedOut,
            }
        }
        None => {
            drain_all(tasks, &mut on_error).await;
            TaskDrain::Completed
        }
    }
}

pub(in crate::server) async fn finish_connection_tasks(
    connections: JoinSet<()>,
    shutdown_mode: ShutdownMode,
    shutdown: watch::Receiver<ShutdownMode>,
) {
    finish_connection_tasks_with_fanout(connections, shutdown_mode, shutdown, None).await;
}

pub(in crate::server) async fn finish_connection_tasks_with_fanout(
    mut connections: JoinSet<()>,
    mut shutdown_mode: ShutdownMode,
    mut shutdown: watch::Receiver<ShutdownMode>,
    fanout: Option<&ShutdownFanout>,
) {
    if shutdown_mode == ShutdownMode::Fast || *shutdown.borrow_and_update() == ShutdownMode::Fast {
        if let Some(fanout) = fanout {
            fanout.send(ShutdownMode::Fast);
        }
        connections.shutdown().await;
        return;
    }

    loop {
        tokio::select! {
            joined = connections.join_next() => {
                if joined.is_none() {
                    return;
                }
            }
            changed = shutdown.changed() => {
                shutdown_mode = if changed.is_err() {
                    ShutdownMode::Fast
                } else {
                    *shutdown.borrow_and_update()
                };
                if let Some(fanout) = fanout {
                    fanout.send(shutdown_mode);
                }
                if shutdown_mode == ShutdownMode::Fast {
                    connections.shutdown().await;
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use tokio::sync::oneshot;

    use super::*;

    struct AbortSignal(Option<oneshot::Sender<()>>);

    impl Drop for AbortSignal {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    #[tokio::test]
    async fn drain_tasks_reports_timeout_and_can_resume_after_release() {
        let (release, released) = oneshot::channel();
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let _ = released.await;
        });

        assert_eq!(
            drain_tasks(&mut tasks, Some(Duration::from_millis(10)), |_| {}).await,
            TaskDrain::TimedOut
        );

        release.send(()).unwrap();
        assert_eq!(
            drain_tasks(&mut tasks, None, |_| {}).await,
            TaskDrain::Completed
        );
    }

    #[tokio::test]
    async fn fast_shutdown_cancels_connections_waiting_in_graceful_mode() {
        let (started, is_started) = oneshot::channel();
        let (aborted, is_aborted) = oneshot::channel();
        let mut connections = JoinSet::new();
        connections.spawn(async move {
            let _signal = AbortSignal(Some(aborted));
            let _ = started.send(());
            pending::<()>().await;
        });

        let (shutdown, receiver) = watch::channel(ShutdownMode::Graceful);
        let task = tokio::spawn(finish_connection_tasks(
            connections,
            ShutdownMode::Graceful,
            receiver,
        ));
        is_started.await.unwrap();
        assert!(!task.is_finished());

        shutdown.send(ShutdownMode::Fast).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("Fast shutdown should cancel tracked connections")
            .unwrap();
        is_aborted.await.expect("connection task should be aborted");
    }

    #[tokio::test]
    async fn shutdown_fanout_and_reload_notifier_update_lock_free_state_and_shards() {
        let mut fanout = ShutdownFanout::new(ShutdownMode::Running, 4);
        let signals: Vec<ShutdownSignal> = (0..8).map(|_| fanout.subscribe()).collect();
        for signal in &signals {
            assert_eq!(signal.mode(), ShutdownMode::Running);
        }

        let (mode_reader, mut wait_rx) = signals[0].clone().into_parts();
        let waiter = tokio::spawn(async move { wait_for_shutdown(&mut wait_rx).await });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());

        fanout.send(ShutdownMode::Graceful);
        assert_eq!(mode_reader.load(), ShutdownMode::Graceful);
        for signal in &signals {
            assert_eq!(signal.mode(), ShutdownMode::Graceful);
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .unwrap()
                .unwrap(),
            ShutdownMode::Graceful
        );

        drop(fanout);
        assert_eq!(mode_reader.load(), ShutdownMode::Fast);

        let reload = ReloadNotifier::new();
        assert_eq!(reload.generation(), 0);
        reload.register_workers(2);
        let mut rx_w0_a = reload.subscribe(0);
        let mut rx_w0_b = reload.subscribe(0);
        let mut rx_w1 = reload.subscribe(1);
        reload.notify();
        assert_eq!(reload.generation(), 1);
        rx_w0_a.changed().await.unwrap();
        rx_w0_b.changed().await.unwrap();
        rx_w1.changed().await.unwrap();
        assert_eq!(*rx_w0_a.borrow_and_update(), 1);
        assert_eq!(*rx_w0_b.borrow_and_update(), 1);
        assert_eq!(*rx_w1.borrow_and_update(), 1);
    }
}

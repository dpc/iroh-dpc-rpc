use super::*;
use std::time::Duration;

use tokio::time::timeout;

#[tokio::test]
async fn shutdown_cancels_admitted_registration_and_rejects_late_registration() {
    let lifecycle = HandlerLifecycle::new();
    let mut admitted = lifecycle.register().unwrap();
    let mut shutdown = Box::pin(lifecycle.shutdown());

    assert!(
        futures_lite::future::poll_once(shutdown.as_mut())
            .await
            .is_none()
    );
    assert!(lifecycle.register().is_none());
    admitted.cancelled().await;
    drop(admitted);
    shutdown.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_cannot_publish_between_admission_check_and_subscription() {
    let hooks = Arc::new(LifecycleTestHooks {
        registration_checked: Barrier::new(2),
        registration_proceed: Barrier::new(2),
        registration_subscribed: Barrier::new(2),
        shutdown_attempted: Barrier::new(2),
        shutdown_locked: Barrier::new(2),
        shutdown_proceed: Barrier::new(2),
    });
    let lifecycle = Arc::new(HandlerLifecycle {
        shutdown: watch::channel(false).0,
        state: Mutex::new(LifecycleState {
            shutting_down: false,
            active_connections: 0,
        }),
        inactive: Notify::new(),
        test_hooks: Some(hooks.clone()),
    });
    let mut observer = lifecycle.shutdown.subscribe();
    let (registration_done_tx, registration_done_rx) = tokio::sync::oneshot::channel();

    let registering_lifecycle = lifecycle.clone();
    let registration_thread = std::thread::spawn(move || {
        let mut registration = registering_lifecycle.register().unwrap();
        futures_lite::future::block_on(registration.cancelled());
        registration_done_tx.send(()).unwrap();
    });
    hooks.registration_checked.wait();

    let shutting_down_lifecycle = lifecycle.clone();
    let shutdown = tokio::spawn(async move {
        shutting_down_lifecycle.shutdown().await;
    });
    hooks.shutdown_attempted.wait();
    hooks.registration_proceed.wait();
    hooks.registration_subscribed.wait();
    hooks.shutdown_locked.wait();
    let publication_was_ordered = !observer.has_changed().unwrap();
    hooks.shutdown_proceed.wait();
    if !publication_was_ordered {
        lifecycle.shutdown.send_replace(false);
        lifecycle.shutdown.send_replace(true);
    }

    timeout(Duration::from_secs(10), observer.changed())
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(10), registration_done_rx)
        .await
        .unwrap()
        .unwrap();
    registration_thread.join().unwrap();
    timeout(Duration::from_secs(10), shutdown)
        .await
        .unwrap()
        .unwrap();
    assert!(publication_was_ordered);
}

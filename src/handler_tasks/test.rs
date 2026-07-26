use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use super::*;

struct PollCounter(Arc<AtomicUsize>);

impl Future for PollCounter {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Poll::Pending
    }
}

#[tokio::test]
async fn capacity_gate_returns_excess_task_without_polling_it() {
    let mut tasks = HandlerTasks::new(NonZeroUsize::MIN);
    assert!(tasks.try_spawn(std::future::pending()).is_ok());

    let polls = Arc::new(AtomicUsize::new(0));
    let excess = PollCounter(polls.clone());
    assert!(tasks.try_spawn(excess).is_err());
    assert_eq!(polls.load(Ordering::SeqCst), 0);

    tasks.abort_and_drain().await;
    assert!(tasks.is_empty());
    assert!(tasks.try_spawn(PollCounter(polls)).is_ok());
    tasks.abort_and_drain().await;
}

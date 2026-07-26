use std::future::Future;
use std::num::NonZeroUsize;

use tokio::task::{JoinError, JoinSet};
use tracing::{debug, error};

use crate::LOG_TARGET;

/// Owns and bounds ordinary request tasks for one connection.
pub(crate) struct HandlerTasks {
    tasks: JoinSet<()>,
    limit: NonZeroUsize,
}

impl HandlerTasks {
    /// Create an empty task owner with a fixed concurrency limit.
    pub(crate) fn new(limit: NonZeroUsize) -> Self {
        Self {
            tasks: JoinSet::new(),
            limit,
        }
    }

    /// Return whether another task must wait for capacity.
    pub(crate) fn is_saturated(&self) -> bool {
        self.tasks.len() >= self.limit.get()
    }

    /// Return whether no tasks remain.
    pub(crate) fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Spawn one task if capacity is available, or return it without polling.
    pub(crate) fn try_spawn<F>(&mut self, task: F) -> Result<(), F>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if self.is_saturated() {
            return Err(task);
        }
        self.tasks.spawn(task);
        Ok(())
    }

    /// Wait for and observe the next task completion.
    pub(crate) async fn reap_one(&mut self) {
        let result = self
            .tasks
            .join_next()
            .await
            .expect("handler task set is nonempty");
        Self::observe_completion(result);
    }

    /// Cancel every remaining task and observe all completion records.
    pub(crate) async fn abort_and_drain(&mut self) {
        self.tasks.abort_all();
        while let Some(result) = self.tasks.join_next().await {
            Self::observe_completion(result);
        }
    }

    /// Log panics and unexpected task cancellation.
    fn observe_completion(result: Result<(), JoinError>) {
        if let Err(err) = result {
            if err.is_panic() {
                error!(
                    target: LOG_TARGET,
                    err = %err,
                    "Rpc request handler task panicked"
                );
                return;
            }
            debug!(
                target: LOG_TARGET,
                err = %err,
                "Rpc request handler task was cancelled"
            );
        }
    }
}

#[cfg(test)]
mod test;

use std::sync::Mutex;

use tokio::sync::{Notify, watch};

#[cfg(test)]
use std::sync::{Arc, Barrier};

#[cfg(test)]
struct LifecycleTestHooks {
    registration_checked: Barrier,
    registration_proceed: Barrier,
    registration_subscribed: Barrier,
    shutdown_attempted: Barrier,
    shutdown_locked: Barrier,
    shutdown_proceed: Barrier,
}

/// Mutable lifecycle state protected by one lock to linearize admission and shutdown.
struct LifecycleState {
    /// Whether shutdown has irreversibly started.
    shutting_down: bool,
    /// Number of connection futures that still own their child tasks.
    active_connections: usize,
}

/// Coordinates cancellation and completion of all active protocol connections.
pub(crate) struct HandlerLifecycle {
    shutdown: watch::Sender<bool>,
    state: Mutex<LifecycleState>,
    inactive: Notify,
    #[cfg(test)]
    test_hooks: Option<Arc<LifecycleTestHooks>>,
}

impl HandlerLifecycle {
    /// Create an active lifecycle with no registered connections.
    pub(crate) fn new() -> Self {
        let (shutdown, _) = watch::channel(false);
        Self {
            shutdown,
            state: Mutex::new(LifecycleState {
                shutting_down: false,
                active_connections: 0,
            }),
            inactive: Notify::new(),
            #[cfg(test)]
            test_hooks: None,
        }
    }

    /// Register a connection, unless shutdown has already started.
    ///
    /// Registration and shutdown publication share `state`, ensuring that a
    /// successful registration subscribes before shutdown can be published.
    pub(crate) fn register(&self) -> Option<ConnectionRegistration<'_>> {
        let mut state = self.state.lock().expect("poisoned");
        if state.shutting_down {
            return None;
        }
        #[cfg(test)]
        if let Some(hooks) = &self.test_hooks {
            hooks.registration_checked.wait();
            hooks.registration_proceed.wait();
        }
        state.active_connections += 1;
        let shutdown = self.shutdown.subscribe();
        #[cfg(test)]
        if let Some(hooks) = &self.test_hooks {
            hooks.registration_subscribed.wait();
        }
        Some(ConnectionRegistration {
            lifecycle: self,
            shutdown,
        })
    }

    /// Cancel active connections and wait until each connection future exits.
    pub(crate) async fn shutdown(&self) {
        {
            #[cfg(test)]
            if let Some(hooks) = &self.test_hooks {
                hooks.shutdown_attempted.wait();
            }
            let mut state = self.state.lock().expect("poisoned");
            #[cfg(test)]
            if let Some(hooks) = &self.test_hooks {
                hooks.shutdown_locked.wait();
                hooks.shutdown_proceed.wait();
            }
            state.shutting_down = true;
            self.shutdown.send_replace(true);
        }
        loop {
            // Enable notification before checking the count so the final lease
            // cannot disappear in the gap between the check and the await.
            let mut inactive = Box::pin(self.inactive.notified());
            inactive.as_mut().enable();
            if self.state.lock().expect("poisoned").active_connections == 0 {
                return;
            }
            inactive.await;
        }
    }
}

/// Keeps a connection visible to shutdown and carries its cancellation signal.
///
/// The registration must outlive all child-task draining so shutdown cannot
/// return while a request handler remains alive.
pub(crate) struct ConnectionRegistration<'a> {
    lifecycle: &'a HandlerLifecycle,
    shutdown: watch::Receiver<bool>,
}

impl ConnectionRegistration<'_> {
    /// Wait until lifecycle shutdown is published.
    pub(crate) async fn cancelled(&mut self) {
        let _ = self.shutdown.changed().await;
    }
}

impl Drop for ConnectionRegistration<'_> {
    fn drop(&mut self) {
        let mut state = self.lifecycle.state.lock().expect("poisoned");
        state.active_connections -= 1;
        if state.active_connections == 0 {
            self.lifecycle.inactive.notify_waiters();
        }
    }
}

#[cfg(test)]
mod test;

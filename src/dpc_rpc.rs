use std::fmt;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use fnv::FnvHashMap;
use futures_lite::FutureExt as _;
use iroh::PublicKey;
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use snafu::{ResultExt as _, whatever};
use tracing::debug;

use crate::error::Whatever;
use crate::{
    DEFAULT_HELLO_NEGOTIATION_TIMEOUT, DEFAULT_MAX_CONCURRENT_REQUESTS_PER_CONNECTION,
    HelloOutcome, LOG_TARGET, RpcError, RpcId, RpcRead, RpcWrite, handler_lifecycle, handler_tasks,
};

/// Type erased handler fn
type HandlerFn<S> = Box<
    dyn Fn(S, RpcWrite, RpcRead) -> futures_lite::future::Boxed<Result<(), RpcError>>
        + Send
        + Sync
        + 'static,
>;
type HandlerHelloFn<S> = Box<
    dyn Fn(S, RpcWrite, RpcRead) -> futures_lite::future::Boxed<Result<HelloOutcome, RpcError>>
        + Send
        + Sync
        + 'static,
>;

struct DpcRpcInner<S> {
    /// Application state cloned into each request handler.
    state: S,
    /// Registered ordinary request handlers.
    handlers: FnvHashMap<RpcId, HandlerFn<S>>,
    /// Registered connection-establishment handlers.
    handlers_hello: FnvHashMap<RpcId, HandlerHelloFn<S>>,
    /// Per-connection bound for ordinary request handler tasks.
    max_concurrent_requests_per_connection: NonZeroUsize,
    /// Total deadline for the serial hello phase.
    hello_negotiation_timeout: Duration,
    /// Shared cancellation and connection-drain state.
    lifecycle: handler_lifecycle::HandlerLifecycle,
}

/// An iroh protocol handler that dispatches RPC streams with bounded concurrency.
///
/// Clones share one lifecycle. Once [`ProtocolHandler::shutdown`] begins, all
/// accepted connections and their request handlers are cancelled, shutdown
/// waits for those tasks to terminate, and the handler cannot be restarted.
/// Handler futures must be cancellation-safe because shutdown may drop them at
/// any await point.
///
/// Registering any hello handler activates a serial hello phase for every
/// connection. Unknown hello IDs, failure to read an ID, handler errors,
/// [`HelloOutcome::Disconnect`], and expiry of the negotiation timeout all
/// close the connection without running ordinary handlers. Remote closure or
/// EOF ends the connection. Only [`HelloOutcome::Promote`] enters ordinary
/// concurrent dispatch.
#[derive(Clone)]
pub struct DpcRpc<S> {
    inner: Arc<DpcRpcInner<S>>,
}
impl<S> DpcRpc<S>
where
    S: Send + Sync + 'static + Clone,
{
    async fn handle_request_hello(
        self,
        send: RpcWrite,
        recv: RpcRead,
        remote_id: PublicKey,
    ) -> HelloOutcome {
        match self.handle_request_hello_try(send, recv, remote_id).await {
            Ok(outcome) => outcome,
            Err(err) => {
                debug!(
                    target: LOG_TARGET,
                    from = %remote_id,
                    err = %err,
                    "Rpc request handler failed"
                );
                HelloOutcome::Disconnect
            }
        }
    }

    async fn handle_request_hello_try(
        &self,
        send: RpcWrite,
        mut recv: RpcRead,
        remote_id: PublicKey,
    ) -> Result<HelloOutcome, Whatever> {
        let rpc_id = recv
            .read_request_id()
            .await
            .whatever_context("Failed to read request id")?;

        debug!(
            target: LOG_TARGET,
            rpc_id = %rpc_id,
            from = %remote_id,
            "Rpc request"
        );

        if let Some(handler) = self.inner.handlers_hello.get(&rpc_id) {
            Ok((handler)(self.inner.state.clone(), send, recv)
                .await
                .with_whatever_context(|_err| {
                    format!("Rpc handler for Hello RpcId {rpc_id} failed")
                })?)
        } else {
            whatever!("Request RpcId {rpc_id} not found");
        }
    }

    async fn handle_request(self, send: RpcWrite, recv: RpcRead, remote_id: PublicKey) {
        if let Err(err) = self.handle_request_try(send, recv, remote_id).await {
            debug!(
                target: LOG_TARGET,
                from = %remote_id,
                err = %err,
                "Rpc request handler failed"
            );
        }
    }

    async fn handle_request_try(
        &self,
        send: RpcWrite,
        mut recv: RpcRead,
        remote_id: PublicKey,
    ) -> Result<(), Whatever> {
        let rpc_id = recv
            .read_request_id()
            .await
            .whatever_context("Failed to read request id")?;

        debug!(
            target: LOG_TARGET,
            rpc_id = %rpc_id,
            from = %remote_id,
            "Rpc request"
        );

        if let Some(handler) = self.inner.handlers.get(&rpc_id) {
            (handler)(self.inner.state.clone(), send, recv)
                .await
                .with_whatever_context(|_err| format!("Rpc handler for RpcId {rpc_id} failed"))?;
        } else {
            whatever!("Request RpcId {rpc_id} not found");
        }
        Ok(())
    }
}

impl<S> fmt::Debug for DpcRpc<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DpcRpc")
    }
}

#[bon::bon]
impl<S> DpcRpc<S> {
    /// Begin building a protocol handler with application state `state`.
    ///
    /// The state is cloned for every dispatched handler. Handler registration,
    /// concurrency, and hello timeout are configured on the returned builder.
    #[builder]
    pub fn new(
        #[builder(start_fn)] state: S,
        #[builder(field)] handlers: FnvHashMap<RpcId, HandlerFn<S>>,
        #[builder(field)] handlers_hello: FnvHashMap<RpcId, HandlerHelloFn<S>>,
        /// Set the maximum ordinary request handlers run concurrently per connection.
        ///
        /// This limit excludes serial hello handlers and does not provide
        /// aggregate admission control across connections. Further streams
        /// remain in iroh's transport-level queue until a handler finishes. The default is
        /// [`DEFAULT_MAX_CONCURRENT_REQUESTS_PER_CONNECTION`].
        #[builder(
            default = DEFAULT_MAX_CONCURRENT_REQUESTS_PER_CONNECTION
        )]
        max_concurrent_requests_per_connection: NonZeroUsize,
        /// Set the total deadline for hello negotiation on each connection.
        ///
        /// The deadline starts when the protocol accepts the connection and
        /// covers waiting for streams, reading IDs, and running all hello
        /// handlers. On expiry, the current hello handler is dropped and the
        /// connection is closed. The default is
        /// [`DEFAULT_HELLO_NEGOTIATION_TIMEOUT`]. This setting has no effect
        /// when no hello handlers are registered.
        #[builder(default = DEFAULT_HELLO_NEGOTIATION_TIMEOUT)]
        hello_negotiation_timeout: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(DpcRpcInner {
                state,
                handlers,
                handlers_hello,
                max_concurrent_requests_per_connection,
                hello_negotiation_timeout,
                lifecycle: handler_lifecycle::HandlerLifecycle::new(),
            }),
        }
    }
}

impl<BS: dpc_rpc_builder::State, S> DpcRpcBuilder<S, BS>
where
    S: Send + Clone,
{
    /// Register an ordinary handler for an RPC ID.
    ///
    /// Ordinary handlers can run only after hello negotiation is promoted, if
    /// any hello handler is registered.
    ///
    /// # Panics
    ///
    /// Panics if an ordinary handler with the same RPC ID was already registered.
    pub fn handler<F, FF>(mut self, rpc_id: impl Into<RpcId>, handler: F) -> Self
    where
        F: Send + Sync + 'static,
        F: Fn(S, RpcWrite, RpcRead) -> FF,
        FF: Future<Output = Result<(), RpcError>> + Send + 'static,
    {
        let rpc_id = rpc_id.into();
        if self
            .handlers
            .insert(rpc_id, Box::new(move |s, w, r| handler(s, w, r).boxed()))
            .is_some()
        {
            panic!("Multiple handler registered for rpc_id: {rpc_id:?}")
        }
        self
    }
}

impl<BS: dpc_rpc_builder::State, S> DpcRpcBuilder<S, BS>
where
    S: Send + Clone,
{
    /// Register a serial hello-negotiation handler for an RPC ID.
    ///
    /// Registering any hello handler activates negotiation for every accepted
    /// connection. The handler owns both stream halves and any reply protocol;
    /// the framework interprets only its returned [`HelloOutcome`].
    ///
    /// # Panics
    ///
    /// Panics if a hello handler with the same RPC ID was already registered.
    pub fn handler_hello<F, FF>(mut self, rpc_id: impl Into<RpcId>, handler: F) -> Self
    where
        F: Send + Sync + 'static,
        F: Fn(S, RpcWrite, RpcRead) -> FF,
        FF: Future<Output = Result<HelloOutcome, RpcError>> + Send + 'static,
    {
        let rpc_id = rpc_id.into();
        if self
            .handlers_hello
            .insert(rpc_id, Box::new(move |s, w, r| handler(s, w, r).boxed()))
            .is_some()
        {
            panic!("Multiple handler registered for rpc_id: {rpc_id:?}")
        }
        self
    }
}

impl<S> ProtocolHandler for DpcRpc<S>
where
    S: Send + Sync + 'static + Clone,
{
    fn accept(
        &self,
        conn: Connection,
    ) -> impl futures_lite::Future<Output = Result<(), AcceptError>> + std::marker::Send {
        let s = self.clone();
        let registration = self.inner.lifecycle.register();
        Box::pin(async move {
            let Some(mut registration) = registration else {
                return Ok(());
            };
            let remote_id = conn.remote_id();

            if !s.inner.handlers_hello.is_empty() {
                let deadline = tokio::time::sleep(s.inner.hello_negotiation_timeout);
                tokio::pin!(deadline);
                loop {
                    let accepted = tokio::select! {
                        biased;
                        _ = registration.cancelled() => {
                            conn.close(0u32.into(), b"RPC handler shutdown");
                            return Ok(());
                        }
                        _ = &mut deadline => {
                            debug!(
                                target: LOG_TARGET,
                                from = %remote_id,
                                timeout = ?s.inner.hello_negotiation_timeout,
                                "Hello negotiation timed out"
                            );
                            conn.close(0u32.into(), b"RPC hello negotiation timed out");
                            return Ok(());
                        }
                        accepted = conn.accept_bi() => accepted,
                    };
                    let (send, recv) = match accepted {
                        Ok(streams) => streams,
                        Err(err) => return Err(err.into()),
                    };
                    let (send, recv) = (RpcWrite { send }, RpcRead { recv });

                    let outcome = tokio::select! {
                        biased;
                        _ = registration.cancelled() => {
                            conn.close(0u32.into(), b"RPC handler shutdown");
                            return Ok(());
                        }
                        _ = &mut deadline => {
                            debug!(
                                target: LOG_TARGET,
                                from = %remote_id,
                                timeout = ?s.inner.hello_negotiation_timeout,
                                "Hello negotiation timed out"
                            );
                            conn.close(0u32.into(), b"RPC hello negotiation timed out");
                            return Ok(());
                        }
                        outcome = s.clone().handle_request_hello(send, recv, remote_id) => outcome,
                    };
                    match outcome {
                        HelloOutcome::Continue => continue,
                        HelloOutcome::Promote => break,
                        HelloOutcome::Disconnect => {
                            conn.close(0u32.into(), b"RPC hello negotiation rejected");
                            return Ok(());
                        }
                    };
                }
            }

            let mut handlers =
                handler_tasks::HandlerTasks::new(s.inner.max_concurrent_requests_per_connection);
            let result = 'accept: loop {
                while handlers.is_saturated() {
                    tokio::select! {
                        biased;
                        _ = registration.cancelled() => break 'accept Ok(()),
                        _ = handlers.reap_one() => {}
                    }
                }

                let accepted = tokio::select! {
                    biased;
                    _ = registration.cancelled() => break 'accept Ok(()),
                    _ = handlers.reap_one(), if !handlers.is_empty() => {
                        continue;
                    }
                    accepted = conn.accept_bi() => accepted,
                };
                let (send, recv) = match accepted {
                    Ok(streams) => streams,
                    Err(err) => break Err(err.into()),
                };
                let (send, recv) = (RpcWrite { send }, RpcRead { recv });

                handlers
                    .try_spawn(s.clone().handle_request(send, recv, remote_id))
                    .unwrap_or_else(|_| unreachable!("capacity checked before accepting stream"));
            };
            handlers.abort_and_drain().await;
            result
        })
    }

    fn shutdown(&self) -> impl Future<Output = ()> + Send {
        self.inner.lifecycle.shutdown()
    }
}

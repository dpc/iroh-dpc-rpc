use std::fmt;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use fnv::FnvHashMap;
use iroh::EndpointId;
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use snafu::{ResultExt as _, whatever};
use tracing::debug;

use crate::error::Whatever;
use crate::{
    DpcRpcBuilder, HelloOutcome, LOG_TARGET, RpcError, RpcId, RpcRead, RpcWrite, handler_lifecycle,
    handler_tasks,
};

/// Type erased handler fn
pub(crate) type HandlerFn<S> = Box<
    dyn Fn(S, RpcWrite, RpcRead) -> futures_lite::future::Boxed<Result<(), RpcError>>
        + Send
        + Sync
        + 'static,
>;
pub(crate) type HandlerHelloFn<S> = Box<
    dyn Fn(S, RpcWrite, RpcRead) -> futures_lite::future::Boxed<Result<HelloOutcome, RpcError>>
        + Send
        + Sync
        + 'static,
>;

struct DpcRpcInner<S> {
    /// Source of shared or connection-local handler context.
    context_source: ContextSource<S>,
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

pub(crate) enum ContextSource<S> {
    Shared(S),
    PerConnection(Box<dyn Fn(Connection, EndpointId) -> S + Send + Sync + 'static>),
}

/// An iroh protocol handler that dispatches RPC streams with bounded concurrency.
///
/// [`DpcRpc::builder`] supplies shared handler state.
/// [`DpcRpc::builder_per_connection`] creates one handler context per admitted
/// connection and keeps a library-owned context anchor through handler drain.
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
        connection_context: Option<&S>,
        send: RpcWrite,
        recv: RpcRead,
        remote_id: EndpointId,
    ) -> HelloOutcome {
        match self
            .handle_request_hello_try(connection_context, send, recv, remote_id)
            .await
        {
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
        connection_context: Option<&S>,
        send: RpcWrite,
        mut recv: RpcRead,
        remote_id: EndpointId,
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
            let context = match connection_context {
                Some(context) => context.clone(),
                None => match &self.inner.context_source {
                    ContextSource::Shared(context) => context.clone(),
                    ContextSource::PerConnection(_) => unreachable!("context created on admission"),
                },
            };
            Ok((handler)(context, send, recv)
                .await
                .with_whatever_context(|_err| {
                    format!("Rpc handler for Hello RpcId {rpc_id} failed")
                })?)
        } else {
            whatever!("Request RpcId {rpc_id} not found");
        }
    }

    async fn handle_request(
        self,
        connection_context: Option<Arc<S>>,
        send: RpcWrite,
        recv: RpcRead,
        remote_id: EndpointId,
    ) {
        if let Err(err) = self
            .handle_request_try(connection_context.as_deref(), send, recv, remote_id)
            .await
        {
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
        connection_context: Option<&S>,
        send: RpcWrite,
        mut recv: RpcRead,
        remote_id: EndpointId,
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
            let context = match connection_context {
                Some(context) => context.clone(),
                None => match &self.inner.context_source {
                    ContextSource::Shared(context) => context.clone(),
                    ContextSource::PerConnection(_) => unreachable!("context created on admission"),
                },
            };
            (handler)(context, send, recv)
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

impl<S> DpcRpc<S> {
    pub(crate) fn from_parts(
        context_source: ContextSource<S>,
        handlers: FnvHashMap<RpcId, HandlerFn<S>>,
        handlers_hello: FnvHashMap<RpcId, HandlerHelloFn<S>>,
        max_concurrent_requests_per_connection: NonZeroUsize,
        hello_negotiation_timeout: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(DpcRpcInner {
                context_source,
                handlers,
                handlers_hello,
                max_concurrent_requests_per_connection,
                hello_negotiation_timeout,
                lifecycle: handler_lifecycle::HandlerLifecycle::new(),
            }),
        }
    }

    /// Begin building a protocol handler with application state `state`.
    ///
    /// The state is cloned for every dispatched handler. Handler registration,
    /// concurrency, and hello timeout are configured on the returned builder.
    pub fn builder(state: S) -> DpcRpcBuilder<S> {
        DpcRpcBuilder::new(ContextSource::Shared(state))
    }

    /// Begin building a protocol with context created once per accepted connection.
    ///
    /// The factory runs after lifecycle admission and receives a clone of the
    /// exact accepted connection plus its authenticated Iroh endpoint identity.
    /// Every handler on that connection receives a clone of the same returned
    /// context. Endpoint identity authenticates the transport peer; applications
    /// remain responsible for authentication, authorization, session replacement,
    /// generation, and stale-request policy.
    ///
    /// The factory runs synchronously on the router task and cannot be cancelled.
    /// It must be fast, nonblocking, and nonpanicking. Its execution counts
    /// against hello negotiation time, and shutdown waits for an entered factory
    /// to return before closing the connection and dropping the context.
    pub fn builder_per_connection<A, F>(app_state: A, make_context: F) -> DpcRpcBuilder<S>
    where
        A: Send + Sync + 'static,
        F: Fn(&A, Connection, EndpointId) -> S + Send + Sync + 'static,
    {
        DpcRpcBuilder::new(ContextSource::PerConnection(Box::new(
            move |connection, peer| make_context(&app_state, connection, peer),
        )))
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
        let hello_deadline = registration.as_ref().and_then(|_| {
            (!self.inner.handlers_hello.is_empty()).then(|| {
                tokio::time::Instant::now().checked_add(self.inner.hello_negotiation_timeout)
            })
        });
        Box::pin(async move {
            let Some(mut registration) = registration else {
                return Ok(());
            };
            let remote_id = conn.remote_id();
            let connection_context = match &s.inner.context_source {
                ContextSource::Shared(_) => None,
                ContextSource::PerConnection(make_context) => {
                    Some(Arc::new(make_context(conn.clone(), remote_id)))
                }
            };

            if !s.inner.handlers_hello.is_empty() {
                let deadline = async move {
                    match hello_deadline.expect("captured on admission") {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                };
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
                        outcome = s.clone().handle_request_hello(connection_context.as_deref(), send, recv, remote_id) => outcome,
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
                        _ = registration.cancelled() => {
                            conn.close(0u32.into(), b"RPC handler shutdown");
                            break 'accept Ok(());
                        }
                        _ = handlers.reap_one() => {}
                    }
                }

                let accepted = tokio::select! {
                    biased;
                    _ = registration.cancelled() => {
                        conn.close(0u32.into(), b"RPC handler shutdown");
                        break 'accept Ok(());
                    }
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
                    .try_spawn(s.clone().handle_request(
                        connection_context.clone(),
                        send,
                        recv,
                        remote_id,
                    ))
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

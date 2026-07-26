//! RPC dispatch over bidirectional iroh streams.
//!
//! Registering at least one hello handler enables a per-connection negotiation
//! phase. During that phase, the server accepts streams serially and dispatches
//! only hello handlers. The client must perform application-level
//! synchronization with a hello handler that returns [`HelloOutcome::Promote`]
//! before it opens ordinary or concurrent RPC streams. Opening an ordinary
//! stream early is unsupported: it cannot run before promotion, and if accepted
//! as the next hello stream its ID is unknown and disconnects the connection.
//!
//! The framework never writes an acknowledgement or any other reply. Every
//! handler owns its [`RpcWrite`] and [`RpcRead`] and is responsible for its
//! application protocol, including writing and finishing any response. The
//! [`HelloOutcome`] takes effect only after the handler future returns.

#[cfg(target_pointer_width = "16")]
compile_error!("iroh-dpc-rpc requires a target pointer width of at least 32 bits");

#[cfg(feature = "bao")]
pub mod bao;
#[cfg(feature = "bincode")]
pub mod bincode;
pub mod error;
mod handler_lifecycle;
mod handler_tasks;
mod util_error;
use std::fmt;
use std::future::Future;
use std::marker::Sync;
use std::num::NonZeroUsize;
use std::result::Result;
use std::sync::Arc;
use std::time::Duration;

use derive_more::From;
use error::Whatever;
use fnv::FnvHashMap;
use futures_lite::FutureExt;
use iroh::PublicKey;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler};
use snafu::{ResultExt as _, Snafu, whatever};
use tracing::debug;
use util_error::BoxedError;

const LOG_TARGET: &str = "iroh-dpc-rpc";

/// Default maximum number of ordinary request handlers running per connection.
pub const DEFAULT_MAX_CONCURRENT_REQUESTS_PER_CONNECTION: NonZeroUsize =
    NonZeroUsize::new(64).expect("default concurrency is nonzero");

/// Default total time allowed for a connection's hello negotiation.
pub const DEFAULT_HELLO_NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum encoded size of an ordinary raw or bincode message: 16 MiB.
///
/// Messages use an unsigned 32-bit big-endian length prefix. BAO transfers use
/// separate authenticated length and hash metadata and do not use this limit.
pub const MAX_MESSAGE_SIZE: u32 = 16 * 1024 * 1024;

/// Determines the server's next state after one hello handler returns.
///
/// The outcome does not write to the stream. The handler owns any reply and
/// should complete its application-level synchronization before returning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelloOutcome {
    /// Keep negotiating and serially accept another hello stream.
    Continue,
    /// Finish negotiation and begin concurrent ordinary RPC dispatch.
    Promote,
    /// Close the connection without accepting another stream.
    ///
    /// Connection closure can preempt buffered stream data, so this outcome
    /// does not guarantee delivery of a reply written by the handler.
    Disconnect,
}

#[derive(Debug, Snafu)]
pub enum RpcReadError {
    Read { source: BoxedError },
    ReadLen { len: u32, limit: u32 },
    Decoding { source: BoxedError },
}

pub type RpcReadResult<T> = Result<T, RpcReadError>;

pub struct RpcRead {
    recv: RecvStream,
}

impl RpcRead {
    /// Read one raw message framed by a four-byte big-endian length.
    ///
    /// The length is rejected before payload allocation when it exceeds
    /// [`MAX_MESSAGE_SIZE`].
    pub async fn read_message_raw(&mut self) -> RpcReadResult<Vec<u8>> {
        let mut len_bytes = [0u8; 4];
        self.recv
            .read_exact(len_bytes.as_mut_slice())
            .await
            .boxed()
            .context(ReadSnafu)?;

        let len = u32::from_be_bytes(len_bytes);

        if MAX_MESSAGE_SIZE < len {
            return ReadLenSnafu {
                len,
                limit: MAX_MESSAGE_SIZE,
            }
            .fail();
        }

        let len = usize::try_from(len).expect("u32 fits in usize on supported targets");

        let mut resp_bytes = vec![0u8; len];

        self.recv
            .read_exact(resp_bytes.as_mut_slice())
            .await
            .boxed()
            .context(ReadSnafu)?;

        Ok(resp_bytes)
    }

    async fn read_request_id(&mut self) -> RpcReadResult<RpcId> {
        let mut id_bytes = [0u8; 2];

        self.recv
            .read_exact(id_bytes.as_mut_slice())
            .await
            .boxed()
            .context(ReadSnafu)?;

        let id = RpcId::from(u16::from_be_bytes(id_bytes));

        Ok(id)
    }
}

#[derive(Debug, Snafu)]
pub enum RpcWriteError {
    Write {
        source: BoxedError,
    },
    /// The attempted outgoing payload or encoded output exceeded its byte ceiling.
    ///
    /// For bounded bincode encoding, `len` is the cumulative size at the
    /// rejected writer call because encoding stops before a final size exists.
    WriteLen {
        /// Attempted payload or cumulative encoded-output size in bytes.
        len: usize,
        /// Applicable payload or output ceiling in bytes.
        limit: usize,
    },
    Encoding {
        source: BoxedError,
    },
}

pub type RpcWriteResult<T> = Result<T, RpcWriteError>;

/// Sending half of an RPC stream.
pub struct RpcWrite {
    send: SendStream,
}

impl RpcWrite {
    async fn write_rpc_id(&mut self, rpc_id: RpcId) -> RpcWriteResult<()> {
        self.send
            .write_all(&rpc_id.0.to_be_bytes())
            .await
            .boxed()
            .context(WriteSnafu)?;
        Ok(())
    }

    /// Write one raw message framed by a four-byte big-endian length.
    ///
    /// The payload is rejected before any bytes are written when it exceeds
    /// [`MAX_MESSAGE_SIZE`].
    pub async fn write_message_raw(&mut self, msg: &[u8]) -> RpcWriteResult<()> {
        let len = checked_write_len(msg.len(), MAX_MESSAGE_SIZE)?;
        self.send
            .write_all(&len.to_be_bytes())
            .await
            .boxed()
            .context(WriteSnafu)?;
        self.send.write_all(msg).await.boxed().context(WriteSnafu)?;
        Ok(())
    }
}

fn checked_write_len(len: usize, limit: u32) -> RpcWriteResult<u32> {
    let limit = limit as usize;
    if limit < len {
        return Err(RpcWriteError::WriteLen { len, limit });
    }
    Ok(len as u32)
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, From)]
pub struct RpcId(u16);

impl fmt::Display for RpcId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_fmt(format_args!("{}", self.0))
    }
}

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

#[derive(Debug, Snafu)]
pub enum RpcError {
    #[snafu(transparent)]
    Read { source: RpcReadError },
    #[snafu(transparent)]
    Write { source: RpcWriteError },
    StreamConnection {
        source: iroh::endpoint::ConnectionError,
    },
    #[snafu(transparent)]
    Other { source: BoxedError },
}
pub type RpcResult<T> = Result<T, RpcError>;

/// Extension trait adding rpc functionality to [`iroh::endpoint::Connection`]
#[async_trait::async_trait]
pub trait RpcExt {
    /// Make an rpc with full control over sequence and types of messages being
    /// sent.
    ///
    /// When the server uses hello handlers, clients must call hello RPCs
    /// serially and wait for application-defined confirmation that a handler
    /// returned [`HelloOutcome::Promote`] before opening ordinary or concurrent
    /// RPCs. This method does not perform that synchronization automatically.
    async fn make_rpc_raw<F, FF, O>(
        &mut self,
        rpc_id: impl Into<RpcId> + Send,
        handler: F,
    ) -> RpcResult<O>
    where
        F: Send + Sync + 'static,
        F: FnOnce(RpcWrite, RpcRead) -> FF + 'static,
        FF: Future<Output = RpcResult<O>> + Send + 'static;
}

#[async_trait::async_trait]
impl RpcExt for Connection {
    async fn make_rpc_raw<F, FF, O>(
        &mut self,
        rpc_id: impl Into<RpcId> + Send,
        handler: F,
    ) -> RpcResult<O>
    where
        F: Send + Sync + 'static,
        F: FnOnce(RpcWrite, RpcRead) -> FF,
        FF: Future<Output = RpcResult<O>> + Send + 'static,
    {
        let (send, recv) = self.open_bi().await.context(StreamConnectionSnafu)?;
        let (mut send, recv) = (RpcWrite { send }, RpcRead { recv });

        send.write_rpc_id(rpc_id.into()).await?;

        (handler)(send, recv).await
    }
}

#[cfg(test)]
mod tests;

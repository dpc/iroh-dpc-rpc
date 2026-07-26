use std::future::Future;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::time::Duration;

use fnv::FnvHashMap;
use futures_lite::FutureExt as _;

use crate::dpc_rpc::{ContextSource, DpcRpc, HandlerFn, HandlerHelloFn};
use crate::{
    DEFAULT_HELLO_NEGOTIATION_TIMEOUT, DEFAULT_MAX_CONCURRENT_REQUESTS_PER_CONNECTION,
    HelloOutcome, RpcError, RpcId, RpcRead, RpcWrite,
};

/// Configures and builds a [`DpcRpc`].
pub struct DpcRpcBuilder<S, BuilderState = ()> {
    /// Source used to obtain each handler invocation's context.
    context_source: ContextSource<S>,
    /// Registered ordinary handlers.
    handlers: FnvHashMap<RpcId, HandlerFn<S>>,
    /// Registered hello handlers.
    handlers_hello: FnvHashMap<RpcId, HandlerHelloFn<S>>,
    /// Per-connection ordinary-handler concurrency bound.
    max_concurrent_requests_per_connection: NonZeroUsize,
    /// Total deadline for each connection's hello phase.
    hello_negotiation_timeout: Duration,
    /// Compatibility parameter for the former generated builder's type state.
    builder_state: PhantomData<fn() -> BuilderState>,
}

impl<S> DpcRpcBuilder<S> {
    pub(crate) fn new(context_source: ContextSource<S>) -> Self {
        Self {
            context_source,
            handlers: FnvHashMap::default(),
            handlers_hello: FnvHashMap::default(),
            max_concurrent_requests_per_connection: DEFAULT_MAX_CONCURRENT_REQUESTS_PER_CONNECTION,
            hello_negotiation_timeout: DEFAULT_HELLO_NEGOTIATION_TIMEOUT,
            builder_state: PhantomData,
        }
    }
}

impl<S, BuilderState> DpcRpcBuilder<S, BuilderState> {
    /// Set the maximum ordinary request handlers run concurrently per connection.
    ///
    /// This limit excludes serial hello handlers and does not provide aggregate
    /// admission control across connections. Further streams remain in iroh's
    /// transport queue until a handler finishes. The default is
    /// [`DEFAULT_MAX_CONCURRENT_REQUESTS_PER_CONNECTION`].
    pub fn max_concurrent_requests_per_connection(mut self, value: NonZeroUsize) -> Self {
        self.max_concurrent_requests_per_connection = value;
        self
    }

    /// Optionally override the ordinary-handler concurrency limit.
    ///
    /// `None` leaves the current value unchanged; its initial value is
    /// [`DEFAULT_MAX_CONCURRENT_REQUESTS_PER_CONNECTION`]. See
    /// [`Self::max_concurrent_requests_per_connection`] for limit semantics.
    pub fn maybe_max_concurrent_requests_per_connection(
        mut self,
        value: Option<NonZeroUsize>,
    ) -> Self {
        if let Some(value) = value {
            self.max_concurrent_requests_per_connection = value;
        }
        self
    }

    /// Set the total deadline for hello negotiation on each connection.
    ///
    /// The deadline starts at lifecycle admission and covers synchronous context
    /// construction, stream waits, ID reads, and every hello handler. Expiry closes
    /// the connection. The setting is inert without hello handlers. The default is
    /// [`DEFAULT_HELLO_NEGOTIATION_TIMEOUT`]. If the duration is too large for the
    /// runtime clock to represent, negotiation does not expire.
    pub fn hello_negotiation_timeout(mut self, value: Duration) -> Self {
        self.hello_negotiation_timeout = value;
        self
    }

    /// Optionally override the total hello negotiation deadline.
    ///
    /// `None` leaves the current value unchanged; its initial value is
    /// [`DEFAULT_HELLO_NEGOTIATION_TIMEOUT`]. See [`Self::hello_negotiation_timeout`]
    /// for deadline semantics.
    pub fn maybe_hello_negotiation_timeout(mut self, value: Option<Duration>) -> Self {
        if let Some(value) = value {
            self.hello_negotiation_timeout = value;
        }
        self
    }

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

    /// Finish building the protocol handler.
    pub fn build(self) -> DpcRpc<S> {
        DpcRpc::from_parts(
            self.context_source,
            self.handlers,
            self.handlers_hello,
            self.max_concurrent_requests_per_connection,
            self.hello_negotiation_timeout,
        )
    }
}

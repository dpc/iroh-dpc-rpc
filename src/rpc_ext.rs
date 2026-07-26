use std::future::Future;

use iroh::endpoint::Connection;
use snafu::ResultExt as _;

use crate::rpc_error::StreamConnectionSnafu;
use crate::{RpcId, RpcRead, RpcResult, RpcWrite};

/// Extension trait adding rpc functionality to [`iroh::endpoint::Connection`]
#[async_trait::async_trait]
pub trait RpcExt {
    /// Make an rpc with full control over sequence and types of messages being
    /// sent.
    ///
    /// When the server uses hello handlers, clients must call hello RPCs
    /// serially and wait for application-defined confirmation that a handler
    /// returned [`crate::HelloOutcome::Promote`] before opening ordinary or concurrent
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

use std::future::Future;

use iroh::endpoint::{SendStream, StoppedError, VarInt};
use snafu::{ResultExt as _, Snafu};

use crate::util_error::BoxedError;
use crate::{MAX_MESSAGE_SIZE, RpcId};

#[derive(Debug, Snafu)]
#[snafu(visibility(pub(crate)))]
/// Failure while encoding or writing an RPC stream.
pub enum RpcWriteError {
    /// Writing a frame or payload to the transport failed.
    Write {
        /// Underlying transport error.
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
    /// A codec could not encode the message.
    Encoding {
        /// Underlying codec error.
        source: BoxedError,
    },
}

/// Result returned by [`RpcWrite`] operations.
pub type RpcWriteResult<T> = Result<T, RpcWriteError>;

/// Sending half of an RPC stream.
///
/// Callers receive this value after the initial RPC ID has been written.
/// Handlers receive it without any framework-generated response; they decide
/// what to write and whether to finish the send stream.
pub struct RpcWrite {
    pub(crate) send: SendStream,
}

impl RpcWrite {
    /// Wait for the peer to stop receiving from this sending half.
    ///
    /// Returns `Ok(Some(code))` if the peer stops the stream, `Ok(None)` if it
    /// acknowledges the finished stream, or an error if the connection is lost
    /// or 0-RTT is rejected.
    ///
    /// A handler can race this future against application work to avoid waiting
    /// after the caller abandons the response. EOF on the request half does not
    /// stop the response half. The future does not borrow `RpcWrite`, and
    /// dropping the future does not stop the stream.
    pub fn stopped(
        &self,
    ) -> impl Future<Output = Result<Option<VarInt>, StoppedError>> + Send + use<> {
        self.send.stopped()
    }

    pub(crate) async fn write_rpc_id(&mut self, rpc_id: RpcId) -> RpcWriteResult<()> {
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

pub(crate) fn checked_write_len(len: usize, limit: u32) -> RpcWriteResult<u32> {
    let limit = limit as usize;
    if limit < len {
        return Err(RpcWriteError::WriteLen { len, limit });
    }
    Ok(len as u32)
}

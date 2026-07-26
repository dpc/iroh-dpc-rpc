use iroh::endpoint::RecvStream;
use snafu::{ResultExt as _, Snafu};

use crate::util_error::BoxedError;
use crate::{MAX_MESSAGE_SIZE, RpcId};

#[derive(Debug, Snafu)]
#[snafu(visibility(pub(crate)))]
/// Failure while reading or decoding an RPC stream.
pub enum RpcReadError {
    /// Reading an ID, frame length, or frame payload failed.
    Read {
        /// Underlying transport error.
        source: BoxedError,
    },
    /// An ordinary frame declared a length above [`MAX_MESSAGE_SIZE`].
    ReadLen {
        /// Peer-declared payload length.
        len: u32,
        /// Maximum accepted payload length.
        limit: u32,
    },
    /// A codec could not decode the complete message.
    Decoding {
        /// Underlying codec error.
        source: BoxedError,
    },
}

/// Result returned by [`RpcRead`] operations.
pub type RpcReadResult<T> = Result<T, RpcReadError>;

/// Receiving half of an RPC stream.
///
/// The server consumes the initial RPC ID from the request receive stream
/// before passing this value to a handler. Client callbacks receive the
/// response receive stream at byte zero; the framework consumes no response
/// bytes.
pub struct RpcRead {
    pub(crate) recv: RecvStream,
}

impl RpcRead {
    /// Read one raw message framed by a four-byte big-endian length.
    ///
    /// The length is rejected before payload allocation when it exceeds
    /// [`MAX_MESSAGE_SIZE`]. Such rejection consumes only the length prefix, not
    /// the declared payload. Abandon the RPC stream after [`RpcReadError::ReadLen`]
    /// or any other read error; recovery and framing synchronization are not
    /// guaranteed.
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

    pub(crate) async fn read_request_id(&mut self) -> RpcReadResult<RpcId> {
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

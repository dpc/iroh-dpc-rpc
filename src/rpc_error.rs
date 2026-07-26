use snafu::Snafu;

use crate::util_error::BoxedError;
use crate::{RpcReadError, RpcWriteError};

#[derive(Debug, Snafu)]
#[snafu(visibility(pub(crate)))]
/// Error returned by complete RPC operations and user handlers.
pub enum RpcError {
    /// Reading or decoding failed.
    #[snafu(transparent)]
    Read {
        /// Underlying read failure.
        source: RpcReadError,
    },
    /// Encoding or writing failed.
    #[snafu(transparent)]
    Write {
        /// Underlying write failure.
        source: RpcWriteError,
    },
    /// Opening the bidirectional stream failed.
    StreamConnection {
        /// Underlying iroh connection error.
        source: iroh::endpoint::ConnectionError,
    },
    /// An application or helper operation failed.
    #[snafu(transparent)]
    Other {
        /// Underlying application or helper error.
        source: BoxedError,
    },
}
/// Result returned by an RPC operation or handler.
pub type RpcResult<T> = Result<T, RpcError>;

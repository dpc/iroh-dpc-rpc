use std::fmt;

use derive_more::From;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, From)]
/// Application-assigned 16-bit RPC method identifier.
///
/// Its wire representation is an unsigned big-endian `u16`. Registering the
/// same ID twice in either the ordinary or hello handler table panics while
/// building [`crate::DpcRpc`].
pub struct RpcId(pub(crate) u16);

impl fmt::Display for RpcId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_fmt(format_args!("{}", self.0))
    }
}

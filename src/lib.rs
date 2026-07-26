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
//!
//! # Wire format
//!
//! Each call occupies one iroh bidirectional stream. The initiator first writes
//! the RPC ID as an unsigned 16-bit integer in big-endian order. Everything after
//! the ID belongs to the handler. [`RpcWrite::write_message_raw`] and
//! [`RpcRead::read_message_raw`] frame each ordinary message as a big-endian
//! `u32` byte length followed by exactly that many bytes. The encoded payload is
//! limited to [`MAX_MESSAGE_SIZE`] (16 MiB).
//!
//! The `bincode` feature uses bincode 2 with [`bincode::STD_BINCODE_CONFIG`];
//! each value occupies one complete ordinary frame and trailing bytes are an
//! error. The `bao` feature instead provides unframed, whole-payload convenience
//! transfers. Applications must communicate and authenticate their length and
//! root hash separately; see [`bao`] for the current allocation limitations.
//!
//! # Compatibility and responsibilities
//!
//! RPC IDs, handler-specific message order and types, hello exchanges, enabled
//! codecs, and application error replies form the application protocol. Peers
//! must agree on all of them. This crate does not negotiate versions, authorize
//! authenticated iroh identities, impose request deadlines, retry calls, finish
//! send streams, or define an error frame. A handler error ends dispatch for that
//! stream and is logged by the server; callers observe only resulting
//! application or transport behavior.

#![warn(missing_docs)]

#[cfg(target_pointer_width = "16")]
compile_error!("iroh-dpc-rpc requires a target pointer width of at least 32 bits");

mod dpc_rpc;
mod dpc_rpc_builder;
mod handler_lifecycle;
mod handler_tasks;
mod outcome;
mod rpc_error;
mod rpc_ext;
mod rpc_id;
mod rpc_read;
mod rpc_write;
#[cfg(test)]
mod tests;
mod util_error;

#[cfg(feature = "bao")]
/// Unframed, authenticated whole-payload BAO transfer helpers.
pub mod bao;
#[cfg(feature = "bincode")]
/// Bincode 2 encoding helpers for ordinary framed messages.
pub mod bincode;
/// Internal catch-all error support retained as public API.
pub mod error;

pub use dpc_rpc::DpcRpc;
pub use dpc_rpc_builder::DpcRpcBuilder;
pub use outcome::HelloOutcome;
pub use rpc_error::{RpcError, RpcResult};
pub use rpc_ext::RpcExt;
pub use rpc_id::RpcId;
pub use rpc_read::{RpcRead, RpcReadError, RpcReadResult};
pub use rpc_write::{RpcWrite, RpcWriteError, RpcWriteResult};

use std::num::NonZeroUsize;
use std::time::Duration;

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

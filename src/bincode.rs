use ::bincode::{Decode, Encode, config};
use snafu::ResultExt as _;

use crate::rpc_read::DecodingSnafu;
use crate::rpc_write::EncodingSnafu;
use crate::{
    MAX_MESSAGE_SIZE, RpcExt, RpcId, RpcRead, RpcReadResult, RpcResult, RpcWrite, RpcWriteResult,
};

#[cfg(test)]
mod test;

/// Bincode configuration used for every encoded RPC message.
///
/// This is bincode 2's standard variable-integer format with big-endian byte
/// order and the same 16 MiB decode allocation limit as raw message framing.
pub const STD_BINCODE_CONFIG: config::Configuration<
    config::BigEndian,
    config::Varint,
    config::Limit<{ MAX_MESSAGE_SIZE as usize }>,
> = config::standard()
    .with_limit::<{ MAX_MESSAGE_SIZE as usize }>()
    .with_big_endian()
    .with_variable_int_encoding();

fn decode_whole<T>(bytes: &[u8]) -> Result<T, bincode::error::DecodeError>
where
    T: bincode::Decode<()>,
{
    let (v, consumed_len) = bincode::decode_from_slice(bytes, STD_BINCODE_CONFIG)?;

    if consumed_len != bytes.len() {
        return Err(bincode::error::DecodeError::Other(
            "Not all bytes consumed during decoding",
        ));
    }

    Ok(v)
}

struct BoundedVecWriter {
    bytes: Vec<u8>,
    rejected_len: Option<usize>,
}

impl BoundedVecWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(128),
            rejected_len: None,
        }
    }
}

const MESSAGE_SIZE_LIMIT_EXCEEDED: &str = "RPC message size limit exceeded";

impl bincode::enc::write::Writer for &mut BoundedVecWriter {
    fn write(&mut self, bytes: &[u8]) -> Result<(), bincode::error::EncodeError> {
        let len = self.bytes.len().saturating_add(bytes.len());
        if len > MAX_MESSAGE_SIZE as usize {
            self.rejected_len = Some(len);
            return Err(bincode::error::EncodeError::Other(
                MESSAGE_SIZE_LIMIT_EXCEEDED,
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
}

fn encode_bounded<T: Encode>(v: &T) -> RpcWriteResult<Vec<u8>> {
    let mut writer = BoundedVecWriter::new();
    let result = ::bincode::encode_into_writer(v, &mut writer, STD_BINCODE_CONFIG);
    match result {
        Err(source) => {
            if matches!(
                &source,
                bincode::error::EncodeError::Other(MESSAGE_SIZE_LIMIT_EXCEEDED)
            ) && let Some(len) = writer.rejected_len
            {
                return Err(crate::RpcWriteError::WriteLen {
                    len,
                    limit: MAX_MESSAGE_SIZE as usize,
                });
            }
            return Err(source).boxed().context(EncodingSnafu);
        }
        Ok(()) if writer.rejected_len.is_some() => {
            let len = writer.rejected_len.expect("checked above");
            return Err(crate::RpcWriteError::WriteLen {
                len,
                limit: MAX_MESSAGE_SIZE as usize,
            });
        }
        Ok(()) => {}
    }
    Ok(writer.bytes)
}

impl RpcWrite {
    /// Write one bincode-encoded message within [`MAX_MESSAGE_SIZE`].
    pub async fn write_message_bincode<T: Encode>(&mut self, v: &T) -> RpcWriteResult<()> {
        let bytes = encode_bounded(v)?;
        self.write_message_raw(&bytes).await
    }
}

impl RpcRead {
    /// Read one complete bincode-encoded message within [`MAX_MESSAGE_SIZE`].
    ///
    /// Trailing encoded bytes are rejected.
    pub async fn read_message_bincode<T: Decode<()>>(&mut self) -> RpcReadResult<T> {
        let bytes = self.read_message_raw().await?;

        decode_whole::<T>(&bytes).boxed().context(DecodingSnafu)
    }
}

/// Extension trait adding bincode-encoded RPC calls to an iroh connection.
///
/// Values use [`STD_BINCODE_CONFIG`] and one complete ordinary 16 MiB-limited
/// frame each. Both peers must use compatible Rust data models and bincode
/// configuration; this crate performs no schema or version negotiation.
#[async_trait::async_trait]
pub trait RpcExtBincode: RpcExt {
    /// Send one bincode request and read one bincode response on a new RPC stream.
    ///
    /// This convenience call does not finish the send stream, set a deadline, or
    /// retry. The response must consume its entire ordinary frame.
    async fn make_request_response_bincode<Req, Resp>(
        &mut self,
        rpc_id: impl Into<RpcId> + Send,
        req: Req,
    ) -> RpcResult<Resp>
    where
        Req: Encode + Send + Sync + 'static,
        Resp: ::bincode::Decode<()> + Send;
}

#[async_trait::async_trait]
impl<T> RpcExtBincode for T
where
    T: RpcExt + Send,
{
    async fn make_request_response_bincode<Req, Resp>(
        &mut self,
        rpc_id: impl Into<RpcId> + Send,
        req: Req,
    ) -> RpcResult<Resp>
    where
        Req: Encode + Send + Sync + 'static,
        Resp: ::bincode::Decode<()> + Send,
    {
        self.make_rpc_raw(rpc_id, |mut w, mut r| async move {
            w.write_message_bincode(&req).await?;
            let resp = r.read_message_bincode().await?;
            Ok(resp)
        })
        .await
    }
}

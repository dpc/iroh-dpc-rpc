use bao_tree::io::outboard::{EmptyOutboard, PreOrderMemOutboard};
use bao_tree::io::round_up_to_chunks;
use bao_tree::{BlockSize, ByteRanges};
use iroh_io::{TokioStreamReader, TokioStreamWriter};
use snafu::ResultExt as _;

use crate::RpcResult;
use crate::rpc_read::DecodingSnafu;
use crate::rpc_write::{EncodingSnafu, checked_write_len};

#[cfg(test)]
mod test;

impl super::RpcWrite {
    /// Write one complete payload as an unframed BAO transfer and return its
    /// BLAKE3 root.
    ///
    /// The application protocol must convey and authenticate both the `u32`
    /// payload length and returned root out of band. This method does not write an
    /// ordinary four-byte message length and is not subject to
    /// [`crate::MAX_MESSAGE_SIZE`]. It accepts one complete slice, constructs
    /// the BAO outboard in memory, and writes the encoded transfer; it is not a
    /// streaming producer API. A length that cannot fit in `u32` is rejected
    /// before transfer; encoding and transport failures are also returned.
    pub async fn write_message_bao(&mut self, bytes: &[u8]) -> RpcResult<bao_tree::blake3::Hash> {
        let bytes_len = checked_write_len(bytes.len(), u32::MAX)?;
        /// Use a block size of 16 KiB, a good default
        /// for most cases
        const BLOCK_SIZE: BlockSize = BlockSize::from_chunk_log(4);
        let ranges = ByteRanges::from(0u64..bytes_len.into());
        let ranges = round_up_to_chunks(&ranges);
        let mut ob = PreOrderMemOutboard::create(bytes, BLOCK_SIZE);

        bao_tree::io::fsm::encode_ranges_validated(
            bytes,
            &mut ob,
            &ranges,
            TokioStreamWriter(&mut self.send),
        )
        .await
        .boxed()
        .context(EncodingSnafu)?;

        Ok(ob.root)
    }
}

impl super::RpcRead {
    /// Read and verify one complete unframed BAO transfer against its expected
    /// length and BLAKE3 root.
    ///
    /// The application protocol must obtain and authenticate `len` and `hash`
    /// out of band. BAO bytes do not carry the ordinary four-byte message
    /// framing and are not subject to [`crate::MAX_MESSAGE_SIZE`]. This
    /// convenience method accepts lengths through [`u32::MAX`], preallocates
    /// for `len`, and materializes the complete verified payload in a
    /// [`Vec`]; BAO's incremental verification does not make this a streaming
    /// consumer API. Truncation, root mismatch, decoding, and transport
    /// failures are returned, and any partially verified data is discarded.
    /// Because the encoding has no resynchronization boundary, the caller must
    /// abandon the RPC stream after any receive failure.
    pub async fn read_message_bao(
        &mut self,
        len: u32,
        hash: bao_tree::blake3::Hash,
    ) -> RpcResult<Vec<u8>> {
        const BLOCK_SIZE: BlockSize = BlockSize::from_chunk_log(4);
        let ranges = ByteRanges::from(0u64..len.into());
        let ranges = round_up_to_chunks(&ranges);
        let mut ob = EmptyOutboard {
            tree: bao_tree::BaoTree::new(len.into(), BLOCK_SIZE),
            root: hash,
        };

        let capacity = usize::try_from(len).expect("u32 fits in usize on supported targets");
        let mut decoded = Vec::with_capacity(capacity);
        bao_tree::io::fsm::decode_ranges(
            TokioStreamReader(&mut self.recv),
            ranges,
            &mut decoded,
            &mut ob,
        )
        .await
        .boxed()
        .context(DecodingSnafu)?;

        Ok(decoded)
    }
}

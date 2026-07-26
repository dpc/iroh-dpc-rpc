use iroh::protocol::Router;
use iroh::{Endpoint, endpoint::presets};
use test_log::test;

use crate::{DpcRpc, RpcExt};
use bao_tree::io::outboard::{EmptyOutboard, PreOrderMemOutboard};
use bao_tree::{BaoTree, BlockSize, ChunkRanges};

const TEST_RPC_ID: u16 = 1;
const TEST_RPC_ALPN: &[u8] = b"bao-test-rpc";

#[test(tokio::test)]
async fn test_bao_rpc() {
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();

    let rpc = DpcRpc::builder(())
        .handler(TEST_RPC_ID, |_, _w, mut r| async move {
            let data_raw = r.read_message_raw().await.unwrap();
            let hash = bao_tree::blake3::hash(&data_raw);

            let data_bao = r
                .read_message_bao(data_raw.len().try_into().unwrap(), hash)
                .await
                .unwrap();

            assert_eq!(data_raw, data_bao);
            Ok(())
        })
        .build();

    // Create server router
    let server_addr = server_endpoint.addr();

    let router = Router::builder(server_endpoint)
        .accept(TEST_RPC_ALPN, rpc)
        .spawn();

    // Create client endpoint
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();

    // Connect to server
    let mut conn = client_endpoint
        .connect(server_addr, TEST_RPC_ALPN)
        .await
        .unwrap();

    // Create test data of various sizes to verify bao encoding/decoding
    let test_data_sizes = [10, 100, 1000, 10000, 16384, 16385, 32768];

    for size in test_data_sizes {
        let test_data = (0..size).map(|i| (i % 256) as u8).collect::<Vec<u8>>();

        // Make RPC request
        let result = conn
            .make_rpc_raw(TEST_RPC_ID, move |mut w, _r| async move {
                let hash = bao_tree::blake3::hash(&test_data);

                w.write_message_raw(&test_data).await?;

                let encoded_hash = w.write_message_bao(&test_data).await?;

                assert_eq!(encoded_hash, hash);

                Ok(())
            })
            .await;

        // Ensure the RPC succeeded
        assert!(
            result.is_ok(),
            "RPC failed for data size {}: {:?}",
            size,
            result.err()
        );
    }

    client_endpoint.close().await;
    router.shutdown().await.unwrap();
}

async fn encoded_fixture(data: &[u8]) -> (Vec<u8>, PreOrderMemOutboard<Vec<u8>>) {
    const BLOCK_SIZE: BlockSize = BlockSize::from_chunk_log(4);
    let mut outboard = PreOrderMemOutboard::create(data, BLOCK_SIZE);
    let ranges = ChunkRanges::all();
    let mut encoded = Vec::new();
    bao_tree::io::fsm::encode_ranges_validated(data, &mut outboard, &ranges, &mut encoded)
        .await
        .unwrap();
    (encoded, outboard)
}

#[test(tokio::test)]
async fn test_bao_fsm_rejects_truncated_input() {
    let data = vec![42; 16385];
    let (mut encoded, outboard) = encoded_fixture(&data).await;
    encoded.pop();
    let mut empty_outboard = EmptyOutboard {
        tree: outboard.tree,
        root: outboard.root,
    };
    let mut decoded = Vec::new();

    let result = bao_tree::io::fsm::decode_ranges(
        std::io::Cursor::new(encoded.as_slice()),
        ChunkRanges::all(),
        &mut decoded,
        &mut empty_outboard,
    )
    .await;

    assert!(result.is_err());
}

#[test(tokio::test)]
async fn test_bao_fsm_rejects_hash_mismatch() {
    let data = vec![42; 16385];
    let (encoded, outboard) = encoded_fixture(&data).await;
    let mut empty_outboard = EmptyOutboard {
        tree: BaoTree::new(data.len() as u64, outboard.tree.block_size()),
        root: bao_tree::blake3::hash(b"wrong root"),
    };
    let mut decoded = Vec::new();

    let result = bao_tree::io::fsm::decode_ranges(
        std::io::Cursor::new(encoded.as_slice()),
        ChunkRanges::all(),
        &mut decoded,
        &mut empty_outboard,
    )
    .await;

    assert!(result.is_err());
}

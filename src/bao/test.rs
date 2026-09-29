use iroh::protocol::Router;
use iroh::{Endpoint, endpoint::presets};
use test_log::test;

use bao_tree::io::outboard::PreOrderMemOutboard;
use bao_tree::{BlockSize, ChunkRanges};

use crate::{DpcRpc, RpcError, RpcExt, RpcReadError};

const TEST_RPC_ID: u16 = 1;
const TEST_RPC_ALPN: &[u8] = b"bao-test-rpc";

#[test(tokio::test)]
async fn test_bao_rpc() {
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();

    let rpc = DpcRpc::builder(())
        .handler(TEST_RPC_ID, |_, mut w, mut r| async move {
            let data_raw = r.read_message_raw().await.unwrap();
            let hash = bao_tree::blake3::hash(&data_raw);

            let data_bao = r
                .read_message_bao(data_raw.len().try_into().unwrap(), hash)
                .await
                .unwrap();

            assert_eq!(data_raw, data_bao);
            w.write_message_raw(b"verified").await?;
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
    let test_data_sizes = [0, 1, 10, 100, 1000, 10000, 16384, 16385, 32768];

    for size in test_data_sizes {
        let test_data = (0..size).map(|i| (i % 256) as u8).collect::<Vec<u8>>();

        // Make RPC request
        let result = conn
            .make_rpc_raw(TEST_RPC_ID, move |mut w, mut r| async move {
                let hash = bao_tree::blake3::hash(&test_data);

                w.write_message_raw(&test_data).await?;

                let encoded_hash = w.write_message_bao(&test_data).await?;

                assert_eq!(encoded_hash, hash);
                assert_eq!(r.read_message_raw().await?, b"verified");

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
async fn test_nonempty_bao_encoding_matches_length_ranges() {
    for size in [1, 1023, 1024, 1025, 16383, 16384, 16385, 32768, 100_000] {
        let data = vec![42; size];
        let (all_encoded, mut outboard) = encoded_fixture(&data).await;
        let byte_ranges = bao_tree::ByteRanges::from(0..size as u64);
        let length_ranges = bao_tree::io::round_up_to_chunks(&byte_ranges);
        let mut length_encoded = Vec::new();
        bao_tree::io::fsm::encode_ranges_validated(
            data.as_slice(),
            &mut outboard,
            &length_ranges,
            &mut length_encoded,
        )
        .await
        .unwrap();
        assert_eq!(
            all_encoded, length_encoded,
            "BAO encoding changed at {size}"
        );
    }
}

async fn assert_rpc_rejects_bao(encoded: &[u8], len: u32, root: bao_tree::blake3::Hash) {
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let rpc = DpcRpc::builder(())
        .handler(TEST_RPC_ID, move |_, mut w, mut r| async move {
            let rejected = matches!(
                r.read_message_bao(len, root).await,
                Err(RpcError::Read {
                    source: RpcReadError::Decoding { .. }
                })
            );
            w.write_message_raw(&[u8::from(rejected)]).await?;
            Ok(())
        })
        .build();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint)
        .accept(TEST_RPC_ALPN, rpc)
        .spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let conn = client_endpoint
        .connect(server_addr, TEST_RPC_ALPN)
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&TEST_RPC_ID.to_be_bytes()).await.unwrap();
    send.write_all(encoded).await.unwrap();
    send.finish().unwrap();

    let mut reply = [0; 5];
    recv.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, [0, 0, 0, 1, 1]);

    client_endpoint.close().await;
    router.shutdown().await.unwrap();
}

#[test(tokio::test)]
async fn test_rpc_read_bao_rejects_truncated_input() {
    let data = vec![42; 16385];
    let (mut encoded, outboard) = encoded_fixture(&data).await;
    encoded.pop();
    assert_rpc_rejects_bao(&encoded, data.len().try_into().unwrap(), outboard.root).await;
}

#[test(tokio::test)]
async fn test_rpc_read_bao_rejects_hash_mismatch() {
    let data = vec![42; 16385];
    let (encoded, _) = encoded_fixture(&data).await;
    assert_rpc_rejects_bao(
        &encoded,
        data.len().try_into().unwrap(),
        bao_tree::blake3::hash(b"wrong root"),
    )
    .await;
}

#[test(tokio::test)]
async fn test_rpc_read_empty_bao_rejects_hash_mismatch() {
    assert_rpc_rejects_bao(&[], 0, bao_tree::blake3::hash(b"wrong root")).await;
}

#[test(tokio::test)]
async fn test_empty_bao_preserves_following_frames() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
        let rpc = DpcRpc::builder(())
            .handler(TEST_RPC_ID, |_, mut w, mut r| async move {
                let empty_root = bao_tree::blake3::hash(&[]);
                // Empty transfers carry no bytes, but still verify their root.
                assert!(r.read_message_bao(0, empty_root).await?.is_empty());
                assert_eq!(r.read_message_raw().await?, b"after empty request");
                assert_eq!(w.write_message_bao(&[]).await?, empty_root);
                w.write_message_raw(b"after empty response").await?;
                Ok(())
            })
            .build();
        let server_addr = server_endpoint.addr();
        let router = Router::builder(server_endpoint)
            .accept(TEST_RPC_ALPN, rpc)
            .spawn();
        let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
        let mut conn = client_endpoint
            .connect(server_addr, TEST_RPC_ALPN)
            .await
            .unwrap();
        conn.make_rpc_raw(TEST_RPC_ID, |mut w, mut r| async move {
            let empty_root = bao_tree::blake3::hash(&[]);
            assert_eq!(w.write_message_bao(&[]).await?, empty_root);
            w.write_message_raw(b"after empty request").await?;
            assert!(r.read_message_bao(0, empty_root).await?.is_empty());
            assert_eq!(r.read_message_raw().await?, b"after empty response");
            Ok(())
        })
        .await
        .unwrap();
        client_endpoint.close().await;
        router.shutdown().await.unwrap();
    })
    .await
    .expect("empty BAO round trip timed out");
}

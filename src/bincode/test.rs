use bincode::config::Config as _;
use bincode::error::DecodeError;
use bincode::{Decode, Encode};
use iroh::protocol::Router;
use iroh::{Endpoint, endpoint::presets};
use test_log::test;

use crate::bincode::{RpcExtBincode, STD_BINCODE_CONFIG, decode_whole, encode_bounded};
use crate::{DpcRpc, MAX_MESSAGE_SIZE, RpcExt, RpcWriteError, message_len};

const TEST_RPC_ID: u16 = 1;
const TEST_RPC_ALPN: &[u8] = b"bincode-test-rpc";

#[derive(Debug, Encode, Decode, PartialEq, Eq, Clone)]
struct TestRequest {
    id: u32,
    message: String,
    data: Vec<u8>,
}

#[derive(Debug, Encode, Decode, PartialEq, Eq, Clone)]
struct TestResponse {
    id: u32,
    message: String,
    data: Vec<u8>,
}

#[test]
fn bincode_rejects_trailing_and_truncated_payloads() {
    assert_eq!(decode_whole::<()>(&[]).unwrap(), ());

    let encoded =
        bincode::encode_to_vec("message".to_owned(), STD_BINCODE_CONFIG).expect("encoding works");
    assert_eq!(
        decode_whole::<String>(&encoded).unwrap(),
        "message".to_owned()
    );

    let mut trailing = encoded.clone();
    trailing.push(0);
    assert!(decode_whole::<String>(&trailing).is_err());

    let truncated = &encoded[..encoded.len() - 1];
    assert!(decode_whole::<String>(truncated).is_err());
}

#[test]
fn bincode_uses_the_raw_message_limit() {
    assert_eq!(STD_BINCODE_CONFIG.limit(), Some(MAX_MESSAGE_SIZE as usize));

    let oversized_element_count = MAX_MESSAGE_SIZE as usize / size_of::<u64>() + 1;
    let encoded_len = bincode::encode_to_vec(oversized_element_count, STD_BINCODE_CONFIG).unwrap();
    assert!(matches!(
        decode_whole::<Vec<u64>>(&encoded_len),
        Err(DecodeError::LimitExceeded)
    ));

    assert_eq!(
        message_len(MAX_MESSAGE_SIZE as usize).unwrap(),
        MAX_MESSAGE_SIZE
    );
    assert!(matches!(
        message_len(MAX_MESSAGE_SIZE as usize + 1),
        Err(RpcWriteError::WriteLen {
            limit: MAX_MESSAGE_SIZE,
            ..
        })
    ));
}

#[test]
fn bincode_stops_encoding_at_the_raw_message_limit() {
    use std::cell::Cell;

    struct Chunked<'a> {
        writes: &'a Cell<usize>,
    }

    impl Encode for Chunked<'_> {
        fn encode<E: bincode::enc::Encoder>(
            &self,
            encoder: &mut E,
        ) -> Result<(), bincode::error::EncodeError> {
            use bincode::enc::write::Writer as _;

            let chunk = [0_u8; 1024 * 1024];
            for _ in 0..64 {
                self.writes.set(self.writes.get() + 1);
                encoder.writer().write(&chunk)?;
            }
            Ok(())
        }
    }

    let writes = Cell::new(0);
    assert!(matches!(
        encode_bounded(&Chunked { writes: &writes }),
        Err(RpcWriteError::WriteLen {
            len,
            limit: MAX_MESSAGE_SIZE,
        }) if len == MAX_MESSAGE_SIZE + 1024 * 1024
    ));
    assert_eq!(writes.get(), 17);
}

#[test]
fn bincode_rejects_swallowed_size_errors() {
    enum AfterRejection {
        Ok,
        DistinctError,
    }

    impl Encode for AfterRejection {
        fn encode<E: bincode::enc::Encoder>(
            &self,
            encoder: &mut E,
        ) -> Result<(), bincode::error::EncodeError> {
            use bincode::enc::write::Writer as _;

            let oversized = vec![0_u8; MAX_MESSAGE_SIZE as usize + 1];
            let _ = encoder.writer().write(&oversized);
            match self {
                Self::Ok => Ok(()),
                Self::DistinctError => Err(bincode::error::EncodeError::Other("distinct")),
            }
        }
    }

    struct SentinelCollision;

    impl Encode for SentinelCollision {
        fn encode<E: bincode::enc::Encoder>(
            &self,
            _encoder: &mut E,
        ) -> Result<(), bincode::error::EncodeError> {
            Err(bincode::error::EncodeError::Other(
                super::MESSAGE_SIZE_LIMIT_EXCEEDED,
            ))
        }
    }

    assert!(matches!(
        encode_bounded(&AfterRejection::Ok),
        Err(RpcWriteError::WriteLen { .. })
    ));
    assert!(matches!(
        encode_bounded(&AfterRejection::DistinctError),
        Err(RpcWriteError::Encoding { .. })
    ));
    assert!(matches!(
        encode_bounded(&SentinelCollision),
        Err(RpcWriteError::Encoding { .. })
    ));
}

#[test(tokio::test)]
async fn test_bincode_rpc() {
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();

    let rpc = DpcRpc::builder(())
        .handler(TEST_RPC_ID, |_, mut w, mut r| async move {
            // Read the request using bincode
            let req: TestRequest = r.read_message_bincode().await.unwrap();

            // Create a response based on the request
            let resp = TestResponse {
                id: req.id,
                message: req.message,
                data: req.data,
            };

            // Send the response using bincode
            w.write_message_bincode(&resp).await.unwrap();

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

    // Test with different data sizes
    let test_data_sizes = [10, 100, 1000, 10000];

    for (i, size) in test_data_sizes.iter().enumerate() {
        let test_data = (0..*size).map(|i| (i % 256) as u8).collect::<Vec<u8>>();

        // Create test request
        let request = TestRequest {
            id: i as u32,
            message: format!("Test message {}", i),
            data: test_data.clone(),
        };

        // Test the low-level API first
        let result = conn
            .make_rpc_raw(TEST_RPC_ID, move |mut w, mut r| async move {
                // Send request using bincode
                w.write_message_bincode(&request).await?;

                // Read response using bincode
                let response: TestResponse = r.read_message_bincode().await?;

                // Verify response matches request
                assert_eq!(response.id, request.id);
                assert_eq!(response.message, request.message);
                assert_eq!(response.data, request.data);

                Ok(())
            })
            .await;

        // Ensure the RPC succeeded
        assert!(
            result.is_ok(),
            "RPC with raw API failed for data size {}: {:?}",
            size,
            result.err()
        );
    }

    // Now test the high-level bincode API
    for (i, size) in test_data_sizes.iter().enumerate() {
        let test_data = (0..*size).map(|i| (i % 256) as u8).collect::<Vec<u8>>();

        // Create test request
        let request = TestRequest {
            id: (i + 100) as u32, // Use different IDs to distinguish from previous tests
            message: format!("High-level API test {}", i),
            data: test_data.clone(),
        };

        // Clone the request for comparison after the RPC call
        let request_clone = request.clone();

        // Use the high-level bincode API
        let response: TestResponse = conn
            .make_request_response_bincode(TEST_RPC_ID, request)
            .await
            .unwrap();

        // Verify response matches request
        assert_eq!(response.id, request_clone.id);
        assert_eq!(response.message, request_clone.message);
        assert_eq!(response.data, request_clone.data);
    }

    client_endpoint.close().await;
    router.shutdown().await.unwrap();
}

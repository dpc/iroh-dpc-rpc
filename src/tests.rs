use super::*;
use iroh::Endpoint;
use iroh::endpoint::presets;
use iroh::protocol::Router;

#[test]
fn it_compiles() {
    let _rpc = DpcRpc::builder(16u32)
        .handler(1, move |s, _w, _r| async move {
            println!("{s}");
            Ok(())
        })
        .build();
}

#[test]
fn message_length_boundaries_use_u32_prefixes() {
    assert_eq!(message_len(0).unwrap().to_be_bytes(), [0, 0, 0, 0]);
    assert_eq!(
        message_len(MAX_MESSAGE_SIZE as usize)
            .unwrap()
            .to_be_bytes(),
        MAX_MESSAGE_SIZE.to_be_bytes()
    );

    assert!(matches!(
        message_len(MAX_MESSAGE_SIZE as usize + 1),
        Err(RpcWriteError::WriteLen {
            len,
            limit: MAX_MESSAGE_SIZE,
        }) if len == MAX_MESSAGE_SIZE + 1
    ));
    #[cfg(target_pointer_width = "64")]
    assert!(matches!(
        message_len(usize::MAX),
        Err(RpcWriteError::WriteLenOverflow {
            len: usize::MAX,
            limit: MAX_MESSAGE_SIZE,
        })
    ));
}

#[tokio::test]
async fn raw_framing_handles_empty_normal_oversize_and_truncation() {
    const ALPN: &[u8] = b"raw-framing-test";
    const RPC_ID: u16 = 1;

    let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let rpc = DpcRpc::builder(result_tx)
        .handler(RPC_ID, |tx, _w, mut r| async move {
            tx.send(r.read_message_raw().await).unwrap();
            Ok(())
        })
        .build();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let mut conn = client_endpoint.connect(server_addr, ALPN).await.unwrap();

    for expected in [Vec::new(), b"ordinary payload".to_vec()] {
        let message = expected.clone();
        conn.make_rpc_raw(RPC_ID, |mut w, _r| async move {
            w.write_message_raw(&message).await?;
            w.send.finish().unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(result_rx.recv().await.unwrap().unwrap(), expected);
    }

    send_incomplete_frame(&mut conn, RPC_ID, &(MAX_MESSAGE_SIZE + 1).to_be_bytes()).await;
    assert!(matches!(
        result_rx.recv().await.unwrap(),
        Err(RpcReadError::ReadLen {
            len,
            limit: MAX_MESSAGE_SIZE,
        }) if len == MAX_MESSAGE_SIZE + 1
    ));

    send_incomplete_frame(&mut conn, RPC_ID, &[0, 0, 0]).await;
    assert!(matches!(
        result_rx.recv().await.unwrap(),
        Err(RpcReadError::Read { .. })
    ));

    send_incomplete_frame(&mut conn, RPC_ID, &[0, 0, 0, 3, 1, 2]).await;
    assert!(matches!(
        result_rx.recv().await.unwrap(),
        Err(RpcReadError::Read { .. })
    ));

    client_endpoint.close().await;
    router.shutdown().await.unwrap();
}

async fn send_incomplete_frame(conn: &mut Connection, rpc_id: u16, bytes: &[u8]) {
    let bytes = bytes.to_vec();
    conn.make_rpc_raw(rpc_id, |mut w, _r| async move {
        w.send.write_all(&bytes).await.unwrap();
        w.send.finish().unwrap();
        Ok(())
    })
    .await
    .unwrap();
}

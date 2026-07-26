use super::*;
use iroh::Endpoint;
use iroh::endpoint::presets;
use iroh::protocol::Router;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Semaphore, mpsc, oneshot};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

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

#[derive(Clone)]
struct SaturationState {
    started: mpsc::UnboundedSender<()>,
    release: Arc<Semaphore>,
}

#[tokio::test]
async fn request_concurrency_limit_backpressures_stream_dispatch() {
    const ALPN: &[u8] = b"request-concurrency-test";
    const RPC_ID: u16 = 1;

    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let rpc = DpcRpc::builder(SaturationState {
        started: started_tx,
        release: release.clone(),
    })
    .max_concurrent_requests_per_connection(NonZeroUsize::new(1).unwrap())
    .handler(RPC_ID, |state, _w, _r| async move {
        state.started.send(()).unwrap();
        state.release.acquire().await.unwrap().forget();
        Ok(())
    })
    .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let conn = client_endpoint.connect(server_addr, ALPN).await.unwrap();

    let _first = open_request(&conn, RPC_ID).await;
    tokio::time::timeout(TEST_TIMEOUT, started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let _second = open_request(&conn, RPC_ID).await;
    assert!(matches!(
        started_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    release.add_permits(1);
    tokio::time::timeout(TEST_TIMEOUT, started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    release.add_permits(1);

    client_endpoint.close().await;
    tokio::time::timeout(TEST_TIMEOUT, router.shutdown())
        .await
        .unwrap()
        .unwrap();
}

#[derive(Clone)]
struct ShutdownState {
    started: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    dropped: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

struct DropSignal(Option<oneshot::Sender<()>>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        let _ = self.0.take().expect("drop signal is present").send(());
    }
}

#[tokio::test]
async fn shutdown_cancels_and_drains_blocked_handler() {
    const ALPN: &[u8] = b"handler-shutdown-test";
    const RPC_ID: u16 = 1;

    let (started_tx, started_rx) = oneshot::channel();
    let (dropped_tx, mut dropped_rx) = oneshot::channel();
    let rpc = DpcRpc::builder(ShutdownState {
        started: Arc::new(Mutex::new(Some(started_tx))),
        dropped: Arc::new(Mutex::new(Some(dropped_tx))),
    })
    .handler(RPC_ID, |state, _w, _r| async move {
        let drop_signal = state.dropped.lock().expect("poisoned").take().unwrap();
        let _drop_signal = DropSignal(Some(drop_signal));
        state
            .started
            .lock()
            .expect("poisoned")
            .take()
            .unwrap()
            .send(())
            .unwrap();
        std::future::pending().await
    })
    .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let conn = client_endpoint.connect(server_addr, ALPN).await.unwrap();

    let _request = open_request(&conn, RPC_ID).await;
    tokio::time::timeout(TEST_TIMEOUT, started_rx)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(TEST_TIMEOUT, router.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dropped_rx.try_recv(), Ok(()));
    client_endpoint.close().await;
}

#[tokio::test]
async fn shutdown_cancels_blocked_hello_handler() {
    const ALPN: &[u8] = b"hello-shutdown-test";
    const RPC_ID: u16 = 1;

    let (started_tx, started_rx) = oneshot::channel();
    let (dropped_tx, mut dropped_rx) = oneshot::channel();
    let rpc = DpcRpc::builder(ShutdownState {
        started: Arc::new(Mutex::new(Some(started_tx))),
        dropped: Arc::new(Mutex::new(Some(dropped_tx))),
    })
    .handler_hello(RPC_ID, |state, _w, _r| async move {
        let drop_signal = state.dropped.lock().expect("poisoned").take().unwrap();
        let _drop_signal = DropSignal(Some(drop_signal));
        state
            .started
            .lock()
            .expect("poisoned")
            .take()
            .unwrap()
            .send(())
            .unwrap();
        std::future::pending().await
    })
    .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let conn = client_endpoint.connect(server_addr, ALPN).await.unwrap();

    let _request = open_request(&conn, RPC_ID).await;
    tokio::time::timeout(TEST_TIMEOUT, started_rx)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(TEST_TIMEOUT, router.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dropped_rx.try_recv(), Ok(()));
    client_endpoint.close().await;
}

async fn open_request(
    conn: &Connection,
    rpc_id: u16,
) -> (iroh::endpoint::SendStream, iroh::endpoint::RecvStream) {
    let (mut send, recv) = conn.open_bi().await.unwrap();
    send.write_all(&rpc_id.to_be_bytes()).await.unwrap();
    (send, recv)
}

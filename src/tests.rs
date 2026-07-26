use super::*;
use crate::rpc_write::checked_write_len;
use iroh::Endpoint;
use iroh::endpoint::Connection;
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
    assert_eq!(
        checked_write_len(0, MAX_MESSAGE_SIZE)
            .unwrap()
            .to_be_bytes(),
        [0, 0, 0, 0]
    );
    assert_eq!(
        checked_write_len(MAX_MESSAGE_SIZE as usize, MAX_MESSAGE_SIZE)
            .unwrap()
            .to_be_bytes(),
        MAX_MESSAGE_SIZE.to_be_bytes()
    );

    assert!(matches!(
        checked_write_len(MAX_MESSAGE_SIZE as usize + 1, MAX_MESSAGE_SIZE),
        Err(RpcWriteError::WriteLen {
            len,
            limit,
        }) if len == MAX_MESSAGE_SIZE as usize + 1
            && limit == MAX_MESSAGE_SIZE as usize
    ));
    assert_eq!(
        checked_write_len(u32::MAX as usize, u32::MAX).unwrap(),
        u32::MAX
    );
    #[cfg(target_pointer_width = "64")]
    assert!(matches!(
        checked_write_len(u32::MAX as usize + 1, u32::MAX),
        Err(RpcWriteError::WriteLen {
            len,
            limit,
        }) if len == u32::MAX as usize + 1 && limit == u32::MAX as usize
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NegotiationEvent {
    Continued,
    Promoted,
    Ordinary,
}

#[tokio::test]
async fn hello_continue_then_promote_enables_ordinary_dispatch() {
    const ALPN: &[u8] = b"hello-continue-promote-test";
    const CONTINUE_ID: u16 = 1;
    const PROMOTE_ID: u16 = 2;
    const ORDINARY_ID: u16 = 3;

    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let rpc = DpcRpc::builder(events_tx)
        .handler_hello(CONTINUE_ID, |events, mut w, _r| async move {
            events.send(NegotiationEvent::Continued).unwrap();
            w.write_message_raw(b"continue").await?;
            w.send.finish().unwrap();
            Ok(HelloOutcome::Continue)
        })
        .handler_hello(PROMOTE_ID, |events, mut w, _r| async move {
            events.send(NegotiationEvent::Promoted).unwrap();
            w.write_message_raw(b"promote").await?;
            w.send.finish().unwrap();
            Ok(HelloOutcome::Promote)
        })
        .handler(ORDINARY_ID, |events, mut w, _r| async move {
            events.send(NegotiationEvent::Ordinary).unwrap();
            w.write_message_raw(b"ordinary").await?;
            w.send.finish().unwrap();
            Ok(())
        })
        .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let mut conn = client_endpoint.connect(server_addr, ALPN).await.unwrap();

    assert_eq!(request_raw_reply(&mut conn, CONTINUE_ID).await, b"continue");
    assert_eq!(request_raw_reply(&mut conn, PROMOTE_ID).await, b"promote");
    assert_eq!(request_raw_reply(&mut conn, ORDINARY_ID).await, b"ordinary");
    assert_eq!(events_rx.recv().await, Some(NegotiationEvent::Continued));
    assert_eq!(events_rx.recv().await, Some(NegotiationEvent::Promoted));
    assert_eq!(events_rx.recv().await, Some(NegotiationEvent::Ordinary));

    client_endpoint.close().await;
    router.shutdown().await.unwrap();
}

#[tokio::test]
async fn hello_disconnect_closes_connection_without_ordinary_dispatch() {
    const ALPN: &[u8] = b"hello-disconnect-test";
    const HELLO_ID: u16 = 1;
    const ORDINARY_ID: u16 = 2;

    let (ordinary_tx, mut ordinary_rx) = mpsc::unbounded_channel();
    let rpc = DpcRpc::builder(ordinary_tx)
        .handler_hello(HELLO_ID, |_ordinary, _w, _r| async move {
            Ok(HelloOutcome::Disconnect)
        })
        .handler(ORDINARY_ID, |ordinary, _w, _r| async move {
            ordinary.send(()).unwrap();
            Ok(())
        })
        .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let conn = client_endpoint.connect(server_addr, ALPN).await.unwrap();

    let _hello = open_request(&conn, HELLO_ID).await;
    tokio::time::timeout(TEST_TIMEOUT, conn.closed())
        .await
        .unwrap();
    assert!(matches!(
        ordinary_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    client_endpoint.close().await;
    router.shutdown().await.unwrap();
}

#[tokio::test]
async fn unknown_hello_id_closes_connection_without_ordinary_dispatch() {
    const ALPN: &[u8] = b"unknown-hello-test";
    const HELLO_ID: u16 = 1;
    const ORDINARY_ID: u16 = 2;
    const UNKNOWN_ID: u16 = 3;

    let (ordinary_tx, mut ordinary_rx) = mpsc::unbounded_channel();
    let rpc = DpcRpc::builder(ordinary_tx)
        .handler_hello(HELLO_ID, |_ordinary, _w, _r| async move {
            Ok(HelloOutcome::Promote)
        })
        .handler(ORDINARY_ID, |ordinary, _w, _r| async move {
            ordinary.send(()).unwrap();
            Ok(())
        })
        .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let conn = client_endpoint.connect(server_addr, ALPN).await.unwrap();

    let _unknown = open_request(&conn, UNKNOWN_ID).await;
    tokio::time::timeout(TEST_TIMEOUT, conn.closed())
        .await
        .unwrap();
    assert!(matches!(
        ordinary_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    client_endpoint.close().await;
    router.shutdown().await.unwrap();
}

#[tokio::test]
async fn hello_handler_error_closes_connection_without_promotion() {
    const ALPN: &[u8] = b"hello-error-test";
    const HELLO_ID: u16 = 1;
    const ORDINARY_ID: u16 = 2;

    let (ordinary_tx, mut ordinary_rx) = mpsc::unbounded_channel();
    let rpc = DpcRpc::builder(ordinary_tx)
        .handler_hello(HELLO_ID, |_ordinary, _w, _r| async move {
            Err(RpcError::Other {
                source: std::io::Error::other("rejected hello").into(),
            })
        })
        .handler(ORDINARY_ID, |ordinary, _w, _r| async move {
            ordinary.send(()).unwrap();
            Ok(())
        })
        .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let conn = client_endpoint.connect(server_addr, ALPN).await.unwrap();

    let _hello = open_request(&conn, HELLO_ID).await;
    tokio::time::timeout(TEST_TIMEOUT, conn.closed())
        .await
        .unwrap();
    assert!(matches!(
        ordinary_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    client_endpoint.close().await;
    router.shutdown().await.unwrap();
}

#[tokio::test]
async fn ordinary_handler_waits_until_hello_promotion() {
    const ALPN: &[u8] = b"ordinary-waits-for-promotion-test";
    const HELLO_ID: u16 = 1;
    const ORDINARY_ID: u16 = 2;

    let (hello_started_tx, hello_started_rx) = oneshot::channel();
    let (probe_tx, probe_rx) = oneshot::channel();
    let (probe_observed_tx, probe_observed_rx) = oneshot::channel();
    let (promote_tx, promote_rx) = oneshot::channel();
    let hello_control = Arc::new(Mutex::new(Some((
        hello_started_tx,
        probe_rx,
        probe_observed_tx,
        promote_rx,
    ))));
    let (ordinary_tx, mut ordinary_rx) = mpsc::unbounded_channel();
    let rpc = DpcRpc::builder((hello_control, ordinary_tx))
        .handler_hello(HELLO_ID, |state, _w, _r| async move {
            let (started, probe, probe_observed, promote) =
                state.0.lock().expect("poisoned").take().unwrap();
            started.send(()).unwrap();
            probe.await.unwrap();
            probe_observed.send(()).unwrap();
            promote.await.unwrap();
            Ok(HelloOutcome::Promote)
        })
        .handler(ORDINARY_ID, |state, _w, _r| async move {
            state.1.send(()).unwrap();
            Ok(())
        })
        .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let conn = client_endpoint.connect(server_addr, ALPN).await.unwrap();

    let _hello = open_request(&conn, HELLO_ID).await;
    hello_started_rx.await.unwrap();
    let (mut ordinary_send, _ordinary_recv) = open_request(&conn, ORDINARY_ID).await;
    ordinary_send.finish().unwrap();
    assert_eq!(ordinary_send.stopped().await.unwrap(), None);
    probe_tx.send(()).unwrap();
    probe_observed_rx.await.unwrap();
    tokio::time::pause();
    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::time::resume();
    assert!(matches!(
        ordinary_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    promote_tx.send(()).unwrap();
    tokio::time::timeout(TEST_TIMEOUT, ordinary_rx.recv())
        .await
        .unwrap()
        .unwrap();

    client_endpoint.close().await;
    router.shutdown().await.unwrap();
}

#[tokio::test]
async fn hello_negotiation_deadline_drops_handler_and_closes_connection() {
    const ALPN: &[u8] = b"hello-timeout-test";
    const HELLO_ID: u16 = 1;
    const HELLO_TIMEOUT: Duration = Duration::from_secs(1);

    let (started_tx, started_rx) = oneshot::channel();
    let (dropped_tx, dropped_rx) = oneshot::channel();
    let signals = Arc::new(Mutex::new(Some((started_tx, dropped_tx))));
    let rpc = DpcRpc::builder(signals)
        .hello_negotiation_timeout(HELLO_TIMEOUT)
        .handler_hello(HELLO_ID, |signals, _w, _r| async move {
            let (started, dropped) = signals.lock().expect("poisoned").take().unwrap();
            let _drop_signal = DropSignal(Some(dropped));
            started.send(()).unwrap();
            std::future::pending().await
        })
        .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let conn = client_endpoint.connect(server_addr, ALPN).await.unwrap();

    let _hello = open_request(&conn, HELLO_ID).await;
    started_rx.await.unwrap();
    tokio::time::pause();
    tokio::time::advance(HELLO_TIMEOUT).await;
    tokio::task::yield_now().await;
    tokio::time::resume();
    tokio::time::timeout(TEST_TIMEOUT, dropped_rx)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(TEST_TIMEOUT, conn.closed())
        .await
        .unwrap();

    client_endpoint.close().await;
    router.shutdown().await.unwrap();
}

async fn request_raw_reply(conn: &mut Connection, rpc_id: u16) -> Vec<u8> {
    conn.make_rpc_raw(rpc_id, |_w, mut r| async move {
        r.read_message_raw().await.map_err(Into::into)
    })
    .await
    .unwrap()
}

async fn open_request(
    conn: &Connection,
    rpc_id: u16,
) -> (iroh::endpoint::SendStream, iroh::endpoint::RecvStream) {
    let (mut send, recv) = conn.open_bi().await.unwrap();
    send.write_all(&rpc_id.to_be_bytes()).await.unwrap();
    (send, recv)
}

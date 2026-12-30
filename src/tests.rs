use super::*;
use crate::rpc_write::checked_write_len;
use iroh::Endpoint;
use iroh::endpoint::Connection;
use iroh::endpoint::presets;
use iroh::protocol::{ProtocolHandler as _, Router};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{Semaphore, mpsc, oneshot};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

async fn test_timeout<F: std::future::Future>(future: F) -> F::Output {
    tokio::time::timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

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
fn public_builder_surface_remains_compatible() {
    fn accepts_builder(_: DpcRpcBuilder<Arc<()>>) {}

    accepts_builder(DpcRpc::builder(Arc::new(())));
    let _ = DpcRpc::builder(Arc::new(()))
        .maybe_max_concurrent_requests_per_connection(None)
        .maybe_hello_negotiation_timeout(None)
        .handler(1, |_state, _write, _read| async { Ok(()) })
        .handler_hello(2, |_state, _write, _read| async {
            Ok(HelloOutcome::Promote)
        })
        .build();
    let _ = DpcRpc::builder(Arc::new(()))
        .maybe_max_concurrent_requests_per_connection(NonZeroUsize::new(1))
        .maybe_hello_negotiation_timeout(Some(Duration::from_secs(1)))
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
    const LOW_LIMIT_RPC_ID: u16 = 2;
    const HIGH_LIMIT_RPC_ID: u16 = 3;
    const LOW_LIMIT: u32 = 3;

    let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let rpc = DpcRpc::builder(result_tx)
        .handler(RPC_ID, |tx, _w, mut r| async move {
            tx.send(r.read_message_raw().await).unwrap();
            Ok(())
        })
        .handler(LOW_LIMIT_RPC_ID, |tx, _w, mut r| async move {
            tx.send(r.read_message_raw_with_limit(LOW_LIMIT).await)
                .unwrap();
            Ok(())
        })
        .handler(HIGH_LIMIT_RPC_ID, |tx, _w, mut r| async move {
            tx.send(r.read_message_raw_with_limit(u32::MAX).await)
                .unwrap();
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

    conn.make_rpc_raw(LOW_LIMIT_RPC_ID, |mut w, _r| async move {
        w.write_message_raw(b"abc").await?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        test_timeout(result_rx.recv()).await.unwrap().unwrap(),
        b"abc"
    );

    for (rpc_id, ceiling) in [
        (LOW_LIMIT_RPC_ID, LOW_LIMIT),
        (HIGH_LIMIT_RPC_ID, MAX_MESSAGE_SIZE),
    ] {
        let (mut request, _response) = open_request(&conn, rpc_id).await;
        request
            .write_all(&(ceiling + 1).to_be_bytes())
            .await
            .unwrap();
        // Keep the request open without sending a payload: rejection must
        // depend only on the length prefix, not on receiving payload or EOF.
        assert!(matches!(
            test_timeout(result_rx.recv()).await.unwrap(),
            Err(RpcReadError::ReadLen { len, limit }) if len == ceiling + 1 && limit == ceiling
        ));
    }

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

#[tokio::test]
async fn response_stop_distinguishes_request_eof_and_connection_loss() {
    const ALPN: &[u8] = b"response-stop-test";
    const RPC_ID: u16 = 1;

    test_timeout(async {
        let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
        server_endpoint.set_alpns(vec![ALPN.to_vec()]);
        let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
        let (client, server) = tokio::join!(
            client_endpoint.connect(server_endpoint.addr(), ALPN),
            async { server_endpoint.accept().await.unwrap().await.unwrap() },
        );
        let client = client.unwrap();

        for close_connection in [false, true] {
            let (mut request, response) = open_request(&client, RPC_ID).await;
            request.finish().unwrap();
            let (send, mut recv) = server.accept_bi().await.unwrap();
            let mut rpc_id = [0; 2];
            recv.read_exact(&mut rpc_id).await.unwrap();
            assert_eq!(rpc_id, RPC_ID.to_be_bytes());
            assert!(recv.read_chunk(1).await.unwrap().is_none());

            let write = RpcWrite { send };
            let mut stopped = std::pin::pin!(write.stopped());
            assert!(
                futures_lite::future::poll_once(stopped.as_mut())
                    .await
                    .is_none()
            );

            if close_connection {
                client.close(0u32.into(), b"test connection loss");
                assert!(matches!(
                    stopped.await,
                    Err(iroh::endpoint::StoppedError::ConnectionLost(_))
                ));
            } else {
                drop(response);
                assert_eq!(stopped.await.unwrap(), Some(0u32.into()));
            }
        }

        client_endpoint.close().await;
        server_endpoint.close().await;
    })
    .await;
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

#[tokio::test]
async fn unrepresentable_hello_deadline_remains_operable() {
    const ALPN: &[u8] = b"unrepresentable-hello-deadline-test";
    const HELLO_ID: u16 = 1;

    let (handled, handled_rx) = oneshot::channel();
    let handled = Arc::new(Mutex::new(Some(handled)));
    let rpc = DpcRpc::builder(handled)
        .hello_negotiation_timeout(Duration::MAX)
        .handler_hello(HELLO_ID, |handled, _write, _read| async move {
            handled.lock().unwrap().take().unwrap().send(()).unwrap();
            Ok(HelloOutcome::Promote)
        })
        .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let connection = client_endpoint.connect(server_addr, ALPN).await.unwrap();

    let _hello = open_request(&connection, HELLO_ID).await;
    test_timeout(handled_rx).await.unwrap();
    test_timeout(router.shutdown()).await.unwrap();
    test_timeout(connection.closed()).await;
    client_endpoint.close().await;
}

async fn request_raw_reply(conn: &mut Connection, rpc_id: u16) -> Vec<u8> {
    test_timeout(conn.make_rpc_raw(rpc_id, |_w, mut r| async move {
        r.read_message_raw().await.map_err(Into::into)
    }))
    .await
    .unwrap()
}

async fn open_request(
    conn: &Connection,
    rpc_id: u16,
) -> (iroh::endpoint::SendStream, iroh::endpoint::RecvStream) {
    let (mut send, recv) = test_timeout(conn.open_bi()).await.unwrap();
    send.write_all(&rpc_id.to_be_bytes()).await.unwrap();
    (send, recv)
}

#[derive(Clone)]
struct ConnectionTestContext(Arc<ConnectionTestRoot>);

struct ConnectionTestRoot {
    id: usize,
    authenticated: OnceLock<()>,
    observations: mpsc::UnboundedSender<(usize, usize, &'static str)>,
}

#[tokio::test]
async fn per_connection_factory_isolated_and_hello_state_is_reused() {
    const ALPN: &[u8] = b"per-connection-context-test";
    const HELLO_ID: u16 = 1;
    const ORDINARY_ID: u16 = 2;

    let calls = Arc::new(AtomicUsize::new(0));
    let (observations, mut observed) = mpsc::unbounded_channel();
    let (peers, mut observed_peers) = mpsc::unbounded_channel();
    let rpc = DpcRpc::builder_per_connection(
        (calls.clone(), observations, peers),
        |(calls, observations, peers), _connection, peer| {
            peers.send(peer).unwrap();
            ConnectionTestContext(Arc::new(ConnectionTestRoot {
                id: calls.fetch_add(1, Ordering::SeqCst),
                authenticated: OnceLock::new(),
                observations: observations.clone(),
            }))
        },
    )
    .handler_hello(HELLO_ID, |context, _w, _r| async move {
        context.0.authenticated.set(()).unwrap();
        let root = Arc::as_ptr(&context.0) as usize;
        context
            .0
            .observations
            .send((context.0.id, root, "hello"))
            .unwrap();
        Ok(HelloOutcome::Promote)
    })
    .handler(ORDINARY_ID, |context, _w, _r| async move {
        assert!(context.0.authenticated.get().is_some());
        let root = Arc::as_ptr(&context.0) as usize;
        context
            .0
            .observations
            .send((context.0.id, root, "ordinary"))
            .unwrap();
        Ok(())
    })
    .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let first_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let second_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let mut expected_peers = [first_endpoint.id(), second_endpoint.id()];
    let first = first_endpoint
        .connect(server_addr.clone(), ALPN)
        .await
        .unwrap();
    let second = second_endpoint.connect(server_addr, ALPN).await.unwrap();

    for connection in [&first, &second] {
        let (mut send, _) = open_request(connection, HELLO_ID).await;
        send.finish().unwrap();
        let (mut send, _) = open_request(connection, ORDINARY_ID).await;
        send.finish().unwrap();
    }

    let mut events = Vec::new();
    for _ in 0..4 {
        events.push(test_timeout(observed.recv()).await.unwrap());
    }
    events.sort_unstable_by_key(|event| (event.0, event.2));
    assert_eq!((events[0].0, events[0].2), (0, "hello"));
    assert_eq!((events[1].0, events[1].2), (0, "ordinary"));
    assert_eq!(events[0].1, events[1].1);
    assert_eq!((events[2].0, events[2].2), (1, "hello"));
    assert_eq!((events[3].0, events[3].2), (1, "ordinary"));
    assert_eq!(events[2].1, events[3].1);
    assert_ne!(events[0].1, events[2].1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let mut actual_peers = [
        test_timeout(observed_peers.recv()).await.unwrap(),
        test_timeout(observed_peers.recv()).await.unwrap(),
    ];
    expected_peers.sort_unstable();
    actual_peers.sort_unstable();
    assert_eq!(actual_peers, expected_peers);

    first_endpoint.close().await;
    second_endpoint.close().await;
    test_timeout(router.shutdown()).await.unwrap();
}

#[tokio::test]
async fn context_connection_supports_reverse_rpc_without_another_factory_call() {
    const ALPN: &[u8] = b"per-connection-reverse-test";
    const FORWARD_ID: u16 = 1;
    const REVERSE_ID: u16 = 2;

    let calls = Arc::new(AtomicUsize::new(0));
    let server_rpc = DpcRpc::builder_per_connection(calls.clone(), |calls, connection, _peer| {
        calls.fetch_add(1, Ordering::SeqCst);
        connection
    })
    .handler(FORWARD_ID, |mut connection, mut write, _read| async move {
        let reply = connection
            .make_rpc_raw(REVERSE_ID, |mut write, mut read| async move {
                write.write_message_raw(b"reverse request").await?;
                read.read_message_raw().await.map_err(Into::into)
            })
            .await?;
        write.write_message_raw(&reply).await?;
        Ok(())
    })
    .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint)
        .accept(ALPN, server_rpc)
        .spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let mut connection = client_endpoint.connect(server_addr, ALPN).await.unwrap();
    let reverse_rpc = DpcRpc::builder(())
        .handler(REVERSE_ID, |(), mut write, mut read| async move {
            assert_eq!(read.read_message_raw().await?, b"reverse request");
            write.write_message_raw(b"reverse reply").await?;
            Ok(())
        })
        .build();
    let reverse_dispatch = tokio::spawn({
        let connection = connection.clone();
        async move { reverse_rpc.accept(connection).await }
    });

    assert_eq!(
        request_raw_reply(&mut connection, FORWARD_ID).await,
        b"reverse reply"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    test_timeout(router.shutdown()).await.unwrap();
    let _closed_by_server = test_timeout(reverse_dispatch).await.unwrap();
    client_endpoint.close().await;
}

struct OrderedRootDrop(mpsc::UnboundedSender<&'static str>);

impl Drop for OrderedRootDrop {
    fn drop(&mut self) {
        self.0.send("context").unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn synchronous_factory_time_counts_against_hello_deadline() {
    const ALPN: &[u8] = b"per-connection-factory-deadline-test";
    const HELLO_ID: u16 = 1;

    let (entered, entered_rx) = oneshot::channel();
    let entered = Arc::new(Mutex::new(Some(entered)));
    let release = Arc::new(Barrier::new(2));
    let (events, mut observed) = mpsc::unbounded_channel();
    let rpc = DpcRpc::builder_per_connection(
        (entered, release.clone(), events.clone()),
        |(entered, release, events), _connection, _peer| {
            entered.lock().unwrap().take().unwrap().send(()).unwrap();
            release.wait();
            Arc::new(OrderedRootDrop(events.clone()))
        },
    )
    .hello_negotiation_timeout(Duration::ZERO)
    .handler_hello(HELLO_ID, {
        let events = events.clone();
        move |_context, _write, _read| {
            let events = events.clone();
            async move {
                events.send("hello").unwrap();
                Ok(HelloOutcome::Promote)
            }
        }
    })
    .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let connection = client_endpoint.connect(server_addr, ALPN).await.unwrap();
    tokio::time::timeout(TEST_TIMEOUT, entered_rx)
        .await
        .unwrap()
        .unwrap();

    release.wait();
    tokio::time::timeout(TEST_TIMEOUT, connection.closed())
        .await
        .unwrap();
    assert_eq!(test_timeout(observed.recv()).await.unwrap(), "context");
    assert!(matches!(
        observed.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    client_endpoint.close().await;
    tokio::time::timeout(TEST_TIMEOUT, router.shutdown())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn hello_deadline_starts_before_accept_future_is_polled() {
    const ALPN: &[u8] = b"accept-poll-delay-deadline-test";
    const HELLO_ID: u16 = 1;
    const HELLO_TIMEOUT: Duration = Duration::from_secs(1);

    let server_endpoint = Endpoint::builder(presets::Minimal)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let server_addr = server_endpoint.addr();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let (client_connection, server_connection) = test_timeout(async {
        tokio::join!(client_endpoint.connect(server_addr, ALPN), async {
            server_endpoint.accept().await.unwrap().await.unwrap()
        })
    })
    .await;
    let client_connection = client_connection.unwrap();
    let factory_calls = Arc::new(AtomicUsize::new(0));
    let hello_calls = Arc::new(AtomicUsize::new(0));
    let rpc = DpcRpc::builder_per_connection(
        factory_calls.clone(),
        |factory_calls, _connection, _peer| {
            factory_calls.fetch_add(1, Ordering::SeqCst);
        },
    )
    .hello_negotiation_timeout(HELLO_TIMEOUT)
    .handler_hello(HELLO_ID, {
        let hello_calls = hello_calls.clone();
        move |(), _write, _read| {
            let hello_calls = hello_calls.clone();
            async move {
                hello_calls.fetch_add(1, Ordering::SeqCst);
                Ok(HelloOutcome::Promote)
            }
        }
    })
    .build();

    tokio::time::pause();
    let mut accept = Box::pin(rpc.accept(server_connection));
    tokio::time::advance(HELLO_TIMEOUT + Duration::from_secs(1)).await;
    futures_lite::future::poll_once(accept.as_mut())
        .await
        .expect("expired hello deadline must complete accept")
        .unwrap();
    tokio::time::resume();

    assert_eq!(factory_calls.load(Ordering::SeqCst), 1);
    assert_eq!(hello_calls.load(Ordering::SeqCst), 0);
    test_timeout(client_connection.closed()).await;
    client_endpoint.close().await;
    server_endpoint.close().await;
}

#[tokio::test]
async fn shutdown_drops_blocked_handler_before_connection_context() {
    const ALPN: &[u8] = b"per-connection-shutdown-order-test";
    const RPC_ID: u16 = 1;

    let (events, mut observed) = mpsc::unbounded_channel();
    let (started, started_rx) = oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let rpc = DpcRpc::builder_per_connection(events.clone(), |events, _connection, _peer| {
        Arc::new(OrderedRootDrop(events.clone()))
    })
    .handler(RPC_ID, {
        let started = started.clone();
        move |_context, _write, _read| {
            let events = events.clone();
            let started = started.clone();
            async move {
                struct HandlerDrop(mpsc::UnboundedSender<&'static str>);
                impl Drop for HandlerDrop {
                    fn drop(&mut self) {
                        self.0.send("handler").unwrap();
                    }
                }
                let _guard = HandlerDrop(events);
                started.lock().unwrap().take().unwrap().send(()).unwrap();
                std::future::pending().await
            }
        }
    })
    .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let connection = client_endpoint.connect(server_addr, ALPN).await.unwrap();
    let _request = open_request(&connection, RPC_ID).await;
    test_timeout(started_rx).await.unwrap();

    test_timeout(router.shutdown()).await.unwrap();
    assert_eq!(observed.try_recv(), Ok("handler"));
    assert_eq!(observed.try_recv(), Ok("context"));
    test_timeout(connection.closed()).await;
    client_endpoint.close().await;
}

#[tokio::test]
async fn shutdown_drops_blocked_hello_before_connection_context() {
    const ALPN: &[u8] = b"per-connection-hello-shutdown-order-test";
    const RPC_ID: u16 = 1;

    let (events, mut observed) = mpsc::unbounded_channel();
    let (started, started_rx) = oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let rpc = DpcRpc::builder_per_connection(events.clone(), |events, _connection, _peer| {
        Arc::new(OrderedRootDrop(events.clone()))
    })
    .handler_hello(RPC_ID, {
        let started = started.clone();
        move |_context, _write, _read| {
            let events = events.clone();
            let started = started.clone();
            async move {
                struct HelloDrop(mpsc::UnboundedSender<&'static str>);
                impl Drop for HelloDrop {
                    fn drop(&mut self) {
                        self.0.send("hello").unwrap();
                    }
                }
                let _guard = HelloDrop(events);
                started.lock().unwrap().take().unwrap().send(()).unwrap();
                std::future::pending().await
            }
        }
    })
    .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let connection = client_endpoint.connect(server_addr, ALPN).await.unwrap();
    let _request = open_request(&connection, RPC_ID).await;
    test_timeout(started_rx).await.unwrap();

    test_timeout(router.shutdown()).await.unwrap();
    assert_eq!(observed.try_recv(), Ok("hello"));
    assert_eq!(observed.try_recv(), Ok("context"));
    test_timeout(connection.closed()).await;
    client_endpoint.close().await;
}

#[tokio::test]
async fn shared_builder_remains_shared_across_connections() {
    const ALPN: &[u8] = b"shared-builder-regression-test";
    const RPC_ID: u16 = 1;

    let root = Arc::new(());
    let (invocations, mut invoked) = mpsc::unbounded_channel();
    let rpc = DpcRpc::builder((root.clone(), invocations))
        .hello_negotiation_timeout(Duration::MAX)
        .handler(RPC_ID, |state, _write, _read| async move {
            state.1.send(Arc::downgrade(&state.0)).unwrap();
            Ok(())
        })
        .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let first_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let second_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let first = first_endpoint
        .connect(server_addr.clone(), ALPN)
        .await
        .unwrap();
    let second = second_endpoint.connect(server_addr, ALPN).await.unwrap();
    for connection in [&first, &second] {
        let (mut send, _) = open_request(connection, RPC_ID).await;
        send.finish().unwrap();
    }
    let first_root = test_timeout(invoked.recv()).await.unwrap();
    let second_root = test_timeout(invoked.recv()).await.unwrap();
    assert!(std::sync::Weak::ptr_eq(&first_root, &second_root));
    assert!(std::sync::Weak::ptr_eq(&first_root, &Arc::downgrade(&root)));

    first_endpoint.close().await;
    second_endpoint.close().await;
    test_timeout(router.shutdown()).await.unwrap();
}

struct CloneObservedState(Arc<AtomicUsize>);

impl Clone for CloneObservedState {
    fn clone(&self) -> Self {
        self.0.fetch_add(1, Ordering::SeqCst);
        Self(self.0.clone())
    }
}

#[tokio::test]
async fn shared_state_is_cloned_only_after_successful_handler_lookup() {
    const ALPN: &[u8] = b"shared-builder-clone-timing-test";
    const KNOWN_ID: u16 = 1;
    const UNKNOWN_ID: u16 = 2;

    let clones = Arc::new(AtomicUsize::new(0));
    let rpc = DpcRpc::builder(CloneObservedState(clones.clone()))
        .handler(KNOWN_ID, |_state, _write, _read| async { Ok(()) })
        .build();
    let server_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let server_addr = server_endpoint.addr();
    let router = Router::builder(server_endpoint).accept(ALPN, rpc).spawn();
    let client_endpoint = Endpoint::bind(presets::Minimal).await.unwrap();
    let connection = client_endpoint.connect(server_addr, ALPN).await.unwrap();
    let (mut send, recv) = open_request(&connection, UNKNOWN_ID).await;
    send.finish().unwrap();
    drop(recv);
    tokio::time::timeout(TEST_TIMEOUT, send.stopped())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(clones.load(Ordering::SeqCst), 0);
    client_endpoint.close().await;
    tokio::time::timeout(TEST_TIMEOUT, router.shutdown())
        .await
        .unwrap()
        .unwrap();
}

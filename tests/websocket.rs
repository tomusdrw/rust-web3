#![cfg(all(not(target_arch = "wasm32"), any(feature = "ws-tokio", feature = "ws-async-std")))]

#[path = "support/logs.rs"]
mod logs;

use serde_json::{json, Value};
use soketto::handshake::{server::Response, Server};
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    time::timeout,
};
use tokio_util::compat::TokioAsyncReadCompatExt;
use web3::{
    api::SubscriptionId, futures::StreamExt, transports::WebSocket, BatchTransport, DuplexTransport, Error, Transport,
    Web3,
};

async fn handshake<T: AsyncRead + AsyncWrite + Unpin>(
    stream: T,
) -> soketto::connection::Builder<tokio_util::compat::Compat<T>> {
    let mut handshake = Server::new(stream.compat());
    let request = handshake.receive_request().await.unwrap();
    assert_eq!(request.path(), "/rpc?chain=dev");
    let accept = Response::Accept {
        key: request.key(),
        protocol: None,
    };
    handshake.send_response(&accept).await.unwrap();
    handshake.into_builder()
}

async fn server(stream: impl AsyncRead + AsyncWrite + Unpin) {
    let (mut sender, mut receiver) = handshake(stream).await.finish();
    let mut calls = Vec::new();
    for _ in 0..2 {
        let mut data = Vec::new();
        receiver.receive_data(&mut data).await.unwrap();
        calls.push(serde_json::from_slice::<Value>(&data).unwrap());
    }
    assert_ne!(calls[0]["id"], calls[1]["id"]);
    sender
        .send_text(
            r#"{"jsonrpc":"2.0","method":"eth_subscription","params":{"subscription":"heads","result":"new head"}}"#,
        )
        .await
        .unwrap();
    for call in calls.iter().rev() {
        let value = match call["method"].as_str().unwrap() {
            "eth_chainId" => "0x539",
            "eth_blockNumber" => "0x2a",
            other => panic!("unexpected method {other}"),
        };
        sender
            .send_text(&json!({"jsonrpc":"2.0","id":call["id"],"result":value}).to_string())
            .await
            .unwrap();
    }
    sender.flush().await.unwrap();
}

async fn client(endpoint: &str) {
    let ws = WebSocket::new(endpoint).await.unwrap();
    let mut notifications = ws.subscribe(SubscriptionId::from("heads".to_owned())).unwrap();
    let eth = Web3::new(ws).eth();
    let (chain, block, head) = tokio::join!(eth.chain_id(), eth.block_number(), notifications.next());
    assert_eq!(chain.unwrap().as_u64(), 1337);
    assert_eq!(block.unwrap().as_u64(), 42);
    assert_eq!(head, Some(json!("new head")));
}

#[tokio::test]
async fn subscriptions_and_concurrent_requests_share_a_connection() {
    logs::start();
    timeout(Duration::from_secs(10), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "ws://example_user:example_pass@{}/rpc?chain=dev",
            listener.local_addr().unwrap()
        );
        tokio::join!(
            async { server(listener.accept().await.unwrap().0).await },
            client(&endpoint)
        );
    })
    .await
    .unwrap();
    logs::assert_omitted(&[
        "example_user",
        "example_pass",
        "/rpc",
        "chain=dev",
        "eth_chainId",
        "new head",
        "0x539",
    ]);
}

#[tokio::test]
async fn concurrent_batches_restore_order_and_preserve_rpc_errors() {
    timeout(Duration::from_secs(10), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/rpc?chain=dev", listener.local_addr().unwrap());
        let peer = async {
            let (mut sender, mut receiver) = handshake(listener.accept().await.unwrap().0).await.finish();
            let mut messages = Vec::new();
            for _ in 0..3 {
                let mut data = Vec::new();
                receiver.receive_data(&mut data).await.unwrap();
                messages.push(serde_json::from_slice::<Value>(&data).unwrap());
            }
            for message in messages.into_iter().rev() {
                let reply = |call: &Value| {
                    if call["method"] == "unknown" {
                        json!({"jsonrpc":"2.0","id":call["id"],"error":{"code":-32601,"message":"unknown method"}})
                    } else {
                        json!({"jsonrpc":"2.0","id":call["id"],"result":call["method"]})
                    }
                };
                let response = match message.as_array() {
                    Some(calls) => Value::Array(calls.iter().rev().map(reply).collect()),
                    None => reply(&message),
                };
                sender.send_text(&response.to_string()).await.unwrap();
            }
            sender.flush().await.unwrap();
        };
        let client = async {
            let ws = WebSocket::new(&endpoint).await.unwrap();
            let a = ws.prepare("a", vec![]);
            let b = ws.prepare("b", vec![]);
            let first = ws.send_batch([a, ws.prepare("unknown", vec![])]);
            let single = ws.execute("single", vec![]);
            let second = ws.send_batch([b, ws.prepare("c", vec![])]);
            let (first, single, second) = tokio::join!(first, single, second);
            let first = first.unwrap();
            assert!(matches!(first.as_slice(), [Ok(a), Err(Error::Rpc(err))]
                if a == "a" && err.code.code() == -32601 && err.message == "unknown method"));
            assert_eq!(single.unwrap(), json!("single"));
            assert_eq!(
                second.unwrap().into_iter().collect::<Result<Vec<_>, _>>().unwrap(),
                vec![json!("b"), json!("c")]
            );
        };
        tokio::join!(peer, client);
    })
    .await
    .unwrap();
}

#[cfg(any(feature = "ws-tls-tokio", feature = "ws-tls-async-std", feature = "ws-rustls-tokio"))]
#[path = "support/tls.rs"]
mod tls;

#[cfg(any(feature = "ws-tls-tokio", feature = "ws-tls-async-std", feature = "ws-rustls-tokio"))]
#[tokio::test]
async fn wss_rejects_an_untrusted_peer() {
    timeout(Duration::from_secs(10), async {
        let (_, acceptor) = tls::identity();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("wss://{}/", listener.local_addr().unwrap());
        let (handshake, connection) = tokio::join!(
            async { acceptor.accept(listener.accept().await.unwrap().0).await },
            WebSocket::new(&endpoint),
        );
        assert!(handshake.is_err());
        assert!(connection.is_err());
    })
    .await
    .unwrap();
}

// OpenSSL reads trust roots from the environment. Scope them to a child process,
// so concurrent tests and the machine's trust store keep their normal settings.
#[cfg(all(target_os = "linux", any(feature = "ws-tls-tokio", feature = "ws-tls-async-std")))]
#[tokio::test]
async fn wss_with_private_trust_root() {
    const CHILD_PORT: &str = "WEB3_TEST_WSS_CHILD_PORT";
    if let Ok(port) = std::env::var(CHILD_PORT) {
        let port: u16 = port.parse().unwrap();
        timeout(
            Duration::from_secs(10),
            client(&format!("wss://127.0.0.1:{port}/rpc?chain=dev")),
        )
        .await
        .unwrap();
        return;
    }
    timeout(Duration::from_secs(15), async {
        let (cert, acceptor) = tls::identity();
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, cert.pem()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "wss_with_private_trust_root"])
            .env("SSL_CERT_FILE", ca)
            .env(CHILD_PORT, listener.local_addr().unwrap().port().to_string())
            .kill_on_drop(true);
        let (status, ()) = tokio::join!(child.status(), async {
            let stream = acceptor.accept(listener.accept().await.unwrap().0).await.unwrap();
            server(stream).await;
        });
        assert!(status.unwrap().success());
    })
    .await
    .unwrap();
}

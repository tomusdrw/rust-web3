#![cfg(all(unix, feature = "ipc-tokio"))]

#[path = "support/logs.rs"]
mod logs;

use serde_json::{json, Value};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixListener,
    sync::oneshot,
    time::timeout,
};
use web3::{api::SubscriptionId, futures::StreamExt, transports::Ipc, BatchTransport, DuplexTransport, Transport};

#[tokio::test]
async fn ipc_handles_fragmented_and_concatenated_messages() {
    timeout(Duration::from_secs(10), async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (ack, seen_notification) = oneshot::channel();
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut input = Vec::new();
            let calls = loop {
                assert_ne!(socket.read_buf(&mut input).await.unwrap(), 0);
                match serde_json::from_slice::<Vec<Value>>(&input) {
                    Ok(calls) => break calls,
                    Err(err) if err.is_eof() => continue,
                    Err(err) => panic!("invalid batch request: {err}"),
                }
            };
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0]["method"], "net_version");
            assert_eq!(calls[1]["method"], "eth_chainId");
            let reply = json!([
                {"jsonrpc":"2.0","id":calls[1]["id"],"result":"0x539"},
                {"jsonrpc":"2.0","id":calls[0]["id"],"result":"1337"}
            ])
            .to_string();
            let notification =
                r#"{"jsonrpc":"2.0","method":"eth_subscription","params":{"subscription":"heads","result":42}}"#;
            let split = reply.len() / 2;
            socket
                .write_all(format!("{notification}{}", &reply[..split]).as_bytes())
                .await
                .unwrap();
            // The acknowledgment ensures the client processes an incomplete JSON value.
            seen_notification.await.unwrap();
            socket.write_all(reply[split..].as_bytes()).await.unwrap();
        };
        let client = async {
            let ipc = Ipc::new(path).await.unwrap();
            let mut events = ipc.subscribe(SubscriptionId::from("heads".to_owned())).unwrap();
            let batch = ipc.send_batch([ipc.prepare("net_version", vec![]), ipc.prepare("eth_chainId", vec![])]);
            assert_eq!(events.next().await, Some(json!(42)));
            ack.send(()).unwrap();
            let results = batch
                .await
                .unwrap()
                .into_iter()
                .collect::<web3::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(results, [json!("1337"), json!("0x539")]);
        };
        tokio::join!(server, client);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cancelled_request_keeps_undelivered_response_out_of_logs() {
    logs::start();
    timeout(Duration::from_secs(10), async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let ipc = Ipc::new(path).await.unwrap();
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut events = ipc.subscribe(SubscriptionId::from("heads".to_owned())).unwrap();
        let (id, call) = ipc.prepare("example_method", vec![]);
        drop(ipc.send(id, call));
        let mut buf = [0; 1024];
        assert_ne!(socket.read(&mut buf).await.unwrap(), 0);
        let reply = json!({"jsonrpc":"2.0","id":id,"result":"example_undelivered"});
        let notification =
            r#"{"jsonrpc":"2.0","method":"eth_subscription","params":{"subscription":"heads","result":42}}"#;
        socket
            .write_all(format!("{reply}{notification}").as_bytes())
            .await
            .unwrap();
        // Delivery of the following notification means the cancelled reply was processed.
        assert_eq!(events.next().await, Some(json!(42)));
        logs::assert_omitted(&["example_undelivered"]);
    })
    .await
    .unwrap();
}

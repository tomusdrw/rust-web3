#![cfg(all(feature = "http", not(target_arch = "wasm32")))]

#[path = "support/logs.rs"]
mod logs;

use http_body_util::{BodyExt, Full};
use hyper::{
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
    Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::{convert::Infallible, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
};
use web3::{
    error::TransportError,
    futures::FutureExt,
    transports::{Batch, Http},
    BatchTransport, Error, Transport, Web3,
};

async fn serve<S, F>(stream: S, reply: F)
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Fn(Value) -> (StatusCode, String),
{
    let handler = |request: Request<Incoming>| async {
        assert_eq!(request.method(), hyper::Method::POST);
        assert_eq!(request.uri().path(), "/rpc");
        let body = request.into_body().collect().await.unwrap().to_bytes();
        let (status, response) = reply(serde_json::from_slice(&body).unwrap());
        Ok::<_, Infallible>(
            Response::builder()
                .status(status)
                .body(Full::new(Bytes::from(response)))
                .unwrap(),
        )
    };
    http1::Builder::new()
        .keep_alive(false)
        .serve_connection(TokioIo::new(stream), service_fn(handler))
        .await
        .unwrap();
}

async fn peer<F>(reply: F) -> (Http, tokio::task::JoinHandle<()>)
where
    F: Fn(Value) -> (StatusCode, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/rpc", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { serve(listener.accept().await.unwrap().0, reply).await });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    (Http::with_client(client, url.parse().unwrap()), server)
}

#[tokio::test]
async fn batch_restores_request_order_and_preserves_item_errors() {
    let (http, server) = peer(|calls| {
        assert_eq!(calls[0]["method"], "eth_chainId");
        assert_eq!(calls[1]["method"], "net_version");
        assert_ne!(calls[0]["id"], calls[1]["id"]);
        (
            StatusCode::OK,
            json!([
                {"jsonrpc":"2.0","id":calls[1]["id"],"error":{"code":-32000,"message":"offline","data":42}},
                {"jsonrpc":"2.0","id":calls[0]["id"],"result":"0x539"}
            ])
            .to_string(),
        )
    })
    .await;
    let requests = [
        http.prepare("eth_chainId", vec![]),
        http.clone().prepare("net_version", vec![]),
    ];
    let results = http.send_batch(requests).await.unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].as_ref().unwrap(), &json!("0x539"));
    assert!(matches!(&results[1], Err(Error::Rpc(err)) if err.code.code() == -32000 && err.data == Some(json!(42))));
    server.await.unwrap();
}

#[tokio::test]
async fn dropping_unpolled_submission_only_cancels_its_calls() {
    let (http, server) = peer(|calls| {
        assert_eq!(calls.as_array().unwrap().len(), 1);
        assert_eq!(calls[0]["method"], "net_version");
        (
            StatusCode::OK,
            json!([{"id":calls[0]["id"],"jsonrpc":"2.0","result":"1"}]).to_string(),
        )
    })
    .await;
    let batch = Batch::new(http);
    let first = batch.execute("eth_chainId", vec![]);
    let second = batch.execute("eth_blockNumber", vec![]);
    let cancelled = batch.submit_batch();

    let other = batch.clone();
    let surviving_call = other.execute("net_version", vec![]);
    let surviving_submission = other.submit_batch();
    let mut queued = batch.execute("eth_gasPrice", vec![]);

    drop(cancelled);
    assert!(matches!(first.now_or_never(), Some(Err(Error::Internal))));
    assert!(matches!(second.now_or_never(), Some(Err(Error::Internal))));
    assert!(surviving_submission.await.unwrap()[0].is_ok());
    assert_eq!(surviving_call.now_or_never().unwrap().unwrap(), json!("1"));
    assert!((&mut queued).now_or_never().is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn dropping_pending_submission_resolves_waiting_call() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let batch = Batch::new(Http::with_client(client, url.parse().unwrap()));
    let mut call = batch.execute("eth_chainId", vec![]);
    let mut submission = Box::pin(batch.submit_batch());

    // The listener stays open without sending a response.
    assert!(submission.as_mut().now_or_never().is_none());
    assert!((&mut call).now_or_never().is_none());
    drop(submission);
    assert!(matches!(call.now_or_never(), Some(Err(Error::Internal))));
}

#[tokio::test]
async fn status_errors_are_distinct_from_rpc_errors() {
    let (http, server) = peer(|_| (StatusCode::SERVICE_UNAVAILABLE, "try later".into())).await;
    assert!(matches!(
        Web3::new(http).eth().chain_id().await,
        Err(Error::Transport(TransportError::Code(503)))
    ));
    server.await.unwrap();
}

#[cfg(any(feature = "http-tls", feature = "http-native-tls", feature = "http-rustls-tls"))]
#[path = "support/tls.rs"]
mod tls;

#[cfg(any(feature = "http-tls", feature = "http-native-tls", feature = "http-rustls-tls"))]
#[tokio::test]
async fn https_only_accepts_trusted_peer_and_decodes_full_width_quantity() {
    let (cert, acceptor) = tls::identity();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url: reqwest::Url = format!("https://{}/rpc", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let server = tokio::spawn(async move {
        assert!(acceptor.accept(listener.accept().await.unwrap().0).await.is_err());
        let stream = acceptor.accept(listener.accept().await.unwrap().0).await.unwrap();
        serve(stream, |call| {
            assert_eq!(call["method"], "eth_getBalance");
            assert_eq!(
                call["params"],
                json!(["0x0000000000000000000000000000000000000000", "latest"])
            );
            (
                StatusCode::OK,
                json!({"jsonrpc":"2.0", "id":call["id"], "result":format!("0x{}", "f".repeat(64))}).to_string(),
            )
        })
        .await;
    });
    let builder = || reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5));
    let untrusted = Http::with_client(builder().build().unwrap(), url.clone());
    assert!(matches!(
        Web3::new(untrusted).eth().chain_id().await,
        Err(Error::Transport(_))
    ));
    let client = builder()
        .tls_certs_only([reqwest::Certificate::from_der(cert.der()).unwrap()])
        .build()
        .unwrap();
    let balance = Web3::new(Http::with_client(client, url))
        .eth()
        .balance(Default::default(), None)
        .await
        .unwrap();
    assert_eq!(balance, web3::types::U256::MAX);
    server.await.unwrap();
}

#[tokio::test]
async fn incomplete_batch_is_reported_to_caller() {
    let (http, server) = peer(|calls| {
        (
            StatusCode::OK,
            json!([{"id":calls[0]["id"],"jsonrpc":"2.0","result":"0x1"}]).to_string(),
        )
    })
    .await;
    let requests = [http.prepare("eth_chainId", vec![]), http.prepare("net_version", vec![])];
    assert!(matches!(
        http.send_batch(requests).await,
        Err(Error::InvalidResponse(_))
    ));
    server.await.unwrap();
}

#[cfg(feature = "arbitrary_precision")]
#[tokio::test]
async fn raw_json_numbers_round_trip_without_float_conversion() {
    const VALUE: &str = "340282366920938463463374607431768211457";
    let (http, server) = peer(|call| {
        (
            StatusCode::OK,
            format!(r#"{{"jsonrpc":"2.0","id":{},"result":{VALUE}}}"#, call["id"]),
        )
    })
    .await;
    let value = http.execute("example_quantity", vec![]).await.unwrap();
    assert!(value.is_number());
    assert_eq!(value.to_string(), VALUE);
    server.await.unwrap();
}

#[tokio::test]
async fn ens_lookup_normalizes_case_and_round_trips_contract_abi() {
    use web3::{api::Namespace, contract::ens::Ens, types::Address};
    let (http, server) = peer(|call| {
        assert_eq!(call["method"], "eth_call");
        assert_eq!(
            call["params"],
            json!([{
            "to":"0x00000000000c2e074ec69a0dfb2997ba6c7d2e1e",
            // owner(bytes32) followed by the independent namehash of alice.eth.
            "data":"0x02571be3787192fc5378cc32aa956ddfdedbf26b24e8d78e40109add0eea2c1a012c3dec"
        }, "latest"])
        );
        let word = format!("0x{}{}", "00".repeat(12), "ab".repeat(20));
        (
            StatusCode::OK,
            json!({"jsonrpc":"2.0","id":call["id"],"result":word}).to_string(),
        )
    })
    .await;
    let ens = Ens::new(http);
    assert_eq!(ens.owner("Alice.ETH").await.unwrap(), Address::repeat_byte(0xab));
    server.await.unwrap();
}

#[tokio::test]
async fn request_and_response_contents_stay_out_of_logs() {
    logs::start();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://example_user:example_pass@{}/rpc?key=example_query",
        listener.local_addr().unwrap()
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let http = Http::with_client(client, endpoint.parse().unwrap());
    let server = tokio::spawn(async move {
        serve(listener.accept().await.unwrap().0, |call| {
            assert_eq!(call["params"], json!(["example_param"]));
            (
                StatusCode::OK,
                json!({"jsonrpc":"2.0","id":call["id"],"result":"example_result"}).to_string(),
            )
        })
        .await;
    });
    assert_eq!(
        http.execute("example_method", vec![json!("example_param")])
            .await
            .unwrap(),
        json!("example_result")
    );
    server.await.unwrap();
    logs::assert_omitted(&[
        "example_user",
        "example_pass",
        "example_query",
        "example_param",
        "example_result",
    ]);
}

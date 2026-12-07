#![cfg(all(
    not(target_arch = "wasm32"),
    feature = "http",
    feature = "ws-tokio",
    feature = "signing"
))]

use std::{net::SocketAddr, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time::timeout,
};
use web3::{
    contract::{Contract, Options},
    signing::{Key, SecretKey},
    transports::{Http, WebSocket},
    types::{TransactionRequest, U256},
    Web3,
};

#[tokio::test]
#[ignore = "requires anvil on PATH; CI explicitly runs this test"]
async fn deploy_sign_mine_and_read_back_over_websocket() {
    timeout(Duration::from_secs(30), async {
        let mut node = Command::new("anvil")
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--chain-id",
                "31337",
                "--color",
                "never",
            ])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut output = BufReader::new(node.stdout.take().unwrap()).lines();
        let addr: SocketAddr = loop {
            let line = output
                .next_line()
                .await
                .unwrap()
                .expect("anvil exited before listening");
            if let Some(endpoint) = line.strip_prefix("Listening on ") {
                break endpoint.parse().unwrap();
            }
        };
        let http = Web3::new(Http::new(&format!("http://{addr}")).unwrap());
        let ws = Web3::new(WebSocket::new(&format!("ws://{addr}")).await.unwrap());
        assert_eq!(http.eth().chain_id().await.unwrap(), U256::from(31337));

        let funder = http.eth().accounts().await.unwrap()[0];
        let key = SecretKey::from_secret_bytes([0x11; 32]).unwrap();
        let sender = (&key).address();
        http.eth()
            .send_transaction(TransactionRequest {
                from: funder,
                to: Some(sender),
                value: Some(10u64.pow(18).into()),
                ..Default::default()
            })
            .await
            .unwrap();

        let abi = include_bytes!("../examples/res/SimpleStorage.abi");
        let contract = Contract::deploy(http.eth(), abi)
            .unwrap()
            .confirmations(0)
            .options(Options::with(|options| options.gas = Some(500_000.into())))
            .execute(include_str!("../examples/res/SimpleStorage.bin"), (), funder)
            .await
            .unwrap();
        let reader = Contract::from_json(ws.eth(), contract.address(), abi).unwrap();
        let read = || reader.query::<U256, _, _, _>("get", (), None, Options::default(), None);
        assert_eq!(read().await.unwrap(), U256::zero());

        let value = U256::from(1) << 200;
        let hash = contract
            .signed_call(
                "set",
                (value,),
                Options::with(|options| {
                    options.gas = Some(100_000.into());
                    options.transaction_type = Some(2.into());
                    options.max_fee_per_gas = Some(10_000_000_000u64.into());
                    options.max_priority_fee_per_gas = Some(1_000_000_000u64.into());
                }),
                &key,
            )
            .await
            .unwrap();
        let receipt = loop {
            if let Some(receipt) = ws.eth().transaction_receipt(hash).await.unwrap() {
                break receipt;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(receipt.status, Some(1.into()));
        assert_eq!(receipt.from, sender);
        assert_eq!(receipt.to, Some(contract.address()));
        assert_eq!(receipt.transaction_type, Some(2.into()));
        assert_eq!(read().await.unwrap(), value);
        node.kill().await.unwrap();
    })
    .await
    .expect("execution client test timed out");
}

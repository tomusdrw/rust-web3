#![cfg(all(target_arch = "wasm32", feature = "eip-1193"))]

use wasm_bindgen::prelude::*;
use wasm_bindgen_test::wasm_bindgen_test;
use web3::{
    futures::{FutureExt, StreamExt},
    transports::eip_1193::{Eip1193, Provider},
    types::U256,
    Error, Web3,
};

#[wasm_bindgen(module = "/tests/fixtures/provider.js")]
extern "C" {
    fn provider() -> Provider;
    #[wasm_bindgen(js_name = changeChain)]
    fn change_chain(provider: &Provider);
    #[wasm_bindgen(js_name = listenerCount)]
    fn listener_count(provider: &Provider) -> u32;
}

#[wasm_bindgen_test]
async fn provider_requests_and_rejections_cross_the_js_boundary() {
    let eth = Web3::new(Eip1193::new(provider())).eth();
    assert_eq!(
        eth.balance(Default::default(), None).await.unwrap(),
        U256::from(u64::MAX) + 2
    );
    let error = eth.chain_id().await.unwrap_err();
    assert!(matches!(error, Error::Rpc(err) if err.code.code() == 4001 &&
        err.message == "user rejected" && err.data == Some(serde_json::json!({"method":"eth_chainId"}))));
}

#[wasm_bindgen_test]
fn provider_clones_share_listeners_until_the_last_drop() {
    let provider = provider();
    let transport = Eip1193::new(provider.clone());
    let last = transport.clone();
    let mut chains = transport.chain_changed_stream();
    assert_eq!(listener_count(&provider), 2);
    drop(transport);
    change_chain(&provider);
    assert_eq!(chains.next().now_or_never(), Some(Some(1337.into())));
    drop(last);
    assert_eq!(listener_count(&provider), 0);
    assert_eq!(chains.next().now_or_never(), Some(None));
}

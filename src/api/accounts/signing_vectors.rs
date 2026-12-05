use crate::{
    signing::{Key, SecretKey},
    transports::test::TestTransport,
    types::{AccessListItem, Address, Bytes, TransactionParameters, H256},
    Web3,
};
use serde::Deserialize;

// Independent byte-for-byte reference values from eth-account 0.14.0's Account.sign_transaction.
// The three envelopes use the same test key, chain ID, recipient, nonce, value and data.
#[derive(Deserialize)]
struct Vector {
    kind: u64,
    raw: String,
    hash: String,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn signed_transaction_envelopes_match_eth_account() {
    let key = SecretKey::from_secret_bytes([0x11; 32]).unwrap();
    let transport = TestTransport::default();
    let accounts = Web3::new(&transport).accounts();
    let to = Address::repeat_byte(0x22);
    for vector in
        serde_json::from_str::<Vec<Vector>>(include_str!("../../../tests/fixtures/transactions.json")).unwrap()
    {
        let tx = TransactionParameters {
            to: Some(to),
            nonce: Some(7.into()),
            gas: 50_000.into(),
            value: 123.into(),
            data: Bytes(vec![0, 0xff]),
            chain_id: Some(1337),
            transaction_type: (vector.kind != 0).then(|| vector.kind.into()),
            access_list: (vector.kind != 0).then(|| {
                vec![AccessListItem {
                    address: to,
                    storage_keys: vec![H256::repeat_byte(0x33)],
                }]
            }),
            gas_price: (vector.kind != 2).then(|| 10.into()),
            max_fee_per_gas: (vector.kind == 2).then(|| 100.into()),
            max_priority_fee_per_gas: (vector.kind == 2).then(|| 3.into()),
        };
        let signed = crate::block_on(accounts.sign_transaction(tx, &key)).unwrap();
        assert_eq!(
            hex::encode(signed.raw_transaction.0),
            vector.raw,
            "type {}",
            vector.kind
        );
        assert_eq!(hex::encode(signed.transaction_hash), vector.hash);
    }
    transport.assert_no_more_requests();
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn personal_message_uses_byte_length_and_recovers_signer() {
    let key = SecretKey::from_secret_bytes([0x11; 32]).unwrap();
    let accounts = Web3::new(TestTransport::default()).accounts();
    let signed = accounts.sign("é\0", &key);
    assert_eq!(hex::encode(&signed.signature.0), "91a1e27ba44c5a140b5676554451128d71efaa72eea93d54c0ce3909dac2a5ce19fb1282e75b0b6adaaf49e407164c73ee6b1a8b57ba40841b5724869c3b21421c");
    assert_eq!(accounts.recover(&signed).unwrap(), (&key).address());
    assert!(crate::signing::recover(&[0; 31], &[0; 64], 0).is_err());
    assert!(crate::signing::recover(&[0; 32], &[0; 64], 4).is_err());
}

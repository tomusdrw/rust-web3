use super::Ens;
use crate::{api::Namespace, contract::Error, transports::test::TestTransport, types::Address};
use futures::executor::block_on;
use serde_json::json;

const REGISTRY: &str = "0x00000000000c2e074ec69a0dfb2997ba6c7d2e1e";
// https://github.com/wevm/viem/blob/419c43c4b6a892894698ec8bdd8d642422515f20/src/utils/ens/namehash.test.ts
const UNICODE_NAME: &str = "awkw𝝣b.eth";
const UNICODE_NODE: &str = "4e372358e2e47fdbba39e5ca56d412e6dc4216a260a733b1b5d8df0001d28202";

#[test]
fn resolver_receives_normalized_node() {
    let mut transport = TestTransport::default();
    let ens = Ens::new(transport.clone());
    let resolver = Address::repeat_byte(0x11);
    let response = format!("0x{}{}", "00".repeat(12), "11".repeat(20));
    transport.add_response(json!(response));
    transport.add_response(json!(format!("0x{:064x}", 1)));
    transport.add_response(json!(response));

    assert_eq!(block_on(ens.eth_address(UNICODE_NAME)).unwrap(), resolver);
    for (to, data) in [
        (json!(REGISTRY), format!("0x0178b8bf{UNICODE_NODE}")),
        (json!(resolver), format!("0x01ffc9a73b3b57de{}", "00".repeat(28))),
        (json!(resolver), format!("0x3b3b57de{UNICODE_NODE}")),
    ] {
        transport.assert_request(
            "eth_call",
            &[json!({"to": to, "data": data}).to_string(), json!("latest").to_string()],
        );
    }
    transport.assert_no_more_requests();
}

#[test]
fn invalid_inputs_fail_before_rpc() {
    let transport = TestTransport::default();
    let ens = Ens::new(transport.clone());
    let addr = Address::zero();
    // Null labels and disallowed stops from the ENSIP-15 validation corpus.
    for name in [
        ".eth",
        "eth.",
        "a..eth",
        "a。eth",
        "xn--bcher-kva.eth",
        "nı\u{307}ck.eth",
    ] {
        assert!(
            matches!(block_on(ens.owner(name)), Err(Error::Abi(ethabi::Error::InvalidData))),
            "{name}"
        );
    }
    for label in ["", "a.b"] {
        assert!(matches!(
            block_on(ens.set_subdomain_owner(addr, "eth", label, addr)),
            Err(Error::Abi(ethabi::Error::InvalidData))
        ));
        assert!(matches!(
            block_on(ens.set_subdomain_record(addr, "eth", label, addr, addr, 0)),
            Err(Error::Abi(ethabi::Error::InvalidData))
        ));
    }
    assert!(matches!(
        block_on(ens.set_canonical_name(addr, "addr.reverse", "a..eth".into())),
        Err(Error::Abi(ethabi::Error::InvalidData))
    ));
    transport.assert_no_more_requests();
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn normalized_namehash_vectors() {
    use super::normalized_namehash;
    use crate::signing::namehash;

    assert_eq!(hex::encode(normalized_namehash(UNICODE_NAME).unwrap()), UNICODE_NODE);
    assert_eq!(normalized_namehash("").unwrap(), [0; 32]);
    // ENSIP-15 corpus (IDNATestV2) and the ENS docs' emoji normalization example:
    // https://github.com/adraffy/ens-normalize.js/blob/v1.11.1/validate/tests.json
    // https://docs.ens.domains/resolution/names/
    for (input, normalized) in [
        ("Öbb.at", "öbb.at"),
        ("O\u{308}bb.at", "öbb.at"),
        ("RaFFY🚴‍♂️.eTh", "raffy🚴‍♂.eth"),
    ] {
        assert_eq!(normalized_namehash(input).unwrap(), namehash(normalized));
    }
}

#[test]
fn subdomain_owner_hashes_a_single_normalized_utf8_label() {
    let mut transport = TestTransport::default();
    let ens = Ens::new(transport.clone());
    let addr = Address::zero();
    transport.add_response(json!(format!("0x{}", "00".repeat(32))));

    block_on(ens.set_subdomain_owner(addr, UNICODE_NAME, "O\u{308}", addr)).unwrap();
    let label = hex::encode(crate::signing::keccak256("ö".as_bytes()));
    let data = format!("0x06ab5923{UNICODE_NODE}{label}{}", "00".repeat(32));
    transport.assert_request(
        "eth_sendTransaction",
        &[json!({"from": addr, "to": REGISTRY, "data": data}).to_string()],
    );
    transport.assert_no_more_requests();
}

#[test]
fn reverse_record_stores_normalized_name() {
    let mut transport = TestTransport::default();
    let ens = Ens::new(transport.clone());
    let addr = Address::zero();
    transport.add_response(json!(format!("0x{}", "00".repeat(32))));
    transport.add_response(json!(format!("0x{}", "00".repeat(32))));

    block_on(ens.set_canonical_name(addr, UNICODE_NAME, "O\u{308}bb.AT".into())).unwrap();
    transport.assert_request(
        "eth_call",
        &[
            json!({"to": REGISTRY, "data": format!("0x0178b8bf{UNICODE_NODE}")}).to_string(),
            json!("latest").to_string(),
        ],
    );
    let args = ethabi::encode(&[
        ethabi::Token::FixedBytes(hex::decode(UNICODE_NODE).unwrap()),
        ethabi::Token::String("öbb.at".into()),
    ]);
    let data = format!("0x77372213{}", hex::encode(args));
    transport.assert_request(
        "eth_sendTransaction",
        &[json!({"from": addr, "to": addr, "data": data}).to_string()],
    );
    transport.assert_no_more_requests();
}

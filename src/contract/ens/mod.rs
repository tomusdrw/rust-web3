//! Ethereum Name Service Interface
//!
//! This interface provides most functions implemented in ENS.
//! With it you can resolve ethereum addresses to domain names, domain name to blockchain addresses and more!
//!
//! # Example
//! ```no_run
//! ##[tokio::main]
//! async fn main() -> web3::Result<()> {
//!     use crate::web3::api::Namespace;
//!
//!     let transport = web3::transports::Http::new("http://localhost:8545")?;
//!     
//!     let ens = web3::contract::ens::Ens::new(transport);
//!
//!     let address = ens.eth_address("vitalik.eth").await.unwrap();
//!
//!     println!("Address: {:?}", address);
//!
//!     Ok(())
//! }
//! ```

mod eth_ens;
pub mod public_resolver;
pub mod registry;
pub mod reverse_resolver;

pub use eth_ens::Ens;

use crate::{contract, signing};

fn normalize_name(name: &str) -> contract::Result<String> {
    ens_normalize::normalize(name).map_err(|_| contract::Error::Abi(ethabi::Error::InvalidData))
}

/// Normalize an ENS name using [ENSIP-15](https://docs.ens.domains/ensip/15/) and hash its UTF-8 labels.
/// The empty name identifies the root node. Invalid names return an ABI invalid-data error.
pub fn normalized_namehash(name: &str) -> contract::Result<signing::NameHash> {
    Ok(signing::namehash(&normalize_name(name)?))
}

fn labelhash(label: &str) -> contract::Result<[u8; 32]> {
    if label.is_empty() || label.contains('.') {
        return Err(contract::Error::Abi(ethabi::Error::InvalidData));
    }
    Ok(signing::keccak256(normalize_name(label)?.as_bytes()))
}

#[cfg(test)]
mod tests;

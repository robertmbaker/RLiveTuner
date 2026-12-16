pub mod broadcastdef;
pub mod defs;
pub mod dtype;
pub mod dynamic_push;
pub mod dynamic_push_v2;
pub mod error;
pub mod gauges;
pub mod isotp;
pub mod logcfg;
pub mod loggerdef;
pub mod mapops;
pub mod maps;
pub mod marker;
pub mod params;
pub mod patch_catalog;
pub mod security;
pub mod snapshot;
pub mod ssm;
pub mod translator;
pub mod tunestore;

pub use error::{Error, Result};

/// Verify locally provided resources against the published SHA-256 pin.
pub fn matches_sha256(bytes: &[u8], expected: &str) -> bool {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    expected.len() == 64
        && digest
            .iter()
            .zip(expected.as_bytes().chunks_exact(2))
            .all(|(&byte, pair)| {
                const HEX: &[u8] = b"0123456789abcdef";
                pair == [HEX[(byte >> 4) as usize], HEX[(byte & 15) as usize]]
            })
}

#[test]
fn sha256_pin_requires_the_entire_digest() {
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert!(matches_sha256(b"abc", ABC));
    assert!(!matches_sha256(b"abd", ABC));
    assert!(!matches_sha256(b"abc", &ABC[..62]));
}

pub mod assist;
pub mod defs;
pub mod dtype;
pub mod dynamic_push;
pub mod dynamic_push_v2;
pub mod error;
pub mod flash_method;
pub mod fsutil;
pub mod gauges;
pub mod isotp;
pub mod logcfg;
pub mod loggerdef;
pub mod mapops;
pub mod maps;
pub mod marker;
pub mod merpmod_features;
pub mod params;
pub mod patch_catalog;
pub mod patching;
pub mod push_catalogs;
pub mod rom_hooks;
pub mod rom_identity;
pub mod security;
pub mod snapshot;
pub mod ssm;
pub mod translator;
pub mod tunestore;

pub use error::{Error, Result};

/// Lowercase hex, the form used for every stored and displayed digest.
pub fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex_lower(&Sha256::digest(bytes))
}

/// SHA-256 and length of everything left in `reader`, without buffering it.
pub fn sha256_reader(mut reader: impl std::io::Read) -> std::io::Result<(String, u64)> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut size = 0;
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok((hex_lower(&hash.finalize()), size));
        }
        hash.update(&buf[..n]);
        size += n as u64;
    }
}

/// Verify locally provided resources against the published SHA-256 pin.
pub fn matches_sha256(bytes: &[u8], expected: &str) -> bool {
    sha256_hex(bytes) == expected
}

#[test]
fn sha256_pin_requires_the_entire_digest() {
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert!(matches_sha256(b"abc", ABC));
    assert!(!matches_sha256(b"abd", ABC));
    assert!(!matches_sha256(b"abc", &ABC[..62]));
    assert_eq!(sha256_reader(&b"abc"[..]).unwrap(), (ABC.into(), 3));
}

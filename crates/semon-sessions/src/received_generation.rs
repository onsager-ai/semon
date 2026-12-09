//! Generation and prefix hash shared by received transcript writers and readers.

use sha2::{Digest, Sha256};

/// How many bytes of a file its head hash covers.
pub const HEAD_BYTES: usize = 4096;

pub fn is_generation(text: &str) -> bool {
    text.len() == 32
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    crate::sealed::hex(&Sha256::digest(bytes))
}

/// The head hash of a file whose first bytes are `prefix` (only the first
/// [`HEAD_BYTES`] count).
pub fn head_sha256(prefix: &[u8]) -> String {
    sha256_hex(&prefix[..prefix.len().min(HEAD_BYTES)])
}

//! Content addresses used by persistent session resources.
use sha2::{Digest, Sha256};
/// Whether a name is a blob's: a SHA-256 in hex.
pub fn is_blob_id(id: &str) -> bool {
  id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A blob's id for its bytes.
pub fn blob_id(bytes: &[u8]) -> String {
  hex::encode(Sha256::digest(bytes))
}

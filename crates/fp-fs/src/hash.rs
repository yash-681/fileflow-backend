//! BLAKE3 content hashing for duplicate detection. Callers never pass cloud
//! placeholders or symlinks: reading those would download or follow them.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Bytes read for the quick first-pass hash.
pub const PARTIAL: u64 = 64 * 1024;

/// Hex BLAKE3 of the first `limit` bytes (or the whole file), calling
/// `on_bytes` with each chunk's length and stopping early if `cancelled`.
pub fn hash_file(
    path: &Path,
    limit: Option<u64>,
    cancelled: &dyn Fn() -> bool,
    on_bytes: &mut dyn FnMut(u64),
) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut left = limit.unwrap_or(u64::MAX);
    while left > 0 {
        if cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let want = buf.len().min(left.min(usize::MAX as u64) as usize);
        let n = f.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        on_bytes(n as u64);
        left -= n as u64;
    }
    Ok(h.finalize().to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_and_full_hashes() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        let mut body = vec![1u8; 100_000];
        std::fs::write(&a, &body).unwrap();
        body[99_999] = 2; // differs after the first 64 KB
        std::fs::write(&b, &body).unwrap();
        let none = &|| false;
        let mut n = 0;
        let pa = hash_file(&a, Some(PARTIAL), none, &mut |b| n += b).unwrap();
        assert_eq!(n, PARTIAL);
        assert_eq!(pa, hash_file(&b, Some(PARTIAL), none, &mut |_| {}).unwrap());
        assert_ne!(
            hash_file(&a, None, none, &mut |_| {}).unwrap(),
            hash_file(&b, None, none, &mut |_| {}).unwrap()
        );
        assert_eq!(
            hash_file(&a, None, none, &mut |_| {}).unwrap(),
            blake3::hash(&std::fs::read(&a).unwrap())
                .to_hex()
                .to_string()
        );
        assert!(hash_file(&a, None, &|| true, &mut |_| {}).is_err());
    }
}

//! Opaque, prefixed IDs. The UI must treat them as opaque strings; the prefix
//! only makes logs and fixtures readable.

pub const SCAN: &str = "scan";
pub const FILE: &str = "file";
pub const FOLDER: &str = "fld";
pub const PLAN: &str = "plan";
pub const OPERATION: &str = "op";
pub const RULE: &str = "rule";
pub const DEVICE: &str = "dev";
pub const PAIRING: &str = "pair";
pub const TRANSFER: &str = "tx";
pub const ITEM: &str = "item";

/// New random ID such as `op-6f1c2a9e0b5d4e7f8a9b0c1d2e3f4a5b`.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}-{:016x}", next_u64())
}

/// 64-bit IDs that grow over time: milliseconds since 1970 in the top 48
/// bits, 16 random bits below, and never less than the previous ID from this
/// process (so they're unique within the process even if the clock steps
/// back). Rows are inserted in ID order, so new IDs land at the end of the
/// primary-key index instead of at random pages, which keeps big scans fast.
/// IDs stay opaque strings of a fixed width: older 32-digit IDs still work.
fn next_u64() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let rand = uuid::Uuid::new_v4().as_u64_pair().0 & 0xffff;
    let fresh = (ms << 16) | rand;
    let mut prev = LAST.load(Ordering::Relaxed);
    loop {
        let next = fresh.max(prev + 1);
        match LAST.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(p) => prev = p,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ids_are_prefixed_and_unique() {
        let a = super::new_id(super::OPERATION);
        let b = super::new_id(super::OPERATION);
        assert!(a.starts_with("op-"));
        assert_eq!(a.len(), "op-".len() + 16);
        assert_ne!(a, b);
    }

    #[test]
    fn ids_are_increasing_and_unique_across_threads() {
        let ids: Vec<String> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..4)
                .map(|_| s.spawn(|| (0..50_000).map(|_| super::new_id("f")).collect::<Vec<_>>()))
                .collect();
            hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
        });
        let set: std::collections::HashSet<&String> = ids.iter().collect();
        assert_eq!(set.len(), ids.len(), "no duplicates");
        let one: Vec<String> = (0..1000).map(|_| super::new_id("f")).collect();
        assert!(
            one.windows(2).all(|w| w[0] < w[1]),
            "sorted in creation order"
        );
    }
}

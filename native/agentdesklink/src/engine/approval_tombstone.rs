//! A human's denial is final for the exact request that was denied.
//!
//! A denied approval leaves a tombstone: the same write, retried, is refused with the denied
//! request's id instead of opening a new pending approval, until the denied request would have
//! expired anyway. A different write may ask again. The key is what the human was shown (the
//! digest of the request the page held, the prepared form or the desktop operation), so no
//! revision, element id or wording can make the same request look different.

use std::time::Instant;

use sha2::{Digest, Sha256};
use uuid::Uuid;

const CAPACITY: usize = 8;

struct Tombstone {
    key: [u8; 32],
    request: Uuid,
    expires: Instant,
}

#[derive(Default)]
pub(super) struct Tombstones(Vec<Tombstone>);

/// The key of a request of `kind` whose content is `proof`.
pub(super) fn key(kind: &str, proof: &[u8]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(kind.as_bytes());
    digest.update([0]);
    digest.update(proof);
    digest.finalize().into()
}

impl Tombstones {
    pub(super) fn record(&mut self, key: [u8; 32], request: Uuid, expires: Instant, now: Instant) {
        self.0.retain(|tombstone| tombstone.expires > now && tombstone.key != key);
        if self.0.len() >= CAPACITY {
            self.0.remove(0);
        }
        self.0.push(Tombstone { key, request, expires });
    }

    /// The id of the denied request that `key` repeats, while its denial stands.
    pub(super) fn denied(&mut self, key: &[u8; 32], now: Instant) -> Option<Uuid> {
        self.0.retain(|tombstone| tombstone.expires > now);
        self.0
            .iter()
            .find(|tombstone| &tombstone.key == key)
            .map(|tombstone| tombstone.request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_denial_stands_for_the_same_request_until_it_expires() {
        let now = Instant::now();
        let mut stones = Tombstones::default();
        let first = Uuid::new_v4();
        stones.record(key("write", b"a"), first, now + Duration::from_secs(60), now);
        assert_eq!(stones.denied(&key("write", b"a"), now), Some(first));
        // a different request, or the same bytes of another kind, may ask again
        assert_eq!(stones.denied(&key("write", b"b"), now), None);
        assert_eq!(stones.denied(&key("form", b"a"), now), None);
        assert_eq!(stones.denied(&key("write", b"a"), now + Duration::from_secs(61)), None);
    }

    #[test]
    fn the_record_is_bounded_and_keeps_the_newest_denials() {
        let now = Instant::now();
        let mut stones = Tombstones::default();
        let later = now + Duration::from_secs(60);
        for index in 0..20u8 {
            stones.record(key("write", &[index]), Uuid::new_v4(), later, now);
        }
        assert_eq!(stones.0.len(), CAPACITY);
        assert!(stones.denied(&key("write", &[0]), now).is_none());
        assert!(stones.denied(&key("write", &[19]), now).is_some());
    }
}

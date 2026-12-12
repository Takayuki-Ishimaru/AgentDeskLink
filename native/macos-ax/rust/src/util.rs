//! Small platform-independent helpers: monotonic uptime, identifiers and the
//! canonical digest used for fingerprints and surface epochs.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    io::Read,
};

/// Seconds since boot excluding sleep, like `ProcessInfo.systemUptime`.
pub fn uptime() -> f64 {
    #[cfg(target_os = "macos")]
    const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_os = "macos"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    let mut spec = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // clock_gettime only fails for an invalid clock id.
    unsafe { libc::clock_gettime(CLOCK, &mut spec) };
    spec.tv_sec as f64 + spec.tv_nsec as f64 / 1_000_000_000.0
}

/// Seconds since the Unix epoch, like `Date().timeIntervalSince1970`.
pub fn unix_time() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0_u8; N];
    let from_os = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !from_os {
        // RandomState is seeded by the operating system for every instance.
        for chunk in bytes.chunks_mut(8) {
            let value = RandomState::new().build_hasher().finish().to_le_bytes();
            chunk.copy_from_slice(&value[..chunk.len()]);
        }
    }
    bytes
}

/// A random version 4 UUID in uppercase canonical form, like `UUID().uuidString`.
pub fn uuid_string() -> String {
    let mut bytes = random_bytes::<16>();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut text = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text.push_str(&format!("{byte:02X}"));
    }
    text
}

/// A random positive tag, like `Int64.random(in: 1...Int64.max)`.
pub fn random_tag() -> i64 {
    let value = i64::from_le_bytes(random_bytes::<8>()) & i64::MAX;
    value.max(1)
}

/// SHA-256 over the key-sorted JSON encoding (serde_json maps are sorted).
pub fn digest(value: &Value) -> String {
    let encoded = serde_json::to_vec(value).unwrap_or_default();
    Sha256::digest(&encoded)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Length of `text` in UTF-16 code units, like Swift's `String.utf16.count`.
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn uuid_is_uppercase_version_four() {
        let id = uuid_string();
        assert_eq!(id.len(), 36);
        assert_eq!(id.chars().filter(|c| *c == '-').count(), 4);
        assert_eq!(id.as_bytes()[14], b'4');
        assert!(id.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
        assert_eq!(id, id.to_uppercase());
        assert_ne!(id, uuid_string());
    }

    #[test]
    fn tags_are_positive() {
        for _ in 0..64 {
            assert!(random_tag() > 0);
        }
    }

    #[test]
    fn digest_is_sixty_four_lowercase_hex_bytes_and_key_order_independent() {
        let first = digest(&json!({"b": 1, "a": [true, "x"]}));
        let second = digest(&json!({"a": [true, "x"], "b": 1}));
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
        assert!(first
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        assert_ne!(first, digest(&json!({"b": 2, "a": [true, "x"]})));
    }

    #[test]
    fn uptime_does_not_go_backwards() {
        let first = uptime();
        assert!(uptime() >= first);
    }
}

/// A rectangle like `CGRect` (origin plus size, no negative sizes expected).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn min_x(&self) -> f64 {
        self.x
    }

    pub fn min_y(&self) -> f64 {
        self.y
    }

    pub fn max_x(&self) -> f64 {
        self.x + self.width
    }

    pub fn max_y(&self) -> f64 {
        self.y + self.height
    }

    pub fn mid_x(&self) -> f64 {
        self.x + self.width / 2.0
    }

    pub fn mid_y(&self) -> f64 {
        self.y + self.height / 2.0
    }

    fn is_empty(&self) -> bool {
        !(self.width > 0.0 && self.height > 0.0)
    }

    /// `CGRect.contains(point)`: the minimum edges are inside, the maximum edges are not.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        !self.is_empty() && x >= self.min_x() && x < self.max_x() && y >= self.min_y() && y < self.max_y()
    }

    /// `CGRect.intersects(_:)`: shared edges alone do not intersect.
    pub fn intersects(&self, other: &Rect) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.min_x() < other.max_x()
            && self.max_x() > other.min_x()
            && self.min_y() < other.max_y()
            && self.max_y() > other.min_y()
    }
}

#[cfg(test)]
mod rect_tests {
    use super::*;

    #[test]
    fn rectangles_follow_core_graphics_edge_rules() {
        let rect = Rect::new(0.0, 0.0, 10.0, 10.0);
        assert!(rect.contains(0.0, 0.0) && !rect.contains(10.0, 5.0) && !rect.contains(5.0, 10.0));
        assert!(rect.intersects(&Rect::new(9.0, 9.0, 5.0, 5.0)));
        assert!(!rect.intersects(&Rect::new(10.0, 0.0, 5.0, 5.0)));
        assert!(!rect.intersects(&Rect::new(5.0, 5.0, 0.0, 5.0)));
        assert_eq!((rect.mid_x(), rect.mid_y()), (5.0, 5.0));
    }
}

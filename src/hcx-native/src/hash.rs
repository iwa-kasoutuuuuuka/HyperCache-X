use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// Fast non-cryptographic FxHash for in-memory cache tables (zero external dependencies).
#[derive(Default)]
pub struct FxHasher {
    hash: u64,
}

const FX_K: u64 = 0x517cc1b727220a95;

impl FxHasher {
    #[inline]
    fn add_to_hash(&mut self, i: u64) {
        self.hash = (self.hash.rotate_left(5) ^ i).wrapping_mul(FX_K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let v = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
            self.add_to_hash(v);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let v = u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as u64;
            self.add_to_hash(v);
            bytes = &bytes[4..];
        }
        if bytes.len() >= 2 {
            let v = u16::from_ne_bytes(bytes[..2].try_into().unwrap()) as u64;
            self.add_to_hash(v);
            bytes = &bytes[2..];
        }
        if let Some(&b) = bytes.first() {
            self.add_to_hash(b as u64);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_to_hash(i);
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

pub type FxBuildHasher = BuildHasherDefault<FxHasher>;
pub type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
pub type FxHashSet<K> = HashSet<K, FxBuildHasher>;

/// Normalize a Windows relative path: replace '/' with '\\' and strip leading '\\'.
/// Lowercases ASCII characters for case-insensitive canonical keys.
#[inline]
pub fn normalize_rel_path_canonical(path: &str) -> String {
    let trimmed = path.trim_start_matches(['\\', '/']);
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch == '/' {
            out.push('\\');
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

/// Normalize a Windows relative path while preserving original case (for display/callbacks).
#[inline]
pub fn normalize_rel_path_preserve_case(path: &str) -> String {
    let trimmed = path.trim_start_matches(['\\', '/']);
    if !trimmed.contains('/') {
        return trimmed.to_owned();
    }
    trimmed.replace('/', "\\")
}

/// Compute a fast case-insensitive hash for a path string without allocating.
#[inline]
pub fn hash_path_ci(path: &str) -> u64 {
    let mut h = FxHasher::default();
    let trimmed = path.trim_start_matches(['\\', '/']);
    if trimmed.is_ascii() {
        for &b in trimmed.as_bytes() {
            let nb = if b == b'/' {
                b'\\'
            } else {
                b.to_ascii_lowercase()
            };
            h.add_to_hash(nb as u64);
        }
    } else {
        for ch in trimmed.chars() {
            let c = if ch == '/' { '\\' } else { ch };
            for lc in c.to_lowercase() {
                h.add_to_hash(lc as u64);
            }
        }
    }
    h.finish()
}

/// Combine path hash and block index for shard routing and map lookup.
#[inline]
pub fn mix_block_hash(path_hash: u64, block_index: i64) -> u64 {
    let mut h = FxHasher::default();
    h.write_u64(path_hash);
    h.write_i64(block_index);
    h.finish()
}

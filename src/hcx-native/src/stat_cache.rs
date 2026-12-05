use std::sync::RwLock;

use crate::hash::{FxHashMap, hash_path_ci, normalize_rel_path_canonical};

const STAT_SHARDS: usize = 16;
const STAT_SHARD_MASK: usize = STAT_SHARDS - 1;
const MAX_ENTRIES_PER_SHARD: usize = 512;

#[derive(Clone, Copy, Debug)]
pub struct StatInfo {
    pub exists: bool,
    pub size: i64,
    pub last_write_utc_ticks: i64,
}

struct StatEntry {
    rel_lower: String,
    exists: bool,
    size: i64,
    last_write_utc_ticks: i64,
    cached_at_ticks: i64,
}

enum StatBucket {
    Single(StatEntry),
    Many(Vec<StatEntry>),
}

#[inline]
fn eq_path_ci_stat(stored_lower: &str, input: &str) -> bool {
    let trimmed = input.trim_start_matches(['\\', '/']);
    if stored_lower.is_ascii() && trimmed.is_ascii() {
        let a = stored_lower.as_bytes();
        let b = trimmed.as_bytes();
        if a.len() != b.len() {
            return false;
        }
        for i in 0..a.len() {
            let cb = if b[i] == b'/' {
                b'\\'
            } else {
                b[i].to_ascii_lowercase()
            };
            if a[i] != cb {
                return false;
            }
        }
        return true;
    }
    stored_lower == normalize_rel_path_canonical(trimmed)
}

pub struct ShardedStatCache {
    shards: Vec<RwLock<FxHashMap<u64, StatBucket>>>,
}

impl Default for ShardedStatCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ShardedStatCache {
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(STAT_SHARDS);
        for _ in 0..STAT_SHARDS {
            shards.push(RwLock::new(FxHashMap::default()));
        }
        Self { shards }
    }

    #[inline]
    pub fn get_valid(
        &self,
        path_hash: u64,
        rel_path: &str,
        now_ticks: i64,
        ttl_ticks: i64,
    ) -> Option<StatInfo> {
        if ttl_ticks <= 0 {
            return None;
        }
        let shard = &self.shards[(path_hash as usize) & STAT_SHARD_MASK];
        let guard = shard.read().unwrap_or_else(|e| e.into_inner());
        let bucket = guard.get(&path_hash)?;
        let entry = match bucket {
            StatBucket::Single(e) => {
                if eq_path_ci_stat(&e.rel_lower, rel_path) {
                    Some(e)
                } else {
                    None
                }
            }
            StatBucket::Many(vec) => vec.iter().find(|e| eq_path_ci_stat(&e.rel_lower, rel_path)),
        }?;

        if now_ticks.saturating_sub(entry.cached_at_ticks) <= ttl_ticks {
            Some(StatInfo {
                exists: entry.exists,
                size: entry.size,
                last_write_utc_ticks: entry.last_write_utc_ticks,
            })
        } else {
            None
        }
    }

    pub fn put(
        &self,
        rel_path: &str,
        exists: bool,
        size: i64,
        last_write_utc_ticks: i64,
        cached_at_ticks: i64,
    ) {
        let rel_lower = normalize_rel_path_canonical(rel_path);
        let path_hash = hash_path_ci(&rel_lower);
        let shard = &self.shards[(path_hash as usize) & STAT_SHARD_MASK];
        let mut guard = shard.write().unwrap_or_else(|e| e.into_inner());

        if guard.len() >= MAX_ENTRIES_PER_SHARD && !guard.contains_key(&path_hash) {
            guard.clear();
        }

        let new_entry = StatEntry {
            rel_lower,
            exists,
            size,
            last_write_utc_ticks,
            cached_at_ticks,
        };

        match guard.get_mut(&path_hash) {
            None => {
                guard.insert(path_hash, StatBucket::Single(new_entry));
            }
            Some(StatBucket::Single(existing)) => {
                if existing.rel_lower == new_entry.rel_lower {
                    *existing = new_entry;
                } else {
                    let prev = std::mem::replace(existing, new_entry);
                    let cur = std::mem::replace(
                        guard.get_mut(&path_hash).unwrap(),
                        StatBucket::Many(Vec::with_capacity(2)),
                    );
                    if let (Some(StatBucket::Many(v)), StatBucket::Single(second)) =
                        (guard.get_mut(&path_hash), cur)
                    {
                        v.push(prev);
                        v.push(second);
                    }
                }
            }
            Some(StatBucket::Many(vec)) => {
                if let Some(existing) = vec.iter_mut().find(|e| e.rel_lower == new_entry.rel_lower)
                {
                    *existing = new_entry;
                } else {
                    vec.push(new_entry);
                }
            }
        }
    }

    pub fn invalidate(&self, rel_path: &str) {
        let path_hash = hash_path_ci(rel_path);
        let shard = &self.shards[(path_hash as usize) & STAT_SHARD_MASK];
        let mut guard = shard.write().unwrap_or_else(|e| e.into_inner());
        let mut remove_bucket = false;
        if let Some(bucket) = guard.get_mut(&path_hash) {
            match bucket {
                StatBucket::Single(e) => {
                    if eq_path_ci_stat(&e.rel_lower, rel_path) {
                        remove_bucket = true;
                    }
                }
                StatBucket::Many(vec) => {
                    vec.retain(|e| !eq_path_ci_stat(&e.rel_lower, rel_path));
                    if vec.is_empty() {
                        remove_bucket = true;
                    }
                }
            }
        }
        if remove_bucket {
            guard.remove(&path_hash);
        }
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            let mut guard = shard.write().unwrap_or_else(|e| e.into_inner());
            guard.clear();
        }
    }
}

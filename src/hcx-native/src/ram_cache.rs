use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::hash::{
    FxHashMap, FxHashSet, hash_path_ci, mix_block_hash, normalize_rel_path_canonical,
    normalize_rel_path_preserve_case,
};
use crate::stat_cache::ShardedStatCache;

const SHARD_COUNT: usize = 16;
const SHARD_MASK: usize = SHARD_COUNT - 1;
const EVICT_SAMPLE_COUNT: usize = 16;

#[inline]
fn now_dotnet_utc_ticks() -> i64 {
    // .NET DateTime.UtcNow.Ticks epoch offset from Unix epoch (1970-01-01): 621355968000000000
    const UNIX_EPOCH_DOTNET_TICKS: i64 = 621_355_968_000_000_000;
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => {
            let secs = d.as_secs() as i64;
            let sub_ticks = (d.subsec_nanos() / 100) as i64;
            UNIX_EPOCH_DOTNET_TICKS + secs * 10_000_000 + sub_ticks
        }
        Err(_) => UNIX_EPOCH_DOTNET_TICKS,
    }
}

#[inline]
fn eq_path_ci(stored_lower: &str, input: &str) -> bool {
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

#[derive(Clone, Debug)]
pub struct RamBlockSnapshot {
    pub relative_path: String,
    pub block_index: i64,
    pub data: Vec<u8>,
    pub valid_length: usize,
    pub is_dirty: bool,
    pub backing_file_size: i64,
    pub backing_last_write_utc_ticks: i64,
    pub last_access_utc_ticks: i64,
    pub ai_score: f64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ReadSliceResult {
    pub hit: bool,
    pub bytes_copied: usize,
    pub is_dirty: bool,
    pub invalidated_stale: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CacheCounts {
    pub cached_blocks: i32,
    pub used_bytes: i64,
    pub dirty_blocks: i32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FastReadRangeResult {
    pub handled: bool,
    pub bytes_read: usize,
    pub blocks_hit: i32,
    pub any_dirty: bool,
}

enum Bucket {
    Single(usize),
    Many(Vec<usize>),
}

impl Bucket {
    #[inline]
    fn push(&mut self, idx: usize) {
        match self {
            Bucket::Single(first) => {
                let f = *first;
                *self = Bucket::Many(vec![f, idx]);
            }
            Bucket::Many(v) => v.push(idx),
        }
    }

    #[inline]
    fn replace(&mut self, old_idx: usize, new_idx: usize) {
        match self {
            Bucket::Single(i) => {
                if *i == old_idx {
                    *i = new_idx;
                }
            }
            Bucket::Many(v) => {
                for item in v.iter_mut() {
                    if *item == old_idx {
                        *item = new_idx;
                        break;
                    }
                }
            }
        }
    }

    /// Removes `target_idx`. Returns true if the bucket is now empty.
    #[inline]
    fn remove(&mut self, target_idx: usize) -> bool {
        match self {
            Bucket::Single(i) => *i == target_idx,
            Bucket::Many(v) => {
                if let Some(pos) = v.iter().position(|&x| x == target_idx) {
                    v.swap_remove(pos);
                }
                if v.is_empty() {
                    true
                } else if v.len() == 1 {
                    let only = v[0];
                    *self = Bucket::Single(only);
                    false
                } else {
                    false
                }
            }
        }
    }
}

struct Entry {
    rel_path_display: String,
    rel_path_lower: String,
    block_index: i64,
    key_hash: u64,
    data: Vec<u8>,
    valid_length: usize,
    is_dirty: bool,
    backing_file_size: i64,
    backing_last_write_utc_ticks: i64,
    last_access_stamp: AtomicU64,
    last_access_utc_ticks: AtomicI64,
    ai_score: f64,
}

struct ShardInner {
    entries: Vec<Entry>,
    buckets: FxHashMap<u64, Bucket>,
    keys_by_file: FxHashMap<String, FxHashSet<i64>>,
    dirty_blocks_by_file: FxHashMap<String, FxHashMap<i64, usize>>,
    dirty_max_end_by_file: FxHashMap<String, i64>,
    dirty_count: usize,
    evict_cursor: usize,
}

struct Shard {
    lock: RwLock<ShardInner>,
    access_clock: AtomicU64,
    dirty_count_atomic: AtomicI64,
    max_blocks: usize,
}

impl Shard {
    fn new(max_blocks: usize) -> Self {
        Self {
            lock: RwLock::new(ShardInner {
                entries: Vec::new(),
                buckets: FxHashMap::default(),
                keys_by_file: FxHashMap::default(),
                dirty_blocks_by_file: FxHashMap::default(),
                dirty_max_end_by_file: FxHashMap::default(),
                dirty_count: 0,
                evict_cursor: 0,
            }),
            access_clock: AtomicU64::new(0),
            dirty_count_atomic: AtomicI64::new(0),
            max_blocks,
        }
    }
}

pub struct ShardedRamCache {
    block_size: usize,
    max_blocks: usize,
    shards: Vec<Shard>,
    total_blocks: AtomicI64,
    total_dirty_count: AtomicI64,
    buffer_pool: Mutex<Vec<Vec<u8>>>,
    max_pool_size: usize,
    stat_cache: ShardedStatCache,
}

impl ShardedRamCache {
    pub fn new(max_size_bytes: i64, block_size: usize) -> Self {
        let block_size = block_size.max(4096);
        let max_blocks = if max_size_bytes <= 0 {
            0
        } else {
            (max_size_bytes as usize) / block_size
        };

        let mut shards = Vec::with_capacity(SHARD_COUNT);
        for i in 0..SHARD_COUNT {
            let base = max_blocks / SHARD_COUNT;
            let extra = if i < (max_blocks % SHARD_COUNT) { 1 } else { 0 };
            shards.push(Shard::new(base + extra));
        }

        let max_pool_size = (max_blocks / 4).clamp(64, 4096);
        Self {
            block_size,
            max_blocks,
            shards,
            total_blocks: AtomicI64::new(0),
            total_dirty_count: AtomicI64::new(0),
            buffer_pool: Mutex::new(Vec::with_capacity(64)),
            max_pool_size,
            stat_cache: ShardedStatCache::new(),
        }
    }

    #[inline]
    pub fn block_size(&self) -> usize {
        self.block_size
    }

    #[inline]
    pub fn max_blocks(&self) -> usize {
        self.max_blocks
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.max_blocks > 0
    }

    #[inline]
    pub fn has_dirty_blocks(&self) -> bool {
        self.total_dirty_count.load(Ordering::Acquire) > 0
    }

    #[inline]
    fn rent_buffer(&self) -> Vec<u8> {
        if let Ok(mut pool) = self.buffer_pool.lock()
            && let Some(buf) = pool.pop()
        {
            return buf;
        }
        vec![0u8; self.block_size]
    }

    #[inline]
    fn return_buffer(&self, buf: Vec<u8>) {
        if buf.len() != self.block_size {
            return;
        }
        if let Ok(mut pool) = self.buffer_pool.lock()
            && pool.len() < self.max_pool_size
        {
            pool.push(buf);
        }
    }

    #[inline]
    fn shard_index(key_hash: u64) -> usize {
        (key_hash as usize) & SHARD_MASK
    }

    #[inline]
    fn find_entry_index(
        inner: &ShardInner,
        key_hash: u64,
        rel_path: &str,
        block_index: i64,
    ) -> Option<usize> {
        match inner.buckets.get(&key_hash)? {
            Bucket::Single(idx) => {
                let e = &inner.entries[*idx];
                if e.block_index == block_index && eq_path_ci(&e.rel_path_lower, rel_path) {
                    Some(*idx)
                } else {
                    None
                }
            }
            Bucket::Many(indices) => {
                for &idx in indices {
                    let e = &inner.entries[idx];
                    if e.block_index == block_index && eq_path_ci(&e.rel_path_lower, rel_path) {
                        return Some(idx);
                    }
                }
                None
            }
        }
    }

    fn set_dirty_index_locked(
        inner: &mut ShardInner,
        rel_lower: &str,
        block_index: i64,
        valid_length: usize,
        block_size: usize,
    ) {
        let map = inner
            .dirty_blocks_by_file
            .entry(rel_lower.to_owned())
            .or_default();
        map.insert(block_index, valid_length);

        let end = block_index
            .saturating_mul(block_size as i64)
            .saturating_add(valid_length as i64);
        let cur = inner
            .dirty_max_end_by_file
            .entry(rel_lower.to_owned())
            .or_insert(0);
        if end > *cur {
            *cur = end;
        }
    }

    fn recompute_dirty_max_locked(inner: &mut ShardInner, rel_lower: &str, block_size: usize) {
        if let Some(map) = inner.dirty_blocks_by_file.get(rel_lower) {
            if map.is_empty() {
                inner.dirty_blocks_by_file.remove(rel_lower);
                inner.dirty_max_end_by_file.remove(rel_lower);
                return;
            }
            let mut max_end = 0i64;
            for (&blk, &vlen) in map {
                let end = blk
                    .saturating_mul(block_size as i64)
                    .saturating_add(vlen as i64);
                if end > max_end {
                    max_end = end;
                }
            }
            inner
                .dirty_max_end_by_file
                .insert(rel_lower.to_owned(), max_end);
        } else {
            inner.dirty_max_end_by_file.remove(rel_lower);
        }
    }

    fn remove_dirty_index_locked(
        inner: &mut ShardInner,
        rel_lower: &str,
        block_index: i64,
        block_size: usize,
    ) {
        let mut need_recompute = false;
        if let Some(map) = inner.dirty_blocks_by_file.get_mut(rel_lower)
            && map.remove(&block_index).is_some()
        {
            need_recompute = true;
        }
        if need_recompute {
            Self::recompute_dirty_max_locked(inner, rel_lower, block_size);
        }
    }

    fn remove_entry_at_locked(&self, inner: &mut ShardInner, idx: usize) -> Entry {
        let last_idx = inner.entries.len() - 1;
        let removed = inner.entries.swap_remove(idx);

        // Remove `idx` from removed entry's bucket
        let remove_bucket = if let Some(b) = inner.buckets.get_mut(&removed.key_hash) {
            b.remove(idx)
        } else {
            false
        };
        if remove_bucket {
            inner.buckets.remove(&removed.key_hash);
        }

        // If another entry moved from last_idx -> idx, update its bucket index
        if idx != last_idx {
            let moved_hash = inner.entries[idx].key_hash;
            if let Some(b) = inner.buckets.get_mut(&moved_hash) {
                b.replace(last_idx, idx);
            }
        }

        // Remove from keys_by_file
        let mut remove_file_key = false;
        if let Some(set) = inner.keys_by_file.get_mut(&removed.rel_path_lower) {
            set.remove(&removed.block_index);
            if set.is_empty() {
                remove_file_key = true;
            }
        }
        if remove_file_key {
            inner.keys_by_file.remove(&removed.rel_path_lower);
        }

        // Remove from dirty index
        if removed.is_dirty {
            inner.dirty_count = inner.dirty_count.saturating_sub(1);
            let shard_idx = Self::shard_index(removed.key_hash);
            self.shards[shard_idx]
                .dirty_count_atomic
                .fetch_sub(1, Ordering::Release);
            self.total_dirty_count.fetch_sub(1, Ordering::Release);
            Self::remove_dirty_index_locked(
                inner,
                &removed.rel_path_lower,
                removed.block_index,
                self.block_size,
            );
        }

        self.total_blocks.fetch_sub(1, Ordering::Release);
        removed
    }

    fn insert_entry_locked(&self, inner: &mut ShardInner, entry: Entry) {
        let idx = inner.entries.len();
        let key_hash = entry.key_hash;
        let is_dirty = entry.is_dirty;
        let block_index = entry.block_index;
        let valid_length = entry.valid_length;
        let rel_lower = entry.rel_path_lower.clone();

        inner.entries.push(entry);
        match inner.buckets.get_mut(&key_hash) {
            Some(b) => b.push(idx),
            None => {
                inner.buckets.insert(key_hash, Bucket::Single(idx));
            }
        }

        inner
            .keys_by_file
            .entry(rel_lower.clone())
            .or_default()
            .insert(block_index);

        if is_dirty {
            inner.dirty_count += 1;
            let shard_idx = Self::shard_index(key_hash);
            self.shards[shard_idx]
                .dirty_count_atomic
                .fetch_add(1, Ordering::Release);
            self.total_dirty_count.fetch_add(1, Ordering::Release);
            Self::set_dirty_index_locked(inner, &rel_lower, block_index, valid_length, self.block_size);
        }

        self.total_blocks.fetch_add(1, Ordering::Release);
    }

    fn pick_victim_index_locked(inner: &mut ShardInner) -> Option<usize> {
        let len = inner.entries.len();
        if len == 0 {
            return None;
        }
        let samples = len.min(EVICT_SAMPLE_COUNT);
        let start = inner.evict_cursor % len;
        inner.evict_cursor = inner.evict_cursor.wrapping_add(samples);

        let mut best_clean: Option<(usize, f64, u64)> = None;
        let mut best_dirty: Option<(usize, f64, u64)> = None;

        for s in 0..samples {
            let idx = (start + s) % len;
            let e = &inner.entries[idx];
            let stamp = e.last_access_stamp.load(Ordering::Relaxed);
            let score = e.ai_score;

            if !e.is_dirty {
                let better = match best_clean {
                    None => true,
                    Some((_, b_score, b_stamp)) => {
                        score < b_score || (score == b_score && stamp < b_stamp)
                    }
                };
                if better {
                    best_clean = Some((idx, score, stamp));
                }
            } else {
                let better = match best_dirty {
                    None => true,
                    Some((_, b_score, b_stamp)) => {
                        score < b_score || (score == b_score && stamp < b_stamp)
                    }
                };
                if better {
                    best_dirty = Some((idx, score, stamp));
                }
            }
        }

        best_clean
            .map(|(i, _, _)| i)
            .or_else(|| best_dirty.map(|(i, _, _)| i))
    }

    fn entry_to_snapshot(entry: &Entry) -> RamBlockSnapshot {
        RamBlockSnapshot {
            relative_path: entry.rel_path_display.clone(),
            block_index: entry.block_index,
            data: entry.data[..entry.valid_length].to_vec(),
            valid_length: entry.valid_length,
            is_dirty: entry.is_dirty,
            backing_file_size: entry.backing_file_size,
            backing_last_write_utc_ticks: entry.backing_last_write_utc_ticks,
            last_access_utc_ticks: entry.last_access_utc_ticks.load(Ordering::Relaxed),
            ai_score: entry.ai_score,
        }
    }

    pub fn try_read_slice(
        &self,
        rel_path: &str,
        block_index: i64,
        block_offset: usize,
        destination: &mut [u8],
        current_backing_size: i64,
        current_backing_ticks: i64,
    ) -> ReadSliceResult {
        if !self.is_enabled() {
            return ReadSliceResult::default();
        }

        let path_hash = hash_path_ci(rel_path);
        let key_hash = mix_block_hash(path_hash, block_index);
        let shard = &self.shards[Self::shard_index(key_hash)];

        let needs_evict_stale;
        {
            let guard = shard.lock.read().unwrap_or_else(|e| e.into_inner());
            if let Some(idx) = Self::find_entry_index(&guard, key_hash, rel_path, block_index) {
                let e = &guard.entries[idx];
                if !e.is_dirty
                    && (e.backing_file_size != current_backing_size
                        || e.backing_last_write_utc_ticks != current_backing_ticks)
                {
                    needs_evict_stale = true;
                } else {
                    let cur_clock = shard.access_clock.load(Ordering::Relaxed);
                    if e.last_access_stamp.load(Ordering::Relaxed) != cur_clock {
                        let stamp = shard.access_clock.fetch_add(1, Ordering::Relaxed) + 1;
                        e.last_access_stamp.store(stamp, Ordering::Relaxed);
                        if (stamp & 15) == 0 {
                            e.last_access_utc_ticks
                                .store(now_dotnet_utc_ticks(), Ordering::Relaxed);
                        }
                    }

                    let available = e.valid_length.saturating_sub(block_offset);
                    let to_copy = destination.len().min(available);
                    if to_copy > 0 {
                        destination[..to_copy]
                            .copy_from_slice(&e.data[block_offset..block_offset + to_copy]);
                    }
                    return ReadSliceResult {
                        hit: true,
                        bytes_copied: to_copy,
                        is_dirty: e.is_dirty,
                        invalidated_stale: false,
                    };
                }
            } else {
                return ReadSliceResult::default();
            }
        }

        if needs_evict_stale {
            let mut guard = shard.lock.write().unwrap_or_else(|e| e.into_inner());
            if let Some(idx) = Self::find_entry_index(&guard, key_hash, rel_path, block_index) {
                let e = &guard.entries[idx];
                if !e.is_dirty
                    && (e.backing_file_size != current_backing_size
                        || e.backing_last_write_utc_ticks != current_backing_ticks)
                {
                    let removed = self.remove_entry_at_locked(&mut guard, idx);
                    self.return_buffer(removed.data);
                    return ReadSliceResult {
                        hit: false,
                        bytes_copied: 0,
                        is_dirty: false,
                        invalidated_stale: true,
                    };
                }
            }
        }

        ReadSliceResult::default()
    }

    pub fn put<FD, FC>(
        &self,
        rel_path: &str,
        block_index: i64,
        block_data: &[u8],
        valid_length: usize,
        is_dirty: bool,
        backing_size: i64,
        backing_ticks: i64,
        ai_score: f64,
        mut on_evict_dirty: FD,
        mut on_evict_clean: FC,
    ) -> Option<RamBlockSnapshot>
    where
        FD: FnMut(&str, i64, &[u8]),
        FC: FnMut(&RamBlockSnapshot),
    {
        if !self.is_enabled() {
            return None;
        }

        let valid_len = valid_length.min(self.block_size).min(block_data.len());
        let path_hash = hash_path_ci(rel_path);
        let key_hash = mix_block_hash(path_hash, block_index);
        let shard_idx = Self::shard_index(key_hash);
        let shard = &self.shards[shard_idx];

        let mut evicted_entry: Option<Entry> = None;
        let mut need_cross_shard_evict = false;

        {
            let mut guard = shard.lock.write().unwrap_or_else(|e| e.into_inner());
            if let Some(idx) = Self::find_entry_index(&guard, key_hash, rel_path, block_index) {
                let e = &mut guard.entries[idx];
                e.data[..valid_len].copy_from_slice(&block_data[..valid_len]);
                if valid_len < self.block_size {
                    e.data[valid_len..self.block_size].fill(0);
                }
                e.valid_length = valid_len;
                let was_dirty = e.is_dirty;
                let next_dirty = was_dirty || is_dirty;
                e.is_dirty = next_dirty;
                e.backing_file_size = backing_size;
                e.backing_last_write_utc_ticks = backing_ticks;
                e.ai_score = ai_score;
                let stamp = shard.access_clock.fetch_add(1, Ordering::Relaxed) + 1;
                e.last_access_stamp.store(stamp, Ordering::Relaxed);
                e.last_access_utc_ticks
                    .store(now_dotnet_utc_ticks(), Ordering::Relaxed);

                let rel_lower = e.rel_path_lower.clone();
                if !was_dirty && next_dirty {
                    guard.dirty_count += 1;
                    shard.dirty_count_atomic.fetch_add(1, Ordering::Release);
                    self.total_dirty_count.fetch_add(1, Ordering::Release);
                }
                if next_dirty {
                    Self::set_dirty_index_locked(
                        &mut guard,
                        &rel_lower,
                        block_index,
                        valid_len,
                        self.block_size,
                    );
                }
                return None;
            }

            // Need to insert new entry: check shard / global capacity
            let total_now = self.total_blocks.load(Ordering::Acquire) as usize;
            if (shard.max_blocks > 0 && guard.entries.len() >= shard.max_blocks)
                || total_now >= self.max_blocks
            {
                if let Some(v_idx) = Self::pick_victim_index_locked(&mut guard) {
                    evicted_entry = Some(self.remove_entry_at_locked(&mut guard, v_idx));
                } else {
                    need_cross_shard_evict = true;
                }
            }

            let mut buf = self.rent_buffer();
            buf[..valid_len].copy_from_slice(&block_data[..valid_len]);
            if valid_len < self.block_size {
                buf[valid_len..self.block_size].fill(0);
            }

            let stamp = shard.access_clock.fetch_add(1, Ordering::Relaxed) + 1;
            let entry = Entry {
                rel_path_display: normalize_rel_path_preserve_case(rel_path),
                rel_path_lower: normalize_rel_path_canonical(rel_path),
                block_index,
                key_hash,
                data: buf,
                valid_length: valid_len,
                is_dirty,
                backing_file_size: backing_size,
                backing_last_write_utc_ticks: backing_ticks,
                last_access_stamp: AtomicU64::new(stamp),
                last_access_utc_ticks: AtomicI64::new(now_dotnet_utc_ticks()),
                ai_score,
            };
            self.insert_entry_locked(&mut guard, entry);
        }

        if need_cross_shard_evict && evicted_entry.is_none() {
            for offset in 1..SHARD_COUNT {
                let other_idx = (shard_idx + offset) & SHARD_MASK;
                let other = &self.shards[other_idx];
                let mut guard = other.lock.write().unwrap_or_else(|e| e.into_inner());
                if !guard.entries.is_empty()
                    && let Some(v_idx) = Self::pick_victim_index_locked(&mut guard)
                {
                    evicted_entry = Some(self.remove_entry_at_locked(&mut guard, v_idx));
                    break;
                }
            }
        }

        if let Some(ev) = evicted_entry {
            let snap = Self::entry_to_snapshot(&ev);
            if ev.is_dirty {
                on_evict_dirty(&ev.rel_path_display, ev.block_index, &ev.data[..ev.valid_length]);
            } else {
                on_evict_clean(&snap);
            }
            self.return_buffer(ev.data);
            return Some(snap);
        }

        None
    }

    pub fn try_patch_or_get_for_write(
        &self,
        rel_path: &str,
        block_index: i64,
        block_offset: usize,
        patch_data: &[u8],
        backing_size: i64,
        backing_ticks: i64,
        ai_score: f64,
        mark_dirty: bool,
    ) -> bool {
        if !self.is_enabled() || block_offset + patch_data.len() > self.block_size {
            return false;
        }

        let path_hash = hash_path_ci(rel_path);
        let key_hash = mix_block_hash(path_hash, block_index);
        let shard = &self.shards[Self::shard_index(key_hash)];

        let mut guard = shard.lock.write().unwrap_or_else(|e| e.into_inner());
        let Some(idx) = Self::find_entry_index(&guard, key_hash, rel_path, block_index) else {
            return false;
        };

        let stale = {
            let e = &guard.entries[idx];
            !e.is_dirty
                && (e.backing_file_size != backing_size
                    || e.backing_last_write_utc_ticks != backing_ticks)
        };
        if stale {
            let removed = self.remove_entry_at_locked(&mut guard, idx);
            self.return_buffer(removed.data);
            return false;
        }

        let end = block_offset + patch_data.len();
        let (was_dirty, next_dirty, new_valid_len, rel_lower) = {
            let e = &mut guard.entries[idx];
            e.data[block_offset..end].copy_from_slice(patch_data);
            if end > e.valid_length {
                e.valid_length = end;
            }
            let wd = e.is_dirty;
            if mark_dirty {
                e.is_dirty = true;
            } else {
                e.backing_file_size = backing_size;
                e.backing_last_write_utc_ticks = backing_ticks;
            }
            let stamp = shard.access_clock.fetch_add(1, Ordering::Relaxed) + 1;
            e.last_access_stamp.store(stamp, Ordering::Relaxed);
            e.last_access_utc_ticks
                .store(now_dotnet_utc_ticks(), Ordering::Relaxed);
            e.ai_score = ai_score;
            (wd, e.is_dirty, e.valid_length, e.rel_path_lower.clone())
        };

        if !was_dirty && next_dirty {
            guard.dirty_count += 1;
            shard.dirty_count_atomic.fetch_add(1, Ordering::Release);
            self.total_dirty_count.fetch_add(1, Ordering::Release);
        }
        if next_dirty {
            Self::set_dirty_index_locked(
                &mut guard,
                &rel_lower,
                block_index,
                new_valid_len,
                self.block_size,
            );
        }
        true
    }

    pub fn snapshot_entries(
        &self,
        filter_rel_path: Option<&str>,
        dirty_only: bool,
    ) -> Vec<RamBlockSnapshot> {
        if dirty_only && !self.has_dirty_blocks() {
            return Vec::new();
        }
        let filter_lower = filter_rel_path.map(normalize_rel_path_canonical);
        let mut out = Vec::new();

        for shard in &self.shards {
            if dirty_only && shard.dirty_count_atomic.load(Ordering::Acquire) <= 0 {
                continue;
            }
            let guard = shard.lock.read().unwrap_or_else(|e| e.into_inner());
            if dirty_only && guard.dirty_count == 0 {
                continue;
            }
            if let Some(ref fl) = filter_lower {
                if let Some(blocks) = guard.keys_by_file.get(fl) {
                    let path_hash = hash_path_ci(fl);
                    for &blk in blocks {
                        let kh = mix_block_hash(path_hash, blk);
                        if let Some(idx) = Self::find_entry_index(&guard, kh, fl, blk) {
                            let e = &guard.entries[idx];
                            if !dirty_only || e.is_dirty {
                                out.push(Self::entry_to_snapshot(e));
                            }
                        }
                    }
                }
            } else {
                for e in &guard.entries {
                    if !dirty_only || e.is_dirty {
                        out.push(Self::entry_to_snapshot(e));
                    }
                }
            }
        }
        out
    }

    pub fn mark_clean(
        &self,
        rel_path: &str,
        block_index: i64,
        new_backing_size: i64,
        new_backing_ticks: i64,
    ) {
        let path_hash = hash_path_ci(rel_path);
        let key_hash = mix_block_hash(path_hash, block_index);
        let shard = &self.shards[Self::shard_index(key_hash)];
        let mut guard = shard.lock.write().unwrap_or_else(|e| e.into_inner());

        if let Some(idx) = Self::find_entry_index(&guard, key_hash, rel_path, block_index) {
            let (was_dirty, rel_lower) = {
                let e = &mut guard.entries[idx];
                let wd = e.is_dirty;
                e.is_dirty = false;
                e.backing_file_size = new_backing_size;
                e.backing_last_write_utc_ticks = new_backing_ticks;
                (wd, e.rel_path_lower.clone())
            };
            if was_dirty {
                guard.dirty_count = guard.dirty_count.saturating_sub(1);
                shard.dirty_count_atomic.fetch_sub(1, Ordering::Release);
                self.total_dirty_count.fetch_sub(1, Ordering::Release);
                Self::remove_dirty_index_locked(&mut guard, &rel_lower, block_index, self.block_size);
            }
        }
    }

    pub fn update_backing_metadata_for_file(
        &self,
        rel_path: &str,
        new_backing_size: i64,
        new_backing_ticks: i64,
    ) {
        let rel_lower = normalize_rel_path_canonical(rel_path);
        let path_hash = hash_path_ci(&rel_lower);
        for shard in &self.shards {
            let mut guard = shard.lock.write().unwrap_or_else(|e| e.into_inner());
            let Some(blocks) = guard.keys_by_file.get(&rel_lower) else {
                continue;
            };
            let block_list: Vec<i64> = blocks.iter().copied().collect();
            for blk in block_list {
                let kh = mix_block_hash(path_hash, blk);
                if let Some(idx) = Self::find_entry_index(&guard, kh, &rel_lower, blk) {
                    let e = &mut guard.entries[idx];
                    e.backing_file_size = new_backing_size;
                    e.backing_last_write_utc_ticks = new_backing_ticks;
                }
            }
        }
    }

    pub fn remove(&self, rel_path: &str, block_index: i64) {
        let path_hash = hash_path_ci(rel_path);
        let key_hash = mix_block_hash(path_hash, block_index);
        let shard = &self.shards[Self::shard_index(key_hash)];
        let mut guard = shard.lock.write().unwrap_or_else(|e| e.into_inner());
        if let Some(idx) = Self::find_entry_index(&guard, key_hash, rel_path, block_index) {
            let removed = self.remove_entry_at_locked(&mut guard, idx);
            self.return_buffer(removed.data);
        }
    }

    pub fn remove_by_file(&self, rel_path: &str) {
        self.stat_cache.invalidate(rel_path);
        let rel_lower = normalize_rel_path_canonical(rel_path);
        let path_hash = hash_path_ci(&rel_lower);
        for shard in &self.shards {
            let mut guard = shard.lock.write().unwrap_or_else(|e| e.into_inner());
            let Some(blocks) = guard.keys_by_file.get(&rel_lower) else {
                continue;
            };
            let block_list: Vec<i64> = blocks.iter().copied().collect();
            for blk in block_list {
                let kh = mix_block_hash(path_hash, blk);
                if let Some(idx) = Self::find_entry_index(&guard, kh, &rel_lower, blk) {
                    let removed = self.remove_entry_at_locked(&mut guard, idx);
                    self.return_buffer(removed.data);
                }
            }
        }
    }

    pub fn truncate_file(&self, rel_path: &str, new_size: i64) {
        self.stat_cache.invalidate(rel_path);
        let new_size = new_size.max(0);
        let rel_lower = normalize_rel_path_canonical(rel_path);
        let path_hash = hash_path_ci(&rel_lower);
        let bsize = self.block_size as i64;

        for shard in &self.shards {
            let mut guard = shard.lock.write().unwrap_or_else(|e| e.into_inner());
            let Some(blocks) = guard.keys_by_file.get(&rel_lower) else {
                continue;
            };
            let block_list: Vec<i64> = blocks.iter().copied().collect();
            for blk in block_list {
                let kh = mix_block_hash(path_hash, blk);
                let Some(idx) = Self::find_entry_index(&guard, kh, &rel_lower, blk) else {
                    continue;
                };
                let block_start = blk.saturating_mul(bsize);
                if block_start >= new_size {
                    let removed = self.remove_entry_at_locked(&mut guard, idx);
                    self.return_buffer(removed.data);
                } else {
                    let max_valid = ((new_size - block_start) as usize).min(self.block_size);
                    let (is_dirty, shortened) = {
                        let e = &mut guard.entries[idx];
                        if e.valid_length > max_valid {
                            e.data[max_valid..e.valid_length].fill(0);
                            e.valid_length = max_valid;
                            (e.is_dirty, true)
                        } else {
                            (e.is_dirty, false)
                        }
                    };
                    if shortened && is_dirty {
                        Self::set_dirty_index_locked(
                            &mut guard,
                            &rel_lower,
                            blk,
                            max_valid,
                            self.block_size,
                        );
                        Self::recompute_dirty_max_locked(&mut guard, &rel_lower, self.block_size);
                    }
                }
            }
        }
    }

    pub fn rename_prefix(&self, old_rel_path: &str, new_rel_path: &str) {
        self.stat_cache.clear();
        let old_lower = normalize_rel_path_canonical(old_rel_path);
        let old_prefix_lower = format!("{}\\", old_lower.trim_end_matches('\\'));
        let new_display_trimmed = normalize_rel_path_preserve_case(new_rel_path);
        let new_display_base = new_display_trimmed.trim_end_matches('\\');

        let mut extracted: Vec<Entry> = Vec::new();
        for shard in &self.shards {
            let mut guard = shard.lock.write().unwrap_or_else(|e| e.into_inner());
            let matching_files: Vec<String> = guard
                .keys_by_file
                .keys()
                .filter(|k| **k == old_lower || k.starts_with(&old_prefix_lower))
                .cloned()
                .collect();

            for file_lower in matching_files {
                let blocks: Vec<i64> = guard
                    .keys_by_file
                    .get(&file_lower)
                    .map(|s| s.iter().copied().collect())
                    .unwrap_or_default();
                let path_hash = hash_path_ci(&file_lower);
                for blk in blocks {
                    let kh = mix_block_hash(path_hash, blk);
                    if let Some(idx) = Self::find_entry_index(&guard, kh, &file_lower, blk) {
                        let mut entry = self.remove_entry_at_locked(&mut guard, idx);
                        let next_display = if entry.rel_path_lower == old_lower {
                            new_display_trimmed.clone()
                        } else {
                            let prefix_chars = old_prefix_lower.chars().count();
                            let suffix: String = entry.rel_path_display.chars().skip(prefix_chars).collect();
                            format!("{new_display_base}\\{suffix}")
                        };
                        let next_lower = normalize_rel_path_canonical(&next_display);
                        let next_path_hash = hash_path_ci(&next_lower);
                        entry.rel_path_display = next_display;
                        entry.rel_path_lower = next_lower;
                        entry.key_hash = mix_block_hash(next_path_hash, entry.block_index);
                        extracted.push(entry);
                    }
                }
            }
        }

        for entry in extracted {
            let target_shard = &self.shards[Self::shard_index(entry.key_hash)];
            let mut guard = target_shard.lock.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing_idx) = Self::find_entry_index(
                &guard,
                entry.key_hash,
                &entry.rel_path_lower,
                entry.block_index,
            ) {
                let old = self.remove_entry_at_locked(&mut guard, existing_idx);
                self.return_buffer(old.data);
            }
            self.insert_entry_locked(&mut guard, entry);
        }
    }

    pub fn get_tracked_max_file_size(&self, rel_path: &str) -> i64 {
        if !self.has_dirty_blocks() {
            return 0;
        }
        let rel_lower = normalize_rel_path_canonical(rel_path);
        let mut max_end = 0i64;
        for shard in &self.shards {
            if shard.dirty_count_atomic.load(Ordering::Acquire) <= 0 {
                continue;
            }
            let guard = shard.lock.read().unwrap_or_else(|e| e.into_inner());
            if guard.dirty_count == 0 {
                continue;
            }
            if let Some(&shard_max) = guard.dirty_max_end_by_file.get(&rel_lower)
                && shard_max > max_end
            {
                max_end = shard_max;
            }
        }
        max_end
    }

    pub fn get_counts(&self) -> CacheCounts {
        let blocks = self.total_blocks.load(Ordering::Acquire).max(0);
        let dirty = self.total_dirty_count.load(Ordering::Acquire).max(0);
        CacheCounts {
            cached_blocks: blocks.min(i32::MAX as i64) as i32,
            used_bytes: blocks * (self.block_size as i64),
            dirty_blocks: dirty.min(i32::MAX as i64) as i32,
        }
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            let mut guard = shard.lock.write().unwrap_or_else(|e| e.into_inner());
            let entries = std::mem::take(&mut guard.entries);
            guard.buckets.clear();
            guard.keys_by_file.clear();
            guard.dirty_blocks_by_file.clear();
            guard.dirty_max_end_by_file.clear();
            guard.dirty_count = 0;
            shard.dirty_count_atomic.store(0, Ordering::Release);
            for e in entries {
                self.return_buffer(e.data);
            }
        }
        self.total_blocks.store(0, Ordering::Release);
        self.total_dirty_count.store(0, Ordering::Release);
        self.stat_cache.clear();
    }

    #[inline]
    pub fn update_stat_cache(
        &self,
        rel_path: &str,
        exists: bool,
        size: i64,
        last_write_utc_ticks: i64,
        cached_at_ticks: i64,
    ) {
        self.stat_cache
            .put(rel_path, exists, size, last_write_utc_ticks, cached_at_ticks);
    }

    #[inline]
    pub fn invalidate_stat_cache(&self, rel_path: &str) {
        self.stat_cache.invalidate(rel_path);
    }

    #[inline]
    pub fn clear_stat_cache(&self) {
        self.stat_cache.clear();
    }

    /// Combined engine-level fast-path read:
    /// 1) Looks up valid cached backing stat in native StatCache (zero allocations)
    /// 2) Computes effective size (with fast atomic skip when no dirty blocks exist)
    /// 3) Copies all requested blocks directly from L1 shards into `destination`
    /// Returns `handled = false` on any stat miss or L1 miss/stale so caller can safely run full L2/HDD fallback.
    pub fn try_fast_read_range(
        &self,
        rel_path: &str,
        offset: i64,
        destination: &mut [u8],
        now_ticks: i64,
        ttl_ticks: i64,
    ) -> FastReadRangeResult {
        if !self.is_enabled() || offset < 0 || destination.is_empty() || ttl_ticks <= 0 {
            return FastReadRangeResult::default();
        }

        let path_hash = hash_path_ci(rel_path);
        let Some(stat) = self.stat_cache.get_valid(path_hash, rel_path, now_ticks, ttl_ticks) else {
            return FastReadRangeResult::default();
        };

        let tracked_max = self.get_tracked_max_file_size(rel_path);
        let effective_size = stat.size.max(tracked_max);
        if (!stat.exists && effective_size == 0) || offset >= effective_size {
            return FastReadRangeResult {
                handled: true,
                bytes_read: 0,
                blocks_hit: 0,
                any_dirty: false,
            };
        }

        let to_read = destination.len().min((effective_size - offset) as usize);
        let bsize = self.block_size;
        let bsize_i64 = bsize as i64;
        let is_pow2 = bsize.is_power_of_two();
        let shift = bsize.trailing_zeros();
        let mask = (bsize - 1) as i64;

        let mut bytes_read = 0usize;
        let mut blocks_hit = 0i32;
        let mut any_dirty = false;

        while bytes_read < to_read {
            let pos = offset + bytes_read as i64;
            let (block_index, block_offset) = if is_pow2 {
                (pos >> shift, (pos & mask) as usize)
            } else {
                (pos / bsize_i64, (pos % bsize_i64) as usize)
            };
            let chunk = (to_read - bytes_read).min(bsize - block_offset);
            let key_hash = mix_block_hash(path_hash, block_index);
            let shard = &self.shards[Self::shard_index(key_hash)];

            let guard = shard.lock.read().unwrap_or_else(|e| e.into_inner());
            let Some(idx) = Self::find_entry_index(&guard, key_hash, rel_path, block_index) else {
                return FastReadRangeResult::default();
            };

            let e = &guard.entries[idx];
            if !e.is_dirty
                && (e.backing_file_size != stat.size
                    || e.backing_last_write_utc_ticks != stat.last_write_utc_ticks)
            {
                return FastReadRangeResult::default();
            }

            let cur_clock = shard.access_clock.load(Ordering::Relaxed);
            if e.last_access_stamp.load(Ordering::Relaxed) != cur_clock {
                let stamp = shard.access_clock.fetch_add(1, Ordering::Relaxed) + 1;
                e.last_access_stamp.store(stamp, Ordering::Relaxed);
                if (stamp & 15) == 0 {
                    e.last_access_utc_ticks
                        .store(now_dotnet_utc_ticks(), Ordering::Relaxed);
                }
            }

            let available = e.valid_length.saturating_sub(block_offset);
            let to_copy = chunk.min(available);
            let dest_slice = &mut destination[bytes_read..bytes_read + chunk];
            if to_copy > 0 {
                dest_slice[..to_copy]
                    .copy_from_slice(&e.data[block_offset..block_offset + to_copy]);
            }
            if to_copy < chunk {
                dest_slice[to_copy..].fill(0);
            }

            any_dirty |= e.is_dirty;
            blocks_hit += 1;
            bytes_read += chunk;
        }

        FastReadRangeResult {
            handled: true,
            bytes_read,
            blocks_hit,
            any_dirty,
        }
    }

    /// Multi-block Write-Back fast-path in-place patch for blocks already resident in L1 RAM.
    /// Returns `(bytes_written, blocks_patched)`. If a block is not in L1 (or is stale),
    /// stops cleanly at that block boundary so the caller can process the remaining tail normally.
    pub fn try_fast_write_range(
        &self,
        rel_path: &str,
        offset: i64,
        source: &[u8],
        now_ticks: i64,
        ttl_ticks: i64,
        ai_score: f64,
    ) -> (usize, i32) {
        if !self.is_enabled() || offset < 0 || source.is_empty() || ttl_ticks <= 0 {
            return (0, 0);
        }

        let path_hash = hash_path_ci(rel_path);
        let Some(stat) = self.stat_cache.get_valid(path_hash, rel_path, now_ticks, ttl_ticks) else {
            return (0, 0);
        };

        let bsize = self.block_size;
        let bsize_i64 = bsize as i64;
        let is_pow2 = bsize.is_power_of_two();
        let shift = bsize.trailing_zeros();
        let mask = (bsize - 1) as i64;

        let mut written = 0usize;
        let mut blocks_patched = 0i32;

        while written < source.len() {
            let pos = offset + written as i64;
            let (block_index, block_offset) = if is_pow2 {
                (pos >> shift, (pos & mask) as usize)
            } else {
                (pos / bsize_i64, (pos % bsize_i64) as usize)
            };
            let chunk = (source.len() - written).min(bsize - block_offset);
            let key_hash = mix_block_hash(path_hash, block_index);
            let shard = &self.shards[Self::shard_index(key_hash)];

            let mut guard = shard.lock.write().unwrap_or_else(|e| e.into_inner());
            let Some(idx) = Self::find_entry_index(&guard, key_hash, rel_path, block_index) else {
                break;
            };

            let stale = {
                let e = &guard.entries[idx];
                !e.is_dirty
                    && (e.backing_file_size != stat.size
                        || e.backing_last_write_utc_ticks != stat.last_write_utc_ticks)
            };
            if stale {
                let removed = self.remove_entry_at_locked(&mut guard, idx);
                self.return_buffer(removed.data);
                break;
            }

            let end = block_offset + chunk;
            let (was_dirty, new_valid_len, rel_lower) = {
                let e = &mut guard.entries[idx];
                e.data[block_offset..end].copy_from_slice(&source[written..written + chunk]);
                if end > e.valid_length {
                    e.valid_length = end;
                }
                let wd = e.is_dirty;
                e.is_dirty = true;
                let stamp = shard.access_clock.fetch_add(1, Ordering::Relaxed) + 1;
                e.last_access_stamp.store(stamp, Ordering::Relaxed);
                if (stamp & 15) == 0 {
                    e.last_access_utc_ticks
                        .store(now_dotnet_utc_ticks(), Ordering::Relaxed);
                }
                if ai_score > e.ai_score {
                    e.ai_score = ai_score;
                }
                (wd, e.valid_length, e.rel_path_lower.clone())
            };

            if !was_dirty {
                guard.dirty_count += 1;
                shard.dirty_count_atomic.fetch_add(1, Ordering::Release);
                self.total_dirty_count.fetch_add(1, Ordering::Release);
            }
            Self::set_dirty_index_locked(&mut guard, &rel_lower, block_index, new_valid_len, bsize);

            written += chunk;
            blocks_patched += 1;
        }

        (written, blocks_patched)
    }
}

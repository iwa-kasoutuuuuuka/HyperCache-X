use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::hash::FxHashMap;

pub const VOL_PAGE_SIZE: usize = 65536;
const VOL_PAGE_SHIFT: u32 = 16;
const VOL_PAGE_MASK: u64 = (VOL_PAGE_SIZE as u64) - 1;
const MAX_POOLED_PAGES: usize = 512; // 32 MB bounded native reuse pool

struct FileData {
    pages: Vec<Box<[u8; VOL_PAGE_SIZE]>>,
}

pub struct NativeVolumeStore {
    max_pages: i64,
    allocated_pages: AtomicI64,
    next_file_id: AtomicU64,
    files: RwLock<FxHashMap<u64, Arc<RwLock<FileData>>>>,
    page_pool: Mutex<Vec<Box<[u8; VOL_PAGE_SIZE]>>>,
}

impl NativeVolumeStore {
    pub fn new(capacity_bytes: i64) -> Self {
        let max_pages = (capacity_bytes / (VOL_PAGE_SIZE as i64)).max(1);
        Self {
            max_pages,
            allocated_pages: AtomicI64::new(0),
            next_file_id: AtomicU64::new(1),
            files: RwLock::new(FxHashMap::default()),
            page_pool: Mutex::new(Vec::with_capacity(64)),
        }
    }

    #[inline]
    pub fn max_pages(&self) -> i64 {
        self.max_pages
    }

    #[inline]
    pub fn allocated_pages(&self) -> i64 {
        self.allocated_pages.load(Ordering::Acquire).max(0)
    }

    #[inline]
    fn rent_zeroed_page(&self) -> Box<[u8; VOL_PAGE_SIZE]> {
        if let Ok(mut pool) = self.page_pool.lock()
            && let Some(page) = pool.pop()
        {
            return page;
        }
        // Allocate zeroed 64KB page directly on native heap (outside .NET GC)
        vec![0u8; VOL_PAGE_SIZE]
            .into_boxed_slice()
            .try_into()
            .unwrap()
    }

    #[inline]
    fn return_page(&self, mut page: Box<[u8; VOL_PAGE_SIZE]>) {
        if let Ok(mut pool) = self.page_pool.lock()
            && pool.len() < MAX_POOLED_PAGES
        {
            page.fill(0);
            pool.push(page);
        }
    }

    #[inline]
    fn reserve_pages(&self, delta: i64) -> bool {
        if delta <= 0 {
            return true;
        }
        loop {
            let cur = self.allocated_pages.load(Ordering::Acquire);
            let next = cur.saturating_add(delta);
            if next > self.max_pages {
                return false;
            }
            if self
                .allocated_pages
                .compare_exchange(cur, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
    }

    #[inline]
    fn release_pages(&self, delta: i64) {
        if delta <= 0 {
            return;
        }
        loop {
            let cur = self.allocated_pages.load(Ordering::Acquire);
            let next = (cur - delta).max(0);
            if self
                .allocated_pages
                .compare_exchange(cur, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
        }
    }

    pub fn create_file(&self) -> u64 {
        let id = self.next_file_id.fetch_add(1, Ordering::Relaxed);
        let entry = Arc::new(RwLock::new(FileData { pages: Vec::new() }));
        let mut guard = self.files.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(id, entry);
        id
    }

    #[inline]
    fn get_file(&self, file_id: u64) -> Option<Arc<RwLock<FileData>>> {
        let guard = self.files.read().unwrap_or_else(|e| e.into_inner());
        guard.get(&file_id).cloned()
    }

    pub fn remove_file(&self, file_id: u64) {
        let removed = {
            let mut guard = self.files.write().unwrap_or_else(|e| e.into_inner());
            guard.remove(&file_id)
        };
        if let Some(file_arc) = removed {
            let mut fguard = file_arc.write().unwrap_or_else(|e| e.into_inner());
            let count = fguard.pages.len() as i64;
            for page in fguard.pages.drain(..) {
                self.return_page(page);
            }
            self.release_pages(count);
        }
    }

    /// Reads up to `dst.len()` bytes starting at `offset` bounded by `file_size`.
    /// Returns bytes copied (0 if offset >= file_size).
    pub fn read(&self, file_id: u64, offset: u64, file_size: u64, dst: &mut [u8]) -> usize {
        if dst.is_empty() || offset >= file_size {
            return 0;
        }
        let Some(file_arc) = self.get_file(file_id) else {
            return 0;
        };
        let to_read = (file_size - offset).min(dst.len() as u64) as usize;
        let fguard = file_arc.read().unwrap_or_else(|e| e.into_inner());

        let mut copied = 0usize;
        while copied < to_read {
            let pos = offset + copied as u64;
            let page_idx = (pos >> VOL_PAGE_SHIFT) as usize;
            let page_off = (pos & VOL_PAGE_MASK) as usize;
            let chunk = (to_read - copied).min(VOL_PAGE_SIZE - page_off);

            if page_idx < fguard.pages.len() {
                dst[copied..copied + chunk]
                    .copy_from_slice(&fguard.pages[page_idx][page_off..page_off + chunk]);
            } else {
                dst[copied..copied + chunk].fill(0);
            }
            copied += chunk;
        }
        copied
    }

    /// Writes `src` at `offset`. Automatically allocates pages within volume capacity.
    /// Returns `Ok(written_len)` or `Err(())` on out-of-space.
    pub fn write(&self, file_id: u64, offset: u64, src: &[u8]) -> Result<usize, ()> {
        if src.is_empty() {
            return Ok(0);
        }
        let Some(file_arc) = self.get_file(file_id) else {
            return Err(());
        };
        let new_end = offset.checked_add(src.len() as u64).ok_or(())?;
        let required_pages = ((new_end + VOL_PAGE_MASK) >> VOL_PAGE_SHIFT) as usize;

        let mut fguard = file_arc.write().unwrap_or_else(|e| e.into_inner());
        if required_pages > fguard.pages.len() {
            let delta = (required_pages - fguard.pages.len()) as i64;
            if !self.reserve_pages(delta) {
                return Err(());
            }
            fguard.pages.reserve(delta as usize);
            while fguard.pages.len() < required_pages {
                fguard.pages.push(self.rent_zeroed_page());
            }
        }

        let mut written = 0usize;
        while written < src.len() {
            let pos = offset + written as u64;
            let page_idx = (pos >> VOL_PAGE_SHIFT) as usize;
            let page_off = (pos & VOL_PAGE_MASK) as usize;
            let chunk = (src.len() - written).min(VOL_PAGE_SIZE - page_off);
            fguard.pages[page_idx][page_off..page_off + chunk]
                .copy_from_slice(&src[written..written + chunk]);
            written += chunk;
        }
        Ok(written)
    }

    /// Resizes backing pages for `target_bytes` and zeroes trailing bytes if `zero_tail_from` is specified.
    pub fn resize(
        &self,
        file_id: u64,
        target_bytes: u64,
        zero_tail_from: Option<u64>,
    ) -> Result<(), ()> {
        let Some(file_arc) = self.get_file(file_id) else {
            return Err(());
        };
        let target_pages = if target_bytes == 0 {
            0usize
        } else {
            ((target_bytes + VOL_PAGE_MASK) >> VOL_PAGE_SHIFT) as usize
        };

        let mut fguard = file_arc.write().unwrap_or_else(|e| e.into_inner());
        if target_pages > fguard.pages.len() {
            let delta = (target_pages - fguard.pages.len()) as i64;
            if !self.reserve_pages(delta) {
                return Err(());
            }
            fguard.pages.reserve(delta as usize);
            while fguard.pages.len() < target_pages {
                fguard.pages.push(self.rent_zeroed_page());
            }
        } else if target_pages < fguard.pages.len() {
            let removed_count = (fguard.pages.len() - target_pages) as i64;
            for page in fguard.pages.drain(target_pages..) {
                self.return_page(page);
            }
            self.release_pages(removed_count);
        }

        if let Some(new_size) = zero_tail_from
            && new_size > 0
        {
            let last_page_idx = ((new_size - 1) >> VOL_PAGE_SHIFT) as usize;
            let used_in_last = (new_size - ((last_page_idx as u64) << VOL_PAGE_SHIFT)) as usize;
            if last_page_idx < fguard.pages.len() && used_in_last < VOL_PAGE_SIZE {
                fguard.pages[last_page_idx][used_in_last..VOL_PAGE_SIZE].fill(0);
            }
        }

        Ok(())
    }

    pub fn clear(&self) {
        let old_files = {
            let mut guard = self.files.write().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for (_, file_arc) in old_files {
            let mut fguard = file_arc.write().unwrap_or_else(|e| e.into_inner());
            for page in fguard.pages.drain(..) {
                self.return_page(page);
            }
        }
        self.allocated_pages.store(0, Ordering::Release);
    }
}

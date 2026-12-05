use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;

use crate::ram_cache::{RamBlockSnapshot, ShardedRamCache};
use crate::volume_store::NativeVolumeStore;
use crate::winfsp_bridge::probe_winfsp_version;

#[repr(C)]
pub struct HcxCacheCounts {
    pub cached_blocks: i32,
    pub dirty_blocks: i32,
    pub used_bytes: i64,
}

#[repr(C)]
pub struct HcxBlockView {
    pub rel_path_ptr: *const u8,
    pub rel_path_len: usize,
    pub block_index: i64,
    pub data_ptr: *const u8,
    pub valid_length: usize,
    pub is_dirty: u8,
    pub backing_file_size: i64,
    pub backing_last_write_utc_ticks: i64,
    pub last_access_utc_ticks: i64,
    pub ai_score: f64,
}

pub type EvictDirtyCallback = extern "C" fn(
    user_ctx: *mut c_void,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
    block_index: i64,
    data_ptr: *const u8,
    valid_length: usize,
);

pub type BlockViewCallback = extern "C" fn(user_ctx: *mut c_void, view: *const HcxBlockView);

#[inline]
unsafe fn slice_to_str<'a>(ptr: *const u8, len: usize) -> Option<&'a str> {
    if len == 0 {
        return Some("");
    }
    if ptr.is_null() {
        return None;
    }
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };
    std::str::from_utf8(bytes).ok()
}

#[inline]
fn snapshot_to_view(snap: &RamBlockSnapshot) -> HcxBlockView {
    HcxBlockView {
        rel_path_ptr: snap.relative_path.as_ptr(),
        rel_path_len: snap.relative_path.len(),
        block_index: snap.block_index,
        data_ptr: snap.data.as_ptr(),
        valid_length: snap.valid_length,
        is_dirty: if snap.is_dirty { 1 } else { 0 },
        backing_file_size: snap.backing_file_size,
        backing_last_write_utc_ticks: snap.backing_last_write_utc_ticks,
        last_access_utc_ticks: snap.last_access_utc_ticks,
        ai_score: snap.ai_score,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn hcx_native_abi_version() -> u32 {
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn hcx_ram_create(max_size_bytes: i64, block_size: i32) -> *mut ShardedRamCache {
    catch_unwind(|| {
        let cache = Box::new(ShardedRamCache::new(max_size_bytes, block_size.max(4096) as usize));
        Box::into_raw(cache)
    })
    .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_destroy(handle: *mut ShardedRamCache) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        drop(Box::from_raw(handle));
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_get_block_size(handle: *const ShardedRamCache) -> i32 {
    if handle.is_null() {
        return 0;
    }
    unsafe { (*handle).block_size() as i32 }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_get_max_blocks(handle: *const ShardedRamCache) -> i32 {
    if handle.is_null() {
        return 0;
    }
    unsafe { (*handle).max_blocks() as i32 }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_has_dirty_blocks(handle: *const ShardedRamCache) -> i32 {
    if handle.is_null() {
        return 0;
    }
    if unsafe { (*handle).has_dirty_blocks() } {
        1
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_try_read_slice(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
    block_index: i64,
    block_offset: i32,
    dst_ptr: *mut u8,
    dst_len: usize,
    current_backing_size: i64,
    current_backing_ticks: i64,
    out_bytes_copied: *mut i32,
    out_is_dirty: *mut u8,
    out_invalidated_stale: *mut u8,
) -> i32 {
    if handle.is_null() || block_offset < 0 {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| unsafe {
        let Some(rel_path) = slice_to_str(rel_path_ptr, rel_path_len) else {
            return 0;
        };
        let dst = if dst_len == 0 || dst_ptr.is_null() {
            &mut []
        } else {
            slice::from_raw_parts_mut(dst_ptr, dst_len)
        };
        let res = (*handle).try_read_slice(
            rel_path,
            block_index,
            block_offset as usize,
            dst,
            current_backing_size,
            current_backing_ticks,
        );
        if !out_bytes_copied.is_null() {
            *out_bytes_copied = res.bytes_copied as i32;
        }
        if !out_is_dirty.is_null() {
            *out_is_dirty = if res.is_dirty { 1 } else { 0 };
        }
        if !out_invalidated_stale.is_null() {
            *out_invalidated_stale = if res.invalidated_stale { 1 } else { 0 };
        }
        if res.hit { 1 } else { 0 }
    }))
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_put(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
    block_index: i64,
    data_ptr: *const u8,
    data_len: usize,
    valid_length: i32,
    is_dirty: u8,
    backing_size: i64,
    backing_ticks: i64,
    ai_score: f64,
    on_evict_dirty: Option<EvictDirtyCallback>,
    on_evict_clean: Option<BlockViewCallback>,
    on_evicted_return: Option<BlockViewCallback>,
    user_ctx: *mut c_void,
) -> i32 {
    if handle.is_null() || valid_length < 0 {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| unsafe {
        let Some(rel_path) = slice_to_str(rel_path_ptr, rel_path_len) else {
            return 0;
        };
        let data = if data_len == 0 || data_ptr.is_null() {
            &[]
        } else {
            slice::from_raw_parts(data_ptr, data_len)
        };
        let evicted = (*handle).put(
            rel_path,
            block_index,
            data,
            valid_length as usize,
            is_dirty != 0,
            backing_size,
            backing_ticks,
            ai_score,
            |ev_path, ev_blk, ev_data| {
                if let Some(cb) = on_evict_dirty {
                    cb(
                        user_ctx,
                        ev_path.as_ptr(),
                        ev_path.len(),
                        ev_blk,
                        ev_data.as_ptr(),
                        ev_data.len(),
                    );
                }
            },
            |ev_snap| {
                if let Some(cb) = on_evict_clean {
                    let view = snapshot_to_view(ev_snap);
                    cb(user_ctx, &view as *const HcxBlockView);
                }
            },
        );
        if let Some(snap) = evicted {
            if let Some(cb) = on_evicted_return {
                let view = snapshot_to_view(&snap);
                cb(user_ctx, &view as *const HcxBlockView);
            }
            return 1;
        }
        0
    }))
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_try_patch_for_write(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
    block_index: i64,
    block_offset: i32,
    patch_ptr: *const u8,
    patch_len: usize,
    backing_size: i64,
    backing_ticks: i64,
    ai_score: f64,
    mark_dirty: u8,
) -> i32 {
    if handle.is_null() || block_offset < 0 {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| unsafe {
        let Some(rel_path) = slice_to_str(rel_path_ptr, rel_path_len) else {
            return 0;
        };
        let patch = if patch_len == 0 || patch_ptr.is_null() {
            &[]
        } else {
            slice::from_raw_parts(patch_ptr, patch_len)
        };
        let ok = (*handle).try_patch_or_get_for_write(
            rel_path,
            block_index,
            block_offset as usize,
            patch,
            backing_size,
            backing_ticks,
            ai_score,
            mark_dirty != 0,
        );
        if ok { 1 } else { 0 }
    }))
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_snapshot_entries(
    handle: *const ShardedRamCache,
    filter_rel_path_ptr: *const u8,
    filter_rel_path_len: usize,
    has_filter: u8,
    dirty_only: u8,
    on_entry: Option<BlockViewCallback>,
    user_ctx: *mut c_void,
) {
    if handle.is_null() {
        return;
    }
    let Some(cb) = on_entry else {
        return;
    };
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        let filter = if has_filter != 0 {
            slice_to_str(filter_rel_path_ptr, filter_rel_path_len)
        } else {
            None
        };
        let entries = (*handle).snapshot_entries(filter, dirty_only != 0);
        for snap in &entries {
            let view = snapshot_to_view(snap);
            cb(user_ctx, &view as *const HcxBlockView);
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_mark_clean(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
    block_index: i64,
    new_backing_size: i64,
    new_backing_ticks: i64,
) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(rel_path) = slice_to_str(rel_path_ptr, rel_path_len) {
            (*handle).mark_clean(rel_path, block_index, new_backing_size, new_backing_ticks);
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_update_backing_meta(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
    new_backing_size: i64,
    new_backing_ticks: i64,
) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(rel_path) = slice_to_str(rel_path_ptr, rel_path_len) {
            (*handle).update_backing_metadata_for_file(rel_path, new_backing_size, new_backing_ticks);
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_remove(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
    block_index: i64,
) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(rel_path) = slice_to_str(rel_path_ptr, rel_path_len) {
            (*handle).remove(rel_path, block_index);
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_remove_by_file(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(rel_path) = slice_to_str(rel_path_ptr, rel_path_len) {
            (*handle).remove_by_file(rel_path);
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_truncate_file(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
    new_size: i64,
) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(rel_path) = slice_to_str(rel_path_ptr, rel_path_len) {
            (*handle).truncate_file(rel_path, new_size);
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_rename_prefix(
    handle: *const ShardedRamCache,
    old_rel_path_ptr: *const u8,
    old_rel_path_len: usize,
    new_rel_path_ptr: *const u8,
    new_rel_path_len: usize,
) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let (Some(old_p), Some(new_p)) = (
            slice_to_str(old_rel_path_ptr, old_rel_path_len),
            slice_to_str(new_rel_path_ptr, new_rel_path_len),
        ) {
            (*handle).rename_prefix(old_p, new_p);
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_get_tracked_max_file_size(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
) -> i64 {
    if handle.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| unsafe {
        match slice_to_str(rel_path_ptr, rel_path_len) {
            Some(rel_path) => (*handle).get_tracked_max_file_size(rel_path),
            None => 0,
        }
    }))
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_get_counts(
    handle: *const ShardedRamCache,
    out_counts: *mut HcxCacheCounts,
) {
    if handle.is_null() || out_counts.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        let c = (*handle).get_counts();
        *out_counts = HcxCacheCounts {
            cached_blocks: c.cached_blocks,
            dirty_blocks: c.dirty_blocks,
            used_bytes: c.used_bytes,
        };
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_clear(handle: *const ShardedRamCache) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        (*handle).clear();
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_update_stat_cache(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
    exists: u8,
    size: i64,
    last_write_utc_ticks: i64,
    cached_at_ticks: i64,
) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(rel_path) = slice_to_str(rel_path_ptr, rel_path_len) {
            (*handle).update_stat_cache(
                rel_path,
                exists != 0,
                size,
                last_write_utc_ticks,
                cached_at_ticks,
            );
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_invalidate_stat_cache(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(rel_path) = slice_to_str(rel_path_ptr, rel_path_len) {
            (*handle).invalidate_stat_cache(rel_path);
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_clear_stat_cache(handle: *const ShardedRamCache) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        (*handle).clear_stat_cache();
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_try_fast_read_range(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
    offset: i64,
    dst_ptr: *mut u8,
    dst_len: usize,
    now_ticks: i64,
    ttl_ticks: i64,
    out_bytes_read: *mut i32,
    out_blocks_hit: *mut i32,
    out_any_dirty: *mut u8,
) -> i32 {
    if handle.is_null() || offset < 0 {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| unsafe {
        let Some(rel_path) = slice_to_str(rel_path_ptr, rel_path_len) else {
            return 0;
        };
        let dst = if dst_len == 0 || dst_ptr.is_null() {
            &mut []
        } else {
            slice::from_raw_parts_mut(dst_ptr, dst_len)
        };
        let res = (*handle).try_fast_read_range(rel_path, offset, dst, now_ticks, ttl_ticks);
        if !out_bytes_read.is_null() {
            *out_bytes_read = res.bytes_read as i32;
        }
        if !out_blocks_hit.is_null() {
            *out_blocks_hit = res.blocks_hit;
        }
        if !out_any_dirty.is_null() {
            *out_any_dirty = if res.any_dirty { 1 } else { 0 };
        }
        if res.handled { 1 } else { 0 }
    }))
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_ram_try_fast_write_range(
    handle: *const ShardedRamCache,
    rel_path_ptr: *const u8,
    rel_path_len: usize,
    offset: i64,
    src_ptr: *const u8,
    src_len: usize,
    now_ticks: i64,
    ttl_ticks: i64,
    ai_score: f64,
    out_blocks_patched: *mut i32,
) -> i32 {
    if handle.is_null() || offset < 0 || src_len == 0 || src_ptr.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| unsafe {
        let Some(rel_path) = slice_to_str(rel_path_ptr, rel_path_len) else {
            return 0;
        };
        let src = slice::from_raw_parts(src_ptr, src_len);
        let (written, blocks) =
            (*handle).try_fast_write_range(rel_path, offset, src, now_ticks, ttl_ticks, ai_score);
        if !out_blocks_patched.is_null() {
            *out_blocks_patched = blocks;
        }
        written as i32
    }))
    .unwrap_or(0)
}

// ============================================================================
// Phase 4: Native RAM Volume Store (off-GC 64KB page store) + WinFsp probe FFI
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn hcx_vol_create(capacity_bytes: i64) -> *mut NativeVolumeStore {
    catch_unwind(|| Box::into_raw(Box::new(NativeVolumeStore::new(capacity_bytes))))
        .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_vol_destroy(handle: *mut NativeVolumeStore) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        drop(Box::from_raw(handle));
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_vol_create_file(handle: *const NativeVolumeStore) -> u64 {
    if handle.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| unsafe { (*handle).create_file() })).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_vol_remove_file(handle: *const NativeVolumeStore, file_id: u64) {
    if handle.is_null() || file_id == 0 {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        (*handle).remove_file(file_id);
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_vol_read(
    handle: *const NativeVolumeStore,
    file_id: u64,
    offset: u64,
    file_size: u64,
    dst_ptr: *mut u8,
    dst_len: usize,
) -> i32 {
    if handle.is_null() || file_id == 0 || dst_len == 0 || dst_ptr.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| unsafe {
        let dst = slice::from_raw_parts_mut(dst_ptr, dst_len);
        (*handle).read(file_id, offset, file_size, dst) as i32
    }))
    .unwrap_or(0)
}

/// Returns written bytes (>= 0) on success, or -1 on out-of-space / error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_vol_write(
    handle: *const NativeVolumeStore,
    file_id: u64,
    offset: u64,
    src_ptr: *const u8,
    src_len: usize,
) -> i32 {
    if handle.is_null() || file_id == 0 {
        return -1;
    }
    if src_len == 0 {
        return 0;
    }
    if src_ptr.is_null() {
        return -1;
    }
    catch_unwind(AssertUnwindSafe(|| unsafe {
        let src = slice::from_raw_parts(src_ptr, src_len);
        match (*handle).write(file_id, offset, src) {
            Ok(n) => n as i32,
            Err(()) => -1,
        }
    }))
    .unwrap_or(-1)
}

/// Returns 1 on success, 0 on out-of-space / error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_vol_resize(
    handle: *const NativeVolumeStore,
    file_id: u64,
    target_bytes: u64,
    has_zero_tail: u8,
    zero_tail_from: u64,
) -> i32 {
    if handle.is_null() || file_id == 0 {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| unsafe {
        let zt = if has_zero_tail != 0 {
            Some(zero_tail_from)
        } else {
            None
        };
        if (*handle).resize(file_id, target_bytes, zt).is_ok() {
            1
        } else {
            0
        }
    }))
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_vol_clear(handle: *const NativeVolumeStore) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        (*handle).clear();
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_vol_get_allocated_pages(handle: *const NativeVolumeStore) -> i64 {
    if handle.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| unsafe { (*handle).allocated_pages() })).unwrap_or(0)
}

/// Probes `winfsp-x64.dll` via native LoadLibraryW/GetProcAddress.
/// Returns 1 on success and writes major/minor version; 0 if unavailable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hcx_winfsp_probe_version(
    dll_path_ptr: *const u8,
    dll_path_len: usize,
    out_major: *mut u16,
    out_minor: *mut u16,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        let path_opt = if dll_path_len == 0 || dll_path_ptr.is_null() {
            None
        } else {
            slice_to_str(dll_path_ptr, dll_path_len)
        };
        if let Some((maj, min)) = probe_winfsp_version(path_opt) {
            if !out_major.is_null() {
                *out_major = maj;
            }
            if !out_minor.is_null() {
                *out_minor = min;
            }
            1
        } else {
            0
        }
    }))
    .unwrap_or(0)
}

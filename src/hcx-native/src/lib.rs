pub mod ffi;
pub mod hash;
pub mod ram_cache;
pub mod stat_cache;
pub mod volume_store;
pub mod winfsp_bridge;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;
    use std::time::Instant;

    use crate::ram_cache::ShardedRamCache;

    #[test]
    fn basic_put_read_patch_and_stale_invalidation() {
        let cache = ShardedRamCache::new(64 * 1024 * 16, 65536);
        let data = vec![0xABu8; 65536];
        cache.put("Dir/FileA.bin", 0, &data, 65536, false, 65536, 1000, 2.0, |_, _, _| {}, |_| {});

        // Case-insensitive & slash-normalized lookup
        let mut out = vec![0u8; 4096];
        let r = cache.try_read_slice("\\dir\\filea.bin", 0, 1024, &mut out, 65536, 1000);
        assert!(r.hit);
        assert_eq!(r.bytes_copied, 4096);
        assert!(!r.is_dirty);
        assert!(out.iter().all(|&b| b == 0xAB));

        // Patch in-place as dirty
        let patch = vec![0xCDu8; 512];
        assert!(cache.try_patch_or_get_for_write("dir\\filea.bin", 0, 1024, &patch, 65536, 1000, 3.0, true));
        assert!(cache.has_dirty_blocks());
        assert_eq!(cache.get_tracked_max_file_size("DIR\\FILEA.BIN"), 65536);

        let r2 = cache.try_read_slice("dir\\filea.bin", 0, 1024, &mut out, 65536, 9999);
        assert!(r2.hit);
        assert!(r2.is_dirty);
        assert!(out[..512].iter().all(|&b| b == 0xCD));

        // Mark clean and verify stale invalidation on backing mismatch
        cache.mark_clean("dir\\filea.bin", 0, 65536, 2000);
        assert!(!cache.has_dirty_blocks());
        let r3 = cache.try_read_slice("dir\\filea.bin", 0, 0, &mut out, 65536, 3000);
        assert!(!r3.hit);
        assert!(r3.invalidated_stale);
    }

    #[test]
    fn truncate_and_rename_prefix() {
        let cache = ShardedRamCache::new(64 * 1024 * 32, 65536);
        let b0 = vec![1u8; 65536];
        let b1 = vec![2u8; 65536];
        cache.put("folder\\sub\\a.dat", 0, &b0, 65536, true, 0, 0, 1.0, |_, _, _| {}, |_| {});
        cache.put("folder\\sub\\a.dat", 1, &b1, 65536, true, 0, 0, 1.0, |_, _, _| {}, |_| {});
        assert_eq!(cache.get_tracked_max_file_size("folder\\sub\\a.dat"), 131072);

        cache.truncate_file("folder\\sub\\a.dat", 70000);
        assert_eq!(cache.get_tracked_max_file_size("folder\\sub\\a.dat"), 70000);

        cache.rename_prefix("folder\\sub", "renamed\\dir");
        assert_eq!(cache.get_tracked_max_file_size("folder\\sub\\a.dat"), 0);
        assert_eq!(cache.get_tracked_max_file_size("renamed\\dir\\a.dat"), 70000);

        let mut buf = vec![0u8; 8192];
        let r = cache.try_read_slice("renamed\\dir\\a.dat", 1, 0, &mut buf, 0, 0);
        assert!(r.hit);
        assert_eq!(r.bytes_copied, 70000 - 65536);
    }

    #[test]
    fn eviction_respects_capacity_and_invokes_callbacks() {
        let cache = ShardedRamCache::new(65536 * 4, 65536);
        let mut clean_evictions = 0usize;
        let payload = vec![0x55u8; 65536];
        for i in 0..32 {
            cache.put(
                &format!("f_{i}.bin"),
                i,
                &payload,
                65536,
                false,
                65536,
                100,
                1.0,
                |_, _, _| {},
                |_| clean_evictions += 1,
            );
        }
        let counts = cache.get_counts();
        assert!(counts.cached_blocks <= 4, "cached_blocks={}", counts.cached_blocks);
        assert!(clean_evictions > 0);
    }

    #[test]
    fn parallel_16_threads_read_write_integrity() {
        let cache = Arc::new(ShardedRamCache::new(65536 * 64, 65536));
        for b in 0..32i64 {
            let data = vec![(b as u8).wrapping_add(1); 65536];
            cache.put("parallel.bin", b, &data, 65536, false, 32 * 65536, 777, 2.0, |_, _, _| {}, |_| {});
        }

        let mut handles = Vec::new();
        for t in 0..16usize {
            let c = Arc::clone(&cache);
            handles.push(thread::spawn(move || {
                let mut buf = vec![0u8; 4096];
                for i in 0..2000usize {
                    let b = ((i + t * 3) % 32) as i64;
                    let res = c.try_read_slice("parallel.bin", b, 0, &mut buf, 32 * 65536, 777);
                    assert!(res.hit);
                    assert_eq!(res.bytes_copied, 4096);
                    let expected = (b as u8).wrapping_add(1);
                    assert!(buf.iter().all(|&x| x == expected));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn microbench_l1_4kb_read_100k() {
        let cache = ShardedRamCache::new(64 * 1024 * 1024, 65536);
        let payload = vec![0x42u8; 65536];
        cache.put("l1_hot.bin", 0, &payload, 65536, false, 65536 * 4, 12345, 5.0, |_, _, _| {}, |_| {});

        let mut buf = vec![0u8; 4096];
        let iters = 100_000usize;
        let start = Instant::now();
        for i in 0..iters {
            let off = (i & 3) * 4096;
            let r = cache.try_read_slice("l1_hot.bin", 0, off, &mut buf, 65536 * 4, 12345);
            assert!(r.hit);
        }
        let elapsed = start.elapsed();
        let mb = (iters as f64 * 4096.0) / (1024.0 * 1024.0);
        let mbps = mb / elapsed.as_secs_f64();
        let iops = iters as f64 / elapsed.as_secs_f64();
        println!(
            "[Rust L1 4KB Read x{iters}] {:.2} ms | {:.1} MB/s | {:.0} IOPS",
            elapsed.as_secs_f64() * 1000.0,
            mbps,
            iops
        );
    }

    #[test]
    fn fast_read_range_multi_block_and_stat_ttl() {
        let cache = ShardedRamCache::new(65536 * 16, 65536);
        let b0 = vec![0x11u8; 65536];
        let b1 = vec![0x22u8; 65536];
        cache.put("multi.bin", 0, &b0, 65536, false, 131072, 500, 2.0, |_, _, _| {}, |_| {});
        cache.put("multi.bin", 1, &b1, 65536, false, 131072, 500, 2.0, |_, _, _| {}, |_| {});
        cache.update_stat_cache("multi.bin", true, 131072, 500, 1000);

        // Read spanning across block 0 and block 1
        let mut dst = vec![0u8; 8192];
        let res = cache.try_fast_read_range("MULTI.BIN", 65536 - 4096, &mut dst, 1050, 100);
        assert!(res.handled);
        assert_eq!(res.bytes_read, 8192);
        assert_eq!(res.blocks_hit, 2);
        assert!(dst[..4096].iter().all(|&x| x == 0x11));
        assert!(dst[4096..].iter().all(|&x| x == 0x22));

        // Expired stat cache falls back cleanly
        let expired = cache.try_fast_read_range("multi.bin", 0, &mut dst, 2000, 100);
        assert!(!expired.handled);

        // Invalidated stat cache falls back cleanly
        cache.update_stat_cache("multi.bin", true, 131072, 500, 2000);
        cache.invalidate_stat_cache("multi.bin");
        let inv = cache.try_fast_read_range("multi.bin", 0, &mut dst, 2001, 100);
        assert!(!inv.handled);
    }

    #[test]
    fn native_volume_store_read_write_resize_and_capacity() {
        use crate::volume_store::{NativeVolumeStore, VOL_PAGE_SIZE};

        let vol = NativeVolumeStore::new((VOL_PAGE_SIZE * 4) as i64);
        let fid = vol.create_file();
        assert_ne!(fid, 0);

        // Write across 2 pages
        let data = vec![0x77u8; VOL_PAGE_SIZE + 5000];
        assert_eq!(vol.write(fid, 1000, &data), Ok(data.len()));
        assert_eq!(vol.allocated_pages(), 2);

        let mut out = vec![0u8; data.len()];
        assert_eq!(vol.read(fid, 1000, 1000 + data.len() as u64, &mut out), data.len());
        assert_eq!(out, data);

        // Exceeding capacity returns Err
        let too_big = vec![1u8; VOL_PAGE_SIZE * 5];
        assert!(vol.write(fid, 0, &too_big).is_err());

        // Resize down + zero tail
        assert!(vol.resize(fid, 2000, Some(2000)).is_ok());
        assert_eq!(vol.allocated_pages(), 1);

        vol.remove_file(fid);
        assert_eq!(vol.allocated_pages(), 0);
    }

    #[test]
    fn fast_write_range_multi_block_patch_and_dirty_tracking() {
        let cache = ShardedRamCache::new(65536 * 16, 65536);
        let b0 = vec![0x10u8; 65536];
        let b1 = vec![0x20u8; 65536];
        cache.put("wfast.bin", 0, &b0, 65536, false, 131072, 500, 2.0, |_, _, _| {}, |_| {});
        cache.put("wfast.bin", 1, &b1, 65536, false, 131072, 500, 2.0, |_, _, _| {}, |_| {});
        cache.update_stat_cache("wfast.bin", true, 131072, 500, 1000);

        let patch = vec![0x99u8; 8192];
        let (written, blocks) = cache.try_fast_write_range("WFAST.BIN", 65536 - 4096, &patch, 1050, 100, 3.0);
        assert_eq!(written, 8192);
        assert_eq!(blocks, 2);
        assert!(cache.has_dirty_blocks());
        assert_eq!(cache.get_tracked_max_file_size("wfast.bin"), 131072);

        let mut verify = vec![0u8; 8192];
        let r = cache.try_fast_read_range("wfast.bin", 65536 - 4096, &mut verify, 1060, 100);
        assert!(r.handled);
        assert!(r.any_dirty);
        assert_eq!(verify, patch);
    }
}

using System;
using System.IO;
using System.Linq;
using System.Threading.Tasks;
using HCX.Core;
using HCX.VirtualFs;
using Xunit;

namespace HCX.Tests;

public sealed class NativeRustL1Tests : IDisposable
{
	private readonly string _tempRoot;
	private readonly string _targetDir;
	private readonly string _ssdDir;

	public NativeRustL1Tests()
	{
		_tempRoot = Path.Combine(Path.GetTempPath(), $"HCX_RustL1Tests_{Guid.NewGuid():N}");
		_targetDir = Path.Combine(_tempRoot, "hdd");
		_ssdDir = Path.Combine(_tempRoot, "ssd");
		Directory.CreateDirectory(_targetDir);
		Directory.CreateDirectory(_ssdDir);
	}

	public void Dispose()
	{
		try
		{
			if (Directory.Exists(_tempRoot))
			{
				Directory.Delete(_tempRoot, recursive: true);
			}
		}
		catch
		{
		}
	}

	[Fact]
	public void NativeLibrary_IsAvailable_AndRoundTripsPutReadPatchTruncateRename()
	{
		Assert.True(NativeRamCacheTier.IsNativeLibraryAvailable(), "hcx_native.dll must be available in test output.");

		const int blockSize = 65536;
		using NativeRamCacheTier tier = new NativeRamCacheTier(16L * blockSize, blockSize);
		Assert.True(tier.IsEnabled);

		byte[] b0 = Enumerable.Repeat((byte)0x5A, blockSize).ToArray();
		byte[] b1 = Enumerable.Repeat((byte)0xA5, blockSize).ToArray();
		BlockKey k0 = new BlockKey("sub/file.bin", 0);
		BlockKey k1 = new BlockKey("sub/file.bin", 1);

		tier.Put(k0, b0, blockSize, isDirty: true, backingSize: 0, backingTicks: 0, aiScore: 2.0);
		tier.Put(k1, b1, blockSize, isDirty: true, backingSize: 0, backingTicks: 0, aiScore: 2.0);
		Assert.True(tier.HasDirtyBlocks);
		Assert.Equal(2L * blockSize, tier.GetTrackedMaxFileSize("SUB\\FILE.BIN"));

		byte[] readBuf = new byte[4096];
		Assert.True(tier.TryReadSlice(k0, 1024, readBuf, 0, 0, out int copied, out bool dirty, out bool stale));
		Assert.Equal(4096, copied);
		Assert.True(dirty);
		Assert.False(stale);
		Assert.All(readBuf, v => Assert.Equal((byte)0x5A, v));

		// Patch
		byte[] patch = Enumerable.Repeat((byte)0xCC, 256).ToArray();
		Assert.True(tier.TryPatchOrGetForWrite(k0, 1024, patch, 0, 0, 3.0, markDirty: true));
		Assert.True(tier.TryReadSlice(k0, 1024, readBuf, 0, 0, out _, out _, out _));
		Assert.All(readBuf.Take(256), v => Assert.Equal((byte)0xCC, v));

		// Truncate & Rename
		tier.TruncateFile("sub\\file.bin", blockSize + 1000);
		Assert.Equal(blockSize + 1000, tier.GetTrackedMaxFileSize("sub\\file.bin"));

		tier.RenamePrefix("sub", "moved");
		Assert.Equal(0, tier.GetTrackedMaxFileSize("sub\\file.bin"));
		Assert.Equal(blockSize + 1000, tier.GetTrackedMaxFileSize("moved\\file.bin"));

		var snaps = tier.SnapshotEntries("moved\\file.bin", dirtyOnly: true);
		Assert.Equal(2, snaps.Count);
	}

	[Fact]
	public void HybridCacheEngine_WithNativeRustRam_ParallelReadsAndWriteBackSync_PreserveIntegrity()
	{
		Assert.True(NativeRamCacheTier.IsNativeLibraryAvailable());

		const int blockSize = 65536;
		const int totalBlocks = 32;
		string rel = "rust_hybrid.bin";
		string fullPath = Path.Combine(_targetDir, rel);
		byte[] seed = new byte[totalBlocks * blockSize];
		new Random(4242).NextBytes(seed);
		File.WriteAllBytes(fullPath, seed);

		using HybridCacheEngine engine = new HybridCacheEngine(new CacheOptions
		{
			TargetRootPath = _targetDir,
			SsdCacheDirectory = _ssdDir,
			L1BackendMode = L1BackendMode.NativeRustRam,
			RamCacheSizeBytes = 32L * blockSize,
			SsdCacheSizeBytes = 64L * blockSize,
			WritePolicy = WritePolicy.WriteBack,
			SequentialThreshold = 1000,
			SsdPromoteScore = 1.0,
			RamPromoteScore = 1.0
		});
		engine.Start();

		// Warm up L1
		byte[] warmup = new byte[blockSize];
		for (int b = 0; b < totalBlocks; b++)
		{
			Assert.Equal(blockSize, engine.ReadBlockRange(rel, (long)b * blockSize, warmup));
		}

		// 16-thread parallel reads hitting Native Rust L1
		Parallel.For(0, 16, t =>
		{
			byte[] local = new byte[blockSize];
			for (int i = 0; i < 64; i++)
			{
				int b = (i * 5 + t * 3) % totalBlocks;
				int read = engine.ReadBlockRange(rel, (long)b * blockSize, local);
				Assert.Equal(blockSize, read);
				Assert.True(local.AsSpan().SequenceEqual(seed.AsSpan(b * blockSize, blockSize)));
			}
		});

		// Write-Back + SyncAll verification
		byte[] writeData = new byte[blockSize];
		new Random(777).NextBytes(writeData);
		engine.WriteBlockRange(rel, 3L * blockSize, writeData);
		engine.SyncAll();

		byte[] onDisk = new byte[blockSize];
		using (FileStream fs = File.OpenRead(fullPath))
		{
			fs.Seek(3L * blockSize, SeekOrigin.Begin);
			fs.ReadExactly(onDisk, 0, blockSize);
		}
		Assert.True(onDisk.AsSpan().SequenceEqual(writeData));

		CacheStatsSnapshot snap = engine.GetStatsSnapshot();
		Assert.True(snap.RamHits >= 1024, $"Expected >=1024 RAM hits, got {snap.RamHits}");
	}

	[Fact]
	public void NativeRustRam_UnicodePath_WriteThrough_Truncate_Rename_And_EofBoundaries()
	{
		Assert.True(NativeRamCacheTier.IsNativeLibraryAvailable());

		const int blockSize = 65536;
		string rel = "日本語フォルダ\\テストデータ.bin";
		string fullPath = Path.Combine(_targetDir, rel);
		Directory.CreateDirectory(Path.GetDirectoryName(fullPath)!);

		byte[] seed = new byte[blockSize + 12345];
		new Random(31415).NextBytes(seed);
		File.WriteAllBytes(fullPath, seed);

		using HybridCacheEngine engine = new HybridCacheEngine(new CacheOptions
		{
			TargetRootPath = _targetDir,
			SsdCacheDirectory = _ssdDir,
			L1BackendMode = L1BackendMode.NativeRustRam,
			RamCacheSizeBytes = 16L * blockSize,
			SsdCacheSizeBytes = 32L * blockSize,
			WritePolicy = WritePolicy.WriteThrough,
			BackingStatCacheTtl = TimeSpan.FromSeconds(5),
			SequentialThreshold = 1000,
			SsdPromoteScore = 1.0,
			RamPromoteScore = 1.0
		});
		engine.Start();

		// 1. Read across block boundary (populates L1 + native StatCache)
		byte[] readAll = new byte[seed.Length];
		Assert.Equal(seed.Length, engine.ReadBlockRange(rel, 0, readAll));
		Assert.True(readAll.AsSpan().SequenceEqual(seed));

		// 2. Fast-path hit on second read + EOF boundary check
		byte[] readFast = new byte[seed.Length];
		Assert.Equal(seed.Length, engine.ReadBlockRange(rel, 0, readFast));
		Assert.True(readFast.AsSpan().SequenceEqual(seed));
		Assert.Equal(0, engine.ReadBlockRange(rel, seed.Length, new byte[64]));

		// 3. WriteThrough patch updates both backing file and L1/StatCache coherently
		byte[] patch = Enumerable.Repeat((byte)0x7E, 2048).ToArray();
		engine.WriteBlockRange(rel, blockSize - 1024, patch);
		byte[] verifyPatch = new byte[2048];
		Assert.Equal(2048, engine.ReadBlockRange(rel, blockSize - 1024, verifyPatch));
		Assert.True(verifyPatch.AsSpan().SequenceEqual(patch));

		// 4. Truncate updates backing file + L1 + StatCache coherently
		using (FileStream fs = new FileStream(fullPath, FileMode.Open, FileAccess.ReadWrite, FileShare.ReadWrite))
		{
			fs.SetLength(5000);
			engine.TruncateFile(rel, 5000, fs);
		}
		byte[] afterTrunc = new byte[10000];
		Assert.Equal(5000, engine.ReadBlockRange(rel, 0, afterTrunc));

		// 5. Rename prefix invalidates old path and serves new path
		string newRel = "移動後フォルダ\\テストデータ.bin";
		string newFull = Path.Combine(_targetDir, newRel);
		Directory.CreateDirectory(Path.GetDirectoryName(newFull)!);
		File.Move(fullPath, newFull);
		engine.NotifyRename("日本語フォルダ", "移動後フォルダ");

		byte[] afterMove = new byte[5000];
		Assert.Equal(5000, engine.ReadBlockRange(newRel, 0, afterMove));
		Assert.True(afterMove.AsSpan().SequenceEqual(seed.AsSpan(0, 5000)));
	}

	[Fact]
	public void InMemoryVolumeStore_UsesNativeRustPages_AndPreservesSaveLoadAndResize()
	{
		InMemoryVolumeStore store = new InMemoryVolumeStore(8L * 1024 * 1024, preferNativeRustPages: true);
		Assert.True(store.IsUsingNativeRustPages, "InMemoryVolumeStore should automatically use Rust off-GC pages when hcx_native.dll is present.");

		store.CreateEntryWithHandle("\\data.bin", isDirectory: false, attributes: 0, securityDescriptor: null, allocationSize: 0, out InMemoryNodeHandle handle);
		Assert.NotNull(handle);

		byte[] payload = new byte[65536 * 3 + 777];
		new Random(2026).NextBytes(payload);
		store.WriteFileByHandle(handle!, 0, payload, writeToEndOfFile: false, constrainedIo: false, out uint written);
		Assert.Equal((uint)payload.Length, written);
		Assert.True(store.GetStats().UsedBytes >= 4L * 65536);

		byte[] readBack = new byte[payload.Length];
		int got = store.ReadFileByHandle(handle!, 0, readBack, out bool eof);
		Assert.False(eof);
		Assert.Equal(payload.Length, got);
		Assert.True(readBack.AsSpan().SequenceEqual(payload));

		// SaveToDirectory & LoadFromDirectory roundtrip
		string snapDir = Path.Combine(_tempRoot, "ramdisk_snap");
		var saved = store.SaveToDirectory(snapDir);
		Assert.Equal(1, saved.FilesSaved);
		Assert.Equal(payload.Length, saved.BytesSaved);

		store.Clear();
		Assert.Equal(0, store.GetStats().UsedBytes);

		var loaded = store.LoadFromDirectory(snapDir);
		Assert.Equal(1, loaded.FilesLoaded);
		byte[] reloaded = new byte[payload.Length];
		Assert.Equal(payload.Length, store.ReadFile("\\data.bin", 0, reloaded, out _));
		Assert.True(reloaded.AsSpan().SequenceEqual(payload));
	}

	[Fact]
	public void HybridCacheEngine_NativeRustFastWrite_WithL2Present_PersistsAndRemainsCoherent()
	{
		Assert.True(NativeRamCacheTier.IsNativeLibraryAvailable());

		const int blockSize = 65536;
		string rel = "fast_write_coherence.bin";
		string fullPath = Path.Combine(_targetDir, rel);
		byte[] seed = new byte[blockSize * 3];
		new Random(555).NextBytes(seed);
		File.WriteAllBytes(fullPath, seed);

		using HybridCacheEngine engine = new HybridCacheEngine(new CacheOptions
		{
			TargetRootPath = _targetDir,
			SsdCacheDirectory = _ssdDir,
			L1BackendMode = L1BackendMode.NativeRustRam,
			RamCacheSizeBytes = 16L * blockSize,
			SsdCacheSizeBytes = 32L * blockSize,
			WritePolicy = WritePolicy.WriteBack,
			FlushInterval = TimeSpan.FromMinutes(10),
			BackingStatCacheTtl = TimeSpan.FromSeconds(5),
			SequentialThreshold = 1000,
			SsdPromoteScore = 1.0,
			RamPromoteScore = 1.0
		});
		engine.Start();

		// Warm up all 3 blocks into L1 + StatCache
		byte[] tmpBuf = new byte[blockSize];
		for (int b = 0; b < 3; b++)
		{
			engine.ReadBlockRange(rel, (long)b * blockSize, tmpBuf);
			engine.ReadBlockRange(rel, (long)b * blockSize, tmpBuf);
		}

		// Multi-block write spanning block 0 -> block 1 -> block 2 via Rust FastWriteRange
		byte[] patch = new byte[blockSize + 8192];
		new Random(888).NextBytes(patch);
		long patchOffset = blockSize - 4096;
		Assert.Equal(patch.Length, engine.WriteBlockRange(rel, patchOffset, patch));

		// Immediate read-back from L1 must match patched bytes
		byte[] readBack = new byte[patch.Length];
		Assert.Equal(patch.Length, engine.ReadBlockRange(rel, patchOffset, readBack));
		Assert.True(readBack.AsSpan().SequenceEqual(patch));

		// SyncAll and verify backing file on disk matches byte-for-byte
		engine.SyncAll();
		byte[] diskBytes = new byte[patch.Length];
		using (FileStream fs = File.OpenRead(fullPath))
		{
			fs.Seek(patchOffset, SeekOrigin.Begin);
			fs.ReadExactly(diskBytes, 0, diskBytes.Length);
		}
		Assert.True(diskBytes.AsSpan().SequenceEqual(patch));
	}
}

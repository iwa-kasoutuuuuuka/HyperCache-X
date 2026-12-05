using System;
using System.Buffers;
using System.Collections.Generic;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

namespace HCX.Core;

/// <summary>
/// Tier-1 (L1) in-process RAM cache backed by the native Rust engine (hcx_native.dll) via C ABI FFI.
/// Zero-allocation hot path for TryReadSlice and TryPatchOrGetForWrite.
/// </summary>
public sealed unsafe class NativeRamCacheTier : IL1CacheTier
{
	private const string NativeLib = "hcx_native";
	private const int StackPathBufferBytes = 512;

	private IntPtr _handle;
	private readonly int _blockSize;
	private readonly int _maxBlocks;

	public int BlockSize => _blockSize;
	public int MaxBlocks => _maxBlocks;
	public bool IsEnabled => _maxBlocks > 0 && Volatile.Read(ref _handle) != IntPtr.Zero;
	public bool HasDirtyBlocks
	{
		get
		{
			IntPtr h = Volatile.Read(ref _handle);
			return h != IntPtr.Zero && NativeMethods.hcx_ram_has_dirty_blocks(h) != 0;
		}
	}

	public string BackendDescription => "Native Rust RAM (hcx_native.dll)";

	public static bool IsNativeLibraryAvailable()
	{
		try
		{
			return NativeMethods.hcx_native_abi_version() == 1;
		}
		catch (DllNotFoundException)
		{
			return false;
		}
		catch (EntryPointNotFoundException)
		{
			return false;
		}
	}

	public NativeRamCacheTier(long maxSizeBytes, int blockSize = 65536)
	{
		if (blockSize <= 0)
		{
			throw new ArgumentOutOfRangeException(nameof(blockSize));
		}

		IntPtr h = NativeMethods.hcx_ram_create(maxSizeBytes, blockSize);
		if (h == IntPtr.Zero)
		{
			throw new InvalidOperationException("Failed to initialize native Rust RAM cache (hcx_native).");
		}
		_handle = h;
		_blockSize = NativeMethods.hcx_ram_get_block_size(h);
		_maxBlocks = NativeMethods.hcx_ram_get_max_blocks(h);
	}

	public bool TryReadSlice(
		BlockKey key,
		int blockOffset,
		Span<byte> destination,
		long currentBackingSize,
		long currentBackingTicks,
		out int bytesCopied,
		out bool isDirty,
		out bool invalidatedStale)
	{
		bytesCopied = 0;
		isDirty = false;
		invalidatedStale = false;

		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero || _maxBlocks <= 0)
		{
			return false;
		}

		string rel = key.RelativePath;
		int maxUtf8 = Encoding.UTF8.GetMaxByteCount(rel.Length);
		byte[]? rentedPath = null;
		Span<byte> pathBuf = maxUtf8 <= StackPathBufferBytes
			? stackalloc byte[StackPathBufferBytes]
			: (rentedPath = ArrayPool<byte>.Shared.Rent(maxUtf8));

		try
		{
			int pathLen = Encoding.UTF8.GetBytes(rel.AsSpan(), pathBuf);
			int copied = 0;
			byte dirty = 0;
			byte stale = 0;
			int hit;

			fixed (byte* pPath = pathBuf)
			fixed (byte* pDst = destination)
			{
				hit = NativeMethods.hcx_ram_try_read_slice(
					h,
					pPath,
					(nuint)pathLen,
					key.BlockIndex,
					blockOffset,
					pDst,
					(nuint)destination.Length,
					currentBackingSize,
					currentBackingTicks,
					&copied,
					&dirty,
					&stale);
			}

			bytesCopied = copied;
			isDirty = dirty != 0;
			invalidatedStale = stale != 0;
			return hit != 0;
		}
		finally
		{
			if (rentedPath != null)
			{
				ArrayPool<byte>.Shared.Return(rentedPath);
			}
		}
	}

	private sealed class PutCallbackState
	{
		public Action<BlockKey, byte[], int>? OnEvictDirty;
		public Action<RamBlockCopy>? OnEvictClean;
		public RamBlockCopy? ReturnedEvicted;
	}

	[UnmanagedCallersOnly(CallConvs = new[] { typeof(CallConvCdecl) })]
	private static void OnEvictDirtyTrampoline(
		IntPtr userCtx,
		byte* relPathPtr,
		nuint relPathLen,
		long blockIndex,
		byte* dataPtr,
		nuint validLength)
	{
		if (userCtx == IntPtr.Zero)
		{
			return;
		}
		PutCallbackState? state = GCHandle.FromIntPtr(userCtx).Target as PutCallbackState;
		if (state?.OnEvictDirty == null)
		{
			return;
		}

		string rel = DecodeUtf8(relPathPtr, relPathLen);
		int vlen = (int)validLength;
		byte[] copy = new byte[vlen];
		if (vlen > 0 && dataPtr != null)
		{
			new ReadOnlySpan<byte>(dataPtr, vlen).CopyTo(copy);
		}
		state.OnEvictDirty(new BlockKey(rel, blockIndex), copy, vlen);
	}

	[UnmanagedCallersOnly(CallConvs = new[] { typeof(CallConvCdecl) })]
	private static void OnEvictCleanTrampoline(IntPtr userCtx, HcxBlockView* view)
	{
		if (userCtx == IntPtr.Zero || view == null)
		{
			return;
		}
		PutCallbackState? state = GCHandle.FromIntPtr(userCtx).Target as PutCallbackState;
		if (state?.OnEvictClean == null)
		{
			return;
		}
		state.OnEvictClean(ViewToRamBlockCopy(view));
	}

	[UnmanagedCallersOnly(CallConvs = new[] { typeof(CallConvCdecl) })]
	private static void OnEvictedReturnTrampoline(IntPtr userCtx, HcxBlockView* view)
	{
		if (userCtx == IntPtr.Zero || view == null)
		{
			return;
		}
		PutCallbackState? state = GCHandle.FromIntPtr(userCtx).Target as PutCallbackState;
		if (state == null)
		{
			return;
		}
		state.ReturnedEvicted = ViewToRamBlockCopy(view);
	}

	[UnmanagedCallersOnly(CallConvs = new[] { typeof(CallConvCdecl) })]
	private static void OnSnapshotEntryTrampoline(IntPtr userCtx, HcxBlockView* view)
	{
		if (userCtx == IntPtr.Zero || view == null)
		{
			return;
		}
		List<RamBlockCopy>? list = GCHandle.FromIntPtr(userCtx).Target as List<RamBlockCopy>;
		list?.Add(ViewToRamBlockCopy(view));
	}

	private static string DecodeUtf8(byte* ptr, nuint len)
	{
		if (ptr == null || len == 0)
		{
			return string.Empty;
		}
		return Encoding.UTF8.GetString(ptr, (int)len);
	}

	private static RamBlockCopy ViewToRamBlockCopy(HcxBlockView* view)
	{
		string rel = DecodeUtf8(view->RelPathPtr, view->RelPathLen);
		int vlen = (int)view->ValidLength;
		byte[] data = new byte[vlen];
		if (vlen > 0 && view->DataPtr != null)
		{
			new ReadOnlySpan<byte>(view->DataPtr, vlen).CopyTo(data);
		}
		return new RamBlockCopy
		{
			Key = new BlockKey(rel, view->BlockIndex),
			Data = data,
			ValidLength = vlen,
			IsDirty = view->IsDirty != 0,
			BackingFileSize = view->BackingFileSize,
			BackingLastWriteUtcTicks = view->BackingLastWriteUtcTicks,
			LastAccessUtc = new DateTime(Math.Clamp(view->LastAccessUtcTicks, DateTime.MinValue.Ticks, DateTime.MaxValue.Ticks), DateTimeKind.Utc),
			AiScore = view->AiScore
		};
	}

	public RamBlockCopy? Put(
		BlockKey key,
		ReadOnlySpan<byte> blockData,
		int validLength,
		bool isDirty,
		long backingSize,
		long backingTicks,
		double aiScore,
		Action<BlockKey, byte[], int>? onEvictDirty = null,
		Action<RamBlockCopy>? onEvictClean = null)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero || _maxBlocks <= 0)
		{
			return null;
		}

		string rel = key.RelativePath;
		int maxUtf8 = Encoding.UTF8.GetMaxByteCount(rel.Length);
		byte[]? rentedPath = null;
		Span<byte> pathBuf = maxUtf8 <= StackPathBufferBytes
			? stackalloc byte[StackPathBufferBytes]
			: (rentedPath = ArrayPool<byte>.Shared.Rent(maxUtf8));

		PutCallbackState state = new PutCallbackState
		{
			OnEvictDirty = onEvictDirty,
			OnEvictClean = onEvictClean
		};
		GCHandle gcHandle = GCHandle.Alloc(state);

		try
		{
			int pathLen = Encoding.UTF8.GetBytes(rel.AsSpan(), pathBuf);
			fixed (byte* pPath = pathBuf)
			fixed (byte* pData = blockData)
			{
				NativeMethods.hcx_ram_put(
					h,
					pPath,
					(nuint)pathLen,
					key.BlockIndex,
					pData,
					(nuint)blockData.Length,
					validLength,
					isDirty ? (byte)1 : (byte)0,
					backingSize,
					backingTicks,
					aiScore,
					onEvictDirty != null ? &OnEvictDirtyTrampoline : null,
					onEvictClean != null ? &OnEvictCleanTrampoline : null,
					&OnEvictedReturnTrampoline,
					GCHandle.ToIntPtr(gcHandle));
			}
			return state.ReturnedEvicted;
		}
		finally
		{
			gcHandle.Free();
			if (rentedPath != null)
			{
				ArrayPool<byte>.Shared.Return(rentedPath);
			}
		}
	}

	public bool TryPatchOrGetForWrite(
		BlockKey key,
		int blockOffset,
		ReadOnlySpan<byte> patchData,
		long backingSize,
		long backingTicks,
		double aiScore,
		bool markDirty)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero || _maxBlocks <= 0)
		{
			return false;
		}

		string rel = key.RelativePath;
		int maxUtf8 = Encoding.UTF8.GetMaxByteCount(rel.Length);
		byte[]? rentedPath = null;
		Span<byte> pathBuf = maxUtf8 <= StackPathBufferBytes
			? stackalloc byte[StackPathBufferBytes]
			: (rentedPath = ArrayPool<byte>.Shared.Rent(maxUtf8));

		try
		{
			int pathLen = Encoding.UTF8.GetBytes(rel.AsSpan(), pathBuf);
			fixed (byte* pPath = pathBuf)
			fixed (byte* pPatch = patchData)
			{
				return NativeMethods.hcx_ram_try_patch_for_write(
					h,
					pPath,
					(nuint)pathLen,
					key.BlockIndex,
					blockOffset,
					pPatch,
					(nuint)patchData.Length,
					backingSize,
					backingTicks,
					aiScore,
					markDirty ? (byte)1 : (byte)0) != 0;
			}
		}
		finally
		{
			if (rentedPath != null)
			{
				ArrayPool<byte>.Shared.Return(rentedPath);
			}
		}
	}

	public List<RamBlockCopy> SnapshotEntries(string? filterRelativePath = null, bool dirtyOnly = false)
	{
		List<RamBlockCopy> result = new List<RamBlockCopy>();
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero || _maxBlocks <= 0)
		{
			return result;
		}
		if (dirtyOnly && !HasDirtyBlocks)
		{
			return result;
		}

		GCHandle gcHandle = GCHandle.Alloc(result);
		byte[]? rentedPath = null;
		try
		{
			if (filterRelativePath != null)
			{
				int maxUtf8 = Encoding.UTF8.GetMaxByteCount(filterRelativePath.Length);
				Span<byte> pathBuf = maxUtf8 <= StackPathBufferBytes
					? stackalloc byte[StackPathBufferBytes]
					: (rentedPath = ArrayPool<byte>.Shared.Rent(maxUtf8));
				int pathLen = Encoding.UTF8.GetBytes(filterRelativePath.AsSpan(), pathBuf);
				fixed (byte* pPath = pathBuf)
				{
					NativeMethods.hcx_ram_snapshot_entries(
						h,
						pPath,
						(nuint)pathLen,
						1,
						dirtyOnly ? (byte)1 : (byte)0,
						&OnSnapshotEntryTrampoline,
						GCHandle.ToIntPtr(gcHandle));
				}
			}
			else
			{
				NativeMethods.hcx_ram_snapshot_entries(
					h,
					null,
					0,
					0,
					dirtyOnly ? (byte)1 : (byte)0,
					&OnSnapshotEntryTrampoline,
					GCHandle.ToIntPtr(gcHandle));
			}
			return result;
		}
		finally
		{
			gcHandle.Free();
			if (rentedPath != null)
			{
				ArrayPool<byte>.Shared.Return(rentedPath);
			}
		}
	}

	public void MarkClean(BlockKey key, long newBackingSize, long newBackingTicks)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero)
		{
			return;
		}
		WithUtf8Path(key.RelativePath, (pPath, len) =>
			NativeMethods.hcx_ram_mark_clean(h, pPath, len, key.BlockIndex, newBackingSize, newBackingTicks));
	}

	public void UpdateBackingMetadataForFile(string normalizedRelPath, long newBackingSize, long newBackingTicks)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero)
		{
			return;
		}
		WithUtf8Path(normalizedRelPath, (pPath, len) =>
			NativeMethods.hcx_ram_update_backing_meta(h, pPath, len, newBackingSize, newBackingTicks));
	}

	public void Remove(BlockKey key)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero)
		{
			return;
		}
		WithUtf8Path(key.RelativePath, (pPath, len) =>
			NativeMethods.hcx_ram_remove(h, pPath, len, key.BlockIndex));
	}

	public void RemoveByFile(string normalizedRelPath)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero)
		{
			return;
		}
		WithUtf8Path(normalizedRelPath, (pPath, len) =>
			NativeMethods.hcx_ram_remove_by_file(h, pPath, len));
	}

	public void TruncateFile(string normalizedRelPath, long newSize)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero)
		{
			return;
		}
		WithUtf8Path(normalizedRelPath, (pPath, len) =>
			NativeMethods.hcx_ram_truncate_file(h, pPath, len, newSize));
	}

	public void RenamePrefix(string oldRelPath, string newRelPath)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero)
		{
			return;
		}
		byte[] oldUtf8 = Encoding.UTF8.GetBytes(oldRelPath);
		byte[] newUtf8 = Encoding.UTF8.GetBytes(newRelPath);
		fixed (byte* pOld = oldUtf8)
		fixed (byte* pNew = newUtf8)
		{
			NativeMethods.hcx_ram_rename_prefix(h, pOld, (nuint)oldUtf8.Length, pNew, (nuint)newUtf8.Length);
		}
	}

	public long GetTrackedMaxFileSize(string normalizedRelPath)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero || !HasDirtyBlocks)
		{
			return 0L;
		}
		int maxUtf8 = Encoding.UTF8.GetMaxByteCount(normalizedRelPath.Length);
		byte[]? rentedPath = null;
		Span<byte> pathBuf = maxUtf8 <= StackPathBufferBytes
			? stackalloc byte[StackPathBufferBytes]
			: (rentedPath = ArrayPool<byte>.Shared.Rent(maxUtf8));
		try
		{
			int pathLen = Encoding.UTF8.GetBytes(normalizedRelPath.AsSpan(), pathBuf);
			fixed (byte* pPath = pathBuf)
			{
				return NativeMethods.hcx_ram_get_tracked_max_file_size(h, pPath, (nuint)pathLen);
			}
		}
		finally
		{
			if (rentedPath != null)
			{
				ArrayPool<byte>.Shared.Return(rentedPath);
			}
		}
	}

	public (int CachedBlocks, long UsedBytes, int DirtyBlocks) GetCounts()
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero)
		{
			return (0, 0, 0);
		}
		HcxCacheCounts counts = default;
		NativeMethods.hcx_ram_get_counts(h, &counts);
		return (counts.CachedBlocks, counts.UsedBytes, counts.DirtyBlocks);
	}

	public void Clear()
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h != IntPtr.Zero)
		{
			NativeMethods.hcx_ram_clear(h);
		}
	}

	public void UpdateStatCache(string relPath, bool exists, long size, long lastWriteUtcTicks, long cachedAtTicks)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero)
		{
			return;
		}
		int maxUtf8 = Encoding.UTF8.GetMaxByteCount(relPath.Length);
		byte[]? rented = null;
		Span<byte> buf = maxUtf8 <= StackPathBufferBytes
			? stackalloc byte[StackPathBufferBytes]
			: (rented = ArrayPool<byte>.Shared.Rent(maxUtf8));
		try
		{
			int len = Encoding.UTF8.GetBytes(relPath.AsSpan(), buf);
			fixed (byte* p = buf)
			{
				NativeMethods.hcx_ram_update_stat_cache(h, p, (nuint)len, exists ? (byte)1 : (byte)0, size, lastWriteUtcTicks, cachedAtTicks);
			}
		}
		finally
		{
			if (rented != null)
			{
				ArrayPool<byte>.Shared.Return(rented);
			}
		}
	}

	public void InvalidateStatCache(string relPath)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero)
		{
			return;
		}
		WithUtf8Path(relPath, (p, len) => NativeMethods.hcx_ram_invalidate_stat_cache(h, p, len));
	}

	public void ClearStatCache()
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h != IntPtr.Zero)
		{
			NativeMethods.hcx_ram_clear_stat_cache(h);
		}
	}

	public bool TryFastReadRange(
		string relPath,
		long offset,
		Span<byte> destination,
		long nowTicks,
		long ttlTicks,
		out int bytesRead,
		out int blocksHit,
		out bool anyDirty)
	{
		bytesRead = 0;
		blocksHit = 0;
		anyDirty = false;

		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero || _maxBlocks <= 0)
		{
			return false;
		}

		int maxUtf8 = Encoding.UTF8.GetMaxByteCount(relPath.Length);
		byte[]? rentedPath = null;
		Span<byte> pathBuf = maxUtf8 <= StackPathBufferBytes
			? stackalloc byte[StackPathBufferBytes]
			: (rentedPath = ArrayPool<byte>.Shared.Rent(maxUtf8));

		try
		{
			int pathLen = Encoding.UTF8.GetBytes(relPath.AsSpan(), pathBuf);
			int read = 0;
			int hits = 0;
			byte dirty = 0;
			int handled;
			fixed (byte* pPath = pathBuf)
			fixed (byte* pDst = destination)
			{
				handled = NativeMethods.hcx_ram_try_fast_read_range(
					h,
					pPath,
					(nuint)pathLen,
					offset,
					pDst,
					(nuint)destination.Length,
					nowTicks,
					ttlTicks,
					&read,
					&hits,
					&dirty);
			}
			bytesRead = read;
			blocksHit = hits;
			anyDirty = dirty != 0;
			return handled != 0;
		}
		finally
		{
			if (rentedPath != null)
			{
				ArrayPool<byte>.Shared.Return(rentedPath);
			}
		}
	}

	public int TryFastWriteRange(
		string relPath,
		long offset,
		ReadOnlySpan<byte> source,
		long nowTicks,
		long ttlTicks,
		double aiScore,
		out int blocksPatched)
	{
		blocksPatched = 0;
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero || _maxBlocks <= 0 || source.IsEmpty)
		{
			return 0;
		}

		int maxUtf8 = Encoding.UTF8.GetMaxByteCount(relPath.Length);
		byte[]? rentedPath = null;
		Span<byte> pathBuf = maxUtf8 <= StackPathBufferBytes
			? stackalloc byte[StackPathBufferBytes]
			: (rentedPath = ArrayPool<byte>.Shared.Rent(maxUtf8));

		try
		{
			int pathLen = Encoding.UTF8.GetBytes(relPath.AsSpan(), pathBuf);
			int blocks = 0;
			int written;
			fixed (byte* pPath = pathBuf)
			fixed (byte* pSrc = source)
			{
				written = NativeMethods.hcx_ram_try_fast_write_range(
					h,
					pPath,
					(nuint)pathLen,
					offset,
					pSrc,
					(nuint)source.Length,
					nowTicks,
					ttlTicks,
					aiScore,
					&blocks);
			}
			blocksPatched = blocks;
			return written;
		}
		finally
		{
			if (rentedPath != null)
			{
				ArrayPool<byte>.Shared.Return(rentedPath);
			}
		}
	}

	public void Dispose()
	{
		IntPtr h = Interlocked.Exchange(ref _handle, IntPtr.Zero);
		if (h != IntPtr.Zero)
		{
			NativeMethods.hcx_ram_destroy(h);
		}
		GC.SuppressFinalize(this);
	}

	~NativeRamCacheTier()
	{
		IntPtr h = Interlocked.Exchange(ref _handle, IntPtr.Zero);
		if (h != IntPtr.Zero)
		{
			NativeMethods.hcx_ram_destroy(h);
		}
	}

	private delegate void Utf8PathAction(byte* ptr, nuint len);

	private static void WithUtf8Path(string path, Utf8PathAction action)
	{
		int maxUtf8 = Encoding.UTF8.GetMaxByteCount(path.Length);
		byte[]? rented = null;
		Span<byte> buf = maxUtf8 <= StackPathBufferBytes
			? stackalloc byte[StackPathBufferBytes]
			: (rented = ArrayPool<byte>.Shared.Rent(maxUtf8));
		try
		{
			int len = Encoding.UTF8.GetBytes(path.AsSpan(), buf);
			fixed (byte* p = buf)
			{
				action(p, (nuint)len);
			}
		}
		finally
		{
			if (rented != null)
			{
				ArrayPool<byte>.Shared.Return(rented);
			}
		}
	}

	[StructLayout(LayoutKind.Sequential)]
	private struct HcxCacheCounts
	{
		public int CachedBlocks;
		public int DirtyBlocks;
		public long UsedBytes;
	}

	[StructLayout(LayoutKind.Sequential)]
	private struct HcxBlockView
	{
		public byte* RelPathPtr;
		public nuint RelPathLen;
		public long BlockIndex;
		public byte* DataPtr;
		public nuint ValidLength;
		public byte IsDirty;
		public long BackingFileSize;
		public long BackingLastWriteUtcTicks;
		public long LastAccessUtcTicks;
		public double AiScore;
	}

	private static class NativeMethods
	{
		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern uint hcx_native_abi_version();

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern IntPtr hcx_ram_create(long maxSizeBytes, int blockSize);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_destroy(IntPtr handle);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern int hcx_ram_get_block_size(IntPtr handle);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern int hcx_ram_get_max_blocks(IntPtr handle);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern int hcx_ram_has_dirty_blocks(IntPtr handle);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern int hcx_ram_try_read_slice(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen,
			long blockIndex,
			int blockOffset,
			byte* dstPtr,
			nuint dstLen,
			long currentBackingSize,
			long currentBackingTicks,
			int* outBytesCopied,
			byte* outIsDirty,
			byte* outInvalidatedStale);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern int hcx_ram_put(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen,
			long blockIndex,
			byte* dataPtr,
			nuint dataLen,
			int validLength,
			byte isDirty,
			long backingSize,
			long backingTicks,
			double aiScore,
			delegate* unmanaged[Cdecl]<IntPtr, byte*, nuint, long, byte*, nuint, void> onEvictDirty,
			delegate* unmanaged[Cdecl]<IntPtr, HcxBlockView*, void> onEvictClean,
			delegate* unmanaged[Cdecl]<IntPtr, HcxBlockView*, void> onEvictedReturn,
			IntPtr userCtx);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern int hcx_ram_try_patch_for_write(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen,
			long blockIndex,
			int blockOffset,
			byte* patchPtr,
			nuint patchLen,
			long backingSize,
			long backingTicks,
			double aiScore,
			byte markDirty);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_snapshot_entries(
			IntPtr handle,
			byte* filterRelPathPtr,
			nuint filterRelPathLen,
			byte hasFilter,
			byte dirtyOnly,
			delegate* unmanaged[Cdecl]<IntPtr, HcxBlockView*, void> onEntry,
			IntPtr userCtx);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_mark_clean(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen,
			long blockIndex,
			long newBackingSize,
			long newBackingTicks);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_update_backing_meta(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen,
			long newBackingSize,
			long newBackingTicks);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_remove(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen,
			long blockIndex);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_remove_by_file(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_truncate_file(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen,
			long newSize);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_rename_prefix(
			IntPtr handle,
			byte* oldRelPathPtr,
			nuint oldRelPathLen,
			byte* newRelPathPtr,
			nuint newRelPathLen);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern long hcx_ram_get_tracked_max_file_size(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_get_counts(IntPtr handle, HcxCacheCounts* outCounts);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_clear(IntPtr handle);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_update_stat_cache(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen,
			byte exists,
			long size,
			long lastWriteUtcTicks,
			long cachedAtTicks);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_invalidate_stat_cache(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_ram_clear_stat_cache(IntPtr handle);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern int hcx_ram_try_fast_read_range(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen,
			long offset,
			byte* dstPtr,
			nuint dstLen,
			long nowTicks,
			long ttlTicks,
			int* outBytesRead,
			int* outBlocksHit,
			byte* outAnyDirty);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern int hcx_ram_try_fast_write_range(
			IntPtr handle,
			byte* relPathPtr,
			nuint relPathLen,
			long offset,
			byte* srcPtr,
			nuint srcLen,
			long nowTicks,
			long ttlTicks,
			double aiScore,
			int* outBlocksPatched);
	}
}

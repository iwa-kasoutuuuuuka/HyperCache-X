using System;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

namespace HCX.VirtualFs;

/// <summary>
/// Safe P/Invoke bridge to the native Rust off-GC 64KB page volume store and WinFsp dynamic probe in hcx_native.dll.
/// </summary>
public sealed unsafe class NativeVolumeBridge : IDisposable
{
	private const string NativeLib = "hcx_native";
	private IntPtr _handle;

	private NativeVolumeBridge(IntPtr handle)
	{
		_handle = handle;
	}

	public static NativeVolumeBridge? TryCreate(long capacityBytes)
	{
		try
		{
			IntPtr h = NativeMethods.hcx_vol_create(capacityBytes);
			return h != IntPtr.Zero ? new NativeVolumeBridge(h) : null;
		}
		catch (DllNotFoundException)
		{
			return null;
		}
		catch (EntryPointNotFoundException)
		{
			return null;
		}
	}

	public static bool TryProbeWinFspVersion(string? dllPath, out Version? version)
	{
		version = null;
		try
		{
			ushort major = 0;
			ushort minor = 0;
			int ok;
			if (!string.IsNullOrWhiteSpace(dllPath))
			{
				byte[] utf8 = Encoding.UTF8.GetBytes(dllPath);
				fixed (byte* p = utf8)
				{
					ok = NativeMethods.hcx_winfsp_probe_version(p, (nuint)utf8.Length, &major, &minor);
				}
			}
			else
			{
				ok = NativeMethods.hcx_winfsp_probe_version(null, 0, &major, &minor);
			}
			if (ok != 0)
			{
				version = new Version(major, minor);
				return true;
			}
			return false;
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

	public ulong CreateFile()
	{
		IntPtr h = Volatile.Read(ref _handle);
		return h != IntPtr.Zero ? NativeMethods.hcx_vol_create_file(h) : 0;
	}

	public void RemoveFile(ulong fileId)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h != IntPtr.Zero && fileId != 0)
		{
			NativeMethods.hcx_vol_remove_file(h, fileId);
		}
	}

	public int Read(ulong fileId, ulong offset, ulong fileSize, Span<byte> destination)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero || fileId == 0 || destination.IsEmpty)
		{
			return 0;
		}
		fixed (byte* pDst = destination)
		{
			return NativeMethods.hcx_vol_read(h, fileId, offset, fileSize, pDst, (nuint)destination.Length);
		}
	}

	public int Write(ulong fileId, ulong offset, ReadOnlySpan<byte> source)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero || fileId == 0)
		{
			return -1;
		}
		if (source.IsEmpty)
		{
			return 0;
		}
		fixed (byte* pSrc = source)
		{
			return NativeMethods.hcx_vol_write(h, fileId, offset, pSrc, (nuint)source.Length);
		}
	}

	public bool Resize(ulong fileId, ulong targetBytes, ulong? zeroTailFrom = null)
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h == IntPtr.Zero || fileId == 0)
		{
			return false;
		}
		return NativeMethods.hcx_vol_resize(
			h,
			fileId,
			targetBytes,
			zeroTailFrom.HasValue ? (byte)1 : (byte)0,
			zeroTailFrom ?? 0UL) != 0;
	}

	public void Clear()
	{
		IntPtr h = Volatile.Read(ref _handle);
		if (h != IntPtr.Zero)
		{
			NativeMethods.hcx_vol_clear(h);
		}
	}

	public long GetAllocatedPages()
	{
		IntPtr h = Volatile.Read(ref _handle);
		return h != IntPtr.Zero ? NativeMethods.hcx_vol_get_allocated_pages(h) : 0L;
	}

	public void Dispose()
	{
		IntPtr h = Interlocked.Exchange(ref _handle, IntPtr.Zero);
		if (h != IntPtr.Zero)
		{
			NativeMethods.hcx_vol_destroy(h);
		}
		GC.SuppressFinalize(this);
	}

	~NativeVolumeBridge()
	{
		IntPtr h = Interlocked.Exchange(ref _handle, IntPtr.Zero);
		if (h != IntPtr.Zero)
		{
			NativeMethods.hcx_vol_destroy(h);
		}
	}

	private static class NativeMethods
	{
		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern IntPtr hcx_vol_create(long capacityBytes);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_vol_destroy(IntPtr handle);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern ulong hcx_vol_create_file(IntPtr handle);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_vol_remove_file(IntPtr handle, ulong fileId);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern int hcx_vol_read(
			IntPtr handle,
			ulong fileId,
			ulong offset,
			ulong fileSize,
			byte* dstPtr,
			nuint dstLen);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern int hcx_vol_write(
			IntPtr handle,
			ulong fileId,
			ulong offset,
			byte* srcPtr,
			nuint srcLen);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern int hcx_vol_resize(
			IntPtr handle,
			ulong fileId,
			ulong targetBytes,
			byte hasZeroTail,
			ulong zeroTailFrom);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern void hcx_vol_clear(IntPtr handle);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern long hcx_vol_get_allocated_pages(IntPtr handle);

		[DllImport(NativeLib, CallingConvention = CallingConvention.Cdecl)]
		public static extern int hcx_winfsp_probe_version(
			byte* dllPathPtr,
			nuint dllPathLen,
			ushort* outMajor,
			ushort* outMinor);
	}
}

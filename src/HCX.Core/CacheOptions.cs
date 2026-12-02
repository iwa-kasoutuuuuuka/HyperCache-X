using System;
using System.IO;
using System.Security.Cryptography;
using System.Text;

namespace HCX.Core;

/// <summary>
/// Configuration options for a HybridCacheEngine instance.
/// </summary>
public sealed class CacheOptions
{
	public const int DefaultBlockSizeBytes = 65536;

	public string TargetRootPath { get; set; } = string.Empty;

	public string SsdCacheDirectory { get; set; } = string.Empty;

	public string? RamDiskCacheDirectory { get; set; }

	public L1BackendMode L1BackendMode { get; set; } = L1BackendMode.AutoPreferRamDisk;

	public bool DemoteL1ToL2OnStop { get; set; } = true;

	public string MountPoint { get; set; } = string.Empty;

	public int BlockSizeBytes { get; set; } = DefaultBlockSizeBytes;

	public long RamCacheSizeBytes { get; set; } = 256L * 1024 * 1024;

	public long SsdCacheSizeBytes { get; set; } = 1024L * 1024 * 1024;

	public WritePolicy WritePolicy { get; set; } = WritePolicy.WriteBack;

	public TimeSpan AiInterval { get; set; } = TimeSpan.FromSeconds(3);

	public TimeSpan FlushInterval { get; set; } = TimeSpan.FromSeconds(10);

	public TimeSpan AutoSaveInterval { get; set; } = TimeSpan.FromSeconds(10);

	public TimeSpan BackingStatCacheTtl { get; set; } = TimeSpan.FromMilliseconds(500);

	public int SequentialThreshold { get; set; } = 8;

	public bool EnableReadAhead { get; set; } = true;

	public int ReadAheadBlocks { get; set; } = 2;

	public bool EnableIdleFlush { get; set; } = true;

	public TimeSpan IdleFlushDelay { get; set; } = TimeSpan.FromSeconds(3);

	public WorkloadPreset WorkloadPreset { get; set; } = WorkloadPreset.Balanced;

	public double SsdPromoteScore { get; set; } = 1.2;

	public double RamPromoteScore { get; set; } = 2.0;

	public string? InstanceId { get; set; }

	public static string NormalizeDirectoryPath(string path)
	{
		string trimmed = path.Trim();
		if (trimmed.Length == 2 && char.IsAsciiLetter(trimmed[0]) && trimmed[1] == ':')
		{
			return char.ToUpperInvariant(trimmed[0]) + @":\";
		}
		string full = Path.GetFullPath(trimmed);
		string? root = Path.GetPathRoot(full);
		if (!string.IsNullOrEmpty(root) && string.Equals(full.TrimEnd('\\'), root.TrimEnd('\\'), StringComparison.OrdinalIgnoreCase))
		{
			return root.EndsWith('\\') ? root : root + "\\";
		}
		return full.TrimEnd('\\');
	}

	public string ResolveInstanceId()
	{
		if (!string.IsNullOrWhiteSpace(InstanceId))
		{
			return SanitizeId(InstanceId);
		}
		string normalizedTarget = NormalizeDirectoryPath(TargetRootPath).TrimEnd('\\').ToUpperInvariant();
		byte[] hash = SHA256.HashData(Encoding.UTF8.GetBytes(normalizedTarget));
		return Convert.ToHexString(hash, 0, 8).ToLowerInvariant();
	}

	public static bool IsUnsafeDeviceOrSpecialPath(string? rawPath)
	{
		if (string.IsNullOrWhiteSpace(rawPath))
		{
			return true;
		}
		foreach (char ch in rawPath)
		{
			if (char.IsControl(ch))
			{
				return true;
			}
		}

		string trimmed = rawPath.Trim();
		string slashNorm = trimmed.Replace('/', '\\');
		if (slashNorm.StartsWith(@"\\?\", StringComparison.OrdinalIgnoreCase) ||
		    slashNorm.StartsWith(@"\\.\", StringComparison.OrdinalIgnoreCase) ||
		    slashNorm.StartsWith(@"\??\", StringComparison.OrdinalIgnoreCase) ||
		    slashNorm.Contains("GLOBALROOT", StringComparison.OrdinalIgnoreCase))
		{
			return true;
		}

		// Block NTFS Alternate Data Streams (':' anywhere other than drive-letter index 1).
		int firstColon = slashNorm.IndexOf(':');
		if (firstColon >= 0)
		{
			if (firstColon != 1 || !char.IsAsciiLetter(slashNorm[0]) || slashNorm.IndexOf(':', 2) >= 0)
			{
				return true;
			}
		}

		// Block Windows reserved DOS device names in any path segment (e.g. CON, NUL, COM1, LPT1, CON.txt).
		ReadOnlySpan<char> span = slashNorm.AsSpan();
		int startIdx = (span.Length >= 2 && span[1] == ':') ? 2 : 0;
		int i = startIdx;
		while (i < span.Length)
		{
			while (i < span.Length && span[i] == '\\') i++;
			int segStart = i;
			while (i < span.Length && span[i] != '\\') i++;
			if (i > segStart && IsReservedWindowsDeviceName(span.Slice(segStart, i - segStart)))
			{
				return true;
			}
		}
		return false;
	}

	public static bool IsReservedWindowsDeviceName(ReadOnlySpan<char> segment)
	{
		segment = segment.TrimEnd(' ').TrimEnd('.');
		if (segment.IsEmpty)
		{
			return false;
		}
		int dot = segment.IndexOf('.');
		ReadOnlySpan<char> stem = dot >= 0 ? segment.Slice(0, dot) : segment;
		if (stem.Equals("CON", StringComparison.OrdinalIgnoreCase) ||
		    stem.Equals("PRN", StringComparison.OrdinalIgnoreCase) ||
		    stem.Equals("AUX", StringComparison.OrdinalIgnoreCase) ||
		    stem.Equals("NUL", StringComparison.OrdinalIgnoreCase) ||
		    stem.Equals("CONIN$", StringComparison.OrdinalIgnoreCase) ||
		    stem.Equals("CONOUT$", StringComparison.OrdinalIgnoreCase) ||
		    stem.Equals("CLOCK$", StringComparison.OrdinalIgnoreCase))
		{
			return true;
		}
		if (stem.Length == 4 &&
		    (stem.StartsWith("COM", StringComparison.OrdinalIgnoreCase) || stem.StartsWith("LPT", StringComparison.OrdinalIgnoreCase)) &&
		    stem[3] >= '1' && stem[3] <= '9')
		{
			return true;
		}
		return false;
	}

	public static bool HasAnyReparsePointInAncestry(string fullPath)
	{
		string? root = Path.GetPathRoot(fullPath);
		int rootLen = string.IsNullOrEmpty(root) ? 0 : root.Length;
		int pos = rootLen;
		while (pos <= fullPath.Length)
		{
			int nextSep = pos < fullPath.Length ? fullPath.IndexOf('\\', pos) : -1;
			string prefix = nextSep < 0 ? fullPath : fullPath.Substring(0, nextSep);
			if (prefix.Length > rootLen && (Directory.Exists(prefix) || File.Exists(prefix)))
			{
				try
				{
					if ((File.GetAttributes(prefix) & FileAttributes.ReparsePoint) != 0)
					{
						return true;
					}
				}
				catch
				{
					return true;
				}
			}
			if (nextSep < 0)
			{
				break;
			}
			pos = nextSep + 1;
		}
		return false;
	}

	public void Validate()
	{
		if (string.IsNullOrWhiteSpace(TargetRootPath))
		{
			throw new ArgumentException("TargetRootPath must not be empty.", nameof(TargetRootPath));
		}
		if (IsUnsafeDeviceOrSpecialPath(TargetRootPath))
		{
			throw new ArgumentException("Raw device/volume or reserved paths are disallowed for TargetRootPath.", nameof(TargetRootPath));
		}
		string fullTarget = NormalizeDirectoryPath(TargetRootPath);
		if (!Directory.Exists(fullTarget))
		{
			throw new DirectoryNotFoundException($"Target root directory not found: {fullTarget}");
		}
		if (BlockSizeBytes < 4096 || (BlockSizeBytes & (BlockSizeBytes - 1)) != 0)
		{
			throw new ArgumentOutOfRangeException(nameof(BlockSizeBytes), "BlockSizeBytes must be a power of 2 >= 4096.");
		}
		if (RamCacheSizeBytes < 0)
		{
			throw new ArgumentOutOfRangeException(nameof(RamCacheSizeBytes));
		}
		if (SsdCacheSizeBytes < 0)
		{
			throw new ArgumentOutOfRangeException(nameof(SsdCacheSizeBytes));
		}
		if (SsdCacheSizeBytes > 0)
		{
			if (string.IsNullOrWhiteSpace(SsdCacheDirectory))
			{
				throw new ArgumentException("SsdCacheDirectory must be provided when SsdCacheSizeBytes > 0.", nameof(SsdCacheDirectory));
			}
			if (IsUnsafeDeviceOrSpecialPath(SsdCacheDirectory))
			{
				throw new ArgumentException("Raw device/volume paths are disallowed for safety. Provide a filesystem directory for the cache file.", nameof(SsdCacheDirectory));
			}
		}
		if (!string.IsNullOrWhiteSpace(RamDiskCacheDirectory))
		{
			if (IsUnsafeDeviceOrSpecialPath(RamDiskCacheDirectory))
			{
				throw new ArgumentException("Raw device/volume paths are disallowed for safety. Provide a filesystem directory for the L1 RAMDisk cache file.", nameof(RamDiskCacheDirectory));
			}
		}
	}

	private static string SanitizeId(string id)
	{
		StringBuilder sb = new StringBuilder(id.Length);
		foreach (char c in id)
		{
			sb.Append(char.IsLetterOrDigit(c) || c == '_' || c == '-' ? c : '_');
		}
		return sb.ToString();
	}
}

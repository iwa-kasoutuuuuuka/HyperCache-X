using System;
using System.Buffers;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.IO;
using System.Security.Cryptography;
using System.Text;

namespace HCX.Core;

public sealed class PersistedBlockEntry
{
	public required string RelativePath { get; init; }
	public long BlockIndex { get; init; }
	public int SlotIndex { get; init; }
	public int ValidLength { get; init; }
	public long BackingFileSize { get; init; }
	public long BackingLastWriteUtcTicks { get; init; }
	public bool IsValid { get; init; }
	public bool IsDirty { get; init; }
	public double AiScore { get; init; }
	public long LastAccessUtcTicks { get; init; }
}

/// <summary>
/// Persists L2 SSD cache slot mappings atomically with SHA-256 verification.
/// </summary>
public sealed class MetadataManager
{
	private const uint MagicV2 = 0x32584348; // "HCX2"
	private const uint FormatVersion = 2;

	private readonly string _metadataPath;

	public string MetadataPath => _metadataPath;

	public MetadataManager(string metadataPath)
	{
		_metadataPath = metadataPath;
	}

	public void SaveMetadata(int blockSize, bool cleanShutdown, IReadOnlyList<PersistedBlockEntry> entries)
	{
		string? dir = Path.GetDirectoryName(_metadataPath);
		if (!string.IsNullOrEmpty(dir))
		{
			Directory.CreateDirectory(dir);
		}

		string tempPath = _metadataPath + ".tmp";
		byte[] utf8Buf = ArrayPool<byte>.Shared.Rent(4096);
		try
		{
			int initialCap = (int)Math.Min(64L * 1024 * 1024, 32L + (long)entries.Count * 96L);
			using MemoryStream payloadStream = new MemoryStream(initialCap);
			using (BinaryWriter pw = new BinaryWriter(payloadStream, Encoding.UTF8, leaveOpen: true))
			{
				pw.Write(MagicV2);
				pw.Write(FormatVersion);
				pw.Write(blockSize);
				pw.Write(cleanShutdown ? (byte)1 : (byte)0);
				pw.Write(entries.Count);

				foreach (PersistedBlockEntry e in entries)
				{
					int maxBytes = Encoding.UTF8.GetMaxByteCount(e.RelativePath.Length);
					if (maxBytes > utf8Buf.Length)
					{
						ArrayPool<byte>.Shared.Return(utf8Buf);
						utf8Buf = ArrayPool<byte>.Shared.Rent(maxBytes);
					}
					int pathByteLen = Encoding.UTF8.GetBytes(e.RelativePath.AsSpan(), utf8Buf);
					pw.Write(pathByteLen);
					pw.Write(utf8Buf, 0, pathByteLen);
					pw.Write(e.BlockIndex);
					pw.Write(e.SlotIndex);
					pw.Write(e.ValidLength);
					pw.Write(e.BackingFileSize);
					pw.Write(e.BackingLastWriteUtcTicks);
					byte flags = (byte)((e.IsValid ? 2 : 0) | (e.IsDirty ? 1 : 0));
					pw.Write(flags);
					pw.Write(e.AiScore);
					pw.Write(e.LastAccessUtcTicks);
				}
			}

			int payloadLen = (int)payloadStream.Length;
			byte[] rawBuffer = payloadStream.GetBuffer();
			Span<byte> sha256 = stackalloc byte[32];
			SHA256.HashData(rawBuffer.AsSpan(0, payloadLen), sha256);

			using (FileStream fs = new FileStream(tempPath, FileMode.Create, FileAccess.Write, FileShare.None))
			{
				fs.Write(rawBuffer, 0, payloadLen);
				fs.Write(sha256);
				fs.Flush(flushToDisk: true);
			}

			File.Move(tempPath, _metadataPath, overwrite: true);
		}
		catch
		{
			if (File.Exists(tempPath))
			{
				try { File.Delete(tempPath); } catch { }
			}
			throw;
		}
		finally
		{
			ArrayPool<byte>.Shared.Return(utf8Buf);
		}
	}

	public (bool Loaded, bool CleanShutdown, List<PersistedBlockEntry> Entries) LoadMetadata(int expectedBlockSize)
	{
		if (!File.Exists(_metadataPath))
		{
			return (false, true, new List<PersistedBlockEntry>());
		}

		FileInfo metaInfo = new FileInfo(_metadataPath);
		if (metaInfo.Length < 49 || metaInfo.Length > 256L * 1024 * 1024)
		{
			return (false, false, new List<PersistedBlockEntry>());
		}

		byte[] allBytes = File.ReadAllBytes(_metadataPath);
		if (allBytes.Length < 49) // minimum header (17) + sha256 (32)
		{
			return (false, false, new List<PersistedBlockEntry>());
		}

		int payloadLength = allBytes.Length - 32;
		ReadOnlySpan<byte> payload = allBytes.AsSpan(0, payloadLength);
		ReadOnlySpan<byte> storedHash = allBytes.AsSpan(payloadLength, 32);
		Span<byte> actualHash = stackalloc byte[32];
		SHA256.HashData(payload, actualHash);
		if (!storedHash.SequenceEqual(actualHash))
		{
			return (false, false, new List<PersistedBlockEntry>());
		}

		uint magic = BinaryPrimitives.ReadUInt32LittleEndian(payload.Slice(0, 4));
		uint version = BinaryPrimitives.ReadUInt32LittleEndian(payload.Slice(4, 4));
		int blockSize = BinaryPrimitives.ReadInt32LittleEndian(payload.Slice(8, 4));
		bool cleanShutdown = payload[12] != 0;
		int count = BinaryPrimitives.ReadInt32LittleEndian(payload.Slice(13, 4));

		const int minEntryBytes = 4 + 1 + 8 + 4 + 4 + 8 + 8 + 1 + 8 + 8; // 54 bytes
		int pos = 17;
		int remainingPayload = payloadLength - pos;
		if (magic != MagicV2 || version != FormatVersion || blockSize != expectedBlockSize ||
		    count < 0 || count > 10_000_000 || (long)count * minEntryBytes > remainingPayload)
		{
			return (false, false, new List<PersistedBlockEntry>());
		}

		List<PersistedBlockEntry> entries = new List<PersistedBlockEntry>(count);
		string? lastDecodedPath = null;
		int lastPathOffset = -1;
		int lastPathLen = -1;

		for (int i = 0; i < count; i++)
		{
			if (payloadLength - pos < minEntryBytes - 1)
			{
				return (false, false, new List<PersistedBlockEntry>());
			}
			int pathLen = BinaryPrimitives.ReadInt32LittleEndian(payload.Slice(pos, 4));
			pos += 4;
			if (pathLen <= 0 || pathLen > 32768 || payloadLength - pos < pathLen + 49)
			{
				return (false, false, new List<PersistedBlockEntry>());
			}

			ReadOnlySpan<byte> pathSpan = payload.Slice(pos, pathLen);
			string relPath;
			if (lastDecodedPath != null && pathLen == lastPathLen &&
			    payload.Slice(lastPathOffset, lastPathLen).SequenceEqual(pathSpan))
			{
				relPath = lastDecodedPath;
			}
			else
			{
				relPath = Encoding.UTF8.GetString(pathSpan);
				if (!IsSafeRelativePath(relPath))
				{
					return (false, false, new List<PersistedBlockEntry>());
				}
				lastDecodedPath = relPath;
				lastPathOffset = pos;
				lastPathLen = pathLen;
			}
			pos += pathLen;

			long blockIndex = BinaryPrimitives.ReadInt64LittleEndian(payload.Slice(pos, 8));
			int slotIndex = BinaryPrimitives.ReadInt32LittleEndian(payload.Slice(pos + 8, 4));
			int validLength = BinaryPrimitives.ReadInt32LittleEndian(payload.Slice(pos + 12, 4));
			long backingSize = BinaryPrimitives.ReadInt64LittleEndian(payload.Slice(pos + 16, 8));
			long backingTicks = BinaryPrimitives.ReadInt64LittleEndian(payload.Slice(pos + 24, 8));
			byte flags = payload[pos + 32];
			double aiScore = BinaryPrimitives.ReadDoubleLittleEndian(payload.Slice(pos + 33, 8));
			long lastAccessTicks = BinaryPrimitives.ReadInt64LittleEndian(payload.Slice(pos + 41, 8));
			pos += 49;

			entries.Add(new PersistedBlockEntry
			{
				RelativePath = relPath,
				BlockIndex = blockIndex,
				SlotIndex = slotIndex,
				ValidLength = validLength,
				BackingFileSize = backingSize,
				BackingLastWriteUtcTicks = backingTicks,
				IsValid = (flags & 2) != 0,
				IsDirty = (flags & 1) != 0,
				AiScore = aiScore,
				LastAccessUtcTicks = lastAccessTicks
			});
		}

		return (true, cleanShutdown, entries);
	}

	private static bool IsSafeRelativePath(string relPath)
	{
		if (string.IsNullOrWhiteSpace(relPath) || relPath.IndexOf('\0') >= 0 || Path.IsPathRooted(relPath))
		{
			return false;
		}
		ReadOnlySpan<char> span = relPath.AsSpan();
		int i = 0;
		while (i < span.Length)
		{
			while (i < span.Length && (span[i] == '\\' || span[i] == '/'))
			{
				i++;
			}
			int start = i;
			while (i < span.Length && span[i] != '\\' && span[i] != '/')
			{
				i++;
			}
			if (i - start == 2 && span[start] == '.' && span[start + 1] == '.')
			{
				return false;
			}
		}
		return true;
	}
}

# HyperCache X (HCX) v2.4.0

低速な HDD の I/O を、**Tier 1 (既存 RAMDisk MMF 優先 / プロセス内 RAM) + Tier 2 (高速 SSD 上の専用キャッシュファイル)** の 3 階層ハイブリッドキャッシュで安全かつ高並列に高速化する Windows 向けユーザーモード・ストレージ加速エンジン＋永続化対応仮想 RAM ディスク＋MCP サーバーです。

---

## Rust ネイティブコア (`hcx_native.dll` / ゼロ外部依存)

L1 RAM キャッシュ・Stat キャッシュ・RAM ディスクページ管理のホットパスを、**外部クレート依存ゼロの Rust ネイティブライブラリ（[`src/hcx-native`](src/hcx-native/Cargo.toml) → `hcx_native.dll`）** へオフロードしています（`hcx_native.dll` が無い環境では従来の C# 実装へ自動フォールバック）。

- **`Native Rust RAM (高速)` L1 バックエンド（`L1BackendMode.NativeRustRam`）**:
  - 16 シャード `RwLock`（Windows ネイティブ `SRWLOCK`）・独自 FxHash・64 KB バッファプール・シャード別アトミックダーティカウンタ（ロック前スキップ）を搭載。
  - **ネイティブ Stat キャッシュ＋一括 FastPath**: `try_fast_read_range` / `try_fast_write_range` により、マルチブロック跨ぎの L1 読み書きと Stat 検証を 1 回のゼロアロケーション C ABI 呼び出しで完結。
  - UI（「L1 キャッシュ」プルダウン）から **`Native Rust RAM (高速)`** を選択でき、MCP サーバー（`HCX.Mcp`）でも利用可能時に自動有効化されます。
- **オフGC 64 KB ページ RAM ディスク（`NativeVolumeStore`）**:
  - `InMemoryVolumeStore` の 64 KB ページ群を .NET GC ヒープ外の Rust ネイティブメモリへ移行。数 GB 規模の RAM ディスク運用でも GC 走査負荷をほぼゼロ化します。
- **WinFsp 動的ローダー基盤（`winfsp_bridge`）**:
  - `kernel32.dll` (`LoadLibraryW` / `GetProcAddress`) 経由で `winfsp-x64.dll` のバージョンをネイティブ検出可能。

### Rust ネイティブコア実測ベンチマーク（Release / 1 スレッド）

| 計測項目 | C# 実装 | Rust ネイティブ (`hcx_native.dll`) | 改善効果 |
|---|---|---|---|
| L1 単体 4KB ランダムリード (200k 回) | 6,578,882 IOPS (25.7 GB/s) | **10,400,524 IOPS (40.6 GB/s)** | **+58%** (Alloc 0 B / GC 0) |
| `HybridCacheEngine` 4KB ランダムリード (200k 回) | 910,114 → 2,276,439 IOPS | **3,471,372 IOPS (13.56 GB/s)** | **元比 3.81 倍** (Alloc 0 B / GC 0) |
| `HybridCacheEngine` Write-Back 4KB ランダムライト (100k 回) | 308,760 IOPS (1,206 MB/s) | **442,754 IOPS (1,730 MB/s)** | **+43.4%** |
| 内蔵 RAM ディスク 32MB 書き込み & GC ヒープ増加 | 2,419 MB/s / +32.09 MB | **3,300 MB/s / +0.07 MB** | **書込 +36.4% / GC ヒープ 99.8% 削減** |

---

## v2.4.0 の主な新機能

- **稼働中 `HCX.App` ↔ `HCX.Mcp` ライブ連携（Named Pipe IPC）**:
  - 現ユーザー SID のみにアクセス許可を絞ったローカル Named Pipe（`HcxControlPipeServer`）を `HCX.App` に搭載。Antigravity / Claude Code から稼働中の `HCX.App` 本体のエンジン起動・WinFsp マウント（`hcx_live_app_start`）、安全停止（`hcx_live_app_stop`）、安全終了（`hcx_live_app_exit`）、リアルタイム統計取得（`hcx_live_app_status`）、即時同期（`hcx_live_app_sync`）、事前ウォームアップ（`hcx_warm_path`）、ホットファイル Top 10 取得（`hcx_get_hot_files`）が可能です。
- **事前ウォームアップ（Pre-Warm）＆ ホットファイルピン留め（Pinning）**:
  - ゲームのアセットフォルダや開発プロジェクトを起動前に一括先読みし、L1 優先ピン留めでコールドスタートを解消します（UI ボタン＋MCP ツール両対応）。
- **永続 RAM ディスクモード（終了時自動保存・起動時自動復元）**:
  - 内蔵 WinFsp RAM ディスク（`InMemoryVolumeStore`）に `SaveToDirectory` / `LoadFromDirectory` を追加。バックアップ先フォルダを指定することで、RAM 速度のまま再起動を跨いでデータを維持できます。
- **拡張子・パス別フィルタ＆ワークロード別プリセット**:
  - `Balanced` / `Gaming` / `Development` / `MediaEditing` の 4 プリセットを搭載。動画・圧縮アーカイブ（`.mp4`, `.mkv`, `.zip` 等）は先頭から即バイパスして汚染を防ぎ、`.pak`, `.dll`, `.db`, `.cs` 等を初回から L1 優先昇格します。
- **アイドル時先行フラッシュ & バッテリー低下時セーフモード**:
  - Write-Back 稼働中でも I/O が途切れたアイドル時（既定 3 秒）に Dirty ブロックを先行同期。ノート PC でバッテリー残量 ≦ 20% になると自動で `WriteThrough` へ切替＆即時 `SyncAll()` します。
- **ホットファイル Top 10 可視化・60 秒リアルタイムスパークライン・固定アクションバー UI・JSON レポート出力**:
  - スループット／ヒット率の 60 秒推移グラフ、ホットファイル Top 10 表示、スクロール不要で常に「エンジンの起動」等へアクセスできる固定アクションバー UI、診断レポート JSON エクスポートをダッシュボードに追加。
- **WinFsp 実機互換性・ドライブ直下マウント修正**:
  - ドライブ直下（`D:\` / `E:\` 等）を加速ターゲットにした際、`TrimEnd('\\')` によりプロセスのカレントディレクトリ相対表記（`E:`）へ化けていた不具合を `CacheOptions.NormalizeDirectoryPath` で解消。
  - 内蔵 RAM ディスク（`InMemoryVolumeStore`）の既定セキュリティ記述子に WinFsp カーネル（`SeAssignSecurityEx`）必須の Owner / Group SID（SDDL）を付与し、実マウント環境でのファイル作成エラーを解消。
  - 仮想ドライブ（`HcxFileSystem`）の削除処理を `CanDelete` の属性・空ディレクトリ事前検証＋`Cleanup(CleanupDelete)` でのハンドル解放後削除へ刷新し、保護フォルダ（`System Volume Information` 等）の例外も `STATUS_ACCESS_DENIED` へ正規マッピング。
  - `Create` / `SetBasicInfo` / `SetFileSize`（ファイル拡張時）での Stat キャッシュ即時更新を徹底。
- **ホットパス高速化（ロックフリー・ゼロアロケーション・N+1 排除）**:
  - `HcxFileSystem`: フォルダ列挙（`ReadDirectoryEntry`）での N+1 `GetEffectiveFileSize` 呼び出しを排除（Dirty ブロックが無い通常時はロック・システムコール・文字列生成ゼロ化＋ジェネリック配列ソート化）、Win32 `GetFileSecurityW` P/Invoke による高速バイナリ ACL 取得、通常 `Write` 時の不要な ReadLock 削除。
  - `CacheFilterRules`: `FrozenSet<string>` Copy-on-Write スナップショット + `ReadOnlySpan<char>` ルックアップによる完全ロックフリー／ゼロアロケーション化＋HDD ミス時遅延評価。
  - `HybridCacheEngine` / `BlockKey`: `_pathHash` 事前計算（`GetHashCode` O(1) 化）、正規化済みパスのゼロアロケーション高速パス、L1/L2 ヒット時の `Path.GetFullPath` 遅延スキップ、In-Flight 退避のファイル別 O(1) 判定、`DateTime.UtcNow` サンプリング遅延取得、ビット演算によるブロック索引計算（`>> _blockShift` / `& _blockMask`）、Win32 `GetFileInformationByHandle` による 1 syscall メタデータ取得。
  - `RamCacheTier` / `InMemoryVolumeStore` / `MetadataManager` / `HcxControlIpc`: 64 KB ブロック／ページ有界再利用プール（返却時ゼロクリア・`Clear` 時解放）、`GetAlternateLookup<ReadOnlySpan<char>>()` によるゼロアロケーション探索、`ArrayPool` + `BinaryPrimitives` メタデータ読み書き、Named Pipe チャンク読み取り化。

### 速度向上の目安（HCX 非使用時との比較）

| ワークロード | HCX 非使用時（素の 7200rpm HDD） | HCX 使用時（L1 RAM / L2 NVMe） | 見込まれる速度向上 |
|---|---|---|---|
| ランダム 4KB〜64KB 読み取り（再読込・ゲームアセット・小ファイル群） | 約 1〜30 MB/s（5〜15 ms/op） | L1 ヒット時：数百〜数千 MB/s（WinFsp 経由でも数十 µs/op） | **10〜100 倍以上** |
| ランダム書き込み（Write-Back 有効時） | 約 1〜30 MB/s（同期シーク待ち） | L1 RAM 吸収＋アイドル／1 MB 結合フラッシュ | **20〜100 倍以上** |
| コールドスタート（Pre-Warm 事前読み込み済み） | 初回 HDD シーク待ち | 起動前から L1/L2 常駐（ヒット率 90%+） | **3〜15 倍** |
| データベース／開発ビルド（大量の `.cs`/`.obj`/`.db` 反復 I/O） | HDD IOPS ボトルネック | プリセット優先昇格＋16 シャード並列アクセス | **5〜30 倍** |
| 大容量動画・アーカイブの初回シーケンシャル読込 | 約 150〜220 MB/s | 自動シーケンシャルバイパス＋一括バッチ読込 | **ほぼ同等（約 0.9〜1.0 倍・キャッシュ汚染なし）** |
| すでに高速な NVMe SSD 上のファイル | 約 3,000〜7,000 MB/s | ユーザーモード WinFsp 経由のオーバーヘッドあり | **非推奨（HDD 加速用途向け）** |

> **参考（エンジン単体 `HCX.Core` Release 計測値）**: L1 RAM 64 KB ランダム読込 **10,030 MB/s（1T / 6.23 µs/op）**・**48,566 MB/s（8T 並列）**、Write-Back 64 KB ランダム書込 **17,488 MB/s（3.57 µs/op）**（同環境での直接 `FileOptions.WriteThrough` 書込 715.4 MB/s に対し約 **24 倍**）。実際の仮想ドライブ経由では WinFsp のカーネル／ユーザーモード切替オーバーヘッドが加算されます。

#### 大型ファイル vs 小容量ファイルの使い分けガイド
- **小〜中容量ファイルの再読み込み・上書き・ランダム I/O（ハイブリッド加速が最適）**: 2 回目以降の読込（または Pre-Warm 済み）や Write-Back 書込で **10〜100 倍以上** の最大効果を発揮します。
- **小容量ファイルの大量「新規作成・コピー」（内蔵 RAMディスクが最適）**: ハイブリッド加速ではファイルの新規作成（NTFS メタデータ作成）自体は安全のため HDD 側へ同期実行されます。数万個の極小ファイルを新規生成・コピー・削除する一時作業には、**「内蔵 RAMディスク」タブ**（終了時自動保存・起動時自動復元対応）を使うとメタデータ処理まで完全にメモリ上で完結します。
- **大型ファイル（動画・ISO 等）の 1 回限りのコピー**: キャッシュ汚染を防ぐため自動でシーケンシャルバイパスされ、素の HDD とほぼ等速で通過します。

### これまでの v2.3.x / v2.2.x / v2.1.x 基盤機能

- **全階層キャッシュのシャード並列化**: `RamCacheTier`（最大 16 シャード）、`RamDiskFileCacheTier`（最大 16 シャード + `MemoryMappedFile` ゼロシステムコール）、`SsdFileCacheTier`（最大 8 シャード並列 NVMe I/O）＋空シャード退避フォールバック。
- **高速化エンジン**: `AiAccessScorer` ロック競合解消＆L1 ヒット時軽量パス、シーケンシャル一括バッチ Read、有界チャネルによる非同期シーケンシャル先読み（Read-Ahead）、`HcxFileSystem` の Win32 `GetFileAttributesW` 1 回化、`InMemoryVolumeStore` 固定 64 ストライプ＆世代ハンドル管理。
- **運用・配布**: 二重起動防止（Mutex＋IPC）、複数ドライブ・RAMDisk プロファイル永続化、デュアル ZIP パッケージ（`HCX.App.exe` + `HCX.Mcp.exe` 同梱）＋`SHA256SUMS.txt`、WinFsp 実機 E2E スクリプト。

---

## 基本的な使い方（クイックスタート）

1. **WinFsp の導入（初回のみ）**: 仮想ドライブ機能を使うため、`winget install WinFsp.WinFsp`（またはアプリ内のセットアップボタン）で導入します。
2. **アプリの起動**: `HCX.App.exe` を起動します（Antigravity / Claude Code からは `hcx_launch_app` で直接起動可能）。
3. **設定の確認・選択**（右ペイン「ハイブリッド加速」タブ）:
   - **加速ターゲット**: 高速化したい HDD ドライブ（例: `D:\` / `E:\`）またはフォルダを選択。
   - **L1 キャッシュ**: 既存の RAMDisk があれば自動検出・優先使用（MMF ゼロシステムコール）、無ければプロセス内 RAM を使用。
   - **L2 SSD キャッシュ先**: 高速な内蔵 SSD（例: `C:\`）と上限容量を選択。
   - **仮想ドライブ**: 空きドライブ文字（例: `O:` / `Y:`）を選択。
4. **加速開始**: 右下固定アクションバーの **「エンジンの起動」** を押すと仮想ドライブ（例: `HCX (E:) (Y:)`）がマウントされます。
   - **仮想ドライブとは？**: 元の HDD（例: `E:\`）に対する **高速化専用の入り口（窓口）** です。ファイルの実体は元の HDD にあり、容量が 2 倍になるわけではありません。
   - **重要**: 元の `E:\` を直接開いても HCX を通らず数値は `0` のままです。**必ずマウントされた仮想ドライブ（`Y:\` 等）経由でファイルを開く・読み書き**してください（同じファイルを 2 回読むとヒット率が上がります）。
5. **常駐・自動復元（任意）**: 「前回設定を記憶・起動時に自動復元」「Windows 起動時にトレイ常駐 (`--minimized`)」を ON にすると、次回からバックグラウンドで自動加速されます（ウィンドウ右上の `×` はシステムトレイ格納、完全終了はトレイ右クリック →「完全に終了」または MCP `hcx_live_app_exit`）。

---

## データ保護・停止時・電源断時の挙動

- **「エンジン停止」ボタン / アプリ終了 / Windows シャットダウン時**:
  1. 仮想ドライブをアンマウントして新規書込を停止
  2. `SyncAll()` により L1（RAM/RAMDisk）・L2（SSD）の全未同期（Dirty）ブロックを HDD へ書き戻し、`FlushToDisk` で確定
  3. L2 キャッシュのメタデータを SHA-256 付きでアトミック保存
  - ※仮想ドライブ上のファイルを開いている他アプリを閉じてから停止するとより安全です。
- **停電・強制電源断（瞬断）時のモード別挙動**:
  - **元の HDD 上の既存ファイル（読込対象）**: 生ディスクや NTFS 構造を直接書き換えないユーザーモード設計のため、キャッシュ原因で既存ファイルが破損することはありません。
  - **ライトスルー (`WriteThrough`)**: 毎回 HDD へ即時書込するため、キャッシュ起因のデータ消失はありません（**重要データや UPS なし環境に推奨。読込の 10〜100 倍高速化はそのまま有効**）。
  - **ライトバック (`WriteBack`)**: 未同期の直近データ（既定 3 秒のアイドル先行フラッシュ／1〜60 秒の定期同期前）が失われる可能性があります。使用する場合は同期間隔を `1〜3 秒` に短縮するか UPS 併用を推奨します。
  - **内蔵 RAM ディスク**: メモリ上の揮発ドライブのため、瞬断時は前回バックアップ保存以降の変更は消えます（一時作業・ビルド出力向け）。

---

## セキュリティ・堅牢性設計

- **生ディスク／予約デバイス名／ADS の一元遮断**: `CacheOptions.IsUnsafeDeviceOrSpecialPath` により、`\\?\` / `\\.\` / `//./` / `\??\` / `GLOBALROOT`、Windows 予約デバイス名（`CON`, `NUL`, `COM1`〜`COM9`, `LPT1`〜`LPT9` 等）、NTFS 代替データストリーム（`:stream`）をエンジン・設定・RAM ディスク・仮想 FS・MCP の全入口で拒否。
- **Named Pipe ユーザー分離 ACL & OOM DoS 耐性**: `HcxControlPipeServer` は `WindowsIdentity.GetCurrent().User` のみに `FullControl` を付与し、最大 4 並列セマフォ・5 秒タイムアウト・64 KB 入力上限・512 KB 応答上限を設定。さらに MCP stdio 入力も 1 行 256 KB 上限（超過行は破棄して `-32600` 返却＆継続）、`settings.json` 1 MB 上限・L2 メタデータ 256 MB 上限でメモリ枯渇を防止。
- **パストラバーサル & 全祖先ジャンクション越境 & 再帰制限**: 字句境界検証、`..`・NUL バイト・`.hcx` / `.hcx_bench_*` の遮断、ルートから末端までの全祖先ディレクトリに対する `ReparsePoint` 検査（`HasAnyReparsePointInAncestry`）、内蔵 RAM ディスクの最大 128 階層制限（`StackOverflowException` 防止）を徹底。
- **最小権限 & 依存パッケージ監査**: `asInvoker` マニフェスト。全 5 プロジェクトで NuGet 既知脆弱性 **0 件**。

---

## MCP サーバー対応（Antigravity / Claude Code）

外部 NuGet 依存ゼロの **MCP JSON-RPC 2.0 over stdio サーバー**（[`src/HCX.Mcp`](src/HCX.Mcp/HCX.Mcp.csproj) / `HCX.Mcp.exe`）を同梱しています。

### 提供ツール一覧（17 ツール）

| ツール名 | 機能 |
|---|---|
| `hcx_launch_app` | `HCX.App.exe` を起動（トレイ常駐済みなら前面復帰）し、任意で加速エンジンも自動起動 |
| `hcx_live_app_show` | トレイ常駐中／最小化中の `HCX.App` ウィンドウを Named Pipe IPC で即座に前面表示 |
| `hcx_live_app_status` | 稼働中 `HCX.App` 本体のライブ統計・Top 10 ホットファイル・RAMDisk 状態を取得（Named Pipe IPC） |
| `hcx_live_app_start` | 稼働中 `HCX.App` 本体の加速エンジンを起動・WinFsp マウント（現在 UI 設定または引数上書き） |
| `hcx_live_app_stop` | 稼働中 `HCX.App` 本体の加速エンジンを安全停止・アンマウント |
| `hcx_live_app_exit` | 稼働中 `HCX.App` 本体を安全同期・設定保存して終了 |
| `hcx_live_app_sync` | 稼働中 `HCX.App` 本体の全 Dirty ブロックを即時 `SyncAll()` |
| `hcx_warm_path` | 指定フォルダ／ファイルを事前ウォームアップ＆ピン留め（`HCX.App` 本体／MCP セッション両対応） |
| `hcx_get_hot_files` | ホットファイル Top 10（ヒット数・ミス数・ヒット率）を取得 |
| `hcx_get_system_info` | 物理ドライブ、検出 RAMDisk、空きドライブレター、WinFsp 導入状態、設定パスを取得 |
| `hcx_get_settings` | サニタイズ済みの `settings.json` を取得 |
| `hcx_run_benchmark` | 3 階層キャッシュ実測ベンチマークを実行し、MB/s・ヒット率・整合性を返却 |
| `hcx_start_session` | MCP 内で独立した `HybridCacheEngine` セッションを起動（最大 8 セッション） |
| `hcx_get_session_stats` | MCP セッションの `CacheStatsSnapshot` を取得 |
| `hcx_sync_session` | MCP セッションの Dirty ブロックを即時フラッシュ |
| `hcx_stop_session` | MCP セッションを安全停止 |
| `hcx_cleanup_cache` | キャッシュフォルダの孤立ファイル（`cache_*.bin`, `l1_cache_*.bin` 等）を安全削除 |

### Claude Code での接続方法

リポジトリ直下に [`.mcp.json`](.mcp.json) を配置済みのため、Claude Code でプロジェクトを開くだけで `hypercache-x` が自動認識されます。グローバル登録する場合：

```powershell
claude mcp add hypercache-x -- "E:\HCX\src\HCX.Mcp\bin\Release\net10.0-windows\HCX.Mcp.exe"
```

### Antigravity での接続方法

`%USERPROFILE%\.gemini\config\mcp_config.json` の `mcpServers` に追加してください：

```json
{
  "mcpServers": {
    "hypercache-x": {
      "command": "E:\\HCX\\src\\HCX.Mcp\\bin\\Release\\net10.0-windows\\HCX.Mcp.exe",
      "args": []
    }
  }
}
```

---

## プロジェクト構成 & 検証結果 (v2.4.0)

- [`src/hcx-native`](src/hcx-native/Cargo.toml): 外部クレート依存ゼロの Rust ネイティブコア (`ShardedRamCache`, `ShardedStatCache`, `NativeVolumeStore`, `winfsp_bridge`, C ABI FFI → `hcx_native.dll`、Rust 単体テスト **8 件**)
- [`src/HCX.Core`](src/HCX.Core/HCX.Core.csproj): 3 階層シャード化キャッシュエンジン・フィルタ・IPC (`HybridCacheEngine`, `NativeRamCacheTier`, `CacheFilterRules`, `HcxControlPipeServer`, `RamCacheTier`, `RamDiskFileCacheTier`, `SsdFileCacheTier`, `AiAccessScorer`, `MetadataManager`, `AppSettingsManager`)
- [`src/HCX.VirtualFs`](src/HCX.VirtualFs/HCX.VirtualFs.csproj): WinFsp 仮想 FS・永続化対応内蔵 RAM ディスク (`HcxFileSystem`, `InMemoryVolumeStore`, `NativeVolumeBridge`, `MemoryFileSystem`, `RamDiskHost`, `WinFspRuntime`)
- [`src/HCX.App`](src/HCX.App/HCX.App.csproj): ダークモード WPF ダッシュボード（32×8 ヒートマップ、60 秒スパークライン、ホットファイル Top 10、事前ウォームアップ、永続 RAMDisk、バッテリー保護、ライブ MCP IPC）
- [`src/HCX.Mcp`](src/HCX.Mcp/HCX.Mcp.csproj): 外部依存ゼロの MCP stdio サーバー（17 ツール）
- [`tests/HCX.Tests`](tests/HCX.Tests/HCX.Tests.csproj): xUnit 自動テストスイート（**88 件** — Rust FFI 並列・FastRead/FastWrite・日本語パス・オフGC RAMDisk・セキュリティ回帰・ADS/予約名/祖先ジャンクション/DoS 検証・ドライブ直下マウント回帰・Named Pipe IPC・Pre-Warm・永続 RAMDisk・シャード並列・ロックフリー最適化・MCP 17 ツール検証を含む）

### ビルド・テスト・配布コマンド

```powershell
# Rust ネイティブコア (hcx_native.dll) のテスト＆Release ビルド
cargo test --manifest-path src\hcx-native\Cargo.toml --release
cargo build --manifest-path src\hcx-native\Cargo.toml --release

# .NET ソリューションのビルド＆テスト
dotnet restore HCX.sln
dotnet build HCX.sln -c Release --no-restore
dotnet test HCX.sln -c Release --no-build

# 配布 ZIP 2種 (Rust コア＋HCX.App.exe＋HCX.Mcp.exe 同梱) + SHA256SUMS.txt の生成
powershell -ExecutionPolicy Bypass -File .\scripts\build-release.ps1

# WinFsp 導入環境での実仮想ドライブ + RAM ディスク E2E 検証
powershell -ExecutionPolicy Bypass -File .\scripts\run-winfsp-e2e.ps1
```

仮想ドライブマウント機能および内蔵 RAM ディスク機能を利用する場合は WinFsp を導入してください: `winget install WinFsp.WinFsp`

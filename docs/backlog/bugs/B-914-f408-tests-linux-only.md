# B-914: F-408 の試験のうち `/proc` を要らない物を、Linux 以外（macOS・BSD）でも回す

**状態: 直した（2026-12-23。E2E 12 本のうち 9 本・単体 5 本を全 unix で回す。`/proc` を読む 3 本と CPU 時間の確かめは Linux のまま）**。優先度 P2。

## 内容

- 事象: E2E `f408_h2_static_streaming_tests` は `mod` ごと Linux 限定、`pull.rs` の単体の多くも Linux 限定。Linux 以外は塊の読みが必ず `offload()` を通る別の経路なのに、F-408 の試験としては見ていなかった。
- した事:
  - E2E のファイルを `cfg(unix)` に。Linux に残す試験は 3 本（下の理由）と `f408_one_byte_windows_…` の CPU 時間の確かめの塊だけ（断言・しきい値は変えていない）。
  - 素の HTTP/2 のクライアント・`serial`・`note`・`MIB` を `tests/standalone/h2_raw_client.rs`（`cfg(all(unix, feature = "http2"))`）へ移した。`b893_` の試験の中身と対象の OS は変えていない。
  - 単体は下の表。

### E2E で Linux に残した試験

| 試験 | 理由 |
|---|---|
| `f408_non_reading_client_releases_streams_and_fds` | `/proc/<pid>/fd` の数を見る |
| `f408_held_streams_do_not_hold_file_contents` | `VmRSS` と fd の数を見る |
| `f408_reset_of_waiting_streams_releases_fds` | `/proc/<pid>/fd` の数を見る |

### 単体 `src/proxy/h2/pull.rs`

| 試験 | 扱い | 理由 |
|---|---|---|
| `f408_write_buffer_is_kept_across_large_responses` | 全 unix | Linux 固有の前提なし（`tempfile`） |
| `f408_offloaded_reads_are_capped_per_worker` | 全 unix | `/proc/version` は「必ず offload を通る」ためだけ。Linux 以外は一時ファイル |
| `f408_reads_of_closed_connections_are_capped` | 全 unix | 同上 |
| `f408_a_read_slot_passes_over_closed_waiters` | 全 unix | 同上 |
| `f408_reads_of_reset_streams_count_until_they_finish` | 全 unix | 同上 |
| `f408_a_waiting_read_starts_over_from_the_page_cache` | Linux のまま | `RWF_NOWAIT` のページキャッシュの当たりを見る |
| ほかの 4 本 | 変更なし | もとから全 OS |

Linux では `uncached_file` は今までどおり `/proc/version`。

- 見つけた所: 2026-12-23 起票。p18 の統合の確かめで親が見つけた。試験の穴

## 確かめ

- 枝の先頭 bfad7fec（7af2cb4f + import の手直し）。
- 51321771166（Linux `full`・E2E `f408_ b893_`、7af2cb4f）: 赤。`h2_raw_client.rs` の `use parity::*` の抜け（E0425）。bfad7fec で直した。
- 51321765852・51321759909（macOS、7af2cb4f）: 同じ誤りになるので取り消し。
- bfad7fec で起動（結果は未確認）: 51322833362（macOS E2E `f408_` repeat=3）・51322839380（macOS 単体 `f408_` repeat=5）・51322846276（Linux clippy `full,epoll`）。

## 確かめていないこと・残り

- BSD（FreeBSD・NetBSD・OpenBSD）のゲストでの実行（親が回す）。
- 未起動（同時 3 本の上限と待ちの上限のため）: Linux の E2E `f408_ b893_`（`full`・`full,epoll`、repeat=3）・単体 `f408_` repeat=5（両方）・clippy `full`・macOS の clippy・Windows の `test-lib`（絞り込みなし）。
- 変異の確かめはしていない（製品の直しが無い）。

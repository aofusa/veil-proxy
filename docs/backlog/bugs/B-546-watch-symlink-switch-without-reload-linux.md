# B-546: `watch = true` でも、File のルートの `path` のシンボリックリンクを付け替えただけ（リロード無し）では新しい先を配信しない（Linux）

**状態: 未着手（2026-12-06 起票。[B-522](B-522-static-root-symlink-switch-not-picked-up-on-reload.md) の確認で見つけた）**

## 事象

- `docs/guide/compression-cache.md` の「Static File Caches Follow Disk Changes」（英日）は、`watch = true` なら「ルートの `path` の
  `mv`・シンボリックリンクの付け替え」でもキャッシュを作り直して追従すると書いている。
- Linux で試すと追従しない（2026-12-06、B-522 を直した木の debug ビルド、`open_file_cache_watch = true`・`[static_file_cache] watch = true`、
  `threads = 1`）:
  1. `path = "<dir>/current"`（`current -> releases/1`）で起動 → `release-1`
  2. `ln -sfn releases/2 current.tmp && mv -T current.tmp current`、2 秒待つ → `release-1`（2 回とも）
- 記録: `docs/artifacts/v0120-backlog/b-522/03-manual-checks.txt`

## 原因（コードの読み。実験は上の 1 件だけ）

- inotify の監視は親ディレクトリの通知でルートの差し替えを捉え、監視を付け直して世代を進める（`cache::watch` の `Owner::Parent`・`reattach`）。
  キャッシュのエントリは作り直される。
- しかし作り直しの open は、起動時に開いた静的ルートの dirfd（`cache::resolve` の `LINUX_ROOTS`）に対する `openat2` で、dirfd は古い
  ディレクトリを指したまま。新しいエントリも古い先から作られる。
- B-522 でリロードのときは dirfd を開き直す（`dup3`）ようにしたので、リロードすれば新しい先になる。リロード無しの追従だけが残る。

## 改修案

- 監視のスレッドがルートの差し替えを捉えたとき（`Owner::Parent` の `IN_CREATE`・`IN_MOVED_TO`）に、B-522 の `reopen_replaced` と同じ
  開き直しを呼ぶ。監視のスレッドは Landlock の中なので、新しい先が `landlock_read_paths` の外なら開けない（前の dirfd のまま警告する）。
- または文書を直す（リンクの付け替えはリロードで反映する、と書く）。どちらにするかは設計の判断（「読み込み時に解決する」という
  B-522 の文書の約束と、`watch` の約束のどちらを取るか）。
- kqueue の OS（FreeBSD は登録した dirfd を使うので同じ問題があり得る。macOS・OpenBSD・NetBSD は名前で開くので封じ込めの検査次第）も確かめる。

## 関連

- [B-522](B-522-static-root-symlink-switch-not-picked-up-on-reload.md)・F-272（`watch`）・F-153（dirfd）

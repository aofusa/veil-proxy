# B-522: 静的配信のルートがシンボリックリンクを指すとき、リンクの先を切り替えて SIGHUP しても古い先を配信し続ける

**状態: 未着手（2026-11-30 起票。[B-516](B-516-route-backend-build-failure-falls-through.md) の計画の「リロードをまたいで残るメモ」の推測を、
release ビルドの実験で確かめた）**

## 事象

- File のルートの `path` に、リリースごとのディレクトリを指すシンボリックリンク（`current -> releases/1`）を書き、リンクの先を
  `releases/2` へ切り替えてから SIGHUP で設定を読み直しても、veil は `releases/1` の内容を返し続ける。再起動するまで変わらない。
  `ln -sfn` でリンクを付け替えてリロードする配置（よくあるデプロイの形）が効かない。
- 実験（2026-11-30、2026-11-26 の release ビルド、`threads = 2`、キャッシュの設定なし）:
  1. `path = "<dir>/current"`（`current -> rel1`）で起動 → `release-1`
  2. `ln -sfn rel2 current` → `release-1`（リロード前。起動時に解決した先を使うので、ここまでは想定どおり）
  3. SIGHUP（「Configuration reloaded successfully」が出る）→ 4 回とも `release-1`
  4. もう一度 SIGHUP → `release-1`
- 原因の候補（どれが効いているかは直すときに確かめる）:
  - `canonical_base_memoized`・`is_dir_memoized` のメモ（`src/config/loaded.rs` の `CANONICAL_BASE_MEMO`・`IS_DIR_MEMO`）は
    スレッドローカルで、消すのは NetBSD の chroot の後だけ。設定のリロードのスレッドは、最初に解決した結果を次のリロードでも使う。
  - 静的ルートの dirfd の登録（`cache::resolve::register_static_roots`）が、同じパスの文字列では開き直されない。
- nginx は要求ごとに `root` を辿るので、リンクの付け替えはリロード無しで効く。veil は起動・リロードの時に解決した先を使う作り
  （要求ごとに辿らない。F-153）なので、少なくともリロードでは新しい先を見るべき。

## 改修案

- 設定の読み込み（起動・リロード）のたびに、メモを捨ててから解決する（読み込みは要求の経路ではないので、費用は問題にならない）。
- 静的ルートの dirfd も、リロードで解決し直した先が変わっていれば開き直す（FreeBSD の capability mode では、登録済みの
  ディレクトリの外へは変えられない。その場合は今までどおり拒否する）。
- 文書: `routing.md` か `running.md`（英日）に、シンボリックリンクの先は起動・リロードの時に解決することを書く。
- 試験: 自己完結型 E2E で、上の手順の 3 が `release-2` になること（io_uring と epoll。`open_file_cache`・`static_file_cache` の
  有無の両方）。

## 関連

- F-153（静的配信のパスの解決）・B-64（メモ化）・[B-516](B-516-route-backend-build-failure-falls-through.md)

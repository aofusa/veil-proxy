# B-547: FreeBSD（capability mode の外）で、File のルートの `path` のシンボリックリンクを付け替えてリロードしても、起動時に開いたディレクトリを配信し続ける

**状態: 修正済み（[B-621](B-621-static-root-handles-owned-by-routes.md) の作り直しで直った。2026-12-13 に FreeBSD 14.3 x86_64 で確かめた。2026-12-06 起票。[B-522](B-522-static-root-symlink-switch-not-picked-up-on-reload.md) で Linux だけを直した残り）**

## 事象（コードの読み）

- FreeBSD は起動時に File のルートの dirfd を `security::capsicum::init_static_dirfds` で開き（`STATIC_DIRS`、`OnceLock`）、capability mode
  かどうかに関わらず静的配信をその dirfd 相対の `openat(O_RESOLVE_BENEATH)` で開く（`open_static_ro`・`stat_static`）。
- リロードは dirfd を開き直さないので、Linux の B-522 と同じく、リンクを付け替えてリロードしても再起動まで古い先を配信する。
- B-522 の後もこの挙動は変えていない（ガイドの `routing.md`「Symbolic Links in `path`」は FreeBSD は再起動が要ると書いた）。
  B-522 で、リロードで先が変わったルートの静的配信のキャッシュは捨てるようになった（FreeBSD でも動くコード）が、作り直すエントリも
  古い dirfd から開く。

## 改修案

- capability mode の外（`cap_enter` していない）では、リロードのときに Linux の `reopen_replaced` と同じく、パスを開き直して
  デバイス・inode が変わっていれば dirfd を差し替える（`dup2` は FD_CLOEXEC を落とすので `F_DUP2FD_CLOEXEC` か `dup3`。
  `limit_static_dir_rights` を新しい fd にも掛ける）。`STATIC_DIRS` の canonical 形（`registered_canonical_root`）も更新が要る
  （今は `OnceLock` の中の値）。
- capability mode の中は新しいディレクトリを開けないので今のまま（リロードは成功し、起動時のディレクトリから応える）。
- FreeBSD の VM（`tools/qemu/`）で B-522 の自己完結型 E2E（`tests/standalone/static_root_reload_tests.rs`）を回す。今の試験は
  リロードの前は Linux だけ旧い先を求めるので、FreeBSD では「リロードの後に新しい先」が落ちるはず（それが本チケットの再現になる）。

## 直ったこと（B-621）

- B-621 で、静的配信はルートのハンドル（設定の読み込みが開いたディレクトリ）の下だけを開くようになり、起動時の `STATIC_DIRS` で
  配信しなくなった。リロードはルートを開き直し、指す先が変わっていれば新しいハンドルにする（どの OS でも同じ関数）。FreeBSD の
  capability mode の中では、リロードが開けるのは起動時の静的配信のディレクトリの下だけなので、付け替えは再起動まで（今までどおり。
  `routing.md`）。
- 確かめたこと（2026-12-13、FreeBSD 14.3 x86_64 のゲスト、7b39bc56〈B-621 の 1 回目〉、`enable_capsicum = true` の有無の両方）:
  (A) ルートのシンボリックリンクを付け替えて SIGHUP すると新しい先を配信する、(B) `watch = true` は最後の段の付け替えをリロード無しで
  追う、(C) リロードは監視を付け直す。いずれも PASS。同じ木で単体 1481・統合 63・自己完結型 E2E 130・security-e2e（capsicum）PASS。

## 関連

- [B-522](B-522-static-root-symlink-switch-not-picked-up-on-reload.md)・F-123・F-178（capsicum の静的配信・リロード）

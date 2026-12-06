# B-547: FreeBSD（capability mode の外）で、File のルートの `path` のシンボリックリンクを付け替えてリロードしても、起動時に開いたディレクトリを配信し続ける

**状態: 未着手（2026-12-06 起票。[B-522](B-522-static-root-symlink-switch-not-picked-up-on-reload.md) で Linux だけを直した残り。FreeBSD では未確認）**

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

## 関連

- [B-522](B-522-static-root-symlink-switch-not-picked-up-on-reload.md)・F-123・F-178（capsicum の静的配信・リロード）

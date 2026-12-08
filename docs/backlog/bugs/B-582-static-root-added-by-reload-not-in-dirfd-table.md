# B-582: リロードで足した File のルートは Linux の dirfd の表に入らず、`path` のシンボリックリンクを付け替えると次のリロードまで 403 になる

**状態: 未着手（2026-12-08。B-546 の作業で見つけた）**

## 事象

- Linux の静的配信は、起動時に開いたルートの dirfd（`src/cache/resolve.rs:667` の `LINUX_ROOTS: OnceLock<Vec<LinuxRoot>>`）に
  対する `openat2(RESOLVE_BENEATH)` で開く。`register_static_roots` は `LINUX_ROOTS.set(dirs)` で、2 回目以降は無視される
  （`:733`。コメントも「複数回呼ばれても 2 回目以降は無視される」）。リロードは登録済みのルートの dirfd を開き直すだけ
  （`reopen_replaced`）で、表は作り直さない。
- そのため、リロードで足したルートは表に無く、名前で開く経路を通る。この経路は、最後のリロードで解決した `path` の正規化した
  パス（`canonical_base`）で封じ込めを検査するので、`path` のシンボリックリンクを付け替えると、正規化したパスが新しい先で基準の
  外になり、次のリロードまでリンクの下の要求が 403 になる（[B-546](B-546-watch-symlink-switch-without-reload-linux.md) の
  「OS ごとの動き」・`b546_watch_on_a_route_added_by_reload_needs_a_reload` で確かめた。B-522 も参照）。
- macOS・OpenBSD・NetBSD・Windows は全部のルートがこの名前で開く経路なので、すべてのルートが同じ動きになる（B-546 の
  記録。実行して確かめていない）。

## 案

- リロードで足したルートの dirfd を開いて表に足す。表は `OnceLock` なので、`Mutex`/ArcSwap の表に替える（要求ごとの検索は
  ホットパスなので、読み取りにロックを足さない設計が要る）。
- または、起動時に決まるルートだけが付け替えに追従すること・リロードで足したルートは付け替えの後にリロードが要ることを
  `docs/guide/compression-cache.md`（英日）に書く（B-546 は OS ごとの動きとして書いている）。

## 関連

- B-522・B-546・B-547（FreeBSD）・F-153（dirfd）

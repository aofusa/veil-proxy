# B-582: リロードで足した File のルートは Linux の dirfd の表に入らず、`path` のシンボリックリンクを付け替えると次のリロードまで 403 になる

**状態: 修正済み（2026-12-09、[B-621](B-621-static-root-handles-owned-by-routes.md) で直した。最初の方式〈穴のあるルートの表と猶予〉は main に入る前に取り下げた。B-621 を参照）**

2026-12-08 起票。B-546 の作業で見つけた。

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

## 原因（2026-12-08 に確かめた）

- 起票の読みどおり。`LINUX_ROOTS` は `OnceLock` で、起動時の `register` だけが作り、リロード（`set_configured_roots` →
  `reopen_replaced`）は表にあるルートの dirfd を開き直すだけだった。
  - リロードで足したルートは表に無いので、HTTP/1.1・HTTP/2・HTTP/3 とも名前で開く経路（canonicalize と、最後の読み込みで解決した
    `canonical_base` での封じ込めの検査）を通った。リンクを付け替えると、正規化したパスが新しい先になって `canonical_base` の外に
    なり、次のリロードまで全プロトコルが 403 を返した（`watch` の有無を問わない。監視はエントリを作り直させるだけで、開き直す
    dirfd が無い）。
  - 同じ理由で、リロードで外したルートは表に残り続けた。HTTP/1.1 はルートを問わず、パスが前方一致した最も深い表のルートの dirfd で
    開く（`open_cached_for_request`・`open_beneath_for_request`）ので、外した入れ子のルート（`site/b`）の下は、外側のルート
    （`site`）の要求でも外したルートの dirfd（外した後は開き直さない）から開いた。`site/b` を別のディレクトリに差し替えると、
    HTTP/1.1 だけ前のディレクトリ（`mv` で移した先。`site` の外へ移せば `site` の外）の中身を返した。

## 修正

- [B-621](B-621-static-root-handles-owned-by-routes.md)（ルートが持つディレクトリのハンドル）で直した。ルートの表は無くなり、
  設定の読み込み（起動・リロード）がルートごとにディレクトリを開いてルートに持たせる。リロードで足したルートも読み込みで開き、
  付け替えはリロードか監視が新しいハンドルをルートのスロットへ置いて追う。要求は自分のルートのハンドルの下だけを開くので、外した
  ルートのハンドルを別のルートの要求が使うことも無い。
- 最初の方式（`LINUX_ROOTS` を読み込みごとに作り直す表にし、開けないルートを「穴」として持ち、外したルートを 60 秒の猶予の間だけ
  穴に残す）は、レビューで猶予を待ち越した要求・キャッシュへの遅れた挿入・2 段目の open が実体のパスからルートを選び直すことなどの
  漏れが見つかり、main に入る前に取り下げた（B-621 の「経緯」）。

## 確かめたこと

修正前は c010abca に試験だけを足したビルド（(a)・(b)・(d) は「足したリロードが dirfd を開いた」ログの確かめを外して、動きで
比べた。2026-12-08、aofish の WSL2〈Linux 6.6〉、debug ビルド）。修正後は B-621 の木（B-621 の「確かめたこと」）。

| 試験（自己完結型 E2E、`tests/standalone/static_root_reload_tests.rs`） | 修正前 | 修正後 |
|---|---|---|
| (a) `b582_route_added_by_reload_follows_a_switch_on_the_next_reload`（`watch` 無し、キャッシュの有無の両方。付け替えの後 2 秒は前の先を返し、次のリロードで新しい先。2 回付け替える） | 失敗（付け替えの直後に `H1 returned 403 ""`） | 通る |
| (b) `b582_watch_follows_a_switch_of_a_route_added_by_reload`（`watch = true`。付け替えの後、全プロトコルが前の先か新しい先を 200 で返しながら新しい先へ） | 失敗（`H1 returned 403 ""`） | 通る |
| (c) `b582_outer_root_sees_current_files_after_a_nested_root_is_removed`（内側 `site/b` のルートをリロードで外し、`site/b` を別のディレクトリに差し替える） | 失敗（`H1 returned 200 "inner-1", want 200 "inner-2"`。HTTP/2・HTTP/3 は通っていた） | 通る |
| (d) `b582_routes_added_and_removed_by_reload_under_seccomp_and_landlock`（(a)・(b)・(c) を seccomp〈filter〉と Landlock の下で） | 失敗（(a) の段で `H1 returned 403 ""`） | 通る |

- 置き換えた試験: `b546_watch_on_a_route_added_by_reload_needs_a_reload`（付け替えの後は 403 を期待していた）。(b) が同じことを
  確かめる。

## 関連

- B-522・B-546・B-547（FreeBSD）・F-153（dirfd）・B-621

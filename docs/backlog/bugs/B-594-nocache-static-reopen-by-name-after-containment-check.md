# B-594: `cache` の feature の無いビルドの静的配信が、封じ込めを正規化したパスの文字列で確かめた後に名前で開き直していた

**状態: 修正済み（2026-12-09、[B-621](B-621-static-root-handles-owned-by-routes.md) で直した。最初の方式〈穴のあるルートの表と猶予〉は main に入る前に取り下げた。B-621 を参照）**

**優先度: P2**

2026-12-08 起票。B-584 の「残り」を確かめる中で見つけた（B-432 が `cache` のあるビルドだけを直していた）。

## 事象

- `cache` の feature の無いビルドの静的配信は、属性を調べるとき（`cache::fetch_file_info_uncached`）に fd を持たない。登録済みの
  dirfd のルートの下でないパスは、`canonicalize()` した正規化したパスを返し、呼び出し側がその文字列でルートの封じ込めを確かめる
  （`sendfile_base_contains`）。登録済みの dirfd のルートの下でないのは、Linux で開けなかったルート（B-431）・リロードで外して
  猶予の間のルート（B-582）・`openat2` の使えない環境の全部、macOS・OpenBSD・NetBSD・Windows は全部、FreeBSD は登録されて
  いないルート（リロードで足したもの等）。
- HTTP/1.1（`proxy::sendfile`）は送る前にそのパスを `runtime::io::OpenOptions::open` で開き直すが、登録済みの dirfd のルートの
  下でなければ名前で開いた（`std::fs::OpenOptions::open`）。
- HTTP/2・HTTP/3（`cache::get_static_file_with_content` の `cache` の無い版の `open_and_read_uncached`）の canonicalize の経路も、
  確かめた後に正規化したパスを `File::open` で名前で開いた。
- ルートの下に書き込める者が、確かめてから開くまでの間に途中の段（`d`）をルートの外を指すシンボリックリンクへ入れ替える競合に
  勝つと、ルートの外のファイル（veil の実行者が読めるもの）を返した。B-432 が `cache` のあるビルドで直したのと同じ形。
- 当たるのは `cache` の無いビルド（`cargo install veil-proxy` を `--features full` 無しで入れたもの等、既定の feature だけの
  ビルドを含む）。配布のバイナリ・コンテナイメージ・パッケージは `full*`（どれも `cache` を含む）なので当たらない。v0.11.0 は
  B-432 の前なので、全部のビルドに同じ競合があった。

## 原因

- B-432 は `cache` のあるビルドの経路（`OpenFileCache::fetch_file_info` の canonicalize の経路・`fallback_open_beneath`）だけを
  直し、正規化したルートから開く `resolve::open_canonical` を `cfg(all(unix, feature = "cache"))` にした。`cache` の無いビルドの
  2 つの open は名前で開いたまま残った。

## 修正

> 取り下げた最初の方式の記録（main には入っていない）。今の修正は [B-621](B-621-static-root-handles-owned-by-routes.md)。

- `src/cache/resolve.rs`: `open_canonical` を `cache` の有無によらず unix で使えるようにした（設定の File のルートの正規化した
  形 `CANONICAL_ROOTS` は、前から unix の全部のビルドで設定の読み込みごとに作っていた）。
- `src/runtime/io.rs`: `OpenOptions::open` の offload の中の open（`open_blocking`）は、読み取り専用で、登録済みの dirfd のルートが
  決めない（Linux の `open_cached_for_request`・`open_beneath_for_request`、FreeBSD の `open_static_ro` が `None`）ときは、名前で
  開く代わりに `open_canonical` で開く（設定の静的ルートの下ならルートから 1 段ずつ `openat(O_NOFOLLOW)`、どのルートの下でも
  なければ名前で開く）。書き込み系のフラグ（`write_like`）を unix の全部で数えるようにした。`runtime::io::OpenOptions` の呼び出し
  元は静的配信の HTTP/1.1（`proxy::sendfile`）だけ。
- `src/cache/mod.rs`: `open_and_read_uncached` の canonicalize の後を `read_canonical_uncached` に分け、封じ込めを確かめた後に
  `open_canonical` で開く。
- 登録済みの dirfd のルートの下の経路には何も足していない（HTTP/1.1 はワーカーの上の `open_cached_for_request`、offload の中の
  `open_beneath_for_request` で返る。HTTP/2・HTTP/3 は `open_beneath_in_root` で返る）。canonicalize の経路だけ、名前で開く
  1 回が段の数 + 1 回の `openat` と `fcntl` 2 回になる（offload のスレッドの上。その経路はもともと `realpath` を伴う）。
- 最後の段は `O_NONBLOCK` で開いてから外すので、HTTP/2・HTTP/3 の canonicalize の経路で名前付きパイプを開いても offload の
  スレッドが止まらなくなった（以前の `File::open` は相手が開くまで止まった）。
- Windows は今までどおり名前で開く（unix の `openat(O_NOFOLLOW)` に当たる、1 段ずつリパースポイントをたどらずに開く手段を
  まだ持たない）。直すには、各段を `FILE_FLAG_OPEN_REPARSE_POINT` で開いてリパースポイント（シンボリックリンク・ジャンクション）
  なら断り、次の段を親のハンドルから相対に開く（`NtCreateFile` の `RootDirectory`）か、開いた後で `GetFinalPathNameByHandleW` の
  パスがルートの下かを確かめ直す必要がある。`cache` のあるビルドの Windows（`OpenFileCache::fetch_file_info` の
  `cfg(not(unix))`）も同じ。
- 利用者向けの文書は変えない（ビルドの feature ごとの封じ込めを書いていない。`security.md` の `openat2` の注の「1 段ずつの
  `openat(O_NOFOLLOW)`」が、`cache` の無いビルドでも正しくなった）。

## 確認（2026-12-09、aofish の WSL2〈Linux 6.6〉、debug ビルド）

> 取り下げた最初の方式の記録（main には入っていない）。今の修正は [B-621](B-621-static-root-handles-owned-by-routes.md)。

| 試験 | 修正前 | 修正後 |
|---|---|---|
| 単体 `runtime::io::tests::b594_read_only_open_refuses_a_component_swapped_to_a_symlink`（unix。設定の File のルートを正規化したルートの一覧だけに入れ〈dirfd の表には入れない〉、確かめたときの正規化したパスを作ってから途中の段をルートの外を指すシンボリックリンクへ入れ替え、`OpenOptions::open` で開く。子プロセスで走る） | 失敗（`opened ".../root/d/f.txt" through the swapped component: "outside"`） | 通る（`--no-default-features --features http2` と `--features full`） |
| 単体 `cache::nocache_file_info_tests::b594_canonical_fallback_refuses_a_component_swapped_to_a_symlink`（unix、`cache` の無いビルド。同じ入れ替えの後に `read_canonical_uncached` で読む） | 失敗（`read ".../root/d/f.txt" through the swapped component: b"outside"`） | 通る（`--no-default-features --features http2`） |

- 修正前は、試験と試験用の関数（`set_canonical_roots_for_test`・`run_test_in_child`）と `read_canonical_uncached` への分割を
  入れ、2 つの open だけを名前で開くまま戻したビルドで比べた（`cargo test --lib --no-default-features --features http2 -- b594`）。
- `cache` の無いビルド: `cargo check --no-default-features`・`cargo check --no-default-features --features http2`・`cargo build`
  （既定の feature）が通る。`cargo test --lib --no-default-features --features http2` は 938 件通り、5 件（圧縮の試験。
  `legacy_bin_tests::compression_config_tests` の 3 件と `static_response::tests` の 2 件）が失敗する（`compression` の
  feature が要るのに `cfg` を付けていない試験。c010abca でも同じ 5 件が失敗する）。
- 競合そのもの（canonicalize と open の間に入れ替える）は再現していない。試験は「確かめた後の正規化したパス」を作ってから段を
  入れ替え、送る前の open（HTTP/1.1 は `OpenOptions::open` そのもの、HTTP/2・HTTP/3 は canonicalize の後の
  `read_canonical_uncached`）が断ることを見る。canonicalize・確かめ・open をつなぐ部分（`open_and_read_uncached` の 2 行、
  `proxy::sendfile` で `fetch_file_info_uncached` の結果のパスを開く流れ）は読んで確かめた。

## 残り

> B-621 で、`cache` の有無によらず要求はルートのハンドルの下だけを開くようになり、下の 1 つ目（探索の権限だけのディレクトリ）は
> B-604 として B-621 で直した。Windows は B-623。


- 正規化したルートから 1 段ずつ開く経路は、ルートと途中の段のディレクトリを `O_RDONLY | O_DIRECTORY` で開くので、読み取りの
  権限が無く探索の権限だけがある（`0711` 等の）ディレクトリの下は開けず 404 になる。`cache` のあるビルドは B-432 から同じで、
  この修正で `cache` の無いビルドも同じになった（以前は名前で開けた）。登録済みの dirfd のルートの下は `openat2` が探索の権限
  だけで途中の段を解決するので当たらない（ルート自身は読み取りの権限が要る）。Linux は `O_PATH` で開けば探索の権限だけで済む
  （→ [B-604](B-604-static-search-only-directory-404-on-stepwise-open.md)）。
- Windows（上）。

## 関連

- B-432・B-431・B-582・B-584

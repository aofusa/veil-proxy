# B-584: 静的配信の圧縮結果のキャッシュは世代を本文の読み取りの後で読むので、差し替えと行き違った要求が古い本文の圧縮結果を新しい世代で保存し得る

**状態: 修正済み（2026-12-08、fix/v0120-b582-static-followups）**

2026-12-08 起票。B-546 の作業（F-272 の順序の調べ）で見つけた。

## 事象

[B-546](B-546-watch-symlink-switch-without-reload-linux.md) の「残り」に挙げた 3 つ（どれも実行して再現してはいない。コードの読み）。

1. **圧縮結果のキャッシュの世代の読み取りが本文の後**。`src/cache/compressed.rs` の `get_or_compress` は、呼び出し側が本文を
   読み終えた後（`src/static_response.rs:856` 付近の `build_bytes_response`）に `crate::cache::watch::stamp(cfg.watch_gen)` を読む
   （`compressed.rs:277`）。付け替えと重なった要求が古い本文を圧縮し、その結果を新しい世代の印で保存し得る。キーの `ident` は
   `file_ident(size, mtime_secs)`（`compressed.rs:72`。大きさと更新時刻〈秒〉だけ）なので、新しいファイルと大きさ・更新時刻が
   同じなら、`valid_duration_secs` まで、またはそのパスの本体が入れ替わるまで古い本体の圧縮結果を返す。F-272 からある順序の問題。
2. **事前圧縮の兄弟（`app.js.br`）は元のファイルとは別に開く**（`src/cache/precompressed.rs:53`〜の `lookup`）。重なった 1 つの
   応答で、元のファイルの検証子（ETag・Last-Modified）と兄弟の本体が別のディレクトリのものになり得る。
3. **監視の開き直しがリロードの比べる「ルートが指すもの」を更新しない**（B-522 の `note_root_identities`。`src/cache/resolve.rs`。
   監視の `reopen_static_root` は dirfd を入れ替えるだけ）。付け替えの後の最初の
   リロードで静的配信のキャッシュをもう 1 回捨て、info の行を 1 本出す（中身は正しい。作り直しが 1 回増えるだけ）。

## 案

- 1: `get_or_compress` に本文を読む前の世代（`stamp`）を渡す、または `file_ident` に B-546 の `FileId`（装置と inode）を足す。
  `build_bytes_response` の呼び出し（HTTP/2・HTTP/3。`src/proxy/h2_request_body.rs:169` ほか）まで値を渡す変更になる。
- 2: 兄弟を開いた後に、元のファイルと同じ `FileId` のディレクトリ側かを確かめる、または世代が進んでいたら兄弟を使わない。
- 3: 監視の開き直しで `note_root_identities` も更新する。

## 原因（2026-12-08 に確かめた）

起票の読みどおりの 3 つ。1. と 3. は試験で再現した（下の「確かめたこと」）。

1. **圧縮結果のキャッシュ**:
   - 世代は `get_or_compress` の中で、圧縮の直前（呼び出し側が本文を読み終えた後）に読んでいた。本文を読んだ後・圧縮する前に監視が
     世代を進めると、古い本文の圧縮結果が進んだ後の世代で入り、次の要求に当たった（単体試験で再現）。
   - 同一性（`file_ident`）は大きさと更新時刻（秒）のハッシュだけだった。監視の無いルートで、名前の差し替え（一時ファイルに書いて
     更新時刻を写してから `rename`）で大きさと更新時刻が同じ別のファイルに入れ替えると、`valid_duration_secs`（既定 60 秒）まで
     前のファイルの圧縮結果を返した（全プロトコル。自己完結型 E2E で再現）。本文が静的コンテンツキャッシュに入る大きさなら、本文を
     入れ直すときに圧縮結果も捨てる（B-496）ので起きない。本文が `max_file_size_bytes` を超えるときだけ。
2. **事前圧縮の兄弟**は、元のファイルとは別に開く（`precompressed::select` の `lookup`）。元のファイルを開いた後・兄弟を開く前に
   ルートが差し替わると、前のディレクトリの元のファイルの検証子（`Last-Modified` は元のファイルの更新時刻）で新しいディレクトリの
   兄弟を返し得た。監視は開き直しの後、配下の木の監視を付け直してから世代を進めていた（`reattach`）ので、その隙間は木の大きさに
   比例した。実行して再現はしていない（タイミング次第）。
3. **ルートの指す先の記録**（B-522 の `ROOT_IDENTITIES`）は設定の読み込みだけが書いていた。監視が追った付け替えの後の最初の
   リロードは、起動時（か前のリロード）の記録と比べて「別のディレクトリを指すようになった」と info を出し、静的配信のキャッシュを
   全部捨てた（試験で再現。中身は正しい）。

## 修正

- `cache::ReadStamp`（新しい型。`cache` feature 無しでは空）: 静的配信の要求が最初のファイルを開く前に、ルートの監視の世代を
  1 回読む（`of_route`・`of_route_config`。監視するルートは原子変数の読み取り 1 回、しないルートは何も読まない）。
  - HTTP/1.1（`proxy::sendfile::handle_sendfile`）は `get_file_info_with_config` の前、HTTP/2（`proxy::h2::h2_sendfile`）と
    HTTP/3（`http3_server::request_task` の `handle_sendfile`）は最初の `get_static_file_with_content` の前に読む。
  - `compressed::get_or_compress` は受け取った値を入れる結果に付ける（中で読み直さない）。`static_response::build_bytes_response`
    の `static_ctx` は `StaticCtx`（パス・設定・どのファイルか・読んだ世代）になった。`mode = "memory"` の経路は今までどおり `None`。
- `compressed::file_ident` は `FileIdent`（大きさ・更新時刻〈秒〉・`FileId`〈装置と inode〉）を返し、ハッシュせずにそのまま比べる。
  事前圧縮の兄弟の表（元のファイルが変わったら探し直す）も同じ値を使う。
- 事前圧縮の兄弟: `precompressed::select` は兄弟を開いた後に世代が読んだ値から進んでいれば兄弟を使わない（元のファイルの経路で、
  その場の圧縮か元のファイルを返す）。`select_with_content`（HTTP/2・HTTP/3）は兄弟の本文を読んだ後にももう一度確かめる。兄弟の
  応答は圧縮しないので、圧縮結果のキャッシュの文脈は渡さない（`None`）。
- 監視（Linux）: dirfd を開き直した（`Replaced`）直後にも世代を進める（`watch` の `reopened`。配下の監視を付け直した後の
  `reattach` の増やし方はそのまま）。残る隙間は `dup3` から増やすまでの数命令（下の「残り」）。
- `cache::resolve`（Linux）: 監視が dirfd を開き直したら、開き直しの排他（`REOPEN`）を握ったまま、ルートの今の先（新しい dirfd の
  デバイス・inode）を `ROOT_IDENTITIES` に書く（`record_root_identity`。ロックの順は `REOPEN` → `ROOT_IDENTITIES`、逆の順は無い）。
- 文書（英日）: `compression-cache.md` の「Static Content Cache and Compressed Variants」（圧縮結果は同じファイルにだけ使う。以前の
  「HTTP/1.1 は置き換わったファイルを圧縮し直す」は、大きさと更新時刻が同じ別のファイルでは成り立っていなかった）と **Swapping `path`**
  （使い回さないものに圧縮結果を足した）。
- ホットパス: 静的配信の要求ごとに原子変数の読み取りが 1 回（監視するルートだけ）、兄弟を返すときに 1〜2 回、圧縮結果のキャッシュの
  当たりで比べる値が 8 バイトから 40 バイトに増えるだけ。確保・syscall・ロックは増えない。

## 確かめたこと（2026-12-08、aofish の WSL2〈Linux 6.6〉、debug ビルド）

| 試験 | 修正前 | 修正後 |
|---|---|---|
| 単体 `cache::compressed::…::stamp_read_before_the_body_is_kept_with_the_result`（世代を読む → 進める → 圧縮して入れる → 次の要求） | 失敗（2 回目が圧縮し直さずに `old-body` を返した。修正の木で `get_or_compress` の中で世代を読み直す 1 行に戻したビルド） | 通る |
| 単体 `cache::precompressed::tests::sibling_is_not_used_when_the_route_changed_after_the_original_was_opened` | 失敗（世代が進んでも兄弟を返した。確かめを外したビルド） | 通る |
| 単体 `changed_file_identity_misses`（大きさ・更新時刻が同じ別のファイルはミス） | （古い API では書けない） | 通る |
| 自己完結型 E2E `b584_compressed_cache_tells_apart_files_with_the_same_size_and_mtime`（本文が `max_file_size_bytes` を超えるファイルを同じ大きさ・更新時刻の別のファイルに `rename` で差し替え、全プロトコルで gzip を求める） | 失敗（試験だけを当てた c010abca。差し替えの後も `old-…` を返した） | 通る |
| `b546_watch_follows_symlink_switch_without_reload`・`..._without_file_caches`（最後にリロードを足し、`cached entries are dropped` の info が出ず、`reopened` が増えないこと） | 失敗（試験だけを当てた c010abca。リロードが付け替えを数え直した） | 通る |

- `cargo test --test standalone_e2e --features full -- b584 b546 b522 b349 b348 b496`: 13 件通った（`b496` に当たる自己完結型 E2E は無い）。
- `cargo test --lib --features full -- compressed:: precompressed static_response content_cache:: watch:: resolve::`: 通った。
- `cargo clippy --all-targets -- -D warnings`（`full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`・`--no-default-features`）・
  `cargo check --no-default-features --features http2`・`RUSTDOCFLAGS=-Dwarnings cargo doc --no-deps --no-default-features --features full,api`:
  成功。`cargo fmt --all -- --check` は、この変更の外の `tests/standalone/privilege_tests.rs` の 1 か所（c010abca にある。main の
  c1e79a63 で直した）だけ。

## 見直しの指摘への対応（2026-12-09、B-621 の作業の中で）

- **open_file_cache だけを監視するルートの圧縮し直し**: `ReadStamp` は静的コンテンツキャッシュの世代が無ければ open_file_cache の
  世代を読むので、`open_file_cache_watch = true`・`[static_file_cache] watch = false` のルートでは、圧縮結果に open_file_cache の世代が
  付き、ルートの下の変更のたびに全部の圧縮結果が古くなっていた（この修正の前は付かなかった）。圧縮結果に付ける世代は静的
  コンテンツキャッシュの世代だけにした（`compressed::get_or_compress`。読むのは本文の前のまま。兄弟の確かめはどちらの世代でも使う）。
- **文書の誤り**: 「置き換えた別のファイルは大きさと更新時刻が同じでも圧縮し直す」は、消してから作り直したファイルでは成り立た
  ない（ext4 は空いた inode の番号をすぐ次のファイルに使う。大きさ・更新時刻も同じなら `FileIdent` が一致する）。
  `compression-cache.md`（英日）を「名前の変更で置き換えたとき」に直し、消して作り直す配置では `watch` か名前の変更を勧めた。
  変更時刻（ctime）を同一性に入れるかは B-624。
- **試験の穴**: `b584_compressed_cache_tells_apart_files_with_the_same_size_and_mtime` は最初に HTTP/1.1 で求めるので、後の
  プロトコルは HTTP/1.1 が作り直した結果に当たるだけで、HTTP/2・HTTP/3 の「どのファイルか」の比べ方を通らなかった。プロトコル
  ごとに置き換えてから、そのプロトコルで最初に求める確かめを足した。

## 残り

- 監視の開き直しの `dup3` から世代を進めるまでの間（排他を外して記録を書いて戻るまで）に、世代を読み・元のファイルを古い
  ディレクトリから開き・兄弟を新しいディレクトリから開き・確かめを終える要求は、まだ混ざり得る。閉じるには開き直しの前後で世代を
  奇数・偶数にする（seqlock）変更が要り、全部のキャッシュの世代の比べ方に触れるので見送った。
- HTTP/1.1 は、`cache` の feature（`full*` の全部が持つ）があれば open_file_cache の有効・無効によらず、属性を調べたときに開いた
  fd から送る（元のファイルも兄弟も。無効のときも `cache::file_cache` の `fetch_file_info` が開いた fd を応答へ渡す）。属性を
  読んだときと送るときの間に名前を差し替えられても、送るのは調べたファイル。成り立たないのは次の 2 つ。
  - `cache` の feature の無いビルド（既定の feature だけのビルドを含む）: 属性を調べるときに fd を持たず、送る直前にパスで開き直す。
    登録済みの dirfd のルートの下なら `openat2` の `RESOLVE_BENEATH` で開くが、そうでなければ正規化したパスの文字列で封じ込めを
    確かめた後に名前で開く（B-432 の競合が残る。HTTP/2・HTTP/3 の戻りの経路も同じ）。B-594 で扱う。
  - Windows: 属性を調べるときに、正規化したパスを名前で開く（`fetch_file_info` の `cfg(not(unix))` の側）。
- HTTP/1.1 の圧縮の経路の本文の登録（`proxy::sendfile::load_file_bytes` → `insert_bytes`）は、今も読んだ後に世代を読む。本文の
  キャッシュは B-349 の版（B-546 から、どのファイルかを含む）を照合するので、別のファイルの本文は当たらない。

## 関連

- B-546・B-522・F-272・B-496・B-348・B-349

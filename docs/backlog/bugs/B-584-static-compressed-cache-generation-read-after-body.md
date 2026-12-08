# B-584: 静的配信の圧縮結果のキャッシュは世代を本文の読み取りの後で読むので、差し替えと行き違った要求が古い本文の圧縮結果を新しい世代で保存し得る

**状態: 未着手（2026-12-08。B-546 の作業（F-272 の順序の調べ）で見つけた）**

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

## 関連

- B-546・B-522・F-272・B-496・B-348・B-349

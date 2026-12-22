# B-714: 静的配信の本文の送り出しが、ページキャッシュに無いページでワーカーを塞ぐ

**状態: 未着手（2026-12-20 に読んで確かめた。F-355 の設計が番号を取った。F-355 の第 2 段の後〈その送り方と計測を使う〉）**

## 事象（読んで確かめた。計測はしていない）

静的配信のファイルの本文を、ワーカーの上の同期の呼び出しで送っている。ページキャッシュに無いページに当たると、その
呼び出しがディスクを待ち、ワーカーの全部の接続が止まる。

- Linux: `sendfile(2)` をワーカーの上で呼ぶ（`src/proxy/sendfile.rs` の `sendfile_body`。平文と kTLS）。Linux の
  `sendfile` には FreeBSD の `SF_NODISKIO` に当たるものが無い。
- Linux 以外: `runtime::io::File::read_at` は `pread`（Windows は `seek_read`）をワーカーの上で呼ぶ（`src/runtime/io.rs`）。
- FreeBSD の kTLS: `sendfile_ktls`（`src/ktls_rustls.rs`）は flags 0 で呼ぶ（`SF_NODISKIO` が無い。平文の経路は付けている）。

F-304 は Linux の open と小さい読み取り（`preadv2(RWF_NOWAIT)` → 待つときだけ offload）を直したが、本文の送り出しは
そのまま。

## 直し方（F-355 の第 2 段の後に決める）

F-355 の第 2 段は、ワーカーを塞がないファイルの送り方（io_uring の SPLICE でファイル → パイプを io-wq で詰め、パイプから
ソケットへはワーカーが流す。epoll は offload で詰める）を、静的配信も使えるところ（`proxy/sendfile.rs` の隣）に置き、
もう 1 つの形（`cachestat(2)` でページが全部キャッシュにあるときだけワーカーで `sendfile`）も計測する。静的配信の最後の形は
その数字で決める（温かい静的配信は A/A の幅より遅くしない。遅くなるなら、塞がれたワーカーと比べて決める）。

## 関連

- [F-355](../features/F-355-proxy-cache-disk-tier.md)（決めたことの問 3）・F-304

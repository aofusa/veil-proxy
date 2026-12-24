# B-960: B-948 の確保の回数の断言が、lib の全部を走らせると「20 more」で落ちる

- 優先度: P2（静的配信・試験）
- 状態: 修正済み（性能は測っていない）
- 関連: [B-948](B-948-h2-precompressed-route-band-expectation-miss.md)（断言を足した票）・F-304（ワーカーの上の待たない読み）

## 事象

`proxy::h2::static_tests::b948_h2_siblings_are_looked_up_in_the_same_job` が、`full,alloc-stats` で lib の全部を走らせると
`app.js: 20 more: Cost { sibling_opens: 2, hops: 1, allocs: 29 }` で落ちる（上限 13）。名前で絞ると緑。試験のスレッドを 1 本に
しても落ちる（nightly 51493670626）。

## 原因

`runtime::io` の「`preadv2(RWF_NOWAIT)` を受け付けない」の旗は、プロセスに 1 つだった。`/proc/version` を読む試験
（`file_reads::test_support::uncached_file`。実行 51495399426 では `http3_server::tests::f408_h3_offloaded_reads_are_capped` が
最初）が `EOPNOTSUPP` で旗を立て、以後は同じプロセスのすべての静的配信の試験が「ワーカーの上で読めない」になる。

旗が立った後のワーカーの道（`cache::static_file::open_and_read_cached`）は、開いて属性を取り、兄弟も開き、本体の大きさの
バッファを確保してから読みに失敗し、offload で全部をやり直していた。**製品でも同じ**で、受け付けないファイル（overlayfs など）を
一度読んだプロセスは、帯・キャッシュに入る大きさの要求のたびに、この捨てる支度をしていた。

20 more の内訳（`app.js`・`gzip, br`。実行 51494861518 の確保の場所の追跡）:

- 元のファイルを返す時は 9 回（ワーカーの道で捨てる 2 回 = MIME の名前〈`file_cache.rs` の `from_open_attrs`〉と本体のバッファ
  〈`runtime/io.rs` の `read_cached_exact`〉、offload の道の 7 回）。
- 兄弟を返す時は 29 回（捨てる 9 回 = MIME の名前 2・元と兄弟の検証子 3 + 3〈`Validators::shared_for_file`〉・兄弟のバッファ 1、
  offload の道と送る側の 20 回）。
- 差の 20 回は、ワーカーの上で読める時と同じ 13 回と、捨てる支度の差の 7 回。

並びや確保の時機には依らず、旗が立っていれば毎回同じになる（同じスレッドの 2 回目・3 回目で同じ回数）。

## 直し

- 製品: ワーカーの道は、丸ごと読むと決めた後、旗が立っていれば兄弟を開かず・バッファを確保せずに offload へ回る
  （`runtime::io::read_cached_unsupported`。`Relaxed` の読み 1 回と分岐 1 つ。丸ごと読む要求だけ。確保・ロック・システム
  コールは増えない）。開く・属性を取る・MIME の名前の確保 1 回は残る（大きさが分かるまで、丸ごと読むかが決まらない）。
  検証子がスレッドごとの表に無い時は、その作り直しの確保 3 回も残る。
  長さ 0 のファイルは offload へ回さない（読むものが無く、ワーカーの上で返せる。本体のキャッシュの無いルートで往復が
  1 回増えないように）。
- 試験: 旗は、試験のビルドではスレッドごと。`/proc` を読む試験がほかの試験の経路を変えない。`assume_nowait_unsupported` で
  旗の立ったスレッドを作れる。
- 上の 2 本は、旗の立ったスレッドで、兄弟の有無によらず待たない読みの口（本体のバッファを確保する口）を 0 回しか呼ばない
  ことも縛る（試験用の数え `test_hooks::worker_reads`）。
- `b960_h2_without_nowait_an_empty_file_is_answered_on_the_worker`: 旗が立っていても、長さ 0 は往復 0（Linux）。Linux 以外は
  ワーカーの上で開かないので、事前圧縮の無いルートは 1、`br` のルートは 2（開いて読む 1 回と、兄弟を探す 1 回）。長さ 0 に
  限らず、帯（64 KiB 超〜256 KiB）より小さいファイルは `whole` を呼ばないので兄弟を同じ仕事の中で探さない（B-948 の範囲外。起票済みの
  [B-952](B-952-precompressed-sibling-lookup-outside-band.md)。直したら `br` のルートの期待を 1 にする）。
  最初の版は Linux 以外を一律 1 と期待していて、Windows の lib の全部（実行 51502663529。1,687 本が緑・1 本が赤）で落ちた。
  期待を OS ごとに直した（製品は変えていない）。
- B-948 の既存の断言と上限（13）は変えていない。

## 試験

- `b960_h2_without_nowait_the_sibling_is_opened_once`・`b960_h3_without_nowait_the_sibling_is_opened_once`: 旗の立ったスレッドで、
  兄弟を開くのは 1 回（直しの前は 2 回）。`alloc-stats` のビルドでは、元のファイルを返す時との差が 13 以下。

## 確かめていないこと

- 性能（命令数・スループット）。overlayfs の上の実機での確かめ。
- ワーカーの上の読みがページキャッシュに無い（`EAGAIN`）時は、今も支度を捨てる。試験でこれが 1 つの要求の 2 回に起きると、
  B-948 の断言は落ち得る（書いた直後のファイルなので、実行では見ていない）。

## 見つけた別の問題（直していない）

`static_response::Validators::shared_for_file` のスレッドごとの表（64 枠）の枠は `(size ^ mtime.rotate_left(17)) % 64` で、
UNIX 秒の上位のビットは 0 なので、**更新時刻は枠に効かず、大きさを 64 で割った余りだけで決まる**。大きさの余りが同じ 2 つの
ファイル（元と事前圧縮の兄弟など）は追い出し合い、`open_file_cache` の無いルートで要求ごとに検証子を作り直す（1 つにつき確保
3 回）。B-948 の上限 13 はこの分（元と兄弟の 6 回）を含む（試験の大きさは余りが同じ）。直す時は上限を 7 へ下げる。

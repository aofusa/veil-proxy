# B-948: 事前圧縮のルートで、兄弟の無い帯のファイルは本体の要否の見込みが外れる

- 優先度: P2（性能）
- 状態: 修正済み（性能の計測と、統合の後の確かめが残る）
- 関連: [B-936](B-936-h2-static-band-whole-read-before-conditions.md)（見込みで読む順を決める形。この票はその残り）・B-932（帯を丸ごと
  読む形）・F-294（事前圧縮の兄弟）・F-361（兄弟の表）・B-584（ルートの差し替えと兄弟）

## 事象

事前圧縮（`precompressed`）を設定したルートで、`accept-encoding` が在り・兄弟の無い帯（64 KiB 超〜256 KiB）のファイルは、「本体は
要らないかもしれない」の見込みが外れて、箱のフューチャ 1 つ（いつも）・`Arc<File>` 1 つ（`open_file_cache` が無効 = 既定の時）・offload
1 → 2 往復（経路がカーネルのキャッシュに無い時と Linux 以外）が要求ごとに増えた。

調べて分かったこと: 兄弟を探す費用はこれとは別に、B-936 より前から在った（`open_file_cache` が無効の時）。受ける方式 1 つごとに、名前の確保
2 回（`String` と `Arc<str>`）と、カーネルのキャッシュで済まなければ offload の往復 1 回。方式 N 個なら、往復は合わせて N + 2 回。

## 直し

**兄弟を探すのを、開くのと同じ 1 回の仕事の中へ入れた**（`open_file_cache` が無効 = 既定のルート）。

- 要求だけから決める見込みを 3 つに分けた（`StaticRequest::body_need` → `BodyNeed`）。`Unlikely`（HEAD・範囲・条件つき。B-936 のまま開く
  だけ）・`Likely`（丸ごと読む）・`UnlessSibling`（受ける方式の兄弟を、渡した順に探してから決める）。ルートのどの方式もクライアントが
  受けなければ `Likely`。
- 帯のファイルで枠が取れた時だけ、同じ仕事（Linux のワーカーの上の待たない読みか、1 回の offload）の中で兄弟を順に開く
  （`precompressed::find_beside`。名前はスレッドごとに使い回す領域に作る）。
  - 無ければ元のファイルを読み、`StaticFileOutcome::Alone` を返す。呼び出し側は、事前圧縮の無いルートと同じ道で送る（兄弟を探し直さない）。
  - 有れば、元のファイルは読まず、その兄弟を読んで（64 KiB 以下と、枠が取れた 256 KiB まで。ほかは開くだけ）`StaticFileOutcome::Sibling`
    を返す。使うか（その場の圧縮の方がよいか・ルートが差し替わっていないか）は `precompressed::accept_found` が決め、使わなければ
    元のファイルの道へ戻る。前は兄弟を 2 回開いていたのが 1 回になる。
- ワーカーの上で 1 つでも決められなければ（名前か本体がカーネルのキャッシュに無い）、全部を 1 回の offload でやり直す。
- 兄弟の有無は覚えない（要求ごとに探す。後から置いた・消した兄弟は次の要求から効く。前と同じ）。
- `open_file_cache` が有効なルートは、兄弟の表で、受ける方式が全部「無い」と分かっている時だけ丸ごと読む（`known_absent`。引くだけ）。
  まだ調べていない・有る時は B-936 のまま開くだけにして、`select` に任せる。表の有効期間・監視の世代・元のファイルの同一性の
  確かめは、`select` の引きと同じ。
- 64 KiB 以下・256 KiB 超・本体のキャッシュに入る大きさのファイルと、HTTP/1.1 は変わらない。
- `cache` の無いビルドも同じ。

### 採らなかった案

- 票の案 (C) 「不在」の小さい覚え: 古さの上限を決めても、その間は後から置いた兄弟を返さない。探すのは失敗する open 1 回で、覚えなくても
  往復と確保を無くせた。
- 票の案 (C) 続きを箱の外で読む形: 箱は無くせるが、`Arc<File>` と往復が残る。
- 案 (B)（どの方式も受けない時は「要る」）と案 (A)（表が全部 `Absent` なら「要る」）は、上の形の一部として入れた。

### 費用（コードで数えた。N は受ける方式の数。速さは測っていない）

`open_file_cache` が無効（既定）・帯のファイル・ふつうの GET・`accept-encoding` あり。

| 場合 | 確保（事前圧縮の無いルートとの差） | offload の往復（Linux のキャッシュに在る時 0） | 開く回数 |
|---|---|---|---|
| 兄弟なし・前 | +2（箱・`Arc<File>`）+ 2N（名前） | N + 2 | 1 + N（N は失敗） |
| 兄弟なし・後 | 0 | 1 | 1 + N（N は失敗） |
| k 番目の方式の兄弟あり・前 | — | k + 2 | 2 + k |
| k 番目の方式の兄弟あり・後 | 前より少ない（名前を作るのは見つけた 1 つだけ・兄弟の `Arc<File>` とエントリが 1 組減る。箱が 1 つ増える） | 1 | 1 + k |
| 受ける方式が無い・後 | 0 | 1 | 1 |
| HEAD・304・範囲 | 変わらない | 変わらない | 変わらない |

- tmpfs のように、無い名前をカーネルが覚えないファイルシステムでは、兄弟の無い要求は Linux でも offload を 1 回使う（前は N 回）。
- `open_file_cache` が有効で兄弟が無い: 箱が無くなり、Linux 以外と経路がキャッシュに無い時の往復が 2 → 1。表を引く回数は 1 → 2。兄弟が
  有る時も表を引く回数が 1 増える（I/O・確保は増えない）。

## 併せて

- 起動のワーカーの本数の合計を関数（`entry::stream_workers`）に出し、単体試験を足した。
- 枠が尽きて塊へ落ちる道を、応答まで通す単体試験を足した（HTTP/2・HTTP/3）。
- `tools/perf/proxy_ab.py --static --static-precompressed`: `{h2c,h2,h3}_static_nopc_100k`（事前圧縮なし）・`_pcmiss_100k`（あり・兄弟
  なし）・`_pchit_100k`（兄弟あり）。どれもキャッシュの無いルートを `accept-encoding: gzip` で取る。

## 試験

- 単体: `b948_h2_siblings_are_looked_up_in_the_same_job`・`b948_h3_…`（応答と offload の回数。`alloc-stats` を足したビルドでは、
  1 要求の確保の回数が事前圧縮の無いルートと同じことも）・`b948_h2_an_exhausted_budget_still_answers`・
  `b948_a_route_with_the_table_reads_once_the_siblings_are_known_to_be_absent`・
  `b948_a_found_sibling_is_cached_and_checked_against_the_route`・`b948_body_need_follows_the_request`・
  `b948_stream_workers_are_the_total_of_all_listeners`・`b948_siblings_are_looked_up_in_the_same_job_without_cache`（`cache` の無いビルド）。
- E2E（Linux）: `b948_h2_reads_only_what_it_sends_on_a_precompressed_route`・`b948_h3_…`（兄弟なし・後から置いた・古い・消した兄弟の
  応答と、veil が読んだバイト数）。

## 確かめ（dev-check）

- 単体の全部（`full`・`full,epoll`・`http2`・`handler,http3`）・自己完結型 E2E の全部（`full` 51457980530）・足した試験の 20 回
  （単体と E2E、`full` と `full,epoll`）= 緑。clippy は `full`・`full,epoll`・`http2`・`http2,http3`・`handler,http3`・1.96.0。
- B-936 の形へ戻すと、兄弟なしの往復が 2 対 1、確保が 10 対 6（`alloc-stats`。受ける方式 1 つ）で赤（51454285239・51454414120）。
  直した形は 6 対 6。
- 兄弟を見ずに元のファイルを読む形にすると、E2E が赤（100 KiB の兄弟を返すのに 300 KiB を読む。51456471856）。

## 確かめていないこと

- 命令数・スループット・フューチャの大きさ。
- BSD での動き。

## この票で直していないこと

- 64 KiB 以下と 256 KiB 超のファイルは、`open_file_cache` が無効なら、今も兄弟を 1 つずつ別の仕事で探す（方式ごとに名前の確保 2 回と、
  カーネルのキャッシュで済まない時の往復 1 回）。帯と同じ形で直せる。

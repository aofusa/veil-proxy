# F-360: HTTP/3 の応答の優先度（RFC 9218）を扱う

**状態: 実装済み（2026-12-14、5・6 巡目 2026-12-20。要求の `priority` ヘッダ〈`u`・`i`〉と要求のストリームへの
PRIORITY_UPDATE。信号の無い要求の命令数は `h3_file_3b` で +47〜+55〈+0.15〜0.18%。並べた文の分〉、epoll の
`h3_proxy_54k` は 6 巡目で対の差 +122〈5 巡目 +620〉だが、負荷の載った 1 回の計測で A/A の幅に戻ったとは言えない〈「費用」〉。上流の応答の `priority` の合成〈RFC 9218 §8〉、HTTP/2
〈[F-370](F-370-h2-response-priority-rfc9218.md)〉、同じ urgency の中の順〈[F-373](F-373-h3-order-within-one-urgency-rfc9218.md)〉は残り）**

2026-12-12 に起票（第 11 波の見直しで、[B-617](../bugs/B-617-h3-canned-error-dropped-when-stream-blocked.md) の「送れないままの
期限が待つ時間の上限を決める」という誤った記述を直したときに分けた）。

## 現状（起票のとき）

- veil の HTTP/3 は RFC 9218（Extensible Prioritization Scheme for HTTP）の優先度を見ない:
  - 要求の `priority` ヘッダを読まない（`src/http3_server/mod.rs` の `classify` は `:method`・`:path`・`:authority`・
    `:protocol`・`accept-encoding`・`user-agent` だけを読む）。
  - PRIORITY_UPDATE フレームは受けて捨てる（`process_h3_events` の `Ok((_, h3::Event::PriorityUpdate)) => did_work = true`）。
  - quiche の `send_response_with_priority`・`stream_priority` を使わない。全部の応答が quiche の既定の優先度
    （`Priority::default()` = urgency 3・incremental でない。quiche の内部の値は 3 + 124 = 127）で送られる。quiche は
    urgency の小さい順に詰め、同じ urgency で incremental でないストリームは**ストリーム ID の小さい順**に 1 本ずつ
    送り切る（輪番にするのは incremental のストリームだけ。「既定の優先度」は輪番の意味ではない）。
- 接続の送信の枠（MAX_DATA）・輻輳窓が足りないとき、どの応答が先に枠を使うかは、veil がストリームを駆動する順で決まる:
  `drive_proxy_streams`（`mod.rs`）は `proxy_streams`（`StreamMap` = ストリーム ID のハッシュの `HashMap`）を
  `iter_mut()` の順に回し、先に回ったストリームが `send_body` で空いた枠を使う（quiche の優先度が決めるのは、渡した後の
  バイトをパケットに詰める順だけ）。メインループの直接の応答（`partial_responses`）は `handle_writable_streams`・
  `flush_partial_responses` が quiche の `writable()` の順・表の順で送る。
- そのため、送り直しを待つ応答（[B-617](../bugs/B-617-h3-canned-error-dropped-when-stream-blocked.md) の決まった 413・502・504 を
  含む）は、同じ接続の大きな応答が枠を使い続ける間、表の順で後ろなら待ち続ける。送れないままの期限（B-487）は、接続の
  ほかのストリームが進んでいる間は数え直すので（`SendStallWatch::stalled_tick` の `conn_progress`）打ち切らない。待つ時間に
  上限は無い。

## 決めたこと

- 範囲: 要求の `priority` ヘッダ（`u`・`i`）と、要求のストリームへの PRIORITY_UPDATE（HTTP/3 だけ）。上流の応答の
  `priority` ヘッダの合成（RFC 9218 §5・§8）と HTTP/2 は範囲の外（残り。HTTP/2 は設計だけの [F-370](F-370-h2-response-priority-rfc9218.md)）。
- 値の読み方は veil の解析器（確保なし・依存を足さない。fuzz にも足さない）。`u=0..7`・`i`・`i=?1`・`i=?0` を読み、
  知らないメンバー・パラメータは無視する。範囲の外・Integer でない urgency は既定の 3、Dictionary として読めない値は
  丸ごと既定の値（RFC 9218 §4）。
- 信号の無い要求は今までどおり `send_response`、信号のある要求は `send_response_with_priority`。PRIORITY_UPDATE は
  見出しの値を上書きする（RFC 9218 §7）。見出しを送った後なら quiche の `stream_priority` へ写し、まだなら見出しのために
  覚える（5 巡目: veil は周をまたいで ID を持たず、値は quiche に残して見出しが届いたときに取り出す。V5-1・V5-2）。
  vendoring の quiche は変えない（urgency の写し方の定数は veil に置き、試験で固定する。5 巡目に `send_response_with_priority`
  の `#[inline(always)]` 1 行だけを計測の選択肢として許した〈P5-2〉。採否は「費用」）。
- 駆動の順: 表（`HashMap`）はそのまま。接続ごとに urgency ごとの数とビットを持つ。urgency が 1 つだけなら今の 1 回の
  駆動のまま、2 つ以上なら急ぐ urgency から 1 回ずつ回す。決まった 413・502・504 と送り直しを待つ見出しは内部の
  urgency 0。5 巡目: 信号の無い接続（ビットが 0）は F-360 より前と同じループ、そうでなければ `#[cold]` の別の関数（P5-1）。
- 設定のキーは置かない（優先度は同じ接続の自分のストリームの順だけを決める）。

## 変更

- **解析器**（`src/h3_fields.rs`）: `h3_priority_parse(value, base) -> Option<u8>`。RFC 8941 §4.2 の Dictionary の解析の
  手順どおりに 1 回走査し、`u`・`i` だけを拾う（値の形: 下位 3 ビットが urgency、`H3_PRIORITY_INCREMENTAL` = 8 が
  incremental。既定は `H3_PRIORITY_DEFAULT` = 3）。確保なし。`#[inline(never)]`（`classify` の命令の並びを変えない）。
  `priority` の複数の行は `H3PriorityLines`（4 バイトの `Copy`。行を重ねる `line` は `#[inline(never)]` の値渡し・値返し。
  `priority` の行がある要求だけが呼ぶ）で重ねる: 前の行の結果に重ね、どれかの行が読めなければ丸ごと既定、メンバーの無い
  行は 1 行だけなら既定・2 行以上の中にあれば丸ごと既定（`, ` でつないだ 1 つの値と同じ結果。5 巡目 V5-3・V5-4）。
- **要求の見出し**（`mod.rs` の `classify`）: ヘッダの比較の最後の枝に `name == b"priority"` を足し（比較の並びの最後まで
  来た見出しの行ごとに 1 回。長さが 8 でなければ長さの比較だけ）、`H3PriorityLines` の値を `classify_prio`（ハンドラの
  1 バイト）に置く。見出しより前の PRIORITY_UPDATE を quiche に残した接続（`prio_early`）だけ、`#[cold]` の
  `take_early_priority` が quiche から値を取り出して見出しの値を上書きする。`ProxyStream`・`BufferedReq`・`PartialResponse` に `prio: u8` を足し、
  決めた経路（Stream・StreamHandler・Tunnel・Buffer・直接の応答）がそれを写す。
- **見出しの送り方**（`streaming.rs` の `h3_send_head`）: `prio == H3_PRIORITY_DEFAULT` なら `send_response`（以前と同じ）、
  それ以外は `#[cold]`・`#[inline(never)]` の `h3_send_head_with_priority` が `send_response_with_priority` を呼ぶ。
  メインループの応答（`send_response`・`try_flush_partial`）と中継の見出し（`send_h3_head_fin`）が通る。
- **PRIORITY_UPDATE**（`process_h3_events`）: `poll` の `PriorityUpdate` は ID を使い回しの `ev_prio` に積むだけにし、
  `poll` のループの後（同じ束の見出しを分類した後）で `apply_priority_updates` が、表（`proxy_streams`・`buffered_reqs`・
  `partial_responses`）にある ID だけ `take_last_priority_update` で値を取り出し、同じ解析器で読んで、表のストリーム
  （urgency ごとの数も動かす。見出しを送った後なら `stream_priority`）・溜める要求・直接の応答に当てる。表に無い ID
  （見出しがまだ届いていない要求）の値は取り出さずに quiche に残し、接続の `prio_early` を立てる（立てたまま）。
  `ev_prio` は関数を出る前に空にする（容量は残す）。veil は周をまたいで ID を持たない: §7 の「開く前に届いた更新を
  覚えておく」の置き場は quiche（ストリームごとに最後の値を 1 つ。新しい値で上書きし、2 つ目ではイベントを出さない）で、
  見出しが届いたら `classify` が取り出す。値が読めない PRIORITY_UPDATE は無視する（`debug!`）。
  `apply_priority_updates` を呼ぶのは、その回に PRIORITY_UPDATE が来たときだけ（5 巡目 V5-1・V5-2。4 巡目は表に無い ID
  のうち `next_req_stream` 以上のものを周をまたいで持ち、見出しの無いまま閉じるストリームへの更新で限りなく増えた。
  `next_req_stream` 未満のものは取り出して捨て、ID の大きい要求の見出しが先に届いた後の更新を失った）。
- **urgency の写し方**: `H3_URGENCY_OFFSET` = 124（quiche の非公開の `PRIORITY_URGENCY_OFFSET`）。
  `set_stream_priority(conn, id, prio)` が `stream_priority(id, 124 + urgency, incremental)` を呼ぶ。試験
  `f360_urgency_offset_matches_quiche` が `send_response_with_priority` と同じ順になることを固定する。
- **駆動の順**（`drive_proxy_streams`）: `PrioLevels` を接続に持つ。数えるのは優先度の信号を送った要求（優先度の
  バイトが既定でない）だけ: urgency ごとの数 `[u32; 8]`・その合計 `signalled`・`bits`（数が 0 でない urgency のビットと、
  前回の駆動で内部の urgency 0 の仕事を残したかのビット）。信号の無い要求（urgency 3）の有無は表のストリームの数と
  `signalled` の差で分かる。表へ入れる・外すのは `insert_proxy_stream`（`#[inline(always)]`）・`remove_proxy_stream`
  だけにした（信号の無い要求は比較 1 回で通し、信号のある要求の数え方は `#[cold]` の外の関数）。
  駆動の入口で `bits` を 1 回見て、2 つのループの片方を回す（5 巡目 P5-1）:
  - `bits` が 0（表に信号のある要求が無く、内部の urgency 0 の仕事も残っていない）: `drive_proxy_streams` の中の 1 回の
    駆動。F-360 より前と同じ文の並びで、ストリームごとの F-360 の文は無い（6 巡目 R6-1。5 巡目までは送れないストリームごとに
    `server_urgent()` を見て `set_urgent(true)` を立てていた）。表から外すのも以前どおり `proxy_streams.remove`（表に信号の
    ある要求が無いので数は動かない。`debug_assert!` で確かめる）。
  - 内部の urgency 0 の仕事のビット（`PRIO_URGENT_WORK`）は、仕事を作った所が立てる（6 巡目 R6-1）。駆動は接続の
    `PrioLevels` を `&mut` で `drive_proxy_stream` → `drive_response_flush` へ渡し（どちらも `#[inline(always)]` なので、
    渡すのはレジスタの上の `self` からの位置で、信号の無い要求の経路では読まれない）、作った所だけが書く:
    1. `drive_response_flush` の 3 段で上流の応答の見出しが `StreamBlocked` になり `head_pending` に載せたとき。
    2. `park_simple_h3_error`（`canned` を立てるのはここだけ。呼ぶのは `drive_response_flush` の本文の上限の 413 と、
       `respond_simple_h3_error` の見出しより前のエラー・応えずに終わったタスクの 502／504。どれも誤りの経路で、
       `park_simple_h3_error`・`respond_simple_h3_error` は 5 巡目から関数として残っている）。
    `head_pending` を書くほかの所は仕事を新しく作らない: `flush_pending` の 1 段の載せ直し（前の駆動から持ち越した
    見出しなら印が立っていて、この駆動は urgency ごとに回す関数。この呼び出しで `park_simple_h3_error` が載せた見出しなら
    そこで立て済み）、`drive_pending_head` の載せ直し（urgency ごとに回す関数だけが呼ぶ）、`reject_body_length`（`None`
    にするだけ）、`ProxyStream` を作る 2 つ（`None`・`false`）。駆動の外で `head_pending`・`canned` を書く所は無い。
    urgency ごとに回す関数は、5 巡目までと同じく回す前に印を下ろし、送れないまま仕事を残したストリームを見て立て直す
    （仕事が無くなれば次の駆動は 1 回の駆動へ戻る）。成り立つこと: 1 回の駆動が始まるとき、表のどのストリームも、前の
    駆動までに作った内部の urgency 0 の仕事を残していない（試験のビルドでは 1 回の駆動の `debug_assert!` がストリームごとに
    確かめる。dist には入らない）。
  - それ以外: `#[cold]`・`#[inline(never)]` の `drive_proxy_streams_by_urgency`。`PrioLevels::passes` が回す urgency を
    決め、urgency が 1 つだけで内部の urgency 0 の仕事も無ければ表を 1 回、そうでなければ同じループで urgency の小さい順に
    表を回し、その urgency のストリームだけを丸ごと駆動する。最初の回（urgency 0）では、ほかの urgency のストリームの
    送り直しを待つ見出しだけを送る（`drive_pending_head`。`#[cold]`）。決まった 413・502・504（`park_simple_h3_error` が
    立てる `ProxyStream::canned`）は内部の urgency 0。
  - 呼び元が 2 つになった `drive_proxy_stream` と、その中の `drive_request_pump`・`drive_response_flush` は
    `#[inline(always)]`（`#[cold]` の側は自分の写しを持つ）。`drive_response_flush` の中の受信は `Receiver::try_recv_inline`
    （`try_recv` と同じ中身の `#[inline(always)]`。`try_recv` はそれを呼ぶだけにした。ほかの呼び元は変わらない）。
- **fuzz**: `fuzz_api::h3_priority_smoke`（どの `base` でも落ちない・結果が 16 未満・空白だけの値は `base` のまま。改行で
  分けた行を `classify` と同じ `H3PriorityLines` で重ねる。写しは持たない）と
  ターゲット `h3_priority`（`fuzz/fuzz_targets/h3_priority.rs`・`run_libfuzzer.sh` の一覧）。依存は足していない。
- 文書: `docs/guide/protocols.md`・`docs/guide/ja/protocols.md`（Response Priority・応答の優先度。設定のキーが無いこと）、
  `docs/dev/protocols-and-proxy.md`（規則）、`docs/guide/testing.md`（英日。fuzz のターゲット）、
  `tools/container_security/README.md`、[F-339](F-339-v0120-user-docs-review.md)（既定の動きの変更）、
  [B-617](../bugs/B-617-h3-canned-error-dropped-when-stream-blocked.md)（待つ順の注記）、[F-370](F-370-h2-response-priority-rfc9218.md) を起票。
  5 巡目: 利用者向けの文書の「同じ urgency の応答の順」を、実際の振る舞い（veil は順を付けない）に直した（V5-5）。
  [F-373](F-373-h3-order-within-one-urgency-rfc9218.md)（同じ urgency の順を RFC 9218 §10 に合わせる）を起票。

## 決めたことからずれたところ

- `flush_partial_responses`（`partial_responses` の送り直し）には urgency ごとの回を足していない。入るのは `classify` の
  直接の 4xx だけで、全部が内部の urgency 0、しかも `drive_proxy_streams` より前に回る（足しても順は変わらない）。
- 信号の無い要求に足した費用は、決めた 3 つのほかに次がある（どれも確保・システムコール・ロックは無い）。決めた 3 つの
  うちヘッダ名の比較は「要求ごとに 1 回」ではなく、`classify` の比較の並びの最後まで来た見出しの行ごとに 1 回（h2load の
  要求は行が少なく、ブラウザの要求は 10 行以上ある。ブラウザに似た 12 行を足した計測は「費用」。V5-6）:
  - 要求ごと: `H3PriorityLines` の初期化と値の読み出し（4 バイト。レジスタ）、`classify_prio` への 1 バイトの書き込み、
    `prio_early` の読み出しと枝 1 つ、`BufferedReq`・`ProxyStream`・`PartialResponse` への `prio` の写し、見出しを送る
    ときの `prio == H3_PRIORITY_DEFAULT` の比較 1 回、表へ入れるときの比較 1 回と同じ ID の古いものの確かめ。
  - 駆動ごと: `bits` の比較 1 回（6 巡目で、送れないストリームごとの `server_urgent()` を無くした）。
  - イベントの回ごと: `prio_updates` の枝（4 巡目の `ev_prio` が空かの確かめは無くした）。
- PRIORITY_UPDATE の値が読めないときは、接続の誤り（RFC 9218 §7 の MAY）にせず無視する。

## 費用

信号の無い要求（今の利用者のほぼ全部）に足したものは「決めたことからずれたところ」の一覧のとおりで、確保・ロック・
システムコール・io_uring の命令は足していない。構造体の大きさは「結果」に書いた。

**命令数（6 巡目。今の形）**（計り方は下の 5 巡目と同じ: dist〈`CARGO_PROFILE_DIST_STRIP=none`〉、10 回の中央値、base は
dfea2144、A/A は base の 2 つの写し。「対の差」は同じ回の base と作業の木の差の中央値〈最小〜最大〉。2026-12-20、aofish）:

| 受け口 | 場合 | A/A（対の差） | A/B（信号なし。対の差） | 信号あり | 見出し 12 行（信号なし） |
|---|---|---|---|---|---|
| io_uring | `h3_file_3b` | 30,870 → 30,868（−0.01%。0〈−33〜+26〉） | 30,859 → 30,906（+47、+0.15%。+46〈+26〜+154〉） | 32,242 → 33,302（+1,060、+3.29%） | 58,447 → 58,510（+63、+0.11%） |
| io_uring | `h3_proxy_3b` | 53,574 → 53,114（−0.86%） | 53,665 → 53,828（+163、+0.30%） | 54,982 → 55,958（+976、+1.78%） | |
| io_uring | `h3_proxy_54k` | 293,635 → 293,444（−0.07%。−166〈−731〜+559〉） | 293,308 → 293,616（+308、+0.11%。+308〈−84〜+705〉） | 295,246 → 312,436（+17,190、+5.82%） | |
| epoll | `h3_file_3b` | 30,610 → 30,612（+0.01%。−6〈−26〜+21〉） | ＊31,019 → 31,074（+55、+0.18%。+59〈−194〜+101〉） | ＊32,398 → 33,459（+1,061、+3.28%） | ＊58,504 → 58,576（+72、+0.12%） |
| epoll | `h3_proxy_3b` | 48,982 → 49,114（+0.27%） | ＊47,749 → 47,748（−1、0.00%） | ＊49,370 → 50,282（+912、+1.85%） | |
| epoll | `h3_proxy_54k` | 296,946 → 297,024（+0.03%。−358〈−2,507〜+425〉） | ＊302,716 → 303,026（+310、+0.10%。+122〈−580〜+816〉） | ＊304,183 → 313,501（+9,318、+3.06%） | |

＊ epoll の A/B・信号あり・見出し 12 行は、計測機にほかの負荷が載った間に回った（load average 約 10。base の要求の速さが
`h3_file_3b` で約 1/3〈32 万/秒。A/A は 89 万/秒〉、上流の 2 つで約 1/2）。base と作業の木は同じ回に交互に回るので比は
比べられるが、要求あたりの命令数そのものは両方とも動いた（`h3_proxy_54k` で約 +6,000）。

- **R6-1 の後の epoll `h3_proxy_54k` は、1 回の計測では A/A の幅に戻ったとは言えない。** 対の差の中央値は 5 巡目の
  +620（〈−9〜+1,045〉。10 回のうち 9 回が 0 以上）から +122（〈−580〜+816〉）に下がり、A/A の対の差の幅（−2,507〜+425）の
  中にあるが、その回は負荷の載った計測機で、同じ回の io_uring の `h3_proxy_54k` は 5 巡目の +70 から +308 に動いた
  （`h3_proxy_54k` の対の差の回ごとの揺れは数百）。取り決めどおり計測はこの 1 回で止めた。
- **シンボル**（6 巡目。同じ比べ方）: 関数として残った名前の集まりは 5 巡目と同じ（信号の無い要求が通るものは quiche の
  `send_response_with_priority` の 2 つと `Drain` の片付け。R6-1 で増えた関数は無い）。大きさが 5 巡目から変わったのは、
  メインループ（`run_http3_server_async::{closure#0}`。`drive_proxy_streams` の 1 回の駆動はここへ展開される）が
  56,762 → 57,059 バイト（io_uring）・65,152 → 65,631 バイト（epoll。どちらも base の 57,661・65,789 より小さい）、
  `drive_proxy_streams_by_urgency` +140 バイト、引数が 1 つ増えた `park_simple_h3_error` +4・`respond_simple_h3_error`
  +5 バイト。メインループの逆アセンブル（io_uring）: 命令の数は 10,401（base 10,447）、印を立てる命令は
  `orb $0x1,0x414d(%rbp)`（`PrioLevels::bits` の上のバイト）の 1 つだけで、上流の見出しが `StreamBlocked` になった枝にある
  （base には無い）。`respond_simple_h3_error` の 2 つの呼び元の片方が展開された（base: `respond_simple_h3_error` 2 回・
  `park_simple_h3_error` 1 回・`flush_pending` 1 回の呼び出し、6 巡目: 1 回・2 回・2 回。どれも誤りの枝）。
- `h3_file_3b` の残り（io_uring +47・epoll +55。5 巡目は +32・+45）は 5 巡目に並べた文の分で、R6-1 は送れないストリームの
  無い要求の経路を変えていない（差は回ごとの揺れの範囲）。

**命令数（5 巡目）**（`tools/perf/proxy_ab.py` の `insn_per_req`。dist プロファイル〈シンボルを残す
`CARGO_PROFILE_DIST_STRIP=none`。命令の並びは同じ〉。要求 1 件あたりの命令数の中央値、10 回。base は dfea2144〈e3a4ab3d の
親。F-360 の無い main〉、A/A は base の 2 つの写し、A/B は base と作業の木〈e3a4ab3d + 5 巡目〉、「信号あり」は A/B の
両方に `-H 'priority: u=1, i'`、「見出し 12 行」は A/B の両方にブラウザに似た 12 行〈`accept`・`accept-language`・
`cookie`・`referer`・`sec-fetch-dest`／`-mode`／`-site`・`sec-ch-ua`・`sec-ch-ua-mobile`・`sec-ch-ua-platform`・
`cache-control`・`pragma`〉を足した回。2026-12-20、aofish）:

| 受け口 | 場合 | A/A | A/B（信号なし） | 信号あり | 見出し 12 行（信号なし） |
|---|---|---|---|---|---|
| io_uring | `h3_file_3b` | 30,862 → 30,872（+0.03%） | 30,868 → 30,900（+32、+0.11%） | 32,240 → 33,306（+1,066、+3.31%） | 58,422 → 58,494（+72、+0.12%） |
| io_uring | `h3_proxy_3b` | 53,170 → 52,492（−1.27%） | 53,780 → 54,422（+642、+1.19%） | 54,588 → 55,696（+1,108、+2.03%） | |
| io_uring | `h3_proxy_54k` | 293,618 → 293,692（+0.03%） | 293,721 → 293,720（0、0.00%） | 295,502 → 312,548（+17,046、+5.77%） | |
| epoll | `h3_file_3b` | 30,603 → 30,602（0.00%） | 30,597 → 30,642（+45、+0.15%） | 31,974 → 33,038（+1,064、+3.33%） | 58,118 → 58,190（+72、+0.12%） |
| epoll | `h3_proxy_3b` | 49,007 → 48,974（−0.07%） | 49,654 → 49,724（+70、+0.14%） | 50,862 → 51,720（+858、+1.69%） | |
| epoll | `h3_proxy_54k` | 296,746 → 296,735（0.00%） | 296,860 → 297,468（+608、+0.20%） | 298,564 → 311,260（+12,696、+4.25%） | |

周期（cycles）の比と要求の速さの比（`h3_file_3b`）: A/B は io_uring 1.002・0.999、epoll 1.010・0.994（A/A は io_uring
1.007・0.979、epoll 1.000・1.035）。見出し 12 行の A/B は io_uring 0.998・1.011、epoll 1.008・1.004。

- **5 巡目の時点で、決めた条件（信号の無い行が A/A の幅に収まる）は満たしていない。** 4 巡目の +121／+108（`h3_file_3b`）は
  +32／+45 に、`h3_proxy_54k` の io_uring は +250 から 0 になったが、`h3_file_3b`（A/A は ±0.03%）と epoll の
  `h3_proxy_54k`（+0.20%。A/A は 0.00%）は幅の外。`h3_proxy_3b` は A/A の幅（io_uring ±1.3%・epoll の最小の比 −1.9%）の
  中。見出し 12 行を足しても差は +72 で、h2load の要求（+32〜+45）から行あたり 3 命令ほどしか増えない（足した 12 行は
  どれも名前の長さが 8 でなく、`name == b"priority"` は長さの比較だけで終わる）。
- 残りを作る文（信号の無い要求が通るもの。下の「シンボル」で関数の出入りを見たもの以外は、どれも数命令）:
  - `classify`: 比較の並びの最後まで来た見出しの行ごとの `name == b"priority"`、`H3PriorityLines` の初期化と値の
    読み出し、`prio_early` の読み出しと枝、`classify_prio` への書き込み。
  - 経路ごとの `prio` の写し（`ProxyStream`・`BufferedReq`・`PartialResponse`）、`insert_proxy_stream` の比較と同じ ID の
    古いものの確かめ。
  - `h3_send_head` の `prio == H3_PRIORITY_DEFAULT` の比較と、quiche の `send_response` の形の違い（下の「シンボル」の 1。
    `send_response_with_priority` が関数として残り、`send_response` が呼び元へ展開されてそれを呼ぶ。2 巡目の標本で約 +8）。
  - `process_h3_events`: `prio_updates` の初期化と枝、`new_headers.drain(..)` の `Drain` の片付けが関数として残ったこと
    （下の「シンボル」の 2。`process_h3_events` を呼ぶごとに 1 回）。
  - 駆動: `drive_proxy_streams` の入口の `bits` の比較（駆動ごとに 1 回）、送れないストリームの `server_urgent()`
    （送れないストリームごと・駆動ごと）。epoll の `h3_proxy_54k` は 1 要求あたりの駆動と送れない回が多く、ここが
    積み上がると読んでいる（io_uring の同じ行は 0）。命令の標本は 5 巡目の取り決めで取っていない。6 巡目（R6-1）で
    送れないストリームごとの `server_urgent()` を無くした（上）。
- **シンボル**（5 巡目 P5-1 の確かめ。dist を `CARGO_PROFILE_DIST_STRIP=none` で作り、`nm -C --size-sort` の関数のうち
  `http3_server`・`http3_stream`・`quiche::h3` を含むものの名前〈ハッシュを除く〉と数を base と比べた。io_uring と
  epoll で同じ違い。base 401 名・作業の木 412 名〈io_uring〉）: 作業の木にだけあるのは、信号のある要求・PRIORITY_UPDATE
  だけが通る関数（`drive_proxy_streams_by_urgency`・`apply_priority_updates`・`take_early_priority`・
  `PrioLevels::add_signalled`／`sub_signalled`／`passes_slow`・`drive_pending_head`・`h3_send_head_with_priority` の 2 つ）と、
  信号の無い要求も通る次の 2 つ:
  1. quiche の `send_response::<HeaderRef, ZcFactory>` が無くなり、`send_response_with_priority::<HeaderRef, …>` と
     `send_response_with_priority::<Header, …>` が関数として残る（veil の `#[cold]` の `h3_send_head_with_priority` が
     2 つ目の呼び元になったため）。
  2. `drop_glue::<Drain<(u64, Vec<Header>, bool, Option<u64>)>>`（`process_h3_events` の `new_headers.drain(..)`）が関数
     として残る。原因は名前からは分からなかった（同じループの中に巻き戻しのある呼び出しが増えたことと読んでいるが、
     確かめていない。標本・二分は 5 巡目の取り決めで取っていない）。
  5 巡目の最初の木（P5-1 だけ）では、ほかに `HashMap::insert` の代わりに `insert_proxy_stream` が、`try_recv` が
  関数として残っていた（`drive_response_flush` の写しが 2 つになり、中の `Receiver::try_recv` の呼び元も 2 つになった）。
  `insert_proxy_stream` を `#[inline(always)]` に、`drive_response_flush` の受信を `try_recv_inline` にして消した。
  `drive_proxy_stream`・`drive_request_pump`・`drive_response_flush` は `#[inline(always)]` で、どちらの木でも関数として
  残っていない。
- **P5-2（quiche の `send_response_with_priority` に `#[inline(always)]`）は入れない。** 同じ回に作った木（作業の木 + その
  1 行）の A/B は、`h3_file_3b` が io_uring で +52（+0.17%。入れない木は +32）、epoll で +38（+0.12%。入れない木は +45）で、
  両方の受け口で A/A の幅を超えて良くなってはいない（シンボルでは `send_response` は base と同じになるが、代わりに
  `send_headers::<Header, …>` が関数として残る）。vendoring の quiche は変えていない。ほかの行: `h3_proxy_3b`
  io_uring −0.06%・epoll +0.18%、`h3_proxy_54k` io_uring −0.01%・epoll +0.24%、信号あり `h3_file_3b` +1,056／+1,052、
  見出し 12 行 +82／+64。
- 信号のある要求の費用（+3.3%〈`h3_file_3b`〉〜+5.8%〈io_uring の `h3_proxy_54k`〉）の多くは quiche の incremental の
  回し方（同じ urgency の incremental のストリームを順に回す）で、incremental でない `priority: u=1` では `h3_proxy_54k` が
  +0.08%（最初の形で計測）。4 巡目とほぼ同じ。

**命令数（4 巡目まで。経緯）**: 4 回作り直した（`h3_file_3b` の io_uring／epoll の差）。

4 巡目の表（base は 42c7ee4d。シンボルを除いた dist。ほかは上と同じ計り方。2026-12-14）:

| 受け口 | 場合 | A/A | A/B（信号なし） | 信号あり |
|---|---|---|---|---|
| io_uring | `h3_file_3b` | 31,718 → 31,712（−0.02%） | 31,702 → 31,823（+121、+0.38%） | 33,092 → 34,108（+1,016、+3.07%） |
| io_uring | `h3_proxy_3b` | 53,452 → 52,982（−0.88%） | 53,412 → 53,764（+352、+0.66%） | 55,124 → 55,814（+690、+1.25%） |
| io_uring | `h3_proxy_54k` | 293,518 → 293,583（+0.02%） | 293,664 → 293,914（+250、+0.09%） | 295,215 → 312,231（+17,016、+5.76%） |
| epoll | `h3_file_3b` | 31,449 → 31,450（0.00%） | 31,451 → 31,559（+108、+0.34%） | 32,830 → 33,842（+1,012、+3.08%） |
| epoll | `h3_proxy_3b` | 49,321 → 49,116（−0.41%） | 49,321 → 49,348（+27、+0.05%） | 50,704 → 51,212（+508、+1.00%） |
| epoll | `h3_proxy_54k` | 296,498 → 296,570（+0.02%） | 296,886 → 297,604（+718、+0.24%） | 298,460 → 311,314（+12,854、+4.31%） |

- 探したこと:
  1. 最初の形: +96／+104。部品（`classify` の比較と解析・urgency ごとの数・見出しの枝・駆動の変更・
     PRIORITY_UPDATE の確かめ）を 1 つずつ外した木（io_uring）では、どれを外しても +67〜+111 で、全部外すと +13。
     費用は 1 つの部品に寄っていない。
  2. `PrioLevels` を信号のある要求だけ数える形にし、urgency ごとの回を別の関数にした: +114／+128。命令の標本
     （同じ dist を記号付きで作った写し）で、`drive_proxy_stream` の呼び元が 2 つになると `drive_response_flush`・
     `drive_request_pump` がメインループへ展開されなくなり（約 +44）、veil が `send_response_with_priority` を呼ぶと
     quiche の `send_response` の中へ展開されなくなる（約 +8）のが見えた。`drive_proxy_stream` に `#[inline(always)]` を
     付けても戻らない（その下の関数の呼び元が 2 つになる）。
  3. urgency ごとの回を 1 つのループへまとめ、信号のある見出しを `send_response` の後の `stream_priority` にした:
     +114／+97。標本では関数の展開の差は消え、残りは標本の分解能より細かく散っている。信号のある要求は
     `h3_file_3b` で +1,439（`stream_priority` が quiche の木を付け替え、鍵の `Arc` を確保する）。
  4. 信号のある見出しだけ `#[cold]` の `h3_send_head_with_priority` が `send_response_with_priority` を呼ぶ形に戻した:
     +121／+108、信号ありは +1,016／+1,012。
  5. 5 巡目（上）: 信号の無い接続は F-360 より前と同じループ、urgency ごとの回は `#[cold]` の別の関数（P5-1）。呼び元が
     2 つになった関数を `#[inline(always)]` にし、関数の出入りをシンボルで確かめた。PRIORITY_UPDATE の扱い・行の重ね方も
     直した（V5-1〜V5-4）: +32／+45。

**システムコール**（4 巡目の木で計測。要求 1 件あたり。`LD_PRELOAD` で数えた〈計測機に strace が無い〉。futex を除く。
5 回の中央値と幅。42c7ee4d の dist の 2 つの写し〈base・aa〉と 4 巡目の木〈new〉。2026-12-20、aofish）:

| 受け口 | 場合 | base | aa | new |
|---|---|---|---|---|
| io_uring | `h3_file_3b` | 0.168（0.161〜0.178） | 0.175（0.164〜0.179） | 0.168（0.147〜0.171） |
| io_uring | `h3_proxy_3b` | 0.526（0.342〜0.836） | 0.659（0.433〜0.749） | 0.447（0.408〜0.762） |
| io_uring | `h3_proxy_54k` | 1.460（1.450〜1.505） | 1.473（1.457〜1.492） | 1.473（1.464〜1.482） |
| epoll | `h3_file_3b` | 0.143（0.139〜0.148） | 0.144（0.139〜0.148） | 0.145（0.138〜0.145） |
| epoll | `h3_proxy_3b` | 3.856（3.801〜3.962） | 3.741（3.656〜3.915） | 3.913（3.671〜3.998） |
| epoll | `h3_proxy_54k` | 4.445（4.440〜4.493） | 4.485（4.453〜4.492） | 4.464（4.436〜4.546） |

呼ぶシステムコールの種類は同じで、要求ごとに決まった数のもの（epoll の中継の `read` 2・`send` 1）は同じ数。揺れるのは
まとめ方で数が変わるもの（`io_uring_enter`・`recvmsg`／`sendmmsg`）と、プールの接続の生存確認（B-93 の
`recv(MSG_PEEK)`。1 ms 以上置いた接続だけ）で、作業の木の値は同じバイナリの 2 つの写しの幅の中にある。作業の差分は
システムコール・io_uring の命令を足していない（5 巡目で足したのは quiche の `take_last_priority_update`〈メモリの上の
値を取り出すだけ〉の呼び出しと、表・フラグの読み書きだけ。5 巡目は数え直していない）。

## 試験

- 解析器（`h3_fields::f360_priority_tests`。各々の場合に RFC の節を書いた）: `u`・`i` の読み方、信号が無いときの既定、
  知らないメンバー・パラメータの無視、範囲の外・型の違う値、同じ鍵の後勝ち、複数の行の重ね方、読めない Dictionary
  （カンマ・鍵・Integer・Decimal・String・Byte Sequence・Boolean・Inner List・パラメータ）、途中で切った値でも
  範囲に収まること。`fuzz_api::f279_smoke_tests::f360_h3_priority_smoke_handles_representative_inputs`。
- 行の重ね方（`H3PriorityLines`。5 巡目 V5-3・V5-4）: `f360_priority_lines_fold_like_the_joined_value`（`["u=1", "i"]` は
  `u=1`・incremental、`["u=1", "u=2,"]`・`["u=2,", "u=1"]`・`["u=1", "u=9x", "i"]` は既定）、
  `f360_priority_empty_line_joins_like_the_joined_value`（`[""]`・`["  "]` は既定、`["u=0", ""]`・`["", "u=0"]`・
  `["u=0", " ", "i"]` は既定、`["u=0"]` は 0）。
- ハンドラ（`http3_server::tests`。quiche のクライアントとの対で、ネットワーク無し）:
  - `f360_urgency_offset_matches_quiche`: `stream_priority` へ写した優先度が `send_response_with_priority` と同じ順になる。
  - `f360_priority_signals_reach_the_stream`: 要求より前に届いた PRIORITY_UPDATE（値は quiche に残り `prio_early` が立つ。
    見出しの `u=6` に勝つ）・1 行・2 行・
    読めない値（既定）・信号なしの 5 つの要求が、ストリームの `prio`・urgency ごとの数・ビット・届く順（urgency の順）に
    なり、表から外すと数が 0 に戻る。
  - `f360_requests_without_priority_keep_one_pass`: 信号の無い要求は 1 回の駆動のまま、表の順（先の要求が送り切ってから
    次）で届く。
  - `f360_urgent_stream_gets_the_next_credit`: 接続の枠（MAX_DATA 16 KiB）を大きな応答 A が使い切った後、`u=0` の B が
    次の枠を先に使い、見出しと本文を送り切る。
  - `f360_parked_head_goes_first_without_priority`: 信号が無くても、送り直しを待つ見出しは次の枠で先に出る。
  - `f360_priority_update_from_a_quiche_client`: クライアントの PRIORITY_UPDATE（B を `u=0`、A を `u=7, i`）が数・ビットを
    動かし、B が先に送り切る。
  - `f360_drive_dispatch_follows_the_bits`（5 巡目 P5-1）: 信号の無い要求だけの接続は 1 回の駆動（urgency ごとの駆動を
    呼んだ数が 0 のまま）、信号のある要求が表に入ると urgency ごとの駆動、それが表から外れるとまた 1 回の駆動。
  - `f360_early_update_wins_after_a_later_request`（V5-2）: 要求 B（ストリーム 4）の見出しが A（0）より先に届いた後に、
    A への PRIORITY_UPDATE（`u=0`）、最後に A の見出し（`priority: u=5`）が別々の周に届くと、A は urgency 0。
  - `f360_early_update_in_the_same_batch`（V5-2）: B の後に、A への PRIORITY_UPDATE と A の見出しが 1 つの周に届く（パケットを
    渡す順は両方。quiche は同じ `poll` の中で制御ストリームを先に読むので、イベントの順はどちらも PRIORITY_UPDATE が先。
    veil は束の見出しを分類してから値を当てるので順に依らない）。A は urgency 0。
  - `f360_second_early_update_wins`（V5-2）: 見出しの届かない要求への PRIORITY_UPDATE が 2 つ（`u=1`・`u=6`）届いた後の
    見出し（`u=2`）は 6。
  - `f360_junk_priority_updates_keep_no_state`（V5-1）: 見出しを送らずに PRIORITY_UPDATE(X) と RESET_STREAM(X) を 12 回
    （X = 0, 4, …, 44）。周ごとに `ev_prio` が空で、容量が最初の周から増えない。
  - `f360_parked_head_flags_the_next_drive`（6 巡目 R6-1）: 信号の無い接続の 1 回の駆動で B の見出しが送り直しを待つと、
    載せた所がビットを立て（`bits` が `PRIO_URGENT_WORK` だけ。urgency ごとの駆動はまだ 0 回）、次の駆動は urgency ごとの
    駆動（1 回目）で、空いた枠で B の見出しを先に送る。
  - `f360_urgent_flag_clears_and_the_single_pass_returns`（6 巡目 R6-1）: その駆動が B の見出しを送るとビットが下り、
    続く 4 回の駆動は 1 回の駆動（urgency ごとの駆動の数が増えない）。
  - B-617 の試験（`b617_blocked_canned_responses_wait_in_the_retry_state`・`b617_413_replaces_a_blocked_upstream_head_once`
    ほか。`drive_response_flush` を直接呼ぶ）は、呼ぶたびに「この呼び出しで内部の urgency 0 の仕事〈送り直しを待つ見出し・
    決まった応答〉を作ったなら、渡した `PrioLevels` にビットが立った」を確かめる（`b617_drive`。6 巡目 R6-1）。
  - 1 回の駆動の `debug_assert!`（6 巡目 R6-1）: 試験のビルド（単体の試験・自己完結型 E2E）では、1 回の駆動へ来た
    ストリームが前の駆動から内部の urgency 0 の仕事を持ち越していないことを、ストリームごとに確かめる。
- 自己完結型 E2E（`tests/standalone/route_preview_tests.rs` の `f360_h3_urgent_response_goes_ahead_of_a_big_one`。quinn の
  クライアント。接続の受信の窓 64 KiB）: 上流の 1 MiB の応答 A（`/big/a`）と静的配信の 1 MiB（`/f/big.bin`）のそれぞれで、
  A の見出しを受けた後に `priority: u=0` の小さな B を送る。B は A を読み進めないと届かず（窓が A で埋まっている）、
  A を窓 2 つ分以下読み進める間に送り切る（クライアントが持っていた窓の次の 1 つ分まで）。

## 結果

**6 巡目**（2026-12-20、aofish の WSL2。e3a4ab3d に 5・6 巡目の差分を当てた）:

- 検査: `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`（`--no-default-features`・`full`・`full,epoll`）、
  `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features --features full,api` が通る。HTTP/3 まわりの単体の
  試験（`http3`・`f360`・`b617`・`h3_fields`・`fuzz_api` で絞った 132 件）が両方の受け口で通る。文書・文字列の lint
  （`tools/lint/check-agents-md.py`・`check-user-docs.py`・`check-messages.py`）が通る（`check-guide-configs.py` は Docker を
  使うので回していない）。
- 単体の試験の全部（`cargo test --lib`）: `full` 1,703 件・`full,epoll` 1,661 件が通る（1 回の駆動の `debug_assert!` は
  全部の試験で効いている）。
- 自己完結型 E2E の全部（`cargo test --test standalone_e2e`）: io_uring・epoll とも 201 件が通る（同じく `debug_assert!` が
  効いている）。
- 繰り返し: F-360 の単体の試験（24 件）と `f360_h3_urgent_response_goes_ahead_of_a_big_one` を、受け口ごとに 20 回
  （10 回ずつ 2 束）回して落ちは 0。B が送り切るまでに A を読み進めたのは 5,616〜6,608 バイト（5 巡目と同じ幅）。
- 戻した木で落ちること（io_uring。`f360`・`b617` で絞った 29 件）:
  - MR1（上流の見出しを送り直しに載せた所の `levels.set_urgent(true)` を消す）: `f360_parked_head_flags_the_next_drive`
    （ビットが立たない）・`f360_parked_head_goes_first_without_priority`（同じ）・
    `f360_urgent_flag_clears_and_the_single_pass_returns`（次の 1 回の駆動の `debug_assert!`: 前の駆動から持ち越した見出し）・
    `b617_413_replaces_a_blocked_upstream_head_once`・`b617_blocked_canned_responses_wait_in_the_retry_state`（`b617_drive` の
    確かめ）の 5 件が落ちる。
  - MR2（`park_simple_h3_error` の `levels.set_urgent(true)` を消す）: `b617_blocked_canned_responses_wait_in_the_retry_state`・
    `b617_413_replaces_a_blocked_upstream_head_once`（`b617_drive` の確かめ）の 2 件が落ちる。
- 最後に、1 回の駆動の `debug_assert!` の文から票の番号を外した（`check-messages.py`。票の番号は上の注釈へ）。その木で
  整形・clippy 3 つ・doc・HTTP/3 まわりの単体の試験（132 件、両方の受け口）・文書の lint を回し直して通った（dist では
  `debug_assert!` は消えるので、計測したバイナリと同じ）。
- 計測（命令数・周期・シンボル・逆アセンブル）は「費用」、B-695 の確かめは [B-695](../bugs/B-695-h3-stream-state-kept-for-streams-reset-before-headers.md)。

**5 巡目**（2026-12-20、aofish の WSL2。e3a4ab3d〈4 巡目の木を main に重ねたもの〉に 5 巡目の差分を当てた）:

- 検査: `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`（`--no-default-features`・`full`・`full,epoll`）、
  `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features --features full,api` が通る。文書・文字列の lint
  （`tools/lint/check-agents-md.py`・`check-user-docs.py`・`check-messages.py`）が通る（`check-guide-configs.py` は Docker を
  使うので回していない。この差分は設定の例を足していない）。
- 単体の試験の全部（`cargo test --lib`）: `full` 1,701 件・`full,epoll` 1,659 件が通る。
- 自己完結型 E2E の全部（`cargo test --test standalone_e2e`）: io_uring・epoll とも 201 件が通る。
- 繰り返し: F-360 の単体の試験（22 件）と `f360_h3_urgent_response_goes_ahead_of_a_big_one` を、受け口ごとに 20 回
  （10 回ずつ 2 束）回して落ちは 0。B が送り切るまでに A を読み進めたのは、上流の A で 5,616〜5,781 バイト、静的配信の
  A で 5,722〜6,608 バイト（上限は窓 2 つ分の 131,072）。
- 戻した木で落ちること（io_uring）:
  - 4 巡目の木（e3a4ab3d）に 5 巡目の試験を足す（4 巡目に無い `prio_early` の確かめは真に置き換え）:
    `f360_junk_priority_updates_keep_no_state`（V5-1。`ev_prio` が周をまたいで残る）・
    `f360_early_update_wins_after_a_later_request`（V5-2。A は見出しの `u=5` のまま）・`f360_second_early_update_wins`
    （`ev_prio` が空でない）が落ちる。`f360_early_update_in_the_same_batch` は 4 巡目でも通る（同じ束なら 4 巡目も当てていた）。
  - 行の重ね方の変異（`h3_fields::f360_priority_tests`）: M1 読めない行で値を既定に戻さない（`self.value =
    H3_PRIORITY_DEFAULT;` を消す）で `f360_priority_lines_fold_like_the_joined_value`・
    `f360_priority_empty_line_joins_like_the_joined_value` が、M2 読めなかった後の行も読む（`if self.bad` を `if false`）で
    `f360_priority_lines_fold_like_the_joined_value`（`["u=2,", "u=1"]` が 1 になる）が、M3 メンバーの無い行を飛ばす
    （`!self.seen` を `true`、`else if self.empty` を `else if false`）で `f360_priority_empty_line_joins_like_the_joined_value`
    が落ちる。
- 構造体の大きさ（x86_64。`size_of`。dfea2144 → 作業の木）: `ProxyStream` 304 → 304、`BufferedReq` 336 → 336、
  `PartialResponse` 80 → 88、`Http3Handler`（接続ごと）16,720 → 16,784（+64。`PrioLevels`・`ev_prio`・`classify_prio`・
  `prio_early`）。
- 計測（命令数・周期・シンボル）は「費用」に書いた。

**4 巡目まで**:

2026-12-14、共有の計測機（aofish の WSL2。16 コア）で 42c7ee4d の上に作業の差分を当てて回した。

- 検査: `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`（`--no-default-features`・`full`・`full,epoll`）、
  `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features --features full,api` が通る（初回の clippy で
  `manual_is_ascii_check`〈解析器〉と `drain_collect`〈試験〉を直した）。
- 単体の試験: `cargo test --lib --features full -- http3 f360 h3_fields fuzz_api` と `full,epoll` で 120 件ずつ通る。
- 自己完結型 E2E の全部（`cargo test --test standalone_e2e`）: io_uring・epoll とも 177 件が通る。
- 繰り返し: 新しい単体の試験（15 件）と `f360_h3_urgent_response_goes_ahead_of_a_big_one` を、受け口ごとに 20 回
  （10 回ずつ 2 束）回して落ちは 0。B が送り切るまでに A を読み進めたのは、上流の A で 5,621〜5,781 バイト、静的配信の
  A で 5,724〜6,608 バイト（上限は窓 2 つ分の 131,072）。
- 戻した木で落ちること（io_uring）:
  - R1 いつも表を 1 回回す（`PrioLevels::passes` の代わりに 0）: `f360_urgent_stream_gets_the_next_credit`・
    `f360_parked_head_goes_first_without_priority`・`f360_priority_update_from_a_quiche_client` が落ちる。
  - R2 PRIORITY_UPDATE を集めない: `f360_priority_signals_reach_the_stream`・`f360_priority_update_from_a_quiche_client` が落ちる。
  - R3 見出しをいつも `send_response` で送る: `f360_priority_signals_reach_the_stream`（届く順）が落ちる。
  - 42c7ee4d の `src` と新しい自己完結型 E2E: A を窓 4 つ分（上流 263,104 バイト・静的配信 262,595 バイト）読み進めても
    B は届かず、試験が落ちる。
- 構造体の大きさ（x86_64。`size_of`。42c7ee4d → 作業の木）: `ProxyStream` 304 → 304（`prio`・`canned` は詰め物に入った）、
  `BufferedReq` 320 → 320、`PartialResponse` 80 → 88、`Http3Handler`（接続ごと）16,704 → 16,768（+64。`PrioLevels`・
  `ev_prio`・`classify_prio`）。
- 計測（命令数・周期・システムコール）は「費用」に書いた。

## 残り

- 上流の応答の `priority` ヘッダの合成（RFC 9218 §5・§8。サーバが優先度を変える）は見ない。
- HTTP/2（RFC 9218 の `priority` ヘッダ・PRIORITY_UPDATE〈0x10〉・RFC 7540 の優先度の扱い）は
  [F-370](F-370-h2-response-priority-rfc9218.md)（設計だけ）。
- 読めない PRIORITY_UPDATE を接続の誤り（H3_GENERAL_PROTOCOL_ERROR。RFC 9218 §7 の MAY）にしない。
- `flush_partial_responses` に urgency ごとの回は無い（上の「ずれたところ」。直接の応答に要求の urgency の差が付く
  経路を足すときに見直す）。
- veil はサーバプッシュをしないので、プッシュのストリームへの PRIORITY_UPDATE は扱わない。
- 同じ urgency の応答の間の順（RFC 9218 §10: incremental でない応答は ID の小さい順に 1 つずつ、incremental な応答は帯域を
  分け合う）は [F-373](F-373-h3-order-within-one-urgency-rfc9218.md)。今は枠が足りないとき表の順の先のストリームが空いた
  枠を全部使う（F-360 より前から。利用者向けの文書はこの振る舞いを書いた）。
- 見出しより前の PRIORITY_UPDATE の値の置き場は quiche（5 巡目）。残る量の上限は quiche のもので、この作業で変えていない:
  quiche は PRIORITY_UPDATE を受けた ID がストリームの上限の窓（`max_streams_bidi() * 4` 以下で、片付け済みでない）の
  中にあるときだけ値を受け、ストリームごとに最後の値を 1 つ（既定の上限 256 バイト）持つ。veil が PRIORITY_UPDATE を
  見なかった F-360 より前と同じ持ち方。quiche の HTTP/3 の層はストリームの項目（PRIORITY_UPDATE の値を含む）を送る側の
  経路（`send_response`・`send_body` などでストリームが終わったとき）でしか消さないので、見出しの無いまま RESET_STREAM で
  閉じたストリームの項目は接続の間残る（PRIORITY_UPDATE が無くても、読めるストリームになった時点で項目ができる）。
  6 巡目（R6-3）に試験で確かめて [B-695](../bugs/B-695-h3-stream-state-kept-for-streams-reset-before-headers.md) に起票した
  （256 本のリセットで 256 件残り、F-360 より前の扱いでも同じ数。ストリームの数の上限・アイドルの期限は限りにならない）。

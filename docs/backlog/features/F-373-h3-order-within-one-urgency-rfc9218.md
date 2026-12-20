# F-373: HTTP/3 の同じ urgency の応答の順を RFC 9218 §10 に合わせる

**状態: 未着手（2026-12-20 起票。[F-360](F-360-h3-response-priority-rfc9218.md)〈HTTP/3 の応答の優先度〉の 5 巡目の見直し
〈V5-5〉で見つけた。チケットだけ）**

## 見つけたこと（2026-12-20、F-360 の 5 巡目の木で読んだ）

接続の送信の枠（クライアントの MAX_DATA・輻輳窓）が足りないとき、同じ urgency の応答の間に veil は順を付けていない:

- `drive_proxy_streams` は urgency ごとの回でも 1 回の駆動でも、表（`proxy_streams`。`StreamIdHasher` の `HashMap`）を
  その順に回す。ストリームの ID の順ではない。
- 各ストリームは `drive_response_flush` の中で、チャネルの本文を `send_body` が書き切れなくなる（Partial）まで送る。表の順で
  先のストリームが空いた枠を全部使い、次のストリームには残らないことがある。
- `ProxyStream::drive_level` は incremental のビットを見ない（incremental でもそうでなくても同じ回で、同じ順に駆動する）。
- quiche がストリームの優先度で決めるのは、quiche が既に持っているバイトをパケットに詰める順だけ（同じ urgency の
  incremental でないものは ID の順、incremental なものは順に回す）。枠を取る順は veil が `send_body` を呼んだ順。

この振る舞いは F-360 より前からある。F-360 の 5 巡目で、利用者向けの文書（`docs/guide/protocols.md`・
`docs/guide/ja/protocols.md`）の記述をこの振る舞いに合わせた。

## RFC 9218 §10 の 2 つの SHOULD

- 同じ urgency の incremental でない応答は、ストリームの ID の小さい順に 1 つずつ送る（先の応答を送り切ってから次）。
- 同じ urgency の incremental な応答は帯域を分け合う（順に少しずつ送る）。

## 設計の制約

- 変えるのは優先度の信号を送った接続（`PrioLevels::bits` が 0 でない接続。`drive_proxy_streams_by_urgency` の側）だけ。
  信号の無い接続の駆動（`drive_proxy_streams` の 1 回の駆動。F-360 より前と同じ文の並び）は変えない。
- 駆動ごとの確保をしない（並べ替えのための `Vec` を作らない。使い回しのバッファか、表を回す回数で順を作る）。
- incremental な応答の分け方（1 回の駆動で各ストリームに書かせる量）を決める。quiche の `send_body` が書いた量で区切るか、
  決まった大きさで区切るか。区切る大きさが小さいと `send_body` の呼び出しが増える。
- 費用: 信号のある接続の命令数/要求（`h3_proxy_3b`・`h3_file_3b`・`h3_proxy_54k` に `priority: u=1` と `priority: u=1, i` を
  足した A/B）と、信号の無い行が A/A の幅に収まること（F-360 の「費用」と同じ計り方）。
- 試験: 枠を絞った接続で、同じ urgency の incremental でない 2 つの応答が ID の順に送り切られること、incremental な 2 つの
  応答のバイトが交互に届くこと（F-360 の `f360_fill_then_park` の舞台を使える）。

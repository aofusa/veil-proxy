# B-792: メッシュの HTTP/2 の中継が、途中で切れた要求の本文を、完結したものとして上流へ送る

**状態: 対応不要（直っていた）。試験を足した（2026-12-22）**。優先度 P2。

## 見つけた所

B-771 の担当が見つけた別の問題（2026-12-22。コードの読みだけ）。`src/mesh/h2.rs` の `Ev::Req(None)` → `finish_request`。

## 起票の内容（今の木には当てはまらない）

`src/mesh/` は `is_cut_off` をどこも見ていない。`to_h1` の本文の読み取りも同じ形に見える。本体の経路は B-277 で直した区別。
切れた本文が上流には完結して見え得る。

## 確かめた事実

製品のコードは変えていない。e7199757（B-755 の直し）で、次のとおりになっている。

| 組（下流 → 上流） | 切れた本文の扱い |
|---|---|
| HTTP/2 → HTTP/2 | `forward` の `Ev::Req(None)` で `is_cut_off` を見て、上流のストリームを捨てる（RST_STREAM） |
| HTTP/2 → HTTP/1.1 | `to_h1` で `is_cut_off` を見て、終わりのチャンクを書かずに上流の接続を捨てる |
| HTTP/1.1 → HTTP/1.1 | `copy_req_body` が読み取りの終わりを誤りにし、`forward` は接続をプールへ戻さずに捨てる |
| HTTP/1.1 → HTTP/2 | `length_into`・`dechunk_into` が誤りにし、`forward_to_h2` は END_STREAM を送らずにストリームを捨てる |

上流の多重化の層（`upstream_mux`）は、要求の本文の送信端が閉じれば END_STREAM を送る。切れた本文で END_STREAM が出ないのは、
呼び手がストリームのハンドルごと捨てるから（`finish_request` を呼ばない）。

## 試験（`src/mesh/outlier_tests.rs`）

`b792_cut_request_{h1,h2}_to_{h1,h2}`。偽の上流に届いたバイトを読み、次を確かめる。

- HTTP/2 の上流: END_STREAM が無く、RST_STREAM が届く。
- HTTP/1.1 の上流: `content-length` は宣言より短いまま、chunked は終わりまで読めないまま、接続が閉じる（閉じるまで読むので、
  その接続はプールへ戻っていない）。
- HTTP/1.1 の下流: 切る所は `content-length` の途中・チャンクの中身・チャンクの間・大きさの行の途中・`0\r\n` の後。切り方は
  FIN と TCP の RST。
- HTTP/2 の下流: `content-length` の有無 × RST_STREAM・FIN・TCP の RST。

既にあった `b755_cut_short_body_is_not_ended_upstream` は、長さの宣言の無い本文と、FIN・RST_STREAM だけを見ていた。その治具の
上流は、本文の終わりが届いたら閉じるようにした（誤りが時間切れでなく断言で落ちる）。

## 確かめ

| 確かめ | 結果 |
|---|---|
| `b792_ b755_ b777_` × 20（`full,mesh-istio,mesh-linkerd`） | 51141197192 成功（26 件 × 20） |
| 同（+ `epoll`） | 51141208374 成功（26 件 × 20） |
| `mesh::` の単体 | 51144867952 成功（214 件） |
| 変異 1: `h2.rs` の `is_cut_off` の腕を外す | 51143802207 赤（`b792_cut_request_h2_to_h2`: END_STREAM was sent） |
| 変異 2: `to_h1` の `is_cut_off` を外す | 51143845784 赤（`b792_cut_request_h2_to_h1`: the chunked body was ended） |
| 変異 3: HTTP/1.1 の下流の読み取りの誤りを終わりに見せる | 51143854069 赤（`b792_cut_request_h1_to_h1`・`h1_to_h2`） |

20 回の 2 本は、上流の治具が本文の終わりで閉じる変更を入れる前のコミットで回した（緑の経路は変わらない）。変更後は `mesh::` の
単体で 1 回通した。

## 確かめていないこと

kind の E2E・性能（製品のコードを変えていない）。`content-length` の分を全部送った後で HTTP/2 のストリームをリセットした場合は
対象外（上流には宣言どおりの本文が届く）。メッシュの下流に HTTP/3 は無い。

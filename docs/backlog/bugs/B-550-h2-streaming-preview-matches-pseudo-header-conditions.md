# B-550: HTTP/2 の本文が後から届く要求で、下見と本番が別のルートを選び、本番のルートの `[route.security]` を通らない（疑似ヘッダの名前の `header` 条件）

**状態: 未着手（2026-12-06、F-337 の作業で見つけた。HEAD〈7d6580d5〉と F-337 の後の両方で再現）**

## 事象

- 本文が HEADERS の後から届く HTTP/2 の要求（`h2_route_streaming_plan` の下見を通る要求）だけ、経路の解決が疑似ヘッダ
  （`:method`・`:path`・`:authority`・`:scheme`）もヘッダとして見る。溜める経路（`h2_dispatch`）とストリーミングの本番
  （`h2_serve_streaming`）、HTTP/1.1・HTTP/3 は疑似ヘッダを除く。
- そのため `[route.conditions.header]` に疑似ヘッダの名前（例: `":method" = "POST"`）を書いたルートは、下見でだけ当たる。
  下見がそのルートでストリーミングに決めると、本番は疑似ヘッダを除いて解決し直して別のルートで上流へ送る。
  ストリーミングの本番は `check_security` を呼ばない（検査は下見だけ）ので、本番のルートの IP 制限・`allowed_methods`・
  レート制限を通らない。本文の上限と受信の打ち切りの秒数も下見のルートのものになる。
- 設定の検査（`veil -t`）は疑似ヘッダの名前の `header` 条件を受け付ける。

## 再現（aofish の WSL、`--release --features full,alloc-stats` の HEAD と F-337 の後の両方）

```toml
[[route]]
[route.conditions]
path = "/b550/*"
[route.conditions.header]
":method" = "POST"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:47191/"   # Respond "upstream-1"

[[route]]
[route.conditions]
path = "/b550/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:47192/"   # Respond "upstream-2"
[route.security]
denied_ips = ["127.0.0.0/8", "::1"]
```

| 要求（127.0.0.1 から） | 結果 |
|---|---|
| HTTP/1.1 POST 1 MB（curl） | 403 |
| h2c POST 1 KB（nghttp。本文が HEADERS と同じ読み取りに入り溜める経路） | 403 |
| h2c GET（nghttp） | 403 |
| h2c POST 1 MB（nghttp。本文が後から届き下見を通る） | **200、本文 `upstream-2`**（拒否するはずの 2 つ目のルートが、検査無しで応えた） |

## 案

- 下見も疑似ヘッダを除いて解決する（`h2_dispatch`・`h2_serve_streaming` と同じ `h2_regular_headers`）。下見と本番が同じルートを選ぶ。
- 疑似ヘッダの名前の `header` 条件は、どのプロトコルでも当たらなくなるので、設定の検査で誤りにする（または警告する）。
  文書（英日）と `examples/config.toml` に書く。
- 守りを重ねるなら、`h2_serve_streaming` で本番のルートの `check_security` を見る（今は下見の結果だけに頼っている）か、下見で選んだ
  ルートを本番へ渡して解決し直さない。

## 関連

- F-337（下見のヘッダの持ち方を直したときに、挙動を変えない約束で疑似ヘッダを含むまま写した）・B-317（ストリーミングの経路の
  検査を下見で行う）・B-481（下見で上流を選ばない）

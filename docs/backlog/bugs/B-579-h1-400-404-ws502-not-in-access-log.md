# B-579: HTTP/1.1 の 400・ルートの無い 404・WebSocket の 502 がアクセスログとメトリクスに載らない

**状態: 未着手（2026-12-08。B-557 の作業で見つけた）**

## 事象

[B-557](B-557-h1-security-rejections-not-logged.md) は `[route.security]` と veil 全体の上限の断りを記録するようにしたが、
次は今も `log_access` を呼ばずに返す（`src/proxy/h1.rs`。行は 2026-12-08 の 87667d68 のもの）。

| 枝 | 状態 | 行 |
|---|---|---|
| 先頭の空行が `MAX_HEADER_SIZE` を超えた | 400 | `:285`〜 |
| `[security] escaped_slashes` で断るパス | 400 | `:418`・`:426` |
| `Content-Length` が複数・不正な値 | 400 | `:444`・`:458` |
| 要求のフレーミング（CL と TE の併用等）が不正 | 400 | `:480` |
| Host ヘッダの検査（`validate_host_header`）の失敗 | 400 | `:551` |
| チャンクの形式が不正 | 400 | `:813`・`:1102` |
| 要求の見出しの解析が `Invalid` | 400 | `:1430` |
| ルートが合わない（`backend_result` が `None`） | 404 | `:672` |
| WebSocket の上流に健全なサーバが無い | 502 | `:1264`（Proxy-Wasm の `on_log` だけを呼ぶ） |

- HTTP/2: ルートが合わない 404 は `h2_emit_error` が `(404, size)` を返し、要求のタスクの終わりが `status != 0` で `log_access`
  を呼ぶ（`src/proxy/h2.rs:1582`）ので記録される。接続・フレームの誤りの 400 相当はストリームのリセット・GOAWAY で、アクセスログの
  対象でない（未確認の細部はある）。
- HTTP/3: ルートが合わない 404 と `:authority`/Host の食い違いの 400 は `log_access` を呼ぶ
  （`src/http3_server/request_task.rs:950`〜・`:731`〜）。

## 案

- 各枝で応答を書いた後に、B-557 の `log_h1_refusal`（`src/proxy/h1.rs:45`。`#[cold]`）で 1 回記録する。要求行が解析前の枝は
  `request_line_method_target`（同 `:71`）で method・要求先を取る。
- WebSocket の 502 は `log_access` を足す（`on_log` はそのまま）。
- 試験: `route_preview_tests::b557_h1_refusals_are_logged_once` と同じ形で、上の各枝が 1 回だけ数えられることを確かめる。

## 関連

- B-557・B-504（Proxy-Wasm のログの段）

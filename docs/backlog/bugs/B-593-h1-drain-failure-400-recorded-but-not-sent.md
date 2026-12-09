# B-593: 本文を読まずに答えるルートで本文の読み捨てに失敗した要求が、400 を書かずに 400 を記録する

**状態: 修正済み（2026-12-08、fix/v0120-b590-h1-small）**

（2026-12-08 に B-580 の作業の続きで、コードを読んで見つけた報告。読みと自己完結型 E2E で確かめた）

## 事象

`src/proxy/h1.rs` の `handle_backend`: Proxy 以外のルート（Respond・File・Redirect・MemoryFile・ハンドラ）は本文を読まずに答えるので、
応答の前に残りの本文を `drain_request_body` で読み捨てる（keep-alive の次の要求に本文が混ざらないため）。これが失敗すると
`return Some((tls_stream, 400, 0, true))` で何も書かずに返し、呼び出し側（`handle_requests`）が戻り値の 400 をアクセスログと
メトリクスに記録して接続を閉じる。クライアントは応答を受け取っていないのに、400 が記録された。

失敗する原因（`drain_request_body`）: 相手が本文を送るのをやめた（`READ_TIMEOUT` の満了）・途中で閉じた（EOF）・chunked の形が壊れている・
chunked の本文が `MAX_BODY_SIZE` を超えた。見出しと同じ読み取りで届いた壊れたチャンクは、その前に `h1.rs` のチャンクの検査が 400 を書く。
見出しの後から届いた壊れたチャンクが、この枝に来る。

## 原因

B-579 が 400 の記録を足したとき、この枝は「戻り値の状態を記録する」だけで済ませられると見て、応答を書く箇所が無いことを見落とした。

## 修正

`handle_backend` のこの枝で、既製の 400（`ERR_MSG_BAD_REQUEST`。`Connection: close`）を書き（`WRITE_TIMEOUT`。相手が閉じていれば失敗してよい）、
`lingering_drain_before_close` で送られてくる本文を読み捨ててから、同じ戻り値を返す。記録は呼び出し側の 1 回のまま
（記録を足さない）。原因ごとの扱い: 相手が送るのをやめた・形が壊れている・上限を超えた chunked は、どれも 400 を書く
（上限超過は 413 にしない。以前の記録が 400 だったので、記録と応答を 400 に合わせた）。EOF は書けなくてもよい。

戻り値の状態だけを返して書かない枝を、`handle_backend` と同じ形の戻り値を持つ関数（`src/proxy/h1.rs`・`forward.rs`・`sendfile.rs`・
`https.rs`）で探した。

- 書かずに返すのは、この枝だけ。`sendfile.rs` の 403・404、`forward.rs` の 413・400・502・504、MemoryFile の 404 は、どれも応答を
  書いてから返す。
- 中継の途中で上流が失敗した枝（`forward.rs` の `H1ViaH2`、`https.rs`）は、応答の見出しを書いた後で本文を切り詰めて閉じ、
  見出しの状態を返す。送った応答と記録が合っている。
- 関連する別の問題（応答は書いてあり、記録は正しい。直していない）: ローカル応答の Wasm の枝（`h1.rs` の
  `write_wasm_local_response_h1` の後）は、応答を書いた後で本文の読み捨てに失敗すると、読み捨てずに閉じる（未読のデータが残れば
  RST で書いた応答が消え得る）。メトリクス・管理 API の応答も、本文を読まずに閉じる。

## 確認

自己完結型 E2E `b593_h1_failed_body_drain_answers_400`（`tests/standalone/route_preview_tests.rs`）。Respond のルートに、
`Transfer-Encoding: chunked` の見出しだけを送り、300ms 待ってから壊れたチャンク（`zz\r\n…`）を送る（veil が見出しを処理して
読み捨てを始めてから届く）。400 の応答が `Connection: close` で最後まで読め、`veil_proxy_http_requests_total` の 400 が 1 であることを
確かめる。

| 木（`--features full`、aofish の WSL、2026-12-08） | `b593_h1_failed_body_drain_answers_400` |
|---|---|
| 修正の前（3dd04ff3 + B-590〜B-592 + 試験だけ） | **失敗**: 応答が 0 バイトで閉じる（400 は記録される） |
| 修正の後 | ok |

修正の後の木で `cargo test --test standalone_e2e --features full -- b593 b592 b591 b590 b579 b580 b557 b555` も 10 passed。
`READ_TIMEOUT` の満了の原因は待ちが長い（既定 30 秒）ので試験にしていない。書く・読み捨てる枝は同じ。

## ホットパス

受け付ける要求の経路は変わらない（足したのは、読み捨てに失敗して閉じる枝の中だけ）。

## 関連

- B-102・B-579・B-592

## メタ

- 実装・仕様変更時は [AGENTS.md](../../../AGENTS.md) と README の更新を同じ変更単位で行う。
- AI が生成する作業ログ・レポートは [AGENTS.md](../../../AGENTS.md) の **「AI 成果物・ログ・一時ファイル」** に従い **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。

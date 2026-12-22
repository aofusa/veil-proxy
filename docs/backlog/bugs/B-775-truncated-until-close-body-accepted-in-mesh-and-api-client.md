# B-775: 長さの無い応答（閉じるまでが本文）の EOF で、TLS がきれいに閉じられたか（`eof_was_clean`）を見ない所が 2 つある（メッシュの HTTP/1.1 の中継・API のクライアント。切り詰められた応答を完了として扱う）

**状態: 修正済み（2026-12-22。枝 `fix/v0120-b775-truncated-until-close-body`）**。優先度 P2。

## 見つけた所

B-691 の見直し（2026-12-22。コードの読み。この問題は B-691 で悪化しない）。
- `src/mesh/http1.rs:1247` あたり: 上流の、長さの無い応答の EOF に `0\r\n\r\n` を付けて完了にする。`UpIo` の `eof_was_clean` は
  既定の真を返すので、close_notify の無い切断（切り詰め）も完了になる。
- `src/api/client.rs:1087` あたり: 同じ形。

## 内容

- 通常のプロキシの経路は F-282 で直してある（close_notify の無い EOF は不完全として扱う。B-691 の見直しの表）。

## 案

- 案: 2 か所とも、TLS の上流では `eof_was_clean` を見て、きれいでない EOF は不完全（メッシュは接続を切って完了にしない・
  API のクライアントは誤りを返す）。平文の上流は今と同じ（TCP の FIN しか手掛かりが無い）。

## 確認

close_notify 無しで切る偽の上流で、クライアントに完了（最後のチャンク）が届かないこと。変異で赤。

## 直し

通常のプロキシの経路（F-282）と同じく、`eof_was_clean` が真の EOF だけを長さの無い本文の終わりにする（EOF の時に 1 回見るだけ）。

- `src/mesh/upstream.rs`: `UpIo` が `eof_was_clean` を中のストリームへ渡す（以前は既定の真を返した）。`h1_put` の判定は平文を除いて
  それを使う。
- `src/mesh/http1.rs` `copy_resp_body`: きれいでない EOF は、終わりのチャンクを書かずに失敗にする（上流が本文の途中で切れた時の
  今ある道。応答の旗 `UpstreamConnectionTermination`・下流の接続を閉じる）。
- `src/mesh/h2.rs` `to_h1`（HTTP/2 の下流 → HTTP/1.1 の上流。同じ形の残り）: きれいでない EOF は RST_STREAM(INTERNAL_ERROR)。
  読み取りの誤り（平文の RST を含む）も、完了にせず RST_STREAM にする（以前は `_ => break` で END_STREAM になった）。
- `src/api/client.rs`: きれいでない EOF は `ErrorKind::Protocol`「connection closed in the middle of the body」（`content-length` に
  届かない時と同じ。再送しない）。公開 API の形と C・Python の束縛は変えていない。

同じ形を `src/mesh/`・`src/api/`・`src/vds*` で調べた。xDS・SDS は gRPC（HTTP/2 の枠で区切る）、HTTP/2 の上流の中継は
チャネルの終わりが END_STREAM の後だけ（切れた時は Reset）で、ほかには無い。`src/wasm/http_executor.rs` は別の問題を起票の案にした。

## 確かめ

- 試験（`b775_`）: `mesh::http1::tests::b775_truncated_until_close_body_is_not_completed`・
  `mesh::h2::tests::b775_truncated_until_close_body_resets_the_stream`・
  `api::client::tests::b775_truncated_until_close_body_is_an_error`。close_notify の有無を選べる TLS の上流の代わり
  （`src/test_tls_upstream.rs`）で、切り詰め・close_notify の後の EOF・平文の 3 通り。
- dev-check: `b775_` を 20 回（`full,api,mesh-istio,mesh-linkerd` と同 + `epoll`。51149172135・51149180574）、`mesh:: api::` の単体
  370 件（51149929300）、`tests/mesh_istio_fixtures`（51150740263）、clippy（`full`・`full,epoll`・メッシュ・`full,api`・feature
  なし・1.96.0）、doc（51151438630）が成功。
- 変異: メッシュの判定を外す（`probe/b775-mut1`。51149293368）と HTTP/1.1・HTTP/2 の 2 件が赤、API のクライアントの判定を外す
  （`probe/b775-mut2`。51149301795）と API の 1 件が赤。
- 確かめていないこと: kind の E2E・BSD・性能・kTLS を有効にした場合。
- ci の `unit (feature sets outside full)`（`handler,http3`）で、試験の上流のモジュールの feature の条件の不一致が見つかり、直した
  （`handler`・`mesh` で囲む）。

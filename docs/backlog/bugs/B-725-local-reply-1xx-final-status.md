# B-725: ローカル応答（最後の応答）を 1xx で送る

**状態: 修正済み（2026-12-21、未リリース。B-701 の見直し〈第 6 段のレビュー〉で見つけた。メッシュの直接の応答・Proxy-Wasm は v0.8.0 から v0.11.0 まで同じ）**

## 事象

1xx は中間の応答で、最後の応答にはならない（RFC 9110 §15.2）。次の 3 つはそれを確かめていなかった。

- Proxy-Wasm の `proxy_send_local_response`（`src/wasm/host/stream.rs`）: v0.10.1 から範囲を 100〜599 に収め、外は 500 にした。
  100〜199 はそのまま送った（v0.10.0 までは `status_code as u16` で、どの値も 16 ビットに切り詰めて送った）。
- メッシュの xDS の `direct_response`（`src/mesh/xds/translate.rs` の `route`）: `d.status as u16`。1xx も、16 ビットを超える値の
  切り詰めた値も受けた。フォルトの注入の abort（`fault_cfg`）の `http_status` も同じ。Envoy は検証で `gte: 200, lt: 600`
  （`route_components.proto` の `DirectResponseAction.status`、`fault.proto` の `FaultAbort.http_status`）の外を拒否する。
- Linkerd の FailureInjector（`src/mesh/linkerd/discovery.rs`）: `fi.status.clamp(100, 599)`。既定値の 0 も 100 になった。

1xx を最後の応答にすると:

- HTTP/1.1: 書き手は 1xx に長さも本文も付けない（B-701）ので、ヘッダだけの 1xx が届き、クライアントは続く最後の応答を待ち続ける
  （キープアライブの接続では、次の要求の応答を前の要求の最後の応答として読む）。
- HTTP/2・HTTP/3: END_STREAM の付いた 1xx の HEADERS（RFC 9113 §8.1 の malformed）。最後の応答の無いままストリームが終わる。

## 修正

決めたこと: 最後のローカル応答は 1xx にしない。

- ホスト（`proxy_send_local_response`）: 200〜599 だけをそのまま使い、100〜199 も 100 未満・599 を超える値と同じく 500 にする
  （範囲の外の扱いをそのまま 1xx に広げた）。
- メッシュの xDS の変換: `direct_response` と フォルトの注入の abort の `http_status`（0 は HTTP の abort が無い）が 200〜599 の外なら、
  どの値かを書いた理由で設定を拒否する（`final_status`。RDS・LDS の NACK。拒否したリソースは前の設定のまま。Envoy と同じ）。
- Linkerd の FailureInjector: 200〜599 はそのまま、599 を超える値は今までどおり 599、200 未満（1xx・0）は 500 にする（Linkerd の
  ポリシーは検証済みの値を送ってくる前提で、拒否はしない）。
- 書き手の `httpcore::local_content_length` の 1xx の扱い（長さも本文も無い）は守りとして残す。

## 試験

- `wasm::tests::failure_policy_tests::local_response_status_outside_200_to_599_is_500`（メッシュでないホストの経路の単体）: 100・
  101・103・199・99・600・-1 は 500、200・204・304・599 はそのまま。
- `mesh::xds::translate::tests::local_reply_statuses_outside_200_to_599_are_rejected`: `direct_response` の 0・100・103・199・600・
  65736 を拒否（経路の表〈RDS〉でもルートとバーチャルホストの名前が付く）、200・204・304・599 は受ける。abort の 100・103・199・600
  を拒否、503 は受け、0 は HTTP の abort 無し。
- `mesh::linkerd::discovery::tests::failure_injector_status_is_a_final_status`。
- `mesh::http1::tests::plugin_reply_1xx_is_sent_as_500`・`mesh::h2::tests::plugin_reply_1xx_is_sent_as_500`（メッシュのプラグインの
  103。HTTP/1.1 はキープアライブで GET・HEAD・GET）。
- 自己完結型 E2E の `wasm_attribute_tests::b724_b725_plugin_reply_fields_and_status_on_{http1,h2c,http2,http3}`（メッシュでない
  経路の 103、`/a/eh`）。

## 確かめ

aofish（WSL2・glibc）で 2026-12-21 に回した。木（作業用のパッチ md5 `08b9c7034b17072cbbf49587e128771e`）・共通の検査
（fmt・clippy の 3 つの組・新しい試験の 20 回・GitHub）は [B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md) の確かめ。

- 直した形を環境変数で直す前の形（ホストは 100〜599 を通す、xDS の変換は `as u16`、Linkerd の FailureInjector は
  `clamp(100, 599)`）に戻せる同じビルドの変異（`R7_B725`。`full,mesh-istio,mesh-linkerd`）: 5 件落ちる。
  - `wasm::tests::failure_policy_tests::local_response_status_outside_200_to_599_is_500`: 100 がそのまま 100 になる。
  - `mesh::xds::translate::tests::local_reply_statuses_outside_200_to_599_are_rejected`: `direct_response` の 0 を受ける
    （`expect_err` が `Direct { status: 0, .. }` のルートで落ちる）。
  - `mesh::linkerd::discovery::tests::failure_injector_status_is_a_final_status`: 0 が 100 になる。
  - `mesh::http1::tests::plugin_reply_1xx_is_sent_as_500`: 最後の応答として 103 が届く。
  - `mesh::h2::tests::plugin_reply_1xx_is_sent_as_500`: 応答のストリームがリセットされる。
  - ほかの新しい試験 9 件は通る。変異なしの同じビルドでは 5 件とも通る。
- 自己完結型 E2E の `wasm_attribute_tests::b724_b725_plugin_reply_fields_and_status_on_{http1,h2c,http2,http3}`（メッシュでない
  経路の 103。`/a/eh`）: `full`・`full,epoll` とも 20 回とも通る。GitHub の ci の自己完結型 E2E（両方のバックエンド）でも通った。

## 関連

- [B-724](B-724-wasm-local-response-header-names-not-checked.md)（同じ関数の、ヘッダの名前）
- [B-726](B-726-linkerd-redirect-status-not-checked.md)（Linkerd のリダイレクトのステータス。未着手）
- [B-701](B-701-mesh-local-reply-body-on-head-and-204.md)

# B-1272: メッシュ（Linkerd）: backendRef の段のヘッダの操作が、警告も無く効かない

**状態: 完了（2026-12-28。F-431 の U5-4）**。起票 2026-12-28。優先度 P2（バグ）。

- 場所・領域: メッシュ（`src/mesh/linkerd/discovery.rs`）

## 事実

HTTPRoute の backendRef の段の `RequestHeaderModifier`・`ResponseHeaderModifier` などが、警告も無く効かない（`targets` は `RouteBackend.filters` から `FailureInjector` だけを取り出し、`cluster_target` は `request_ops`・`response_ops` を既定値にする）。ヘッダの削除に使う設定なら、削ったはずのヘッダが上流へ届く。Linkerd の控え（`tests/fixtures/linkerd/`）で確かめ、試験は今の事実を固定してある（直すと落ちて教える）。

## 仕分け

v0.12.0。理由 = P2 のバグ（受け取った設定が意味どおりに効かない）。F-431 で直る見込み。

## 直し方

- `route_targets` が backendRef のヘッダの操作を読み、`FailableTarget`・`WeightedTarget` に持たせる。操作の在る宛先は、1 本でも重みつきの形にする（操作の無いルートは 1 本の形のまま）。
- 失敗を返す項目と混ざる分配（`WithFailures`）は、選んだ番号を返し、その宛先の操作を当てる。応答の操作は Linkerd の応答の道でも当てる（宛先の操作の後に、規則の操作）。
- backendRef のリダイレクトと、使えない値の在るヘッダの操作は、その重みの分を 500 にする（黙って無視しない）。
- GRPCRoute の規則の段（inbound・outbound）のヘッダの操作も読む。使えない値の規則は、その規則だけ 500。
- 適用の順は proto の add → set → remove と同じ結果にする（B-1327）。`RequestRedirect.status` の省略は 301（B-1328）。

## 試験

`src/mesh/linkerd/header_tests.rs`（`b1272_`）。控えの試験（`fixture_tests.rs`）は `x-veil-t9-backend` を読む期待にした。E2E は `tools/k8s/linkerd-e2e.sh` の `backend-headers` の場面。

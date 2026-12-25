# B-1021: メッシュ（Linkerd）: 拒否の設定が効かない

**状態: 一部完了（2026-12-25。HTTP・gRPC のルート = 1/2。opaque・TLS のルートは残り）**。優先度 P1（安全性・効かない事は [コード]。使われる場面は事実の確かめから）。

- 場所・領域: メッシュ

## 事実

メッシュ（Linkerd）: **拒否の設定が効かない**。`HttpFailureInjector` はルートの `fault` に入れるが、見るのは `hcm.filters` に `Fault` が在る時だけで、Linkerd の 4 か所は `filters = Vec::new()` = 常に効かない（`linkerd/discovery.rs:925-932`・`l7.rs:709-714`）。gRPC のルートのフィルタを読まない（`discovery.rs:1076-1106`・`1389-1417`）。opaque・TLS のルートの `Forbidden`・`Invalid` を読まず、TLS ルートの SNI の条件も見ない（`discovery.rs:1162-1174`・`1208-1220`）。ガイド（`docs/guide/ja/mesh.md:115`・`149`）は「対応」と書いている。既存の試験 `failure_injector_status_is_a_final_status` は値だけを見て、要求を通していない（S5・S6・S7）。出どころ = 点検 A2（2026-12-24。コードの読み。動かして確かめていない）

## 1/2: HTTP・gRPC のルート（2026-12-25）

- **原因**: ①規則の `FailureInjector` を `MeshRoute.fault` に入れていたが、そこは HCM に fault のフィルタが在る時だけ見る（Linkerd の HCM のフィルタは
  いつも空）②gRPC のルートのフィルタを読まない ③`RouteBackend.filters`（欄 3）の定義が無く、送り先の無いバックエンドは分配から黙って消えて、
  その割合が有効なバックエンドへ振り直された。
- **直し方**: 失敗をルート（`MeshRoute::failures`）と行き先（`ClusterTarget::WithFailures`）に持ち、HCM のフィルタに依らずに返す（`src/mesh/l7.rs` の
  `injected_failure`・`pick_failable`）。無効なバックエンドは重みの分だけ失敗を返す。gRPC は `code` が gRPC の状態ならその値、状態に無い値と 0 は
  UNKNOWN（2）。gRPC のルートに来た gRPC でない要求は 403（`code` 7）か 500。種類の読めないフィルタは、そのルート・バックエンドを 500 にする。
- **変えていない物**: Istio のルートの fault（HCM にフィルタが在る時だけ）・Linkerd の inbound・opaque と TLS のルート（2/2）。
- **試験**: `src/mesh/linkerd/failure_tests.rs`（制御プレーンが送る形のポリシーを変換に通し、要求を送って、応答と上流に届いた接続を見る）と、
  `src/mesh/l7.rs` の `b1021_route_fault_needs_the_filter_outside_linkerd`。
- **残り（2/2）**: opaque・TLS のルートの `Forbidden`・`Invalid`・`Distribution.Empty`・SNI。

# B-1021: メッシュ（Linkerd）: 拒否の設定が効かない

**状態: 完了（2026-12-25。HTTP・gRPC のルート = 1/2、opaque・TLS のルート = 2/2）**。優先度 P1（安全性・効かない事は [コード]。使われる場面は事実の確かめから）。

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

## 2/2: opaque・TLS のルート（2026-12-25）

- **原因**: ①規則の `Forbidden` とバックエンドの `Invalid` を読まない ②送り先の無い分配・読めないポリシーを、元の宛先への素通しで置き換えた
  ③`TlsRoute.snis` の定義が無く、SNI に依らずに最初のルートの行き先を使った ④HTTP だけのポリシーの宛先への HTTP でない接続を、元の宛先へ
  素通しにした（GRPCRoute の在る `EgressNetwork` の `Deny` を、TLS の接続が抜けた）。
- **直し方**: 閉じるルートは行き先の無い L4 の設定、無効なバックエンドは重みの分だけ「閉じる行き先」（`src/mesh/linkerd/discovery.rs` の
  `l4_target`・`REFUSED`）。TLS は ClientHello の SNI（`src/mesh/detect.rs`）で `TlsRoutes` から選ぶ（完全一致 → 長い接尾辞 → 条件なし。
  設定の変換の時に並べる）。当たるルートが無ければ閉じる。SNI の無い接続・TLS でない接続は、条件なしのルートにも当てずに閉じる（下の「見直しの直し」）。
- **読めない物**: ルートか規則が 1 つでない opaque、規則が 1 つでない TLS のルート、種類の読めないフィルタ・SNI の条件・プロトコル、変換に失敗した
  最初のポリシーは、接続を閉じる。読めるポリシーの後に読めない更新が来たら、前の設定のまま動く。
- **変えていない物**: 制御プレーンへ届かない・ポリシーが 3 秒で届かない・「その宛先は無い」と返る（Pod の IP など）時の素通し。
- **試験**: `src/mesh/linkerd/failure_tests.rs`（接続を `conn::outbound` に通し、返ったバイトと、上流・元の宛先に届いた接続を見る）。

## 見直しの直し（2026-12-25）

2/2 では、TLS のポリシーの宛先への TLS でない接続と SNI の無い TLS を、条件（`snis`）の無いルートに当てていた。この決めを置き換えた。

- **原因**: `hostnames` の無い許可の TLSRoute が在ると、`Deny` の `EgressNetwork` でも、任意の TCP（SSH など）がそのルートで元の宛先へ届いた。
  TLSRoute の許可は TLS の接続への許可で、生のバイトへの許可ではない。
- **直し方**: TLS のポリシーの宛先では、TLS でない接続と、SNI の無い・空の・読めない TLS の接続を、ルートに依らずに閉じる（`conn::outbound`・
  `TlsRoutes::find`）。linkerd2-proxy も SNI の無い接続を断る（`linkerd/tls/src/server/required_sni.rs`）。
- **利用者に見える変化**: TLSRoute を付けた Service・`Allow` の `EgressNetwork` への、平文の TCP と SNI の無い TLS は閉じる。
- **試験**: `b1021_tls_route_without_snis_needs_a_tls_connection_with_an_sni`。見直しで足りないとされた、`conn::outbound` を通す
  試験（割れた ClientHello・HTTP/2 の直の開始・`CONNECT`）も足した。
- **残り**: ポリシーの種類が HTTP から TLS・opaque に変わる更新は、続いている HTTP の接続に効かない（B-1156）。ポリシーが届かない間は
  素通しする（B-1151）。

実物の Linkerd（E2E の egress の組）で確かめた（2026-12-26。実行 51800362995）。

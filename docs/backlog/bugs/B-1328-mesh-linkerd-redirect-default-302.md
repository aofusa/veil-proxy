# B-1328: メッシュ（Linkerd）: 状態を省いたリダイレクトが 302 になる（proto の既定は 301）

**状態: 完了（2026-12-28。F-431 の U5-4。v0.12.0・未リリース。2026-12-28 起票）**。優先度 P4（バグ）。

- 場所・領域: メッシュ

## 事実

proto（`linkerd2-proxy-api` 0.20.0 の `http_route.proto`）の `RequestRedirect.status` の注釈は「If not specified, 301 is used.」だが、veil は 302 を返した。制御プレーンは CRD の既定で値を必ず送る見込みで、実害は小さい。

## 直し

`src/mesh/linkerd/discovery.rs` の `redirect_cfg` の省略の既定を 301 にした（次の版の票だったが、同じ所の直しで一緒に閉じた）。

試験: `b1033_readable_redirects_keep_their_meaning`（`src/mesh/linkerd/rules_tests.rs`）。

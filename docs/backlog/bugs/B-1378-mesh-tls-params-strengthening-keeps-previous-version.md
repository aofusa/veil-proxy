# B-1378: メッシュ（xDS）: `tls_params` を強めた更新が丸ごと断られ、弱い前の版が残る

**状態: 完了（2026-12-29。v0.12.0・未リリース）**。起票 2026-12-29。優先度 P3（安全性）。

- 場所・領域: メッシュ（`src/mesh/xds/proto.rs` の `TlsParameters`・`src/mesh/xds/ads.rs` の `keep_reason`）

## 事実

xDS の資源を「知らない番号の欄」で断る時は、当てた前の版を残す（F-431。`keep_reason`・`KEPT`）。[B-1027](B-1027-mesh-xds-tls-params-field-missing.md)
で `TlsParameters` を読むようになったので、`compliance_policies`(6) のような守れない安全上の欄と一緒に版・スイートの絞りを強めた更新は、
丸ごと断られて、弱い前の版のまま残り得た（NACK と `warn` は出る = 黙ってはいない）。版の欄の範囲の外の値も同じ扱いだった。

## 直し

- `TlsParameters` に `#[wire(deny(6, "compliance_policies"))]` を足した。
- 版の 2 欄を `values(any, …)` にし、範囲の外の値は `tls_restriction` の `Err` で断る。
- どちらも、当てた版を残さず、受け口の鎖を閉じ、クラスタは 503 にする。
- 宣言の無い番号が同じ受け口に 1 つでも在れば、今までどおり前の版が残る（F-431 の決め）。

## 確かめ

- `ads` の `handle` を通す試験 `b1027_ads_listener_update_with_unenforceable_params_closes_the_chain`・
  `b1027_ads_cluster_update_with_unenforceable_params_drops_the_previous_version`。
- 宣言を外す変異（dev-check 52471658294）で意図して赤。版の欄を `values(0..=4)` に戻す変異は 52471228992。

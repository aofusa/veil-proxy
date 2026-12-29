# B-1379: メッシュ: `tls_params` を強めた後も、続いている HTTP の接続が要求を送り続ける

**状態: 未着手（2026-12-29 起票）**。起票 2026-12-29。優先度 P3（安全性）。

- 場所・領域: メッシュ（`src/mesh/l7.rs` の `Relookup::admitted_by`）

## 事実

`admitted_by` は、クライアント証明書の要否・信頼の根の名前・SAN だけを比べる。[B-1027](B-1027-mesh-xds-tls-params-field-missing.md) で
`tls_params` が効くようになったので、最小の版を 1.3 に強めた（か、使っているスイートを一覧から外した）後も、TLS 1.2 で張った続いている
HTTP の接続が要求を送り続けられる。[B-1286](B-1286-mesh-tls-only-update-not-applied-to-connections.md) の約束（今つないでも受け入れられる
接続だけを続ける）に反する。B-1027 の独立の見直し（直す 2。コードの読みで、動かしていない）。

## 直し方の案

受け付けの時に交渉した版とスイートを `Relookup` に持ち、`DownstreamTls` の許す版・スイートと `admitted_by` で比べる。比べるのは表の版が
変わった時だけなので、要求ごとの費用は増えない。[B-1031](B-1031-mesh-trust-change-keeps-open-connections.md) と同じ関数 = 同じ単位で扱う。

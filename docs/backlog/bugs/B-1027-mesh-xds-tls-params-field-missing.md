# B-1027: メッシュ（xDS）: TLS の `tls_params` の欄の定義が無い

**状態: 完了（2026-12-29。kind の E2E = Envoy のサイドカーとの握手は、統合の時に確かめる）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

メッシュ（xDS）: TLS の `tls_params`（最小の版・暗号スイート）の欄の定義が無く、rustls の既定で動いていた（`xds/proto.rs`・`identity.rs`）。
Gateway の `minProtocolVersion`・`cipherSuites` が効かなかった（S13）。出どころ = 点検 A2（2026-12-24。コードの読み）。

istiod 1.31.1 の実物の写し（`tests/fixtures/istio/1.31.1/`）の中身:

| TLS の文脈 | `tls_params`（最小・最大） | スイート |
| --- | --- | --- |
| サイドカーの受け口（virtualInbound の mTLS の鎖） | 1.2・1.3 | 6 つ（ECDHE の AES-GCM 4 つと、静的 RSA の `AES256-GCM-SHA384`・`AES128-GCM-SHA256`） |
| HBONE の終端（connect_terminate） | 1.3・1.3 | なし |
| Gateway の受け口 | 1.2・指定なし（`0.0.0.0_8443`）、欄なし（ほか） | なし |
| クラスタ（上流） | 1.2・1.3、または 1.3・1.3（HBONE） | なし |

`ecdh_curves`・`signature_algorithms` を持つ写しは無い。直す前の veil は、この一覧に無い TLS 1.2 の ChaCha20-Poly1305 でも受けていた
（メモリの中の握手の試験で確かめた）。

## 直し方

`TlsParameters` の欄 1〜5 を読み（`xds/proto.rs`。6 = `compliance_policies` は `deny` で宣言して拒否し、当てた版を残さない。ほかの番号は
拒否）、訳す時に rustls の構成を絞る
（`xds/translate.rs` の `tls_restriction`・`identity.rs` の `TlsRestriction`）。受け口（サーバ）と上流（クライアント）に同じ規則。絞りが
要らなければ、指定の無い時と同じ構成。要求・接続・握手の道には何も足していない。

- 版: 最小は指定なし・1.0・1.1・1.2 → 1.2、1.3 → 1.3 だけ。最大は指定なし・1.3 → 1.3 まで、1.2 → 1.3 を交渉しない。最大が 1.0・1.1、
  最小が最大より上、知らない値は拒否（当てた版も残さない）。
- `cipher_suites`（TLS 1.2 だけに効く）: 許す一覧。OpenSSL の形の名前（大小文字は問わない・`[A|B]` は分けて読む）を、rustls の 6 つの
  スイートへ対応づける。対応しない名前・式は捨てて、警告を 1 度出す。受け側が一覧の順で選ぶのは、最大が 1.2 で、受け口の
  `prefer_client_ciphers` が真でない時だけ（rustls の `ignore_client_order` は版ごとに分けられないので、TLS 1.3 を許す時は
  クライアントの順。一覧は許す集合）。使える物が無ければ TLS 1.2 を止めて、そう警告する（最大が 1.2 なら拒否）。
- 除く指定（`!`・`-` で始まる名前）は拒否する（捨てると、除いたはずのスイートを許すため）。
- `ecdh_curves`: 許す一覧（`X25519`・`P-256`・`P-384`・`P-521`・`X25519MLKEM768` のうち暗号の実装が持つ物）。使える物が無ければ拒否
  （最大が 1.2 で、TLS 1.3 専用の群だけの時も）。
- `signature_algorithms`: 指定が在れば拒否（対応しない）。

## 試験

`src/mesh/xds/tls_params_tests.rs`（`b1027_`。制御プレーンのバイト列から訳して、メモリの中の握手で確かめる）、
`tests/mesh_istio_fixtures.rs` の `istio_inbound_tls_params_limit_the_tls12_suites`。直す前の木では 13 本のうち 11 本が失敗する
（残り 2 本は「絞りが無ければ既定のまま」の対照）。守れない指定の更新が前の版を残さない事は、ADS の応答を通す `src/mesh/xds/ads.rs` の
`b1027_ads_` 2 本で確かめる。

# B-1306: メッシュ: `headers_with_underscores_action` を読まず、下線つきのヘッダ名が上流へ届く

**状態: 完了（2026-12-28。v0.12.0・未リリース）**。起票 2026-12-28。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

（R-f431 の直す 2・F-431 の D2 の未実装）メッシュ（Istio）: HCM の `common_http_protocol_options.headers_with_underscores_action`（`REJECT_REQUEST`・`DROP_HEADER`）を読まず、警告だけで素通し = 下線つきのヘッダ名が上流へ届く（上流の枠組みがハイフンと同じに扱うと、プロキシが付ける識別のヘッダを偽れる）。`profile: EDGE` の Gateway は既定で `REJECT_REQUEST` を出す。直しの向き = 欄を読み、設定が既定でない HCM の要求だけ、ヘッダ名に `_` が在れば 400／そのヘッダを落とす（既定の時は旗の 1 分岐だけ = 費用を足さない）

## 仕分け

v0.12.0。

## 直し（2026-12-28）

- HCM の欄 5 を `UnderscoreNames`（`HttpCm::underscore_names`）として読む。知らない値は、受け口のほかの安全上の値と同じく、その鎖を閉じる
  （更新なら前の版を残す。どちらも NACK）。
- 効かせる所は `l7::filter_chain` の先頭 1 か所（HTTP/1.1・HTTP/2・HBONE の中身に共通。パスの正規化・JWT・認可・Wasm・ルートの一致より前）。
  `REJECT_REQUEST` は 400（`DPE`。HTTP/2 はそのストリームだけ、HTTP/1.1 は接続を保つ）、`DROP_HEADER` は同じ名前の全部を除く。
  設定の無い受け口に足したのは、1 バイトを見る分岐 1 つ（名前は見ない）。
- bootstrap の静的な受け口も同じ欄を読む。知らない値の受け口は作らない（`src/mesh/envoy/bootstrap.rs`）。
- 400 のアクセスログの詳細は `downstream_protocol_error`（下流のプロトコルの誤り全体。以前は上流の失敗と同じ文字列）。
- トレーラ: 上流へ中継するのは HTTP/1.1 の chunked だけ。通さない設定ではトレーラをそろえて名前を確かめてから渡し、除くか、上流の要求を
  打ち切って 400 で閉じる（`http1::check_trailers`）。HTTP/2 の要求のトレーラは、前からどこへも渡していない。
- 事実の訂正: Istio 1.31.1 の控えで `REJECT_REQUEST` が在るのは Gateway API の Gateway の場面の受け口だけ（ingress gateway・waypoint・
  サイドカーには欄が無い）。何がこの値を出すか（`profile: EDGE` か）は確かめていない。
- 試験: `src/mesh/underscore_tests.rs`、`xds/ads/enforce_tests.rs` の `b1306_underscore_action_values`、`tests/mesh_istio_fixtures.rs` の
  `istio_gateway_rejects_header_names_with_underscores`。

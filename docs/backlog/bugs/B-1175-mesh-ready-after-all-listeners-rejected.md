# B-1175: メッシュ: 最初の LDS の資源が全部拒否でも ready になる

**状態: 解決（2026-12-28。F-431 の U4-2）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

最初の LDS の資源が全部拒否（NACK）でも、`lds_ready` と `update_success` が進み、サイドカーが ready になる（`src/mesh/xds/ads.rs`）= ポートを開く受け口（virtualInbound）が無いまま ready になり、前の版の Pod が置き換わる。出どころ = F-431 の設計

## 直し方

- 当てた版の無いまま断った・復号できない受け口（ポートを開く物・内部の物）と、サイドカーの受信側の閉じた鎖（ゲートウェイ・
  waypoint は、ポートを開く受け口の鎖が全部閉じた時）が在る間は、`lds_ready` にせず `update_success` を進めない
  （`src/mesh/xds/ads.rs` の `Gate`）。一度 ready になったら戻さない。
- 張り直しで、断っている名前を版を空で伝える（切断中の削除で永久に待たない）。
- `/config_dump` の `error_state` に、受け口・クラスタ・ルートの最後の拒否の文を出す。
- 試験: `src/mesh/xds/ads.rs` の `b1175_*`。

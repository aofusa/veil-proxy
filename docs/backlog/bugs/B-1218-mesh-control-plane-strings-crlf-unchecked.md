# B-1218: メッシュ: 制御プレーンから来た文字列の CR・LF・NUL を調べずに HTTP/1.1 の先頭へ書く

**状態: 未着手（2026-12-27 起票）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

ルート・重みつき宛先の `host_rewrite_literal`、ヘッダの足し込みの値（要求・応答）、CORS の `allow_methods`・`allow_headers`・`expose_headers`・`max_age`、リダイレクトの宛先（`location`）、パスの書き換え（要求の行）などを、CR・LF・NUL を調べずに HTTP/1.1 の先頭へ書く。veil の検査は JWT の出力ヘッダと 301（`require_tls`）だけ。istiod 1.31.1 の検証は `rewrite`／`redirect` の authority・uri と足し込みの名前の CR・LF を見ないので、VirtualService を書ける人が、ほかの名前空間のサイドカーに、その利用者の mTLS の身元で余分のヘッダ・要求を送らせられる（優先度は P2。`addenda/F-431-decisions.md` D34）。

直しの向き: 変換の時に断る（その資源を NACK。要求の経路の費用は 0）。足し込みの名前が `:` 始まり・`host`・`content-length`・`transfer-encoding`・`connection`・`upgrade` の物も断る。

## 仕分け

v0.12.0。理由 = P2 の安全性（名前空間をまたぐ。制御プレーンの検証が防がない）

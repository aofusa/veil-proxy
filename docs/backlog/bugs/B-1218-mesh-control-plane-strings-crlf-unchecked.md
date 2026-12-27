# B-1218: メッシュ: 制御プレーンから来た文字列の CR・LF・NUL を調べずに HTTP/1.1 の先頭へ書く

**状態: 完了（2026-12-27。制御プレーンの文字列を変換の時に検査する。ルートの動作と書き換えの失敗はそのルートだけを 500 に閉じて NACK、仮想ホストの段なら全ルート、一致の条件と RouteConfiguration の段は表を断る。プロキシが決めるヘッダへの足し込みはその操作だけを落として警告。試験 `b1218_*`）**。優先度 P2（安全性）。

- 場所・領域: メッシュ

## 事実

ルート・重みつき宛先の `host_rewrite_literal`、ヘッダの足し込みの値（要求・応答）、CORS の `allow_methods`・`allow_headers`・`expose_headers`・`max_age`、リダイレクトの宛先（`location`）、パスの書き換え（要求の行）などを、CR・LF・NUL を調べずに HTTP/1.1 の先頭へ書く。veil の検査は JWT の出力ヘッダと 301（`require_tls`）だけ。istiod 1.31.1 の検証は `rewrite`／`redirect` の authority・uri と足し込みの名前の CR・LF を見ないので、VirtualService を書ける人が、ほかの名前空間のサイドカーに、その利用者の mTLS の身元で余分のヘッダ・要求を送らせられる（優先度は P2。`addenda/F-431-decisions.md` D34）。

直し（2026-12-27）: 制御プレーンの文字列を変換の時に検査する（要求の経路の費用は 0）。ヘッダの値は CR・LF・NUL、ホストは空白・制御文字、パスは空白・制御文字・`#` を断る。`:` 始まりと `Host` の足し込みは断る。`Content-Length`・`Transfer-Encoding`・`Connection`・`Keep-Alive`・`Proxy-Connection`・`TE`・`Trailer`・`Upgrade` の足し込みは、その操作だけを落として警告する。断る単位は、ルートの動作と書き換えの失敗ならそのルートだけを 500 に閉じて NACK、一致の条件の失敗なら表の全体（waypoint ではリスナ）。実物の制御プレーンでは確かめていない。

## 仕分け

v0.12.0。理由 = P2 の安全性（名前空間をまたぐ。制御プレーンの検証が防がない）

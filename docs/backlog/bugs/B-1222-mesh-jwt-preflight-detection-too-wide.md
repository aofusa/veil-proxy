# B-1222: メッシュ: JWT を飛ばす preflight の見分けが広い

**状態: 完了（2026-12-27。JWT を飛ばすのは CORS の preflight だけ。試験 `b1222_*`）**。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

JWT の検証を飛ばす preflight の見分けが `access-control-request-method` を見なかった。直し: `OPTIONS` + `origin` + `access-control-request-method` の時だけ飛ばす。

## 仕分け

v0.12.0。理由 = 安全性（JWT の検査を外れる要求の範囲が、設定の意味より広い）。P3 でも v0.12.0。前から

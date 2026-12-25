# B-1124: Python の束縛が `Content-Type` の無い本文を JSON として読む

**状態: 未着手（2026-12-25 起票）**。優先度 P3（安全性。点検 A1 で見つけた）。

- 場所・領域: ライブラリ（Python）

## 事実

（点検 A1 の R1）Python の束縛は、`Content-Type` の無い本文を JSON として読む（FastAPI に合わせた。`crates/veil-python/python/veil/__init__.py`、B-418）。Rust の `Json<T>` と C は 415。型の無い Blob を送る別サイトの `fetch`・`sendBeacon` は CORS の事前確認が要らないので、CSRF の形が残る（影響は推測）

## 直しの向き

直し案 = 本文が在って `Content-Type` の無い時は 415（型を付けないクライアントには利用者に見える変化）。今の FastAPI の側の扱いは未確認

## 出どころ

点検 A1（2026-12-25。433b29cc のコードの読み。動かして確かめていない）。

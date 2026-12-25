# B-1128: Python の kit のセッションの Cookie に `Secure` が既定で無い

**状態: 未着手（2026-12-25 起票）**。優先度 P3（安全性。点検 A1 で見つけた）。

- 場所・領域: ライブラリ（Python）

## 事実

（点検 A1 の R6）Python の kit のセッションの Cookie は `Secure` が既定で無し（`https_only=False`。`crates/veil-python-kit/src/veil_kit/sessions.py`）。内容は署名だけ。Rust の kit は `Secure`・暗号化が既定

## 直しの向き

直し案 = `https_only` の既定を `True` にする（平文の開発は明示で `False`。`TestClient` が http の時の扱いを確かめる）

## 出どころ

点検 A1（2026-12-25。433b29cc のコードの読み。動かして確かめていない）。

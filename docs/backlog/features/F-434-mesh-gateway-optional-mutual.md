# F-434: メッシュ: Gateway の OPTIONAL_MUTUAL を読む

**状態: 次の版（2026-12-27 起票）**。優先度 P3（機能の追加・**次の版**）。

- 場所・領域: メッシュ

## 内容

Gateway の OPTIONAL_MUTUAL（`CertificateValidationContext.trust_chain_verification`(10) = ACCEPT_UNTRUSTED）を読む。v0.12.0 では `warn` + 厳しい側（信頼できない証明書の相手を通さない）

## 仕分け

次の版。理由 = 新しい対応の追加（今は厳しい側に倒れる = 安全）

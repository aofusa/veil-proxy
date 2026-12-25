# B-1096: SAN の種類を見ず、新旧の SAN の欄を足し合わせる

**状態: 完了（2026-12-24）**。優先度 P3（安全性）。

- 場所・領域: メッシュ

## 事実

メッシュ: SAN の照合が、SAN の種類（DNS・URI・IP・メール）を見ず、古い欄 `match_subject_alt_names` と新しい欄 `match_typed_subject_alt_names` を足し合わせていた（広く通す）。種類を見る・新しい欄が在ればそれだけ、にした

# B-1033: メッシュ（Linkerd）: 読まないフィルタ・照合の残り

**状態: 完了（2026-12-28。v0.12.0・未リリース。2026-12-24 起票）**。優先度 P3（安全性の束・Linkerd。S34 は測る）。

- 場所・領域: メッシュ

## 事実

メッシュ（Linkerd）: `HttpLocalRateLimit`・未知の HTTP のフィルタを読まない・未知のヘッダ／メソッド／パスの条件を落とす・行き先の ID の種類が未知や TLS の設定を作れない時に**平文で送る**（`linkerd/discovery.rs:456-475`・`upstream.rs:494-498`・`780`）（S31〜S33）。**測る**: outbound のポリシーが届かない・翻訳に失敗した間は、元の宛先へ平文でそのまま（`discovery.rs:283-287`・`conn.rs:138-139`）= 窓の長さと、上限つきで待つ形との比べ（S34）。出どころ = 点検 A2（2026-12-24。コードの読み。動かして確かめていない）

## 直し（2026-12-28。F-431 の U5-2・U5-3・U5-5a）

- 読めないメソッド・ヘッダ・クエリの条件とフィルタの在る規則は 500（gRPC は `UNKNOWN`）。条件を落とさず、条件の数を保つ。パスとホスト名の条件が読めない時は、そのポート・宛先の全体を断る。
- 相手の ID の読めない端点は使わない（平文にしない）。知らない番号の欄は、その認可・規則・端点だけを閉じる（入れ物の型は警告）。
- `HttpLocalRateLimit` は、警告（`ignoring unsupported field …: this rate limit is not enforced`）を出して、その設定を使わない。読む実装は [F-440](../features/F-440-mesh-linkerd-http-local-rate-limit-policy.md)（次の版）。
- S34: ポリシーが届かない間の素通しは、B-1151 で閉じた（待つ形は [B-1151](B-1151-mesh-linkerd-outbound-passthrough-without-policy.md)）。窓の長さは測っていない。
- 試験: `src/mesh/linkerd/rules_tests.rs`（`b1033_`）・`wire_tests.rs`（`f431_u5_`）。

# B-788: メッシュのアクセスログとフィルタから見える応答の詳細（`code_details`）が、クライアントが本文を途中で切った 400 を、上流の失敗（`…{connection_failure}`）と区別しない

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P4。

## 見つけた所

B-728 の束の載せ直し（2026-12-22）。`l7::code_details` が `DownstreamConnectionTermination` に当たる値を
分けない。外れ値検出の数え（B-728 で直した）とは別で、見える文字列だけの問題。

## 内容

- `src/mesh/h2.rs:1139` あたり（載せ直しの後の木）の `LocalReply::new(400, out.flag)` は、途中で切れた要求
  （`DownstreamConnectionTermination`）の印を渡す。`src/mesh/l7.rs:570` あたりの `code_details` にこの印の腕が無いので、
  `upstream_reset_before_response_started{connection_failure}` になる。腕を足して `downstream_remote_disconnect` を返す。

## 案

クライアント側の原因（本文の中断・期限）に Envoy の対応する値を返す。`%RESPONSE_CODE_DETAILS%` と
フィルタの `response.code_details` の両方。確認: 単体（原因ごとの表）。

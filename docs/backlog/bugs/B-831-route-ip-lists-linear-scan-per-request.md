# B-831: ルートの `allowed_ips`・`denied_ips`・`trusted_proxies` は、要求ごとの線形走査で、件数の上限が無い

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- ルートの `allowed_ips`・`denied_ips`（`IpFilter::is_allowed_addr`。`Vec<CidrRange>` の線形）と `trusted_proxies`
  （`SecurityConfig::is_trusted_proxy`。文字列を解析してから線形。`src/config/net_policy.rs`）は要求ごとに全件を調べる。
  想定の件数は数件〜数十件だが上限が無く、VDS のルートで大きくできる。件数が数十を超えるなら `BlockedIps` と同じ形に
  載せる価値がある（拒否・許可の 2 本。`to_canonical` の回数も 1 回になる）。
- 見つけた経緯: 2026-12-22、[B-780](B-780-blocked-ips-linear-scan-per-accept.md) の担当の点検。コードの読み。

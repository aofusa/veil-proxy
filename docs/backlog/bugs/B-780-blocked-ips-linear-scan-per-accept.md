# B-780: `security.blocked_ips` の照合が線形走査（受理ごと・UDP の新しいセッションごとに全件をなめる。上限も無い）

**状態: 実装済み（2026-12-22。枝 `perf/v0120-b780-blocked-ips-binary-search`。命令数は未測定）**。優先度 P2。

## 見つけた所

F-391 の R1 の見直し（2026-12-22）。`src/config/runtime_state.rs:51` あたりの `is_ip_blocked`。

## 内容

- 前からある。F-391（VDS で `blocked_ips` を配る）で、脅威の一覧を自動で配る使い方が開くので、件数が大きくなり得る
  （上限は VDS の応答の大きさ 16 MiB だけ = 短い IPv4 なら約 160 万件・約 50 MB を、受理ごとにワーカーの上でなめる）。

## 案

適用時（リロード・VDS の適用。ホットパスでない）に、IPv4・IPv6 を分けて、重なりをまとめた範囲の整列した並びを作り、
受理の経路は二分探索（確保なし・ロックなし。今の `ArcSwap` の読みのまま）。件数が小さいとき（数件）に今より遅くならない
こと（小さい並びは線形のまま、など）を命令数で確かめる。件数の上限（設定の検証と VDS）を決めて文書に書く。
ルートごとの `allowed_ips`・`denied_ips` の照合が同じ形なら、同じ道具を使う。

## 確認

単体（境界・重なり・IPv4 射影の IPv6）・命令数（0 件・数件・10 万件）。

## 直し方（2026-12-22）

- `BlockedIps`（`src/config/net_policy.rs`）: IPv4・IPv6 を分け、両端を含む範囲を始まりの順に並べて重なりと隣り合いを
  まとめた `Box<[_]>`。起動・リロード・VDS の適用（`set_global_blocked_ips`）で作る。
- 照合（`is_ip_blocked`）: `ArcSwap` の読み → 空なら分岐 1 つで抜ける → `to_canonical` 1 回 → `partition_point` → 終わりと
  比べる。件数が少ないときの線形の分岐は足さない（以前は項目ごとに `to_canonical`・族の判定・マスクの組み立てをしていた）。
- IPv4 射影の IPv6 は以前と同じく IPv4 として比べる（IPv6 の範囲〈`::/0` など〉は射影のクライアントに当たらない）。
- 上限: `security.blocked_ips` は 1,000,000 件まで（`validate_config`。起動・リロード・VDS の適用・`veil -t`）。
- ルートの `allowed_ips`・`denied_ips`・`trusted_proxies`、起動ログの件数（設定に書いた項目の数）は変えていない。

## 試験

`config::net_policy::blocked_ips_tests`（境界・まとめ・10 万件・以前の線形の照合との差分）、
`config::validate` の `b780_blocked_ips_entry_limit`、VDS の実行時の値の試験に上限超えの NACK を追加。

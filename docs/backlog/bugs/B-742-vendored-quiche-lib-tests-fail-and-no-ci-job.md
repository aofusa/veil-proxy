# B-742: vendoring の quiche の lib の試験が 75 件落ちたままで、CI のどのジョブも quiche の試験を回していない

**状態: 修正済み（2026-12-22。試験のビルドと試験のコードだけを直し、製品のコードの動きは変えていない。`ci.yml` と
nightly の `quiche-lib` のジョブで関門にした）**

## 事象

- `third_party/quiche` の lib の試験（`cargo test --lib --no-default-features --features aws-lc-sys`。1,230 件。起票時の「1,231」は誤記で、当時の実行の
  記録も 1,155 件通過・75 件失敗）は、veil の木
  （ddceb112 + B-695・B-700・B-708）で 75 件落ちる。B-695 より前の木でも同じ 75 件が落ちる。
  [README.veil.md](../../../third_party/quiche/README.veil.md) の 7 は「aws-lc で動かすと 0-RTT などの 75 件が当てる前から失敗
  する」とだけ書き、なぜ落ちるかは書いていない。
- `.github/workflows/` のどのジョブも quiche の試験を回さない（`third_party/quiche` は workspace から外してあり
  〈`Cargo.toml` の `exclude`〉、ルートの `cargo test` は quiche の試験をビルドしない）。veil が vendoring の quiche に足した
  直し（B-648・B-649・B-650・B-695・B-700・B-708 など）の試験（`src/tests.rs`・`src/h3/mod.rs` の `b6xx_*`・`b7xx_*`）も、
  作業の中で手で回したときにしか走らない。quiche の退行は GitHub では見えない。
- 試験は upstream の `examples/` の証明書（`cert.crt`・`cert.key`・`cert-big.crt`・`rootca.crt`）を読むが、vendoring は
  `examples/` を取り込んでいない（README.veil.md の 7）。手で回すときは upstream のパッケージから写して置いている。

## 原因（75 件の分け方。2026-12-21、aofish の WSL・rustc 1.99.1）

落ちる 75 件を 3 つに分け、分けた理由を試験の木を変えて確かめた（どれも製品のコードは変えていない一時的な木。結果は
`docs/artifacts/` ではなく、この票に書く）。

| 組 | 件数 | 原因 | 確かめ |
|---|---|---|---|
| A. aws-lc の既定の鍵共有 | 62 | aws-lc の既定のグループの先頭がポスト量子のハイブリッド（X25519MLKEM768）で、ClientHello が Initial の 2 つのパケットに分かれる（クライアントの最初のフライトが `[1200, 1200]`、サーバの最初のフライトが `[1200, 1200, 196]`）。upstream の期待値は BoringSSL の既定（古典のグループだけ。ClientHello は 1 つのパケット）の握手の形とバイト数で書いてある | 試験のビルドだけで TLS の文脈のグループを `X25519:P-256:P-384` にすると（`src/tls/mod.rs` の `Context::new` に `#[cfg(all(test, feature = "aws-lc-sys"))]` の `SSL_CTX_set1_groups_list`）、62 件が全部通る（クライアントの最初のフライトは `[1200]`） |
| B. STREAM フレームの詰め合わせ | 9 | veil が意図して変えた所（README.veil.md の 1: 1 つのパケットに複数のストリームの STREAM フレームを詰める）。試験はパケットごとにストリームが 1 つと決めて、送る順をパケットの並びで確かめる | 詰め合わせを upstream と同じ fuzzing のときだけに戻すと 9 件が全部通る（veil の試験 `b700_stop_then_reset_then_ack_returns_the_credit` は代わりに落ちる。詰め合わせのある quiche を前提に書いた試験） |
| C. TLS の実装の握手のバイト数 | 4 | aws-lc の握手は BoringSSL より 8 バイト長い。upstream の試験は BBR2 の窓の期待値を TLS の実装ごとに書いている（`cfg!(feature = "openssl")` なら 12,345、それ以外〈BoringSSL〉は 12,299）が、aws-lc の値（12,307）の枝が無い | A と B の両方を変えた木でも、この 4 件だけが同じ値（12,307 対 12,299）で落ちる |

- A の 62 件: `missing_initial_source_connection_id`・`invalid_initial_source_connection_id`・`missing_retry_source_connection_id`・
  `invalid_retry_source_connection_id`・`limit_handshake_data`・`handshake_anti_deadlock`・`handshake_packet_type_corruption`・
  `coalesce_padding_short`・`validate_peer_sent_ack_range`・`validate_peer_sent_ack_range_for_multi_path`・`handshake_0rtt`・
  `handshake_0rtt_reordered`・`zero_rtt`（各 3 つの輻輳制御）と `h3::tests::h3_handshake_0rtt`（1）の 40 件は握手の形
  （パケットの数・番号・大きさ・0-RTT の届く順）。BBR2 の 2 つの実装（`bbr2`・`bbr2_gcongestion`）で落ちる
  `client_rst_stream_while_bytes_in_flight`（8）・`client_rst_stream_while_bytes_in_flight_with_packet_loss`（4）・
  `send_capacity`（4）・`initial_cwnd`・`resilience_against_migration_attack`・`update_max_datagram_size`（各 2）の 22 件は、
  握手で ACK されたバイトが多い分だけ握手の後の窓が大きい（例: 15,030 対 13,878。差は 1,152 バイトで、パケット 1 つほど）。
- B の 9 件: `stream_round_robin`（3）・`stream_reprioritize`（6）。どちらも quiche のストリームの優先度の順（同じ urgency の
  incremental でないものは ID の順、incremental なものは順に回す）を確かめる試験で、veil の HTTP/3 の応答の順
  （F-360・F-373）がこの順に頼っている。今は GitHub でも手でも確かめていない。
- C の 4 件: `sends_ack_only_pkt_when_full_cwnd_and_ack_elicited`・`..._despite_max_unacknowledging`（`bbr2`・
  `bbr2_gcongestion`）。
- 3 つの組を合わせて 75 件（同じ 75 件が、aofish で全部の試験を 20 回回したどの回でも落ち、それ以外は落ちなかった。B-708 の
  part 0）。

## 直し方（2026-12-22）

起票時の計画から変えたのは証明書の置き方だけ（リポジトリに取り込まず、試験の前に取り出す）。

- A（62 件）: `src/tls/mod.rs` の `Context::new` に `#[cfg(all(test, feature = "aws-lc-sys"))]` で鍵共有のグループを
  `X25519:P-256:P-384` に絞る所を足した。ポスト量子の既定のままの握手は `tls::with_default_groups` で作る文脈で試す。
- B（9 件。`stream_round_robin`・`stream_reprioritize`）: 1 つのパケットの中の STREAM フレームの並びの完全な一致と、後に
  送る物が無いこと（`Err(Done)`）で確かめる形に直した。`#[ignore]` は使っていない。
- C（4 件）: `cfg!(feature = "aws-lc-sys")` の枝（12,307）を足した。
- 足した試験（各 3 つの輻輳制御）: `b742_default_groups_handshake_with_two_initials`（最初のフライトが Initial の 2 つ・
  合意したグループが X25519MLKEM768・データが届く）、`b742_coalesced_stream_frames_follow_priority`（詰めたパケットの中の順が
  urgency・非 incremental の ID の順・incremental の送った順）。
- 証明書: `tools/release/quiche-lib-test.sh` が upstream の `quiche-0.24.9.crate` を取得し、SHA-256
  （`ba053386c3a3b16441cb8a34574f91a9178fd3d813c0639514fcd8e4f274a44b`）を照合してから `examples/` の 4 つだけを
  `third_party/quiche/examples/` へ取り出す（管理外。照合に失敗したら何も取り出さずに失敗）。
- lock: 同じ台本がルートの `Cargo.lock` を `third_party/quiche` へ写し、cargo はその中から呼ぶ。
- CI: `ci.yml` に `quiche-lib` のジョブ（push・PR のたび。パスの絞り込みはしない）、nightly にも同じジョブ、
  `dev-check.yml` に `command=quiche-lib`（`filter`・`repeat` が効く）。

## 確かめ（2026-12-22、GitHub の dev-check）

| 実行 | 内容 | 結果 |
|---|---|---|
| 50967133247 | 直す前（台本と入口だけ足した木） | 1,230 件中 75 件が失敗（A 62・B 9・C 4） |
| 50967584074 | 直した後の全部 | 1,236 件が通り、失敗 0・無視 0 |
| 50967642568 | B の 9 件・C の 4 件を含む試験と足した試験の 21 件を 20 回 | 20 回とも通過 |
| 50967637679 | 変異（`probe/b742-mut`: `peek_flushable` を `back()` にして送る順を逆にする 1 行） | 12 件中 12 件が順の断言で失敗 |

### 時間（GitHub の `ubuntu-latest`。キャッシュ無し）

| | 時間 |
|---|---|
| 試験のビルド（aws-lc-sys の C のビルドを含む） | 約 50〜59 秒 |
| 試験の実行（1,236 件） | 約 15 秒 |
| ジョブの全体（apt・toolchain・入力の用意を含む） | 約 83〜100 秒 |

このジョブは rust-cache を使わない（`ci.yml`・nightly・dev-check とも。リポジトリの Actions のキャッシュが上限の
10 GB に近く、足すと main のほかのジョブのキャッシュが追い出される。無しでも全体 1 分半ほど）。aofish の WSL
（2026-12-21、load average 20 前後）では空の target から 87 秒 + 実行約 10 秒。

2026-12-22: `integ/v0120-p1` の ci 50972079323 と nightly 50972083821 の `unit (vendored quiche)` のジョブが成功（1,236 件）

## upstream への覚え書き（送らない。この票だけ）

- upstream の試験の期待値は BoringSSL の既定のグループ（古典だけ）の握手の形を前提にしている。aws-lc（既定でポスト量子の
  ハイブリッドを先に出す）で回すと 62 件が落ちる。試験の文脈でグループを固定すれば、TLS の実装に依らずに通る。
- BBR2 の窓の期待値は TLS の実装ごとの枝（`openssl`）があるが、aws-lc の枝は無い（BoringSSL より握手が 8 バイト長い）。

## 関連

- [B-708](B-708-h3-stream-stopped-after-response-fin-not-collected.md)（part 0 でこの分け方を確かめた）
- [F-360](../features/F-360-h3-response-priority-rfc9218.md)・[F-373](../features/F-373-h3-order-within-one-urgency-rfc9218.md)
  （B の試験が確かめる quiche の順に頼る）
- `third_party/quiche/README.veil.md` の 1（詰め合わせ）・18（lib の試験と回し方）

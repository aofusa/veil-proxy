# B-742: vendoring の quiche の lib の試験が 75 件落ちたままで、CI のどのジョブも quiche の試験を回していない

**状態: 未着手（2026-12-21 起票。B-708 の 4 周目の後のまとめ役の確認〈part 0〉で、落ちる 75 件を分けて原因を確かめた。
チケットだけ。直すのは別の作業）**

## 事象

- `third_party/quiche` の lib の試験（`cargo test --lib --no-default-features --features aws-lc-sys`。1,231 件）は、veil の木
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

## 試験を関門にするには（計画）

1. **A**: 試験のビルドだけ、TLS の文脈のグループを古典のもの（`X25519:P-256:P-384`）にする（上の確かめと同じ 1 か所。
   `#[cfg(all(test, feature = "aws-lc-sys"))]`。製品のビルドは変わらない）。upstream の期待値はそのまま使える。ポスト量子の
   既定の握手（2 つの Initial）は、試験の文脈ごとに外せる形（試験だけのスレッドローカルの旗など）にして、veil の試験を
   1〜2 件足して確かめる（今は veil の HTTP/3 の E2E が既定のまま握手を通すことだけが確かめ）。
2. **B**: veil が意図して変えた所なので、期待値を詰め合わせのある形に直す。送る順は 1 つのパケットの中のフレームの順として
   残るので、パケットの並びでなく「パケットの中の STREAM フレームのストリームの順」で確かめる形にする（`#[ignore]` で外すと、
   F-360・F-373 が頼る順を確かめる試験が無くなる）。直した所は README.veil.md の 1 に書く。
3. **C**: `cfg!(feature = "aws-lc-sys")` の枝（12,307）を足す（upstream の `openssl` の枝と同じ形）。
4. **証明書**: upstream 0.24.9 のパッケージの `examples/` の 4 つ（`cert.crt`・`cert.key`・`cert-big.crt`・`rootca.crt`）を
   `third_party/quiche/examples/` に取り込み、由来を README.veil.md に書く（`Cargo.toml` の `include` は既に `/examples` を
   含む。upstream のパッケージも同じものを配っている）。`cert.key` は upstream の公開の試験の鍵だが、秘密鍵の検出
   （GitGuardian）に掛かるので、取り込む前に除外の設定を人が入れる。試験の中で作る（rcgen など）案は採らない:
   `cert-big.crt` の大きさが握手のバイト数を決め、`limit_handshake_data` などの期待値が変わる。
5. **lock**: `third_party/quiche` は workspace の外なので、ルートの `Cargo.lock` を写してからビルドする（製品と同じ依存の版で
   試す。B-708 の確かめもこの形）。`third_party/quiche` 用の lock を別に置く案は、`cargo audit` の対象と更新の手間が増えるので
   採らない。cargo はルートの `.cargo/config.toml` の `[env]` が効くよう `third_party/quiche` の中から呼ぶ（ルートから
   `--manifest-path` で呼ぶと `[env]` が効かず、aws-lc-sys のリンクに失敗する）。
6. **CI のジョブ**: `ci.yml` に「quiche（vendoring の lib の試験）」のジョブを足す（Linux・x86_64、`aws-lc-sys` feature。
   `third_party/quiche/**` と `Cargo.lock` が変わった push・PR と nightly）。1〜5 の後は落ちる試験が 0 件になるので、1 件でも
   落ちたら失敗にする。
7. **手順**: [docs/dev/](../../dev/README.md) のビルドと試験の文書と README.veil.md の「追従手順」に、quiche を直したら lib の
   試験を回すこと・落ちる試験を `#[ignore]` で黙らせないこと（外すなら理由を `#[ignore = "..."]` に書き、この票に足す）を書く。

### 時間（2026-12-21、aofish の WSL。ほかの作業で load average 20 前後）

| | 時間 |
|---|---|
| 試験のビルド（空の target から。aws-lc-sys の C のビルドを含む） | 87 秒 |
| 試験の実行（1,231 件） | 約 10 秒 |
| quiche の 1 ファイルを変えた後のビルド | 13 秒 |

GitHub の Linux のランナー（4 vCPU）は aofish より CPU が少ないので、空のキャッシュでビルド 3〜5 分ほど、rust-cache が効けば
1 分ほどと見込む（ジョブを足した最初の実行で測って、この票に書く）。

## upstream への覚え書き（送らない。この票だけ）

- upstream の試験の期待値は BoringSSL の既定のグループ（古典だけ）の握手の形を前提にしている。aws-lc（既定でポスト量子の
  ハイブリッドを先に出す）で回すと 62 件が落ちる。試験の文脈でグループを固定すれば、TLS の実装に依らずに通る。
- BBR2 の窓の期待値は TLS の実装ごとの枝（`openssl`）があるが、aws-lc の枝は無い（BoringSSL より握手が 8 バイト長い）。

## 関連

- [B-708](B-708-h3-stream-stopped-after-response-fin-not-collected.md)（part 0 でこの分け方を確かめた）
- [F-360](../features/F-360-h3-response-priority-rfc9218.md)・[F-373](../features/F-373-h3-order-within-one-urgency-rfc9218.md)
  （B の試験が確かめる quiche の順に頼る）
- `third_party/quiche/README.veil.md` の 1（詰め合わせ）・7（試験の 75 件）

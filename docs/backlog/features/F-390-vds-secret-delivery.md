# F-390: VDS で証明書と秘密鍵を配る（SDS 相当。内部 PKI 向け）

**状態: 着手（S1 = 秘密の置き場を実装。S2〜S6 は未着手。起票 2026-12-22。[F-211](F-211-vds-vs-xds-gap-analysis.md) の 7。優先度 P2）**

## 背景

- veil の証明書はファイル（SIGHUP・`auto_reload`）か ACME だけ。ACME を使わない内部 PKI では、証明書を各ノードのファイルへ
  配る別の仕組みが要る。
- 上流の mTLS の設定（`upstream_tls::intern`）はファイルの中身を鍵にして終わりまで持つので、短命の証明書を差し替え続ける
  使い方に合わない（B-765。S5 で直す）。

## やること

1. `StreamSecrets`（名前で購読。`proto/veil/vds/v1/vds.proto` に足すだけ）と `[vds] secrets`。https と mTLS を必須にする。
2. `[tls] vds_secret`: HTTP/1.1・2・3 と L4 の TLS 終端の証明書を、再起動・ファイル無しで差し替える。
3. `[upstreams.<name>] tls_client_vds_secret`・`tls_ca_vds_secret`。
4. 起動は参照する秘密が届くまで待つ。証明書がどこにも無ければ起動を失敗にする。
5. 制御プレーンへ出すクライアント証明書を、接続のたびに読み直す。
6. `/__admin/vds`・メトリクス・参照の制御プレーン・利用者の文書（英日）。

## 受け入れ条件

- 配信した証明書が HTTP/1.1・2・3 の新しいハンドシェイクで使われ、張ってある接続は続く。SIGHUP でファイルの証明書へ戻らない。
- 組の合わない鍵・壊れた PEM・期限切れは NACK になり、前の証明書のまま。1 つの誤りで一部だけが替わらない。
- mTLS でない接続では `secrets = true` の設定が起動しない。
- 鍵がファイル・ログ・NACK・管理 API・メトリクスに出ない（E2E で全出力を探す）。
- 秘密の届いていない上流へ、クライアント証明書なしで接続しない。
- `vds_secret` を使わない構成で、TLS の新規接続と要求の命令数が変わらない（交互 A/B）。
- Linux（Landlock + seccomp strict）・FreeBSD・OpenBSD で差し替えが通る。

## 決めたこと（2026-12-22）

- 秘密を受ける接続は https + mTLS を必須にする（逃げ道のキーは作らない）。共有のトークンでは、鍵の宛先のノードを
  確かめられない。
- 秘密は別の RPC `StreamSecrets` で運ぶ（スナップショットに入れると、鍵が TOML のオーバーレイに残る）。REST では配らない。
- 届いた秘密がファイルの証明書に勝つ。ACME とは排他（設定の誤り）。
- 期限までに証明書が届かず、ファイルも無ければ、起動を失敗にする。
- 期限切れの証明書は拒否する。`notBefore` が未来なら警告して受ける（時計のずれで新しい証明書を断らない）。
- 秘密を使う上流は TLS の再開を切る（前の証明書で確かめた相手・身元のまま続けない）。
- 後に回す: SNI ごとの複数の証明書・`[tls] client_ca` の配信・CRL と OCSP・Delta の配信・秘密の TTL・メッシュの置き場との統合。

## 作業の単位

| 単位 | 前提 | やること・触るファイル | 試験 | OS・計測 | 状態 |
|---|---|---|---|---|---|
| **S1** 秘密の置き場 | – | 新 `src/vds_secrets.rs`、`system.rs`（`cfg`）、`lib.rs` | 単体: 組の不一致・壊れた PEM・期限切れ・全部か無か・`Debug` と誤りに鍵が出ない。変異: `keys_match` を外す、`Debug` を derive | Linux | 実装（下の節） |
| **S2** 転送と認証 | S1 | `vds.proto`・`vds_grpc.rs`・`vds.rs`（検証・`ClientIdentity`・待ちの条件） | 単体: mTLS 無しは起動しない、`UNIMPLEMENTED` でもスナップショットは続く。変異: https の検査を外す | Linux。Landlock の下で証明書の読み直し | 未着手 |
| **S3** サーバ証明書 | S2 | `config/tls_server.rs`・`tls_reload.rs`・`entry.rs`・`listeners.rs`・`cli.rs`・`loaded.rs`・`l4/proxy.rs` | E2E: 配信→差し替え→NACK、SIGHUP で戻らない、期限切れで終了コード 1。変異: リゾルバの順を逆に | Linux（kTLS 有・無）、FreeBSD・OpenBSD の VM。TLS の新規接続の A/B（`vds_secret` 無しで命令数が変わらない） | 未着手 |
| **S4** HTTP/3 | S3 | `tls_reload.rs`・`http3_server/{mod,upstream}.rs`・`listener_workers.rs`・`entry.rs` | 単体: 登録の前の配信が届く・失敗したワーカーでもゼロ化される。E2E: 待ちの間の秘密で HTTP/3 が始まる。変異: 世代をワーカーが読む形へ戻す | Linux・macOS（BoringSSL の側） | 未着手 |
| **S5** 上流 | S2 | `upstream_tls.rs`・`trust_store.rs`・`config/{validate,loaded}.rs`・接続の経路 | E2E: 上流の mTLS の差し替え、空のスロットで証明書なしの接続をしない。単体: 100 回差し替えて設定が 1 つ。変異: 空の検査を外す | Linux | 未着手 |
| **S6** 参照の制御プレーン・観測・文書 | S3〜S5 | `tools/vds/server`（`--client-ca`・`--secrets-dir`・ノードごとの許し）、`metrics.rs`、`vds::status_json`、`docs/guide/{vds,tls,security,admin-api,observability}.md`（英日）、`vds-schema.json`、`examples/config.toml` | `f211_vds_secrets_*`（鍵がログ・管理 API に無いことを含む） | Linux | 未着手 |

FreeBSD の capability mode で VDS の接続が切れたら張り直せない問題（元の設計の S7）は、秘密と関係なく今もあるので、別の票
（B-764）で先に直す。

## S1: 秘密の置き場（`src/vds_secrets.rs`）

どこからも配線していない（製品の動きは変わらない。設定のキー・proto も足していない）。

- `VdsSecret`（受けた 1 件。PEM）→ 組み立てと検査 → `SecretStore::apply` が**全部通ってから**名前ごとの `SecretSlot` へ入れる。
  TLS の設定は `SecretSlot` を `Arc` で持ち、ハンドシェイクで `load()` を呼ぶ（`ArcSwapOption` の読み取りと `Arc` の複製が 1 回ずつ。
  錠・確保なし）。
- 参照する名前は `set_requested` で置き換える。`waiting()` が、まだ届いていない名前（空なら全部そろった）。頼んでいない名前は、
  中身を見ずに捨てて警告する。
- 状態は `status()`（`waiting`・`active`、葉の証明書の SHA-256・`notAfter`・更新の時刻）。鍵も PEM も持たない。
- 誤りの文は `secret "<名前>": <種類>`。PEM の誤りは `tls_reload::pem_error_text` を通し、rustls の誤りの文は使わず決まった文にする。

実装で決めたこと:

- **期限を見るのは葉の証明書だけ。** 中間の証明書は形だけ、CA は信頼の根にできるかだけを見る。期限の切れた相互署名の中間を
  わざと付ける運用と、入れ替えの途中に古い CA の残る束があり、rustls の検証も信頼の根の期限を見ない。
- 証明書と鍵は組でなければ拒否する。CA は、単独でも組と一緒でもよい。CA の束に 1 つでも使えない証明書があれば拒否する。
- 組の一致を確かめられない鍵（公開鍵を返さない種類）も拒否する（rustls の `CertifiedKey::from_der` は通す）。
- 同じ名前が 2 つある応答・使えない名前のある応答は、全体を拒否する（使えない名前は文に入れない）。
- 参照が外れた名前のスロットは、前の設定がまだ持っていれば値を残し、誰も持たなくなったら次の `set_requested` で捨てる
  （前の設定で処理中の接続を失敗させない。同じ名前は、誰かが持っている間は同じスロットなので、差し替えが全員に届く）。

鍵のゼロ化の範囲（rustls 0.23.46・rustls-pki-types 1.14.1・aws-lc-rs 1.18.1・aws-lc-sys 0.45.0 のソースで確かめた）:

| 場所 | 結果 |
|---|---|
| 受けた PEM（`VdsSecret` の鍵） | ゼロになる（`WipeOnDrop`。誤りで抜けるとき・使わずに捨てるときも） |
| PEM から作った DER | ゼロになる（rustls のプロバイダの `load_private_key` が `Zeroizing` で包む） |
| `CertifiedKey` の中の鍵（AWS-LC） | `OPENSSL_free` が解放の前に消す（独自のアロケータの関数を差し込まない限り） |
| `CertifiedKey` の中の鍵（ring。OpenBSD・NetBSD） | 未確認 |
| PEM の解析器の中の base64 のバッファ | **ゼロにならない**（`rustls-pki-types` の `SliceIter::b64_buf`。鍵の base64 の写しが、解放したヒープに残り得る） |
| base64 の誤りで捨てた、途中まで復号した DER | **ゼロにならない**（同じ解析器の中） |

## S1 の確かめ

| 確かめ（GitHub の dev-check） | 番号 | 結果 |
|---|---|---|
| 単体の全部（`full`） | 50981770834 | 1832 件成功・1 件 ignored |
| 足した試験 12 件 × 20 回（`full` / `full,epoll`） | 50980594707 / 50980599953 | 成功 |
| clippy `full` / `full,epoll` / feature なし | 50979725513 / 50981013694 / 50981017822 | 成功（`full` は、試験の断言の順を変える前のコミットで回した） |
| clippy `vds,wasm`（`--no-default-features`。`http3` 無し） | 50982215375 | 成功 |
| ビルド `vds` だけ（`--no-default-features`） | 50981021866 | 成功（SHA-256・X.509 は既にある依存で足りる） |
| clippy `vds` だけ（`--no-default-features`） | 50979731328 | **失敗**。`src/proxy/h2.rs` の `unreachable call` 4 件。この変更の前の 4ab507d7 でも同じ 4 件で落ちる（50981776427） |
| 変異: `keys_match` を外す | 50980062591 | 赤（`a_key_of_another_certificate_is_rejected`・`one_bad_secret_leaves_every_slot_unchanged`） |
| 変異: `Debug` を derive にする | 50980589546 | 赤（`debug_and_status_show_no_secret_bytes` の、PEM のバイトを探す断言） |
| 変異: 1 件ずつ入れる | 50980073767 | 赤（`one_bad_secret_leaves_every_slot_unchanged`。1 件目だけ新しい） |
| 変異: `Drop` でゼロにしない | 50981785087 | 赤（`dropping_wipes_the_buffer`） |

確かめていないこと: 実機のヒープの中身、ring（OpenBSD・NetBSD）の中のゼロ化、ECDSA P-256 以外の鍵、Linux 以外の OS のビルド、性能
（要求・ハンドシェイクの経路に足したものは無い）。

S2 で決めること: 置き場は秘密の使い道（証明書の組か CA か）を知らないので、証明書として参照した名前に CA だけの秘密が届いても
受け入れる。参照する名前に使い道を付け、合わない秘密を拒否する。

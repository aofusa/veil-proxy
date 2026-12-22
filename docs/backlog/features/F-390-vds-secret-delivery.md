# F-390: VDS で証明書と秘密鍵を配る（SDS 相当。内部 PKI 向け）

**状態: 進行中（S1 = 秘密の置き場を実装。S2〜S6 は未着手。起票 2026-12-22。[F-211](F-211-vds-vs-xds-gap-analysis.md) の 7。優先度 P2）**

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
- 秘密の置き場は、名前ごとに使い道（証明書と鍵の組か、CA の束か）を持つ。届いた秘密の種類が合わなければ、その更新を NACK
  して前の秘密を残す（S2 で `set_requested` に足す）。
- 配られなくなった秘密は、ファイルの証明書に戻る（ファイルに無ければ、前の秘密を持ち続ける。S2）。
- 秘密の名前は `[A-Za-z0-9._-]` の 1〜128 バイトで、先頭が `.` でない（S6 の `--secrets-dir` がファイル名に使う。後から締めると
  互換を壊す）。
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
- 後の単位（S3・S5）では、TLS の設定が `SecretSlot` を `Arc` で持ち、ハンドシェイクで `certified_key()`・`current()` を呼ぶ。錠も
  確保も無く、共有の `ActiveSecret` の参照数にも書かない（`load_full()` は管理 API・試験用）。配線したときの、ハンドシェイクごとの
  共有の書き込みは、今の経路（`ServerConfig` と `CertifiedKey` の `Arc` の複製と破棄で 4 回）と同じ数にとどまる見込み。ワーカーごとの
  写し（HTTP/3 の世代の確かめの形）で 0 にできるかは、S3 で計測して決める。
- 参照する名前は `set_requested` で置き換える。`waiting()` が、まだ届いていない名前（空なら全部そろった）。頼んでいない名前は、
  中身を見ずに捨て、1 応答につき 1 行（件数と、先頭の 3 件の名前）で警告する。
- 状態は `status()`（`waiting`・`active`、葉の証明書の SHA-256・`notAfter`・更新の時刻）。鍵も PEM も持たない。
- 誤りの文は `secret "<名前>": <種類>`。PEM の誤りは `tls_reload::pem_error_text` を通し、rustls の誤りの文は使わず決まった文にする。
  名前は 64 バイトまでに切って 1 行で出し、使えない名前は出さない。

実装で決めたこと:

- **期限を見るのは葉の証明書だけ。** 中間の証明書は形だけ、CA は信頼の根にできるかだけを見る。期限の切れた相互署名の中間を
  わざと付ける運用と、入れ替えの途中に古い CA の残る束があり、rustls の検証も信頼の根の期限を見ない。
- **今の値と中身が同じ再送は、期限を見ず、差し替えもしない**（更新の時刻も進めない）。中身は、証明書の鎖と CA の束の DER の
  SHA-256 で比べる。制御プレーンは毎回全部の秘密を送るので、配布済みの 1 件の期限が切れただけで、ほかの秘密の更新まで止めない。
  鍵と証明書の組の照合は、同じ中身でも毎回する。新しい中身の期限切れは断る。
- **参照が外れた名前の秘密は、最後の持ち主が離れた時点で鍵ごと捨てる。** 表は `Weak` で持ち、頼んでいる間だけ留める。前の設定が
  まだ持っている間は値が残る（処理中の接続を失敗させない）。同じ名前は、誰かが持っている間は同じスロットなので、差し替えが
  全員に届く。
- **証明書の欄・CA の欄に証明書でない節（鍵など）が混ざっていれば、復号したものをゼロにして断る。** 受けた 3 つの欄は、どれも
  破棄でゼロにする。
- 証明書と鍵は組でなければ拒否する。CA は、単独でも組と一緒でもよい。CA の束に 1 つでも使えない証明書があれば拒否する。
- 組の一致を確かめられない鍵（公開鍵を返さない種類）も拒否する（rustls の `CertifiedKey::from_der` は通す）。
- 同じ名前が 2 つある応答・使えない名前のある応答は、全体を拒否する。
- 期限切れの 1 件で配布を止めない（D19）のは、その名前の値を**すでに持っている**プロセスだけ。再起動の直後・新しいノード・名前を外して足し直したときは置き場が空なので、期限切れが 1 件あると応答の全体が NACK になり、ほかの秘密も入らない（S2・S4 で、起動のときの扱いを決める）。

鍵のゼロ化の範囲（rustls 0.23.46・rustls-pki-types 1.14.1・aws-lc-rs 1.18.1・aws-lc-sys 0.45.0 のソースで確かめた）:

| 場所 | 結果 |
|---|---|
| 受けた PEM（`VdsSecret` の 3 つの欄） | ゼロになる（`WipeOnDrop`。誤りで抜けるとき・使わずに捨てるときも） |
| 鍵の PEM から作った DER | ゼロになる（rustls のプロバイダの `load_private_key` が `Zeroizing` で包む） |
| `CertifiedKey` の中の鍵（AWS-LC） | `OPENSSL_free` が解放の前に消す（独自のアロケータの関数を差し込まない限り） |
| `CertifiedKey` の中の鍵（ring 0.17。OpenBSD・NetBSD） | **ゼロにならない**（署名鍵に、解放のときに消す実装が無い） |
| PEM の解析器の中の base64 のバッファ | **ゼロにならない**（`rustls-pki-types` の `SliceIter::b64_buf`。鍵の base64 の写しが、解放したヒープに残り得る。自前の解析器は作らない） |
| base64 の誤りで捨てた、途中まで復号した DER | **ゼロにならない**（同じ解析器の中） |

そのほかの限界:

- gRPC・HTTP/2・TLS の受信バッファの中の写しは消せない。`Vec` の長さより後ろの余りの容量は、ゼロにしない。
- 秘密の大きさの上限は `apply` が見ない。S2 の転送の側で、解析の前に断る。
- PEM の解析器の知らない節（`TRUSTED CERTIFICATE`・`ENCRYPTED PRIVATE KEY` など）は黙って飛ばされ、「使えない節があれば断る」は効かない。
- 設定を終わりまで持ち続ける所（今の `upstream_tls::intern`）がスロットを持つと、参照が外れても鍵は消えない。S5 で扱う。
- S6 で、利用者向けガイドの「秘密の扱い」にこれらを 1 文で書く。

関連: `x509_san::der_time` が、月日の範囲・末尾の `Z`・時差を見ない（B-787。証明書の期限もこれで読む）。

## 次の単位への注意

- S2: 今の `apply` は「応答に無い名前は、前のものを使い続ける」。決めたこと（配られなくなったらファイルへ戻る）のために、取り下げの
  口を足す。
- S2: `Secret` を `#[derive(Clone, PartialEq, prost::Message)]`（`vds_grpc.rs` の流儀）で書くと、derive が `Debug` も作って鍵のバイトが
  `{:?}` に出る。`Drop` のゼロ化も無い。その型の `Debug` と誤りの経路の試験を足す。
- S2: `set_requested` は、設定の入れ替えが成功した後にだけ、`[tls]` と全部の上流の名前の和で呼ぶ（先に呼んで入れ替えが失敗すると、
  使用中の名前への更新を「頼んでいない」と捨てる）。使い道を一緒に渡す。
- S2: `apply` は 1 本のスレッドから呼ぶ（並べると、遅い古い応答が新しい値を上書きする）。
- S4: `apply` は PEM を消費して消す。HTTP/3 用の PEM の保持と、quiche での試し入れは「組み立て」の段に足す。
- 期限切れの 1 件で配布を止めない（D19）のは、その名前の値を**すでに持っている**プロセスだけ。再起動の直後・新しいノード・名前を外して足し直したときは置き場が空なので、期限切れが 1 件あると応答の全体が NACK になり、ほかの秘密も入らない（S2・S4 で、起動のときの扱いを決める）。

## S1 の確かめ

載せ直した枝（`feat/v0120-f390-s1-p4`。基点 = 統合の枝 p4 の 66ac0cea）で回した。＊は、`src/lib.rs` のコメント 1 つを直す前の
コミット 6e09089f（ほかのコードは同じ）、無印は af0cf287。

| 確かめ（GitHub の dev-check） | 番号 | 結果 |
|---|---|---|
| 足した試験 17 件 × 20 回（`full` / `full,epoll`） | 51019383945 / 51020033868 | 成功 |
| 単体の全部（`full`）＊ | 51015381734 | 1920 件成功・1 件 ignored |
| 自己完結型 E2E（VDS・設定のリロード。32 件。`full`）＊ | 51017530229 | 成功 |
| clippy `full` / `full,epoll`＊ / `full,mesh-istio,mesh-linkerd`＊ | 51020044012 / 51016399087 / 51016407303 | 成功 |
| clippy feature なし＊ / `vds,wasm`＊（`--no-default-features`） | 51016959598 / 51016966502 | 成功 |
| clippy `vds` だけ＊（`--no-default-features`） | 51015387077 | **失敗**。`src/proxy/h2.rs` の `unreachable call` 4 件だけ（`wasm` の無い組で前から出る。B-752） |
| doc（`full,api`） | 51019025219 | 成功（直す前は `vds_secrets` のリンク 6 件で失敗: 51017537134） |

変異（1 本の枝に、当たる試験の別々な変異を束ねた。どれも赤）:

| 変異 | 番号 | 落ちた試験 |
|---|---|---|
| 参照の外れたスロットを、次の `set_requested` まで表が持つ | 51019033780 | `a_slot_lives_while_someone_holds_it` |
| 握手の読み口が `load_full` を使う | 51019033780 | `reading_for_a_handshake_does_not_count_a_reference` |
| 先頭の `.` を許す | 51019033780 | `names_are_checked` |
| 同じ中身の再送でも期限を見る | 51018095743 | `resending_the_same_content_changes_nothing_even_after_expiry` |
| 証明書の欄の鍵を黙って飛ばす | 51018095743 | `a_private_key_in_a_certificate_field_is_refused` |
| 警告に全部の名前を並べる | 51018095743 | `names_are_shortened_in_messages` |
| 混ざった鍵の DER を消さない | 51018738097 | `a_refused_section_is_wiped` |
| `keys_match` を外す | 51018738097 | `a_key_of_another_certificate_is_rejected`・`one_bad_secret_…`・`resending_…` |
| `Drop` でゼロにしない | 51018748188 | `dropping_wipes_the_buffer` |
| 1 件ずつ入れる | 51018748188 | `one_bad_secret_leaves_every_slot_unchanged` |
| `Debug` を derive にする | 51018748188 | `debug_and_status_show_no_secret_bytes` |

確かめていないこと:

- 最後の持ち主が離れた後の、鍵の領域がゼロになることそのもの（解放した後のメモリは、未定義の読み方なしには見られない）。試験は
  スロットと署名鍵の `Weak` が切れる（= 鍵の解放の処理が走る）ことまでを見る。AWS-LC が解放の前に消すことは、ソースで確かめた。
- ECDSA P-256 以外の鍵（RSA・Ed25519・PKCS#1・SEC1）、Linux 以外の OS のビルド、`mesh` だけの組、性能（要求・ハンドシェイクの
  経路に、まだ何も足していない）。

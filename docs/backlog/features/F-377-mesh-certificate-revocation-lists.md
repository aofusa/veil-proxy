# F-377: メッシュの mTLS で証明書の失効リスト（CRL）を検査する

**状態: 実装済み（2026-12-20、fix/v0120-mesh-crl。[B-704](../bugs/B-704-istio-rootca-empty-crl-rejected.md)・
[B-705](../bugs/B-705-mesh-tls-resumption-skips-new-trust.md) と一緒。結合した検証の既定の側の失効リストは未対応〈下の「残り」〉）**

## 背景

- [B-323](../bugs/B-323-mesh-tls-policy-gaps.md)（v0.11.0）は、失効リストを黙って捨てないよう、検証コンテキストの `crl` を
  検査せずに拒否（NACK）した。istio-agent は `ROOTCA` に空の失効リストのファイルを既定で付けるので、Istio の既定の構成で
  サイドカーの mTLS が全部失敗した（B-704）。空は受け、中身のあるものは Envoy と同じ意味で検査する。
- Envoy の `CertificateValidationContext` の `crl`（tag 7、`DataSource`）と `only_verify_leaf_cert_crl`（tag 14、bool）を読む
  （`src/mesh/xds/proto.rs`）。

## 意味（Envoy に合わせる）

| 項目 | veil |
|---|---|
| 与え方 | インラインのバイト・インラインの文字列・ファイル名（PEM の `X509 CRL`。いくつでも）。ファイルは適用の時に制御のスレッド（SDS・ADS・xDS のスレッド）で読み、ハンドシェイクでは読まない（`translate::revocation_lists`） |
| 環境変数 | 拒否（NACK） |
| 読めないファイル | 拒否。文はパスを名指し、中身を載せない（NACK は制御プレーンへ返る。B-657 と同じ）。普通のファイルでない（FIFO・装置で制御のスレッドを止めない。`O_NONBLOCK` で開く）・32 MiB を超えるものも拒否 |
| 空・空白だけ | 失効リストなし（`crl` が無いのと同じ。B-704） |
| 壊れた中身 | 拒否: PEM の誤り・`X509 CRL` の無い中身・webpki が解析できない DER（版 1・差分〈delta〉・間接・理由で分けた失効リストを含む。BoringSSL は版 1 を受ける） |
| 検査の範囲（既定） | 信頼アンカーそのものを除く連鎖の全部。発行者の失効リストが無い証明書は失敗（Envoy・BoringSSL の `X509_V_FLAG_CRL_CHECK_ALL`。rustls の `UnknownStatusPolicy::Deny` と深さ `Chain`） |
| `only_verify_leaf_cert_crl` | 葉だけ（葉の発行者の失効リストは要る。rustls の `only_check_end_entity_revocation`） |
| 期限 | 次の更新の時刻（`nextUpdate`）を過ぎた失効リストは失敗（BoringSSL と同じ。rustls の `enforce_revocation_expiration`） |
| 同じ発行者の失効リストが複数 | 配布点で分けていない失効リストを先に、その中で発行の時刻（`thisUpdate`）の最も新しいものを使う。Envoy と選び方の違う組がある（下の「複数の失効リスト」「Envoy との違い」） |
| 方向 | 受け側（クライアント証明書。`roots.client_verifier`）と送り側（上流のサーバ証明書。`roots.crl_server_verifier`）の両方 |
| 更新 | 信頼アンカーと失効リストを全部作ってから 1 回で差し替える（`identity::set_roots`）。新しいハンドシェイクから効き、張ってある接続は続く。断った更新は前の信頼アンカーと失効リストを両方残す |
| セッションの再開 | 中身の変わる適用の後は前のセッションで再開しない（B-705） |
| ファイルの見張り | 下の「ファイルの見張り」 |

## 置き場所

- (a) SDS の秘密（Istio の `ROOTCA`、ゲートウェイの `-cacert`。SDS と ADS で届くもの）: 全部（`envoy::sds::apply`）。
- (b) xDS の TLS コンテキストのインラインの検証コンテキスト（自前の `trusted_ca`）: 対応。信頼アンカーの名前に失効リストの印を
  入れる（`inline:<信頼アンカーの SHA-256>:crl:<失効リストの印>`。同じ信頼アンカーで失効リストの違うコンテキストを別にする）。
  `trusted_ca` の無い失効リストは拒否。どの設定も使わなくなった名前は消す（下の「インラインの信頼アンカーの後片付け」）。
- (c) 結合した検証（`CombinedValidationContext`。Istio の ISTIO_MUTUAL）の `default_validation_context`: 中身のある失効リストと
  `only_verify_leaf_cert_crl: true` は拒否する（文に「SDS の検証コンテキストの秘密へ置く」と書く）。空の失効リストは受ける。
  Envoy は既定の側と SDS の秘密を合わせる（既定の側の失効リストも効く）ので、ここは Envoy との差（下の「残り」）。Istio はこの側に
  `crl` を置かない。

## 複数の失効リスト

- rustls-webpki（0.103.16）は、検査する証明書ごとに、並びの最初の「効く」失効リストだけを使う（`crl/mod.rs` の
  `RevocationOptions::check` の `find`）。「効く」は、発行者の名前が合い、issuingDistributionPoint（IDP）があればその範囲に証明書が
  入るもの（`crl/types.rs` の `authoritative` と `authoritative_for`）。webpki は IDP の配布点（distributionPoint）で分けた失効リストを、
  CRL 配布点（CRLDP）の拡張の無い証明書にも効くとみなし（`authoritative_for` の `None => return true`）、authority key id を見ない
  （`remember_extension` で読み捨てる）。BoringSSL（Envoy）は候補ごとに点数を付ける: 範囲（IDP と証明書の CRLDP。`crl_crldp_check`。
  CRLDP の無い証明書には配布点で分けた失効リストは範囲の外）・発行者の鍵（`crl_akid_check`）・時刻を見て、同じ点ならその中で
  `lastUpdate`（`thisUpdate`）の最も新しいものを選ぶ（`crypto/x509/x509_vfy.c` の `get_crl_sk` と `get_crl_score`）。
- ファイルの順のまま渡すと、同じ発行者の古い失効リストが前にあるとき、新しい失効リストの失効が効かなかった（1 回目の見直し）。
  `thisUpdate` の新しい順だけで並べると、配布点で分けた新しい失効リストが、発行者の全部の証明書の古い失効リストより前に来て、
  CRL 配布点の無い証明書（istiod が出す証明書は持たない）にも webpki の最初の一致になり、古い方だけが失効させた相手を通した
  （2 回目の見直しの後の木。開く側の誤り。Envoy はこの組では分けた方を範囲の外として、古い方で断る）。
- veil: `RevocationLists::from_pem` が「配布点で分けた失効リストか（偽が先）、`thisUpdate` の新しい順」で並べ替える（安定な
  並べ替え。同じなら元の順）。どれも捨てない。結果:
  - 分けていない（IDP が無い・IDP に配布点の名前が無い）失効リストを持つ発行者: その発行者のどの証明書にも、最も新しい分けて
    いない失効リストを使う。同じ発行者の分けた失効リストは使わない。適用の時に、両方の種類を持つ発行者ごとに 1 行警告する
    （発行者の名前と、分けていない数・分けた数を名指し、「the partitioned lists of this issuer are not used」。同じ中身では
    1 回だけ。制御のスレッド）。
  - 分けた失効リストだけの発行者: CRL 配布点を持つ証明書には、配布点の合う中で最も新しいもの（合うものが無ければ失効の状態が
    分からず断る。Envoy と同じ）。CRL 配布点の無い証明書には、最も新しい分けた失効リスト（下の「Envoy との違い」）。
  - 発行者ごとに分けずに全体を並べても、証明書ごとの最初の一致は上のとおり（webpki が発行者の名前と範囲で選ぶ）なので、並べるのに
    発行者は読まない（警告だけが発行者の名前〈DER〉で数える）。
- DER は木の中の読み手で読み、依存を足さない。`thisUpdate` は `x509_san::parse_crl_this_update`（`tbs_fields` で `TBSCertList` の
  項目を分け、版の有無を見て 3 つ目〈署名の方式・発行者の次〉の UTCTime / GeneralizedTime を UNIX 秒にする）。分けたかは
  `x509_san::parse_crl_partitioned`（`thisUpdate` の後ろの `[0]`〈crlExtensions〉の拡張を 1 つずつ見て、2.5.29.28 の
  `IssuingDistributionPoint` の最初の要素が `[0]`〈distributionPoint〉なら真）。どちらも長さを確かめる読み手（`der_next`）だけを
  通り、壊れた DER で panic しない（正しい DER をどこで切っても panic しないことを試験が確かめる）。`thisUpdate` を読めない・拡張を
  読めない DER は後ろへ置く（その DER は検証器の組み立てが拒否する）。中身の印（`id`）は並べ替えた後の並びで取るので、ファイルの
  順だけが違う失効リストは同じ印になる。
- 古い失効リストが期限切れで新しいものが有効なら、新しいものが前に来て通る（BoringSSL と同じ）。
- 利用者への勧め（ガイドにも書く）: 発行者ごとに、分けていない失効リストを 1 つ置く。配布点で分けた失効リストは、その発行者の全部の
  証明書が CRL 配布点を持つときだけ使い、その発行者には分けた失効リストだけを置く。
- 証明書ごとに BoringSSL と同じに選ぶこと（RFC 5280 の 6.3.3 の範囲・使えるものの中で最も新しいもの）は
  [F-379](F-379-mesh-crl-per-certificate-selection.md)、名前が同じで鍵の違う発行者は [B-711](../bugs/B-711-mesh-crl-same-name-issuers-refused.md)。

## インラインの信頼アンカーの後片付け（xDS の TLS コンテキスト）

- (b) の名前は失効リストの中身の印を持つので、失効リストを出し直すたびに新しい名前が増え、前の名前の信頼アンカーと解析した失効
  リスト（失効リストの大きさに比例する常駐。上の「費用」）が残り続けた。
- veil: インラインの名前を入れる（`identity::set_inline_roots`）と、その名前の貸し出し（`Arc<InlineRootsLease>`）を返し、名前を使う
  検証器（受け側の `MeshClientVerifier`・送り側の `MeshServerVerifier`）が持つ。検証器は rustls の設定の中にあるので、変換した
  設定・途中のハンドシェイク・プールの接続・送り側の世代ごとの写し（B-705）が持つ間は貸し出しが生きる。LDS・CDS の適用の後
  （`xds::ads::handle`）に `identity::prune_inline_roots` が、`set_inline_roots` が入れた名前のうち、生きた貸し出しの無いものだけを
  消す（使っているかどうかを設定から数えず、設定の寿命そのものを境にする）。置き換えた設定をまだ持つ接続があれば、次の LDS・CDS の適用で消える。
- 消しても信頼の世代は進めない（使う設定が無い名前なので、検証の結果は変わらない）。名前に失効リストの印があるので、失効リストの
  違うコンテキストが信頼アンカーを分け合うことはない。消す名前と貸し出す名前は、`set_inline_roots` が入れた名前（`INLINE_LEASES` に
  ある名前）だけで、名前の接頭辞では決めない: SDS の秘密・Linkerd の名前は、`inline:` で始まっても（独自の制御プレーン）消さない
  （2 回目の見直しの後の木は接頭辞で決め、`inline:` で始まる SDS の秘密を、参照の無い間の後片付けで消した）。
- 錠（`INLINE_LEASES`、`Mutex`）は制御のスレッドの変換と後片付けだけが取る。ハンドシェイクは貸し出しを持つだけで触らない。

## ファイルの見張り（SDS の秘密）

- istio-agent は失効リストのファイル（ConfigMap `istio-ca-crl`）が変わっても `ROOTCA` を送り直さない（`security/pkg/nodeagent/sds/sdsservice.go`
  の `toEnvoySecret` は `isCrlFileProvided`〈`os.Stat`〉でファイル名を入れるだけで、`security/pkg/nodeagent/cache/secretcache.go` に
  失効リストの見張りは無い）。Envoy は SDS の秘密の中のファイル（`trusted_ca`・`crl`）のディレクトリを見張り、変わったら読み直す
  （`source/common/secret/sds_api.cc` の `CertificateValidationContextSdsApi::getDataSourceFilenames` と `onFilesystemUpdate`）。
  適用の時に読むだけだと、新しい失効リストは関係の無い次の `ROOTCA` の送り直しまで効かない。
- veil: `sds::apply` が、`crl.filename` を持つ検証コンテキストの秘密を `CRL_WATCH` に記録する。名前ごとに 2 つの枠: 受け入れた
  最後の秘密（今効いている）と、それより後に届いて拒否した秘密。それぞれ検証コンテキスト・ファイルのパス・適用したときのファイルの
  印・失敗したときの印（秘密鍵は持たない）。SDS のスレッドの 1 回（`sds::step`、
  200 ミリ秒）の 25 回ごと（約 5 秒）に `sds::poll_crl_files` がファイルを開いて `fstat` の印（装置・inode・大きさ・更新時刻・状態の
  変更時刻。ConfigMap の `..data` の付け替えも、その場の書き換えも変わる）を比べ、変わっていたら記録した検証コンテキストを同じ
  適用の経路で適用する（信頼アンカーと一緒に差し替え・世代を進める・B-705 の再開の打ち切り）。inotify の記述子は使わない。
  データプレーンには何も載らない。ストリームを始めるのと見張りは同じ `step` にあり、見張りだけを外すことはできない（試験が確かめる）。
- **2 つの枠**: 受け入れた秘密は受け入れた枠を替え（ファイルを指さなければ空にし）、拒否した枠を空にする。拒否した秘密は拒否した
  枠だけを替え（ファイルを指さなければ空にし）、受け入れた枠には触れない。見張りの 1 回は名前ごとに、(1) 拒否した秘密を、その
  ファイルの印が変わっていて失敗した印でなければ試し、通れば受け入れた枠へ移す、(2) それから、受け入れた秘密のファイルの印が
  変わっていれば、受け入れた秘密を適用し直す（失敗は前を残し、同じ印では 1 回だけ警告）。受け入れた秘密より前に届いた秘密を、
  その上へ適用することはない。
  - 拒否した秘密を記録するのは、istio-agent が NACK の後もファイルが変わっても送り直さないため（記録しなければ、最初の `ROOTCA`
    を壊れたファイルで拒否すると信頼アンカーが入らないまま、ファイルを直しても入らなかった）。ファイルが壊れている間に CA を
    入れ替える秘密が届けば、ファイルが直ったときに新しい信頼アンカーが入る。
  - 受け入れた秘密の見張りを続けるのは、拒否した秘密がファイルでは直らない理由（信頼アンカーの束・別の誤り）で拒否されたとき、
    今効いている秘密のファイルに入る新しい失効を効かせるため（2 回目の見直しの後の木は名前ごとに最後に届いた 1 つだけを見張り、
    拒否した秘密が見張りを奪って、受け入れた秘密のファイルに入った失効が効かなかった。開く側の誤り）。
- 読めない・壊れたファイル（消えた・書きかけ・解析できない）は前の信頼アンカーと失効リストを残し、同じ印では 1 回だけ警告して、
  印が変わったらまた試す。中身 → 空は失効リストを外す（失効リストの無い検証器に戻る。Envoy と同じ）。
- 両方の枠が空になった名前は記録から外す（受け入れた秘密が `crl.filename` を持たず、拒否した秘密が無い）。検証コンテキストの適用
  （SDS・ADS のスレッド）は記録の錠の中で行うので、見張りの適用と新しい秘密の適用は入れ違わない。
- インラインの検証コンテキスト（b）のファイルは見張らない（Envoy と同じく、次の LDS・CDS の変換で読み直す）。SDS のソケットの無い
  起動（ブートストラップに `sds_uds` が無い）では SDS のスレッドが無く、見張らない（Istio のサイドカー・ゲートウェイには在る）。

## Envoy との違い

- (c) の既定の側の失効リスト（未対応・拒否）。
- 発行の時刻（`thisUpdate`）が未来の失効リスト: rustls-webpki は見ない（BoringSSL は時刻の合わないものとして点を下げる）。受け入れた差。
- 同じ発行者の失効リストのうち、最も新しいものが期限切れで、古いものがまだ有効なとき: veil は最も新しいもの（期限切れ）を使って
  失敗する。BoringSSL は時刻の合う古いものを選んで通す。並べ方を時刻に合わせて変えることはできない（並べるのは適用の時で、期限は
  ハンドシェイクの時に決まる）ので、閉じる側（失敗）に倒した差。
- 版 1・差分・間接・理由で分けた失効リストは拒否する（webpki の解析。上の表）。
- CRL 配布点の無い証明書の発行者が、配布点で分けた失効リストだけを持つとき: veil は最も新しい分けた失効リストで検査する（失効して
  いれば断り、いなければ通す）。Envoy は範囲の外（`X509_V_ERR_DIFFERENT_CRL_SCOPE`）として断る。webpki が分けた失効リストを CRL
  配布点の無い証明書にも効くとみなすため（上の「複数の失効リスト」）。
  `crl_envoy_difference_leaf_without_crldp_uses_a_partitioned_only_list` が固定する。
- CRL 配布点の合う証明書の発行者が、分けていない失効リスト（古い）と、配布点の合う分けた失効リスト（新しい）を両方持つとき: veil は
  分けていない方で検査する（新しい分けた失効リストだけにある失効は効かない。適用の時に警告する）。Envoy は新しい方を使う。
  `crl_envoy_difference_leaf_with_crldp_uses_the_complete_list` が固定する。
- 名前が同じで鍵の違う 2 つの発行者（名前を保った CA の鍵の入れ替え）が、それぞれ失効リストを出すとき: webpki は発行者の名前で
  最初の（最も新しい）失効リストを選び、その署名を証明書の発行者の鍵で確かめるので、その失効リストを出していない方の CA の証明書は
  失効リストの署名の誤り（rustls の `InvalidCertRevocationList(BadSignature)`）で断る。通すことはない（閉じる側）。Envoy は
  authority key id で候補を外すので両方通す。`crl_envoy_difference_same_name_issuers_refuse_by_the_crl_signature` が固定する。直し方の
  案は [B-711](../bugs/B-711-mesh-crl-same-name-issuers-refused.md)。利用者への勧め: 鍵を入れ替える CA には別の名前を付ける（または
  重なる間は失効リストを置かない）。
- 見張りは約 5 秒ごとの確かめ（Envoy は inotify の `MovedTo` ですぐ）。

## rustls の振る舞いへの依存（rustls 0.23.46・rustls-webpki 0.103.16）

- `WebPkiServerVerifier::verify_server_cert` は連鎖と失効を先に（`verify_server_cert_signed_by_trust_anchor_impl` に失効の検査を
  渡す）、名前（`verify_server_name`）を最後に検査する。webpki が `CertNotValidForName` を返すのは名前の照合
  （`verify_is_valid_for_subject_name`）だけで、rustls はそれを `NotValidForNameContext` に写す。veil の送り側は、SAN の条件で名前を
  見る（Istio の SNI は証明書の名前に無い）ので、失効リストのある信頼アンカーでは `verify_with_crls` がこの検証器を呼び、名前の
  誤りだけを捨てて、名前は失効リストの無い経路と同じ規則（SAN の条件、無ければ SNI の名前。B-323・B-375）で見る。この順への
  依存は `mesh::identity::tests::crl_server_verifier_checks_name_last` が固定する（rustls を上げたら通ることを確かめる。
  docs/dev/protocols-and-proxy.md）。
- 受け側は `WebPkiClientVerifier`（`with_crls`・`allow_unauthenticated`・`enforce_revocation_expiration`・必要なら
  `only_check_end_entity_revocation`）。
- webpki は、検査する証明書ごとに、発行者の失効リストの署名をハンドシェイクのたびに確かめる（`crl/mod.rs` の
  `RevocationOptions::check`。「一度だけにできないか」の TODO〈rustls/webpki#81〉）。署名の確かめは失効リスト全体（DER）の
  ハッシュを取るので、費用は失効リストの大きさに比例する。失効した番号の検索は `BTreeMap`。どちらの検証器も
  ハンドシェイクごとに失効リストの参照の `Vec` を 1 つ確保する（失効リストのある信頼アンカーだけ）。

## 費用

- **失効リストの無い信頼アンカー（空の失効リストを含む）**: 受け側の検証器は以前と同じ組み立て（Debug の全部の項目が同じことを
  試験で確かめる）。送り側は `roots.crl_server_verifier` の `None` を見る分岐が 1 つ増えるだけで、以降は以前と同じ関数
  （試験の数え口で経路を確かめる）。確保・ロック・共有の書き込みは増えない。B-705 の分は B-705 の「費用」。
- **失効リストのある信頼アンカー**: 再開しない（全部の）ハンドシェイクのたびに、検査する証明書ごとに失効リストの署名を 1 回確かめる
  （失効リスト全体のハッシュ）。キャッシュは持たない（決めたこと）。release ビルドで 1 回の検証の時間
  （`mesh::identity::tests::crl_verification_cost`、`VEIL_MESH_CRL_COST=1`）:

| 失効した番号の数 | PEM の大きさ | 受け側の 1 回の検証 | 送り側の 1 回の検証 | 適用（解析 + 検証器 2 つの組み立て） | 常駐の増え |
|---:|---:|---:|---:|---:|---:|
| 0（失効リストなし） | — | 39 µs（34〜50） | 40 µs（33〜55） | — | — |
| 1 | 390 B | 92 µs（64〜108） | 89 µs（65〜105） | 1 ms 未満 | 0〜128 KiB |
| 1,000 | 52 KiB | 106 µs（80〜135） | 113 µs（82〜130） | 0.4〜24 ms | 384 KiB |
| 100,000 | 5.0 MiB | 1.81 ms（1.74〜2.38） | 1.85 ms（1.74〜2.48） | 110 ms（73〜231） | 41〜58 MiB |

  - 計り方: aofish（AMD Ryzen AI Z2 Extreme・論理 16・WSL2）、`cargo test --release --lib --features mesh-istio,mesh-linkerd`
    （release は cargo の既定〈opt-level 3・LTO なし〉、既定の feature なので mimalloc）、`--test-threads=1`。同じバイナリを 3 回
    回し、中央の値（括弧は最小〜最大）。1 回の検証は、信頼アンカーが直に出した葉を 2,000 回（100,000 件は 50 回）検証した平均で、
    検査する証明書は 1 枚（失効リストの署名の確かめが 1 回）。受け側は `WebPkiClientVerifier::verify_client_cert`、送り側は
    `MeshServerVerifier::verify_server_cert`（SAN の条件あり）。ハンドシェイクのほかの費用（鍵交換・署名）は含まない。
  - 失効リストなしの行は連鎖の検証（葉の ECDSA P-256 の署名の確かめ）だけ。失効リストが 1 件でも、その署名の確かめ（約 50 µs）が
    1 回足される。そこから先は失効リストの DER のハッシュの分で、100,000 件（約 5 MB）で約 1.8 ms。連鎖の全部を検査する既定で
    中間の CA があれば、中間の発行者の失効リストの分がもう 1 回足される。相互 TLS では両側がそれぞれ相手の証明書を検査する。
  - 適用の時間は制御のスレッド（SDS・xDS のスレッド）で使い、データプレーンは止めない。1,000 件の 24 ms・100,000 件の 231 ms は
    1 回目（その後は 0.4・0.8 ms と 110・73 ms）。常駐の増えは、受け側・送り側の 2 つの検証器がそれぞれ解析した失効リスト
    （rustls-webpki の `OwnedCertRevocationList`: 失効した番号の `BTreeMap` と、署名した部分の DER の写し）を持つため（計りでは
    試験が持つ元の DER も 1 つ生きている。運用では適用の後に捨てる）。

## 試験

単体（rcgen 0.14.8 で作る本物の証明書と失効リスト・メモリの中の rustls のハンドシェイク。`mesh::identity::test_pki`）:

- `mesh::identity::tests`:
  - `crl_pem_empty_whitespace_and_malformed`（空・空白は失効リストなし、壊れた PEM・証明書だけ・解析できない DER は拒否、文に中身を
    載せない、2 つの失効リスト）
  - `no_list_roots_keep_the_previous_verifiers_and_path`（失効リストの無い信頼アンカーの受け側の検証器が以前の組み立てと Debug で
    同じ、送り側は以前の関数を通る〈試験の数え口 `SERVER_PATH`〉、失効リストのある信頼アンカーは別の経路）
  - `crl_server_verifier_checks_name_last`（rustls の検査の順の固定）
  - `inbound_crl_rejects_revoked_client_cert`・`inbound_crl_chain_policy`（信頼アンカー → 中間 → 葉。中間の失効リストだけ: 既定は
    失敗・葉だけは成功〈失効した葉は失敗〉。信頼アンカーの失効リストだけ: どちらも失敗。両方: 成功〈失効した葉は失敗〉）・
    `inbound_crl_expired_list_fails`
  - `outbound_crl_rejects_revoked_server_cert_with_san_matchers`（SAN が合い失効 → 失効、失効なしで SAN が違う → 名前、SAN の条件が
    無ければ SNI の名前）・`outbound_crl_chain_policy`・`outbound_crl_expired_list_fails`
  - `crl_update_applies_to_new_handshakes_only`（失効リスト A → 相手を失効させる B: 新しいハンドシェイクは断り、前に張った接続は
    受け側・送り側とも続く）・`crl_rejected_update_keeps_previous_anchors_and_lists`
  - `crl_verification_cost`（既定は 0・1・1,000 件で正しさだけ。`VEIL_MESH_CRL_COST=1` で 100,000 件と時間・常駐）
  - `crl_lists_of_one_issuer_use_the_newest`（同じ発行者の 2 つの失効リストを両方のファイルの順で: 新しい方だけが相手を失効させる
    → 受け側・送り側とも失効。古い方が期限切れ・新しい方が有効 → 通る。発行者の違う失効リスト〈信頼アンカーと中間〉は両方の順で
    それぞれ効く。ファイルの順だけが違う失効リストは同じ印）
  - `crl_complete_list_is_used_before_a_newer_partitioned_list`（分けていない古い失効リストが相手 S を失効させ、配布点で分けた
    新しい失効リストは S を載せない。CRL 配布点の無い S を、両方のファイルの順で受け側・送り側とも失効で断り、失効していない
    兄弟は通す。警告の対象の数え。2 回目の見直しの後の木では落ちる）・
    `crl_partitioned_only_issuer_checks_certificates_of_its_distribution_point`（分けた失効リストだけの発行者で、CRL 配布点が
    その配布点を指す証明書: 失効は断り、ほかは通す）
  - Envoy との違いの固定: `crl_envoy_difference_leaf_without_crldp_uses_a_partitioned_only_list`・
    `crl_envoy_difference_leaf_with_crldp_uses_the_complete_list`・
    `crl_envoy_difference_same_name_issuers_refuse_by_the_crl_signature`（名前が同じで鍵の違う 2 つの CA: 断るのは失効リストの
    署名の誤り〈`BadSignature`〉で、通しはしない。失効リストを出し直すと断られる側が替わる）
  - B-705 の 5 つ（B-705 の「試験」）
- `x509_san::tests::crl_this_update_is_read`（UTCTime・GeneralizedTime の `thisUpdate`、壊れた DER は `None`）・
  `crl_partition_and_issuer_are_read`（IDP の配布点の有無・発行者・commonName。壊れた DER と、正しい DER のどこで切っても panic
  しない）
- `mesh::xds::translate::tests::crl_sources_follow_envoy`（FIFO〈時間切れの下で、待たずに「普通のファイルでない」〉・装置への
  シンボリックリンク・上限より 1 バイト大きいファイルを含む）・`crl_placement_in_tls_contexts`
- `mesh::xds::ads::tests::cds_apply_prunes_inline_roots_of_replaced_lists`（インラインの検証コンテキストを失効リスト A → B で
  CDS に出し直す: A の設定を持つ間は A が残って使え、新しい設定は B で検証し〈B が相手を失効させる〉、持たなくなった A は次の
  適用で消える。消しても世代は進まない）・`prune_keeps_sds_secrets_with_an_inline_name`（`inline:` で始まる SDS の秘密は、参照の
  無い間の後片付けで消えない。インラインの検証コンテキストの名前は消える）
- `mesh::envoy::sds::tests::sds_rootca_with_istio_agent_crl_file`（B-704）・`sds_crl_file_watch_reapplies_changed_lists`（見張り:
  変わらなければ何もしない・空 → 中身・中身 A → B〈ConfigMap の付け替え〉・その場の書き換え・壊れたファイル〈前を残し、同じ印では
  繰り返さない〉・消えたファイル・中身 → 空〈失効リストの無い検証器に戻る〉・`crl.filename` の無い秘密に替わると見張りから外す）・
  `sds_rejected_rootca_is_retried_when_its_crl_file_changes`（最初の秘密を壊れたファイルで拒否 → ファイルを直す → 見張りが信頼
  アンカーを入れる）・`sds_rotation_pushed_while_the_crl_file_is_broken_installs_the_new_anchors`（ファイルが壊れている間に届いた
  CA の入れ替えを拒否 → ファイルを直す → 新しい信頼アンカーが入り、古い秘密に戻らない）・`sds_loop_step_polls_crl_files`（本番の
  SDS のスレッドの 1 回〈`step`〉が 25 回目に見張る）・2 つの枠の 3 件: `sds_rejected_newer_secret_keeps_watching_the_accepted_file`
  （受け入れた秘密の後に信頼アンカーの束で拒否した秘密が届き、受け入れた秘密のファイルに失効が入る → 効く。2 回目の見直しの後の木
  では落ちる）・`sds_rejected_secret_without_a_file_keeps_watching_the_accepted_file`（壊れたインラインの失効リストで拒否しても
  見張りは続く）・`sds_rejected_secret_on_another_file_is_installed_when_that_file_is_valid`（別のファイル F2 を指す秘密を拒否:
  F の変化は受け入れた秘密に効き、F2 ができると拒否した秘密が入って受け入れた枠になり、以後は F2 だけを見る）

フィクスチャ: `tests/mesh_istio_fixtures.rs` の `agent_secrets::istio_agent_rootca_with_crl_file_drives_mtls`（istiod のフィクスチャの
受け口とクラスタ・istio-agent の形の秘密・ConfigMap の形のファイル。空で両方向が通る → ファイルだけを替えて見張りで失効 → 張った
接続は続き、新しいハンドシェイクは両方向とも失効で断る → 無いファイルの秘密は NACK で前が残る → 受け入れた秘密のファイルを空に
すると見張りが受け入れた秘密を適用し直し、また通る〈2 回目の見直しの後の木は逆を固定していた〉 → 拒否した秘密のファイルが
〈失効させる中身で〉できると見張りがそれを入れて両方向とも断り、以後は元のファイルを見ない → 元のファイルを指す送り直しを受け、
また通る）。

確かめ（aofish、土台 267c8358 + この変更。2 回目の見直しの後の木）:

- fmt・clippy（`--all-targets -D warnings`。full,mesh-istio,mesh-linkerd・full・full,epoll・--no-default-features・
  mesh-istio,mesh-linkerd,epoll,wasm）・`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features
  --features full,api,mesh-istio,mesh-linkerd` は通る（土台で落ちる `src/mesh/mod.rs` の `argv[0]` はバッククォートで囲んだ）。
  単体の全部は io_uring 1,815・epoll 1,769・wasm の組 1,369 が通り、フィクスチャは 3 つ通る。
- 20 回: 新しい・変えた単体の試験 28 件（受け側・送り側の 6 件と B-710 の 1 件を含む）を io_uring・epoll で各 20 回、
  フィクスチャを 20 回、全部通る。
- クラスタ: GitHub の実行 50630560834 の `mesh E2E on kind (istio)`（1 回目の見直しの木 integ/v0120-crl 2bdbbce1。Istio 1.31.1 の
  既定のインストール）は回避なしで通る（`veil all` 87 件・`mixed smoke` 26 件。B-704）。
- 戻した証拠（変異を入れた木で、落ちた試験とその文で確かめる。土台ではこの試験が使う関数が無くコンパイルできないため、
  振る舞いを戻す変異で確かめる）:
  - M1（`reject_unsupported_validation` で `crl` を拒否する。土台と同じ）: SDS の 5 件・`crl_placement_in_tls_contexts`・
    `cds_apply_prunes_inline_roots_of_replaced_lists`（「certificate revocation lists (crl) are not supported」）・フィクスチャ
    （istio-agent の `ROOTCA` が同じ文で NACK）。
  - M2（失効リストを捨てて失効リストの無い検証器を作る）: 単体 20 件（受け側・送り側の 6 件、
    `crl_lists_of_one_issuer_use_the_newest` の失効の確かめ、`crl_pem_empty_…`・`no_list_roots_…`・
    `crl_server_verifier_checks_name_last`・`crl_update_…`・`crl_rejected_update_…`・`trust_generation_moves_…`・resumption の
    2 件・SDS の 3 件・ADS・`crl_placement_in_tls_contexts`）。
  - M3（失効リストの経路で SAN の条件が無いときの名前の検査を外す）: `outbound_crl_rejects_revoked_server_cert_with_san_matchers`
    （SAN の条件が無く SNI の名前が違うハンドシェイクが通り、`unwrap_err` が `Ok` で落ちる）。
  - M4（受け側の表と送り側の作り直しを外す）: resumption の受け側（前のセッションで再開して通る）・送り側（同じ設定が返る）。
    M5r（2 回目の木の `writable` から表へ入れない時間の確かめを外し、世代を進めるのを外す）:
    `resumption_settle_window_refuses_server_puts`（「!s.can_cache()」）・`trust_generation_moves_only_on_changed_content`
    （「anchors changed」）・`crl_update_applies_to_new_handshakes_only`・`resumption_put_and_can_cache_race_with_a_bump`
    （「put at point 1」）・`sds_rootca_with_istio_agent_crl_file`。M6（見張りを止める）: SDS の見張りの 4 件・フィクスチャ
    （ファイルを替えても失効リストが入らない）。
  - M7（失効リストの無い受け側の検証器に `enforce_revocation_expiration` を足す）: `no_list_roots_keep_the_previous_verifiers_and_path`。
  - N1（失効リストを並べ替えない）: `crl_lists_of_one_issuer_use_the_newest`（ファイルの順で印が変わる。印の確かめを外した木でも、
    古い方を先に置いた順で受け側が「inbound: Ok(())」〈失効した相手を通す〉で落ちる）。
  - M8（読めないファイルを失効リストなしにする）: `crl_sources_follow_envoy`（無いファイルが `Ok(None)`）・
    `sds_rootca_with_istio_agent_crl_file`（NACK にならない）・`sds_crl_file_watch_reapplies_changed_lists`。
  - M9（環境変数の失効リストを失効リストなしにする）: `crl_sources_follow_envoy`（`Ok(None)`）・
    `sds_rootca_with_istio_agent_crl_file`（NACK にならない）。
  - N2（`writable` で世代を読む前に表へ入れない時間を見る）・N3（読んだ世代と表の世代の一致を見ない）:
    `resumption_put_and_can_cache_race_with_a_bump`（「put: a bump at point 2 (swap false|true) left the session in the new
    generation」）。
  - N4（ADS の適用の後に後片付けを呼ばない）: `cds_apply_prunes_inline_roots_of_replaced_lists`（「unused inline trust anchors
    were kept」）。N5（貸し出しを見ずに消す）: 同じ試験（A の設定を持つ間に A の信頼アンカーが消える）。
  - N6（拒否した秘密を見張りに記録しない）: `sds_rejected_rootca_is_retried_when_its_crl_file_changes`（見張りに無い）・
    `sds_rotation_pushed_while_the_crl_file_is_broken_installs_the_new_anchors`・フィクスチャ（最後に届いた秘密のファイルが
    できても失効のまま）。N7（拒否したら前の記録を残す）: 同じ 2 つ（古い信頼アンカーのまま）・フィクスチャ（前の秘密の
    ファイルの書き換えで前の秘密を適用し直す）。
  - N8（SDS のスレッドの 1 回から見張りを外す）: `sds_loop_step_polls_crl_files`。
  - N9（`O_NONBLOCK` なし）: `crl_sources_follow_envoy`（「reading a FIFO as a revocation list blocked: Timeout」）。N10（普通の
    ファイルの確かめなし）: 同じ試験（ディレクトリで「not a regular file」の代わりに EISDIR）。N11（大きさの確かめなし）:
    同じ試験（上限より 1 バイト大きいファイルで「larger than」の代わりに PEM の誤り）。
  - N12（`thisUpdate` の代わりに別の欄を読む）: `crl_this_update_is_read`・`crl_lists_of_one_issuer_use_the_newest`。
  - `crl_verification_cost` は計りで、守りの試験ではない（失効していない証明書が通ることだけを見る）。

### 3 巡目の確認（2026-12-20。GitHub）

3 巡目（並べ方に範囲を入れた・見張りの 2 つの枠・作った名前だけの後片付け・ログの名前の無害化・台本）は、取りまとめが
GitHub のランナーで確かめた（担当の共有機の確認〈20 回の繰り返し・同じ変異〉は順番待ちで、済み次第ここへ足す）。

- 統合した木（main f35b9751 の上。`integ/v0120-crl` fb4b073e。入れたコミットとの差は票の文だけ）: ci 50689423766・
  bindings 50689427544 が全部成功（`mesh features (unit + xDS fixtures)`・feature を絞った単体・Windows・macOS を含む）。
- nightly（メッシュの E2E 付き。ログの名前の無害化の前の木 9724a0cd。実行 50688525530）: `mesh E2E on kind (istio)` 成功。
  `mesh E2E on kind (linkerd)` は証明書の更新の確かめ（B-712）が通り、failure accrual の確かめが 17/20 で落ちた（B-710。
  この束のコードとは別の、以前からある間欠の不合格。票は未解決）。ほかのジョブは全部成功。
- 変異（1 本の枝に 3 つ。`probe/crl3-mutants` 747bbf6e = fb4b073e の上。ci 50690392868 の `mesh features` のジョブ:
  1828 passed・5 failed。落ちたのは狙いの 5 本だけ）:

  | 変異 | 落ちた試験 | 文 |
  |---|---|---|
  | MA: 並べ替えの鍵から範囲（配布点で分けたか）を外す | `mesh::identity::tests::crl_complete_list_is_used_before_a_newer_partitioned_list` | `order 0: Ok(())`（失効済みの相手が通る） |
  | 同上 | `mesh::identity::tests::crl_envoy_difference_leaf_with_crldp_uses_the_complete_list` | `order 0: Err(Server(InvalidCertificate(Revoked)))`（分けた失効リストが使われる） |
  | MB: 拒否した秘密が受け入れた枠を消す | `mesh::envoy::sds::tests::sds_rejected_newer_secret_keeps_watching_the_accepted_file` | `a new revocation in the accepted secret's file was not applied` |
  | 同上 | `mesh::envoy::sds::tests::sds_rejected_secret_on_another_file_is_installed_when_that_file_is_valid` | 信頼アンカーの比較（受け入れた秘密の更新が反映されない） |
  | MC: 名前の接頭辞で後片付けする | `mesh::xds::ads::tests::prune_keeps_sds_secrets_with_an_inline_name` | `an SDS secret named inline:... was pruned` |

### 3 巡目の確認（2026-12-21。担当の共有機 aofish）

- 3 巡目の木（土台 267c8358 + 3 巡目の変更。ログの名前の無害化の前）: fmt・clippy（`--all-targets -D warnings`。
  full,mesh-istio,mesh-linkerd と mesh-istio,mesh-linkerd,epoll,wasm）が通り、単体の `mesh::`・`x509_san` の 102 件と
  フィクスチャの 3 件が io_uring・epoll とも通る。
- 20 回: 3 巡目の新しい・変えた単体の試験 19 件（SDS の見張りの 8 件・失効リストの並べ方と Envoy との違いの 6 件・
  `x509_san` の 2 件・ADS の後片付けの 2 件・B-710 の 1 件）を io_uring・epoll で各 20 回、フィクスチャを各 20 回、全部通る。
- ログの名前の無害化の後の木: main 225d19fd + B-710 の直しの上で、fmt・clippy の 2 組が通り、単体の `mesh::`・`x509_san`
  （106 件）が io_uring・epoll とも通る。上の 18 件（B-710 の 1 件を除く）は B-710 の試験と一緒に io_uring・epoll で各 20 回、
  全部通る。
- 変異 MA・MB・MC（GitHub と同じ 3 つ。B-710 の変異と同じビルドで、別々の試験で捕まるものだけを組にした）: MA は
  `crl_complete_list_is_used_before_a_newer_partitioned_list`（「order 0: Ok(())」）と
  `crl_envoy_difference_leaf_with_crldp_uses_the_complete_list`（「order 0: Err(Server(InvalidCertificate(Revoked)))」）、MB は
  `sds_rejected_newer_secret_keeps_watching_the_accepted_file`（「a new revocation in the accepted secret's file was not
  applied」）と `sds_rejected_secret_on_another_file_is_installed_when_that_file_is_valid`（信頼アンカーの比較）、MC は
  `prune_keeps_sds_secrets_with_an_inline_name`（「an SDS secret named inline:... was pruned」）だけが落ちた（GitHub と同じ）。

## 残り

- (c) 結合した検証の既定の側の失効リスト（拒否のまま。Istio は使わない）。必要になったら、既定の側の失効リストを SDS の秘密の
  信頼アンカーと合わせた値を作る（名前に両方の印を入れる）。
- 準備の判定が SDS の秘密を見ない（[B-706](../bugs/B-706-mesh-ready-without-sds-secrets.md)）。
- 失効リストの署名の確かめを適用の時に 1 回にする（webpki が持たない。キャッシュは持たないと決めた）。

## 関連

- [B-704](../bugs/B-704-istio-rootca-empty-crl-rejected.md)・[B-705](../bugs/B-705-mesh-tls-resumption-skips-new-trust.md)・
  [B-706](../bugs/B-706-mesh-ready-without-sds-secrets.md)・[B-323](../bugs/B-323-mesh-tls-policy-gaps.md)・
  [B-657](../bugs/B-657-vds-snapshot-reads-files-outside-landlock.md)
- 利用者向け: `docs/guide/mesh.md`（英日）の Differences and limitations

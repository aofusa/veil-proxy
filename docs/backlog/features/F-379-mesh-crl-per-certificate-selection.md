# F-379: メッシュの失効リストを、証明書ごとに BoringSSL（Envoy）と同じ規則で選ぶ

**状態: 実装済み（2026-12-22、feat/v0120-f379-crl-select。[B-711](../bugs/B-711-mesh-crl-same-name-issuers-refused.md) もこれで解消。
2026-12-20 起票、[F-377](F-377-mesh-certificate-revocation-lists.md) の 3 回目の見直しで分けた）。kind の上の E2E は統合の後**

## 背景

- F-377 は失効リストを適用の時に 1 回並べ（配布点で分けていない失効リストが先、それぞれ `thisUpdate` の新しい順）、
  rustls-webpki（0.103.16）が証明書ごとに並びの最初の「効く」失効リストを使う（`crl/mod.rs` の `RevocationOptions::check` の
  `find`）ことに頼る。並びは 1 つなので、証明書ごとに違う選び方はできず、次の 3 つが Envoy（BoringSSL）と違う（F-377 の
  「Envoy との違い」。全部試験で固定してある）:
  1. CRL 配布点（CRLDP）の無い証明書の発行者が、配布点で分けた失効リストだけを持つ: veil はその最も新しいもので検査する。
     BoringSSL は範囲の外（`X509_V_ERR_DIFFERENT_CRL_SCOPE`）として断る（`crypto/x509/x509_vfy.c` の `crl_crldp_check` と
     `check_crl`）。
  2. CRLDP の合う証明書の発行者が、分けていない失効リスト（古い）と配布点の合う分けた失効リスト（新しい）を持つ: veil は分けて
     いない方を使う。BoringSSL は範囲の合う候補のうち新しい方を使う（`get_crl_sk`・`get_crl_score`）。
  3. 名前が同じで鍵の違う発行者: veil は最初の失効リストの署名の誤りで断る。BoringSSL は authority key id で候補を外す
     （`crl_akid_check`）。これは [B-711](../bugs/B-711-mesh-crl-same-name-issuers-refused.md)（閉じる側の誤り。先に直す案がある）。

## 目標

- 検査する証明書ごとに、RFC 5280 の 6.3.3 の範囲で選ぶ: 証明書の発行者の名前が合い、(a) 証明書が CRLDP を持てば、IDP の無い
  失効リストか、IDP の配布点の名前が CRLDP の名前と合う失効リスト、(b) 持たなければ、発行者の名前を配布点の名前とみなす
  （「assumed DP」。IDP に配布点の名前を持つ失効リストは範囲の外）。その中で、失効リストの authority key id が証明書の
  authority key id（発行者の鍵）と合うもの、時刻の合うもの（`thisUpdate` ≤ 今 < `nextUpdate`）を優先し、同じ点なら最も新しい
  もの。候補が無ければ、今と同じく失効の状態が分からないとして断る。
- 上の 1〜3 が Envoy と同じになる（1 は断る、2 は新しい方、3 は両方通す）。F-377 の「Envoy との違い」の該当の項と、固定した
  試験（`crl_envoy_difference_` で始まる 3 件）を、同じ結果を確かめる試験に書き換える。期限切れの最も新しい失効リストで失敗する
  差（F-377 の「Envoy との違い」）も、時刻を見て選べば無くなる。

## 設計（`src/mesh/crl.rs` の `CrlVerifier`）

- 失効リストのある信頼アンカーだけが使う。rustls-webpki を直接呼び、検証のたびに、証明書ごとに選んだ失効リストの参照だけを
  渡す。連鎖・署名・期限・cRLSign・失効した番号の検査は rustls-webpki のまま（方針は今までと同じ: 連鎖の全部か葉だけ・失効の
  状態が分からなければ断る・期限切れは断る）。受け側（`Roots::client_verifier`）と送り側（`Roots::crl_server_verifier`）が同じ値を
  分け合う（解析は適用の時に 1 回）。
- **選び方**（`CrlVerifier::choose`）: 発行者の名前（DER の中身のバイト）が同じ失効リストのうち、
  1. 範囲: issuingDistributionPoint（IDP）が無いか、IDP の配布点の名前が証明書の CRL 配布点の名前と合い得るもの（下の「配布点の
     名前」）。onlyContainsUserCerts・onlyContainsCACerts は葉・中間の役で見る。CRL 配布点の無い証明書には、IDP のある失効
     リストは範囲の外。
  2. 鍵: authority key id の keyIdentifier が、**発行者の証明書の subject key id** と同じもの（BoringSSL の `X509_check_akid`。
     どちらかに無ければ合うとみなし、署名の確かめに任せる）。検査する証明書の authority key id は見ない: 発行者の誤りで違う値が
     入っていると、正しい鍵の新しい失効リストを外し、authority key id の無い古いもので通し得る（1 回目の見直しで見つけた）。
  3. 時刻: `thisUpdate` ≤ 今 < `nextUpdate` の最も新しいもの。無ければ期限切れの最も新しいもの（webpki が期限切れとして断る）。
     まだ始まっていないものは選ばない。
  どれも無ければ失効の状態が分からないとして断る。BoringSSL の `get_crl_score`（範囲の合うものを時刻より優先し、鍵の合わない
  ものは候補から外す）と同じ結果になる。
- **配布点の名前**（`x509_san::crldp_matches`・`parse_idp`）: 新しい失効リストを黙って外すと、古い範囲の広いもので失効した証明書を
  通し得る（1 回目の見直しで見つけた。directoryName だけの IDP など）。なので、外すのは「証明書の配布点が指していない」と言い切れる
  ときだけにする。
  - 適用の時に断る（NACK。理由と `CRL #n` を書く）: IDP の配布点の名前が無い・発行者からの相対の名前
    （`nameRelativeToCRLIssuer`）・URI が 1 つも無い。webpki が対応を決められるのは URI だけなので、通しても使えない。
  - 名前は GeneralName の符号化（タグと中身）の一致で比べる。directoryName だけは、符号化だけが違うかもしれないものも合うと
    する（[B-776](../bugs/B-776-crl-name-encoding-lax.md)）。URI 以外の名前だけが合う組は選び、webpki が権限を認めないので
    断る（失効の状態が分からない）。
  - 証明書の側の reasons・cRLIssuer のある配布点は distributionPoint の名前だけを見て、相対の名前は IDP の directoryName の最後の
    RDN と比べて、合えば選ぶ。名前の無い配布点（cRLIssuer だけのものを含む。B-776）・壊れた配布点・空の拡張は何とでも合うとする。どれも webpki は権限を認めないので断る。
- **発行者**: 1 回目は、示された中間と信頼アンカーのうち、主体の名前が証明書の発行者と同じものの全部を候補とし、subject key id が
  1 通りならそれを使う（本当の発行者は必ず候補に入る）。違う値が混ざれば決めずに 2 回目へ回し、作れた連鎖の次の証明書（最後は
  信頼アンカー）で決める。rustls の `TrustAnchor` は subject key id を持たないので、適用の時に CA の証明書から読む。
- **authorityCertIssuer・authorityCertSerialNumber** は比べない（外す理由にも、適用の時に断る理由にもしない）。BoringSSL は発行者の
  証明書の発行者・番号と違えば候補から外すが、鍵を保って CA の証明書を出し直すと番号が変わるので、外すと新しい失効リストが消え、
  古いもので通し得る。適用の時に断ると、OpenSSL の `authorityKeyIdentifier=keyid,issuer` で作った普通の失効リストが使えない。
  選んでおけば、鍵が違えば失効リストの署名の誤りで断られ、鍵が同じなら正しく検査される（断る側）。
- **渡す並びには、発行者の名前ごとに高々 1 つ**（この作業で見つけた落とし穴）。webpki は並びから発行者の名前と範囲で最初の 1 つを
  使い、IDP のある失効リストを CRL 配布点の無い証明書にも当てるので、選んだものを全部並べるだけでは、ある証明書に別の証明書の
  失効リストが当たる。示された連鎖には相手が何でも混ぜられるので、信頼アンカーの名前を発行者に書き、分けた失効リストの配布点を
  指す偽の証明書を中間の前に置くと、分けていない失効リストで失効した中間が通ってしまう（変異で確かめた。下の表）。
  - 1 回目は、示された証明書の全部について選ぶ。1 通りに決まらない（発行者の名前が同じなのに選んだものが違う〈片方だけが
    選べないときを含む〉・発行者の候補の subject key id が違う・印を読めない証明書がある・中間か発行者の名前が 8 を超える・下の
    長さの上限を超える）なら、先に失効を見ずに連鎖を作り、その連鎖の証明書だけで選び直して、その連鎖とその信頼アンカーだけで
    検証する（検証は多くて 2 回）。それでも決まらなければ断り、`debug!` に 1 行出す（失効リストが無いときと見分けるため）。
  - 葉だけの検査（`only_verify_leaf_cert_crl`）は葉の失効リストだけを渡す。
- **署名を確かめる前の費用の上限**: 1 回目は、示された証明書の CRL 配布点の拡張の中身の合計が 1 KiB
  （`MAX_UNVERIFIED_CRLDP`。B-776 までは 1 枚ごと）を超えたら突き合わせず、2 回目（連鎖の署名を確かめた後）へ回す。突き合わせは「配布点の名前の数 × 失効リストの数 × その名前の数」の掛け算で、
  ハンドシェイクの検証はワーカーの上で直に走る（`ktls_rustls.rs` の `process_new_packets`。`offload` には回していない）ので、
  誰でも作れる証明書にその長さを決めさせない（TLS の証明書のメッセージは 64 KiB まで積める）。普通の証明書の配布点は 1〜2 個の
  URI（多くて 300 バイトほど）で、1 KiB なら 1 回の検証で済む。時間は測っていない。
- 印の読み手は `x509_san::parse_crl_scope`・`parse_cert_crl_scope`・`crldp_matches`（木の中の DER の読み手。確保しない）。壊れた拡張・
  同じ拡張が 2 つ・扱わない範囲は「無い」と読まずに誤りにする（失効リストは適用の時に理由と番号を添えて拒否〈NACK〉、証明書は
  断る。範囲を狭める印を読み落とすと広く読み違える）。番号はファイルの順（`RevocationLists::from_pem` は並べ替えず、中身の印〈`id`〉
  を作るときだけ並べる）。
- 名前の検査は veil が最後に行う（`MeshServerVerifier::verify_with_crls`。規則は失効リストの無い経路と同じ）。誤りは rustls の
  `pki_error` と同じ対応で写す（alert が変わらない。用途の不一致だけは中身の無い `InvalidPurpose`）。
- 失効リストの無い信頼アンカーは今までの rustls の検証器と同じ関数のまま（`no_list_roots_keep_the_previous_verifiers_and_path`）。
- 警告（分けていない失効リストと分けた失効リストの両方を持つ発行者）は外した。
- 依存: `webpki`（`rustls-webpki`）をメッシュの feature の optional の直接の依存にした。版の指定は rustls 0.23.46 と同じ
  `0.103.14`、feature は `std` だけ（暗号の feature は付けず、署名のアルゴリズムは rustls のプロバイダの
  `signature_verification_algorithms`）。ルートの `Cargo.lock` は veil-proxy の依存の一覧に 1 行増えるだけで、パッケージも版も
  増えない（どの lock も rustls-webpki 0.103.16 の 1 つだけ）。

### 費用

- 失効リストの無い信頼アンカー: 変わらない。
- 失効リストのある信頼アンカーのハンドシェイク: 示された証明書ごとに DER の拡張の読みと表の引き 1 回が増える。ハンドシェイク
  ごとの参照の `Vec` は無くなった（固定の配列）。ロック・共有の書き込みは無い。選び方が 1 通りに決まらない連鎖だけ、連鎖の検証が
  もう 1 回と `Vec` が 1 つ。名前が同じで鍵の違う CA が 2 つとも信頼アンカーにある間（B-711 の構成）は、その CA の証明書の
  ハンドシェイクが毎回これに当たる。時間は測っていない。
- 常駐: 解析した失効リストは受け側・送り側で 1 つ（前は検証器ごとに 1 つずつ）。大きさは測っていない。

### 残る差（Envoy と違うもの）

- 1 つの連鎖の中に、名前が同じで鍵の違う発行者が 2 つあり、それぞれの失効リストが要るとき（葉 → 相互に署名した CA の証明書 →
  同じ名前の新しい鍵の信頼アンカー）: 断る。webpki には発行者の名前ごとに 1 つしか安全に渡せない。Envoy は通す。葉を発行した CA も
  信頼アンカーなら通る。`crl_same_name_issuers_within_one_chain_fail_closed` が固定する。
- 配布点の対応は、webpki が権限を認める形（reasons・cRLIssuer の無い配布点の URI）だけで通す。
  - URI の無い IDP・相対の名前の IDP は適用の時に断る（Envoy は URI 以外の名前も比べる）。
  - URI 以外の名前だけが合う・reasons か cRLIssuer のある配布点が合う・相対の名前・名前の無い配布点の証明書は断る（Envoy は、
    ほかの種類の名前と、名前の無い配布点なら使う）。AWS-LC は reasons・cRLIssuer のある配布点を読み飛ばす。boring-sys 4.22.0 は
    cRLIssuer が失効リストの発行者と合えば範囲の内にする。veil は覆う側に倒して断る。cRLIssuer だけの配布点は、B-776 までは
    範囲の外になり得て、古い全体の失効リストで通し得た。
    `crl_unverifiable_distribution_point_match_fails_closed` が固定する。
- 発行者に subject key id が無く、名前が同じ 2 つの CA が失効リストを出すとき: 最も新しいものを選ぶので、違う鍵のものなら署名の
  誤りで断る。Envoy も鍵の印では区別できない。`crl_certificate_without_authority_key_id_is_checked` が固定する。
- 同じ名前・同じ鍵で subject key id の値が違う信頼アンカーを並べたとき: 断る（Envoy は連鎖に使った方の値で比べる）。
- 失効リストの authorityCertIssuer・authorityCertSerialNumber は見ない（上の「設計」。Envoy は合わなければ候補から外す）。
- 失効リストに署名した鍵が、連鎖の次の証明書でなく、その先の同じ名前の証明書のもの（鍵の入れ替え）なら断る（Envoy は連鎖の先も
  探す）。
- 発行者の名前の符号化だけが証明書と違う失効リストが、範囲の合う最新のとき: 失効していない証明書も断る（Envoy は使う。webpki は
  名前をバイトで比べるので渡せない。[B-776](../bugs/B-776-crl-name-encoding-lax.md)）。
- **veil の方が緩い組が 2 つある**:
  - authorityCertIssuer・authorityCertSerialNumber の合わない失効リストを候補から外さない（上の「設計」）。Envoy が外す新しい失効
    リストに番号が無く、残る古い失効リストに在れば、Envoy は断り、veil は通す（どちらも同じ鍵の署名の合う失効リスト）。
  - 信頼アンカーの keyUsage に cRLSign が無くても、その失効リストを使う（rustls の `TrustAnchor` は keyUsage を持たない。署名は
    確かめる）。中間は cRLSign を見る。

2 巡目の見直し（2026-12-22）で、緩い組がほかに 2 つ見つかった: 失効リストの発行者名の符号化の違い（`lists.get` が
バイトの一致で引く）と、配布点の directoryName の符号化の違い。どちらも古い全体の失効リストが同居すると、Envoy が断る
失効済みの証明書を通し得た。[B-776](../bugs/B-776-crl-name-encoding-lax.md) で塞いだ。

Envoy の側の振る舞いは、BoringSSL から分かれた AWS-LC（aws-lc-sys 0.48.0・aws-lc-fips-sys 0.14.6 の `crypto/x509/x509_vfy.c`・
`v3_purp.c`）を読んで書いた。B-776 で、BoringSSL の原典（boring-sys 4.22.0 に同梱の `x509_vfy.c`・`x_name.c`・`v3_genn.c`）の
選び方（`get_crl_sk`）と名前の比べ方も読んだ。Envoy が使う BoringSSL の版そのものではなく、Envoy を動かしての比べもしていない。
aws-lc-sys 0.48.0 は配布点の合う分けた失効リストを、もっと新しい範囲の広いものより優先する（`CRL_SCORE_IDP_MATCH`）。
BoringSSL と aws-lc-fips-sys 0.14.6 にはこの優先が無く、範囲の合う今有効なものの新しい方を使う。veil は後者と同じ。

## 上流向けの覚え（rustls-webpki 0.103.16。報告・プルリクエストは出していない）

- 配布点で分けた失効リスト（IDP に distributionPoint を持つ）を、CRLDP の無い証明書にも効くとみなす: `crl/types.rs` の
  `IssuingDistributionPoint::authoritative_for` は、証明書の CRLDP が無いと `None => return true` で真を返す（コメントは「発行者が
  合い範囲が証明書を含めば効く」）。RFC 5280 の 6.3.3 は、CRLDP の無い証明書には発行者の名前を配布点の名前とみなす（assumed DP）
  ので、配布点の名前を持つ IDP とは合わず、範囲の外になる。BoringSSL・OpenSSL もそうする。webpki のこの振る舞いは、分けた
  失効リストが発行者の全部の証明書の失効リストを隠す（veil は F-377 の並べ方で避けた）。
- authority key id で選ばない: CRL の拡張の authority key id（2.5.29.35）は解析の時に読み捨てる（`crl/types.rs` の
  `remember_extension` で `35 => Ok(())`）。`RevocationOptions::check` は発行者の名前と範囲だけで最初の失効リストを選び
  （`find`）、その署名が発行者の鍵で確かめられなければ `InvalidCrlSignatureForPublicKey` で止まり、次の候補を試さない。名前を
  保った CA の鍵の入れ替え（同じ名前の 2 つの発行者）では、片方の証明書が必ず断られる。RFC 5280 の 6.3.3 (f) は失効リストの
  発行者の鍵を確かめることを求め、候補を替えることを妨げない。
- 上流に同じ報告があるかは確かめていない。出すかどうか・出す形は所有者が決める（AI は issue・プルリクエストを作らない）。

## 受け入れ条件

- 上の 1・2 の組で Envoy と同じ結果（1 は断る、2 は新しい分けた失効リストを使う）。分けていない失効リストと分けた失効リストの
  両方を持つ発行者の警告（F-377）は要らなくなる（外す）。
- 時刻: 最も新しい失効リストが期限切れで古いものが有効なら、古いものを使って通す（BoringSSL と同じ）。
- 失効リストの無い信頼アンカーの経路と、F-377 の試験（失効・連鎖の範囲・葉だけ・期限・更新・再開）が全部そのまま通る。

## 試験

`mesh::identity::tests`（受け側・送り側の両方。`verify_at` は時計を渡して検証器を直に呼ぶ）:

- `crl_out_of_scope_lists_are_not_used`（差 1。CRL 配布点の無い証明書・別の配布点の証明書を断る）
- `crl_newest_list_in_scope_is_used_for_a_matching_distribution_point`（差 2。分けた方・分けていない方のどちらが新しくても、ファイルの
  両方の順で）
- `crl_same_name_issuers_use_their_own_lists`（差 3 = B-711）
- `crl_selection_prefers_lists_valid_now`（期限切れの新しいもの・まだ始まっていないもの・有効なものが無い・範囲の外の有効なもの）
- `crl_unrelated_presented_certificates_do_not_change_the_choice`（混ぜた偽の証明書。発行者の名前が 8 を超える連鎖・信頼アンカーに
  つながらない連鎖も）
- `crl_same_name_issuers_within_one_chain_fail_closed`（残る差）・`crl_certificate_without_authority_key_id_is_checked`
- 見直しで足したもの: `crl_distribution_point_without_uri_is_rejected_at_apply`・
  `crl_unverifiable_distribution_point_match_fails_closed`（配布点の名前）、`crl_key_is_matched_against_the_issuer_certificate`
  （発行者の subject key id）、`crl_same_key_intermediates_are_judged_by_their_own_lists`（2 回目の検証に渡すのは作れた連鎖だけ）、
  `crl_long_distribution_points_are_compared_after_the_signature`（長さの上限。突き合わせの回数を数える）、
  `crl_user_only_and_ca_only_lists_apply_to_their_certificates`、`crl_signed_by_an_intermediate_without_crl_sign_is_refused`
- F-377 の試験（失効・連鎖の範囲・葉だけ・期限・更新・再開）はそのまま。`crl_server_verifier_checks_name_last` は veil の検証器で確かめる。
  試験の PKI の葉と中間に authority key id を付けた（istiod の証明書と同じ）。

`x509_san::tests::crl_selection_scopes_are_read`（印の読み・手で組んだ DER・壊れた拡張・どこで切っても読めない）。ファジングの
ターゲット `crl_scope`（`fuzz_api::crl_scope_smoke`。読み手どうしの結論が食い違わないこと）。

## 確かめたこと（GitHub の dev-check。1 回目の見直しの前の木）

- clippy（`full,mesh-istio,mesh-linkerd`）50968038774 成功。
- 単体の全部（`full,mesh-istio,mesh-linkerd`）50968045395: 1908 passed・1 failed。落ちたのは
  `cache::resolve::tests::link_shapes_resolve_beneath_the_root_only`（EAGAIN。この変更は `src/cache` に触れていない。別の問題として
  報告）。文書と doc コメントだけを足した木での回し直し 50970114073 は全部通過。
- clippy（`full`）50969834408・doc（`--no-default-features --features full,api,mesh-istio,mesh-linkerd`）50970109238 成功。
- 20 回（`full,mesh-istio,mesh-linkerd`。`mesh::identity`・`x509_san`）50970119110: 全部通過。
- 20 回（`full,mesh-istio,mesh-linkerd,epoll`。`mesh::identity`・`x509_san`・SDS・ADS・失効リストの変換の 56 件）50968844441: 全部通過。
- `mesh_istio_fixtures`（istio-agent の形の秘密でのハンドシェイクを含む）50968851176: 全部通過。
- 変異（入れない枝）:

| 枝・実行 | 変異 | 落ちた試験 | 文 |
|---|---|---|---|
| `probe/f379-mut` 50968903035 | 範囲の検査を外す | `crl_complete_list_is_used_before_a_newer_partitioned_list` | `order 0: Ok(())`（失効した相手が通る） |
| 同上 | 同上 | `crl_out_of_scope_lists_are_not_used` | `34000001 None (inbound): Err(… Revoked)`（範囲の外のものを使う） |
| 同上 | 同上 | `crl_unrelated_presented_certificates_do_not_change_the_choice` | `chain 0 (inbound): Ok(())` |
| 同上 | authority key id の比べを外す | `crl_same_name_issuers_use_their_own_lists` | `crl-same-dn-0-0 (inbound): Err(InvalidCertRevocationList(BadSignature))` |
| 同上 | 時刻の優先を外す（始まっていないものも選ぶ） | `crl_selection_prefers_lists_valid_now` | `order 0 in 2021 (inbound): Err(… Revoked)` |
| `probe/f379-mut2` 50969646800 | 期限切れでも最も新しいものを選ぶ | `crl_selection_prefers_lists_valid_now` | `order 0 in 2026 (inbound): Err(… ExpiredRevocationListContext …)` |
| 同上 | 同じ発行者の名前の失効リストを 2 つ渡す | `crl_unrelated_presented_certificates_do_not_change_the_choice` | `chain 1 (inbound): Ok(())`（偽の証明書で失効した中間が通る） |
| 同上 | 同上 | `crl_same_name_issuers_within_one_chain_fail_closed` | `new anchor only (inbound): Err(… BadSignature)`（断る理由が変わる） |

## 確かめたこと（1 回目の見直しの後）

- コードの先頭は 8bf71ee8（その後のコミットは文書だけ）。
- clippy（`full`）50977237888・clippy（`full,mesh-istio,mesh-linkerd`）50977248837・doc（`--no-default-features --features
  full,api,mesh-istio,mesh-linkerd`）50977258646: 成功。
- 単体の全部（`full,mesh-istio,mesh-linkerd`）50976859064: 1917 passed・0 failed・1 ignored。
- 20 回（`mesh::identity`・`x509_san`・`fuzz_api`）: epoll 無し 50977547012・有り 50976867707。どちらも 20 回とも通過。
- `mesh_istio_fixtures` 50977556213: 4 件通過。
- 途中の失敗: 50975317165（`crl_certificate_without_authority_key_id_fails_closed`。鍵を発行者の証明書と比べるようにして、断って
  いた組が正しく判定されるようになったため。試験を新しい振る舞いに書き換えた）。
- 変異（入れない枝 `probe/f379-r2a`〜`r2d`）:

| 枝・実行 | 変異 | 落ちた試験 | 文 |
|---|---|---|---|
| r2a 50976406306 | 2 回目の検証に示された全部を渡す（`&used` → `intermediates`） | `crl_same_key_intermediates_are_judged_by_their_own_lists` | `complete first (inbound): Ok(())`（失効した中間が通る） |
| 同上 | CRL 配布点の長さの上限を外す | `crl_long_distribution_points_are_compared_after_the_signature` | `2 comparisons with 100 more names`（偽の証明書を突き合わせる） |
| r2b 50976415967 | 配布点を URI だけで比べる | `crl_unverifiable_distribution_point_match_fails_closed` | `directory name (inbound): Ok(())` |
| 同上 | 鍵を検査する証明書の authority key id と比べる | `crl_key_is_matched_against_the_issuer_certificate` | `other akid (inbound): Ok(())` |
| r2c 50976426076 | reasons・cRLIssuer・相対の配布点を「合わない」にする | `crl_unverifiable_distribution_point_match_fails_closed` | `reasons (inbound): Ok(())` |
| 同上 | 発行者の候補の最初の 1 つで決める | `crl_key_is_matched_against_the_issuer_certificate` | `unrelated certificate with the issuer name (inbound): Ok(())` |
| r2d 50976877875 | onlyContainsUserCerts・onlyContainsCACerts を見ない | `crl_user_only_and_ca_only_lists_apply_to_their_certificates` | `CA-only list, leaf (inbound): Err(… UnknownRevocationStatus)` |

- ファジングのターゲット `crl_scope` のビルドと実行は未確認（dev-check は fuzz のクレートを作らない）。

## 関連

- [F-377](F-377-mesh-certificate-revocation-lists.md)・[B-711](../bugs/B-711-mesh-crl-same-name-issuers-refused.md)

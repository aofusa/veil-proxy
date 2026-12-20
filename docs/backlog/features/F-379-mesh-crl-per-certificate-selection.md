# F-379: メッシュの失効リストを、証明書ごとに BoringSSL（Envoy）と同じ規則で選ぶ

**状態: 未着手（2026-12-20 起票。[F-377](F-377-mesh-certificate-revocation-lists.md) の 3 回目の見直しで分けた。チケットだけ）**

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

## 案

- rustls の `WebPkiClientVerifier`・`WebPkiServerVerifier` は失効リストの並びを組み立ての時に固定し、ハンドシェイクごとに変え
  られない。rustls-webpki の公開の API は、検証のたびに失効リストの参照の並びを渡せる（`RevocationOptionsBuilder::new` は
  `&[&CertRevocationList]` を取り、`EndEntityCert::verify_for_usage` がそれを使う）。そこで、veil の検証器（`MeshClientVerifier`・
  `MeshServerVerifier`）が失効リストのある信頼アンカーでは rustls-webpki を直接呼び、検証のたびに、示された連鎖（葉と中間）の
  各証明書について上の規則で 1 つ選んだ失効リストの参照だけを並べて渡す（各証明書の発行者の名前ごとに、選んだもの 1 つ。webpki
  の `find` はそれを取る。範囲の外しか無い証明書は、その発行者の失効リストを渡さないので失効の状態が分からずに断る）。
- 解析は適用の時に 1 回（`OwnedCertRevocationList` と、選ぶための印: 発行者の名前・IDP の配布点の名前・authority key id・
  `thisUpdate`・`nextUpdate`。木の中の DER の読み手〈`x509_san`〉で読む）。ハンドシェイクでは、証明書の発行者の名前・CRLDP・
  authority key id を DER から読み、表から選ぶ。
- 費用: 失効リストの無い信頼アンカーの経路は変えない。失効リストのある経路は、今も rustls がハンドシェイクごとに参照の `Vec` を
  1 つ確保するので、それを veil の側で作る（確保の数は同じ。連鎖の長さ程度の固定の配列にできれば 0）。証明書の拡張を読む分の
  CPU が足される（失効リストの署名の確かめ〈約 50 µs〉に比べて小さい）。ロック・共有の書き込みは増えない。
- 依存: rustls-webpki はロックに在る（rustls が使う）が、veil の直接の依存ではない。直接の依存にするか（新しいクレートは増えない）、
  rustls の公開の API で同じことができないかは、作業のときに所有者が決める。rustls の名前の検査の順への依存
  （`crl_server_verifier_checks_name_last`）は、直接呼ぶなら veil の側で名前を最後に見る形に置き換わる。
- B-711 の案（鍵ごとの検証器の組と、失効リストの署名の誤りのときだけ次を試す）は、この形にすれば要らなくなる（authority key id で
  選ぶ）。B-711 を先に入れたなら、この作業で外す。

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

## 関連

- [F-377](F-377-mesh-certificate-revocation-lists.md)・[B-711](../bugs/B-711-mesh-crl-same-name-issuers-refused.md)

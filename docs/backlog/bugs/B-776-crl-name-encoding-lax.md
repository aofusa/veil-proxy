# B-776: 失効リストの選び方が、名前の符号化の違いで緩くなる（Envoy が断る失効済みの証明書を通し得る 2 か所）

**状態: 修正済み（2026-12-22、fix/v0120-b776-p5）**。優先度 P2（セキュリティ）。
[F-379](../features/F-379-mesh-crl-per-certificate-selection.md) の 2 回目の見直しで、コードの読みで見つかった。

## 事象

Envoy（BoringSSL）は名前を `X509_NAME_cmp`（文字列の型・ASCII の大文字と小文字・空白を揃えた形）で比べる。veil は DER の
バイトの一致で比べた。同じ CA が名前を違う符号化で書くと、Envoy が断る失効済みの証明書を veil が通した。

- **S1: 失効リストの発行者の名前**（`src/mesh/crl.rs` の `choose` が、証明書の発行者の名前のバイトで表を引く）。CA の主体と葉の
  発行者が UTF8String で、古い全体の失効リスト（発行者も UTF8String・期限内）は葉を載せず、新しい失効リスト（同じ鍵・発行者は
  PrintableString）が葉を失効にしている。新しい方は別の表に入って見えず、古い方で葉が通る。失効リストの発行者の名前を CA の
  証明書から写さずに組み直すツール（Go 1.19 より前の `CreateRevocationList` など）を、別のツールで作った CA と混ぜると起き得る。
- **S2: 配布点の directoryName**（`src/x509_san.rs` の `crldp_matches`）。失効リストの issuingDistributionPoint が {URI,
  directoryName（UTF8String）}、証明書の配布点が directoryName（PrintableString）だけで、期限内の古い全体の失効リストが同居すると、
  新しい失効リストが範囲の外とされ、古い方で通る。

どちらも失効リストを出す CA の側の構成でだけ起き、接続の相手からは起こせない。F-379 の前の木でも起きる（退行ではない。
失効リストの検査は未リリース）。

直す前の木（c9167840）に試験だけを足した `probe/b776-red` で再現した（dev-check 51024239100）: S1 は `revoked, "crl enc" (inbound):
Ok(())`、S2 は `printable (inbound): Ok(())`。

## 直し

- **名前の緩い比べ**（`x509_san::names_may_match`）: 2 つの名前が「違うと言い切れる」ときだけ偽を返す。確保・再帰をせず、長さに
  比例した時間で終わる。BoringSSL（boring-sys 4.22.0 に同梱の `x_name.c` の `asn1_string_canon`）と比べて:

  | 名前の部分 | BoringSSL | veil |
  |---|---|---|
  | UTF8String・ASCII の PrintableString と IA5String | UTF-8 に直し、ASCII の小文字に揃え、前後の空白を除き、間の空白の連なりを 1 つにして比べる | 同じ（空白の 6 文字も同じ。ASCII でない UTF8String もバイトで決まるので同じ） |
  | BMPString・UniversalString・TeletexString・ASCII でない PrintableString と IA5String | UTF-8 に直して同じに比べる | 直さない。同じかもしれない |
  | そのほかの型 | 型と中身のバイトで比べる | 同じかもしれない |
  | 属性が 2 つ以上の RDN | 並べ替えて比べる | 並べ替えない。同じかもしれない |
  | RDN の数・属性の種類（OID） | 違えば違う | 同じ |
  | 読めない DER・空の RDN | 証明書・失効リストを読めない・読み飛ばす | 名前の全体を、同じかもしれないとする |

  「同じかもしれない」部分があっても、ほかの部分が違うと言い切れれば、名前は違う（読めない DER を除く）。指示の案（ASCII だけの
  文字列を比べ、ASCII でないものは全部「同じかもしれない」）と違い、ASCII でない UTF8String どうしは比べる: BoringSSL と同じ結果に
  なり、「同じかもしれない」とすると、日本語の名前で分けた配布点（`配布点 1`・`配布点 2`）の証明書を余計に断る。
- **S1**: 適用の時に、発行者の名前がバイトは違うが同じかもしれない表どうしへ、相手の失効リストの印（中身の無い `List`。`crl` が
  `None`）を入れる（`mark_name_clashes`）。ハンドシェイクの表の引きは今までどおり 1 回。範囲と鍵の合う、今有効な最も新しいものが
  印なら、失効の状態が分からないとして断る。発行の時刻が同じなら印を先にする（断る側）。印は中身を持たないので、rustls-webpki に
  渡すことは型の上でできない。信頼アンカーの中身が変わったときに `warn!` を 1 行出す（失効リストの番号の組は最初の 1 つ）。拒否
  （NACK）にはしない: 前の失効リストのままになり、新しい失効が効かない。
- **S2**: 配布点の directoryName と、発行者からの相対の名前を `names_may_match` と同じ規則で比べる。
- **署名を確かめる前の費用**（同じ見直しの指摘）: CRL 配布点の長さの上限 1 KiB を、証明書ごとでなく、示された証明書の全部の
  合計で数える（`MAX_UNVERIFIED_CRLDP`）。

### この直しで厳しくなること

発行者の名前の符号化の違う失効リストが、範囲の合う最新のものである間、その CA の証明書は失効していなくても断られる（Envoy は
失効リストを使えるので通す）。名前がバイトの上で同じ失効リストを新しく出せば直る。ガイドの「Envoy との差」に書いた。

### 費用

- ハンドシェイク: 確保・ロックは増えない。増えるのは、`Selection::lists` の `Option` の確かめが発行者ごとに 1 つ、配布点の長さの
  足し算が証明書ごとに 1 つ、`crldp_matches` でバイトの違う directoryName どうしを比べるときだけの読み（URI だけの配布点では、
  種類の確かめ 1 つ）。
- 適用: 発行者の名前の種類の数の 2 乗の比べと、印の複製（名前がぶつかったときだけ）。時間は測っていない。

## 残り

- 発行者の名前の符号化が違う失効リストを使うには、rustls-webpki が名前を揃えて比べる必要がある（直していない。断る側）。
- 緩い側に残る差は F-379 の「残る差」の 2 つ（authorityCertIssuer と番号・信頼アンカーの cRLSign）。

## 試験

- `mesh::identity::tests::crl_newer_list_with_a_differently_encoded_issuer_is_not_ignored`（S1。型・大文字と小文字・空白、ファイルの
  両方の順、同じ時刻、期限切れ・範囲の外・別の鍵の印、名前の違う CA、警告の番号）
- `crl_differently_encoded_directory_name_is_not_out_of_scope`（S2。相対の名前と、`{URI, CN=p 1}`・`{URI, CN=p 2}` の普通の分割も）
- `crl_distribution_point_limit_counts_all_presented_certificates`（合計の上限）
- `x509_san::tests::names_differing_only_in_encoding_may_match`（緩い比べの表）、`crl_selection_scopes_are_read` に行を足した
- ファジングの `crl_scope`（`fuzz_api::crl_scope_smoke`）に、比べの対称と、揃えた名前どうしが合うことを足した

## 確かめたこと（GitHub の dev-check）

@@RUNS@@

## 確かめていないこと

- Envoy を動かしての比べ（BoringSSL はソースを読んだだけ）。
- ファジングのターゲット `crl_scope` のビルドと実行（dev-check は fuzz のクレートを作らない。入口の関数は単体の試験で通した）。
- 時間（ハンドシェイク・適用）と常駐。

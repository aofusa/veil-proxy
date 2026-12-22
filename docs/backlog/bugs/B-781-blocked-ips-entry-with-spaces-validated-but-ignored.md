# B-781: `security.blocked_ips` の項目に前後の空白があると、検証は通るのに遮断されない（黙って捨てられる）

**状態: 直した（2026-12-22。fix/v0120-b781-blocked-ips-whitespace）**。優先度 P2。

## 見つけた所

F-391 の R1 の見直し（2026-12-22。コードの読み。確信は高）。`validate_ip_list` は `trim()` してから検証するが、
`set_global_blocked_ips` は trim せずに読み、読めない項目を黙って捨てる。`" 203.0.113.0/24"` は検証を通り、遮断しない。
VDS では ACK され、状態の表示にも「効いている」と出る。ファイルの設定でも同じ。

## 案

検証と適用で同じ読み方を使う（1 つの関数で、検証が通ったものは必ず適用される）。適用の側で読めない項目が
残ったら、黙って捨てずに誤りにする。同じ形（検証と適用で読み方が違う）が、`allowed_ips`・`denied_ips`・`trusted_proxies`・
メトリクスの `allowed_ips` に無いかを点検する。

## 確認

空白つきの項目で遮断されること（単体と E2E）。変異で赤。F-339 の表に 1 行（守りが効いていなかった設定が効くようになる）。

## 直し（2026-12-22）

- 票の読みは再現した（直す前の木で、単体・VDS の適用・E2E が赤）。
- 項目 1 つを読む `CidrRange::parse_entry`（前後の空白を落として読む）を、検査（`validate_ip_list`）と適用
  （`set_global_blocked_ips`・`IpFilter::from_lists`）で使う。一覧を読む `parse_ip_list` は読めない項目を誤りにする。
- `set_global_blocked_ips` は `io::Result` を返し、読めない項目があれば一覧を変えない。読み込みでは、プロセス全体の値を
  書き換える最初（`own_headers.commit()` の前）に呼ぶので、誤りのリロードは何も変えない（起動は失敗・VDS は NACK）。
- 誤りの文は値を写さず、何番目の項目かだけ（B-801。前は検査の文が値を入れていた）。
- `conditions.source_ip`: 読み込み（`resolve_routes`）で `normalize_ip_list` が、検査の読んだ範囲そのものの標準の表記に
  書き直す（`/` の有無は保つ）。照合の経路のコードは変えていない。

## 同じ形の点検

| 一覧 | 検査の読み方 | 適用の読み方 | 食い違い | 扱い |
|------|--------------|--------------|----------|------|
| `[security] blocked_ips` | `validate.rs` の `validate_ip_list`（trim + `CidrRange::parse`） | `runtime_state.rs` の `set_global_blocked_ips`（直す前は trim 無し・黙って捨てる） | あり（遮断しない） | 直した |
| ルートの `allowed_ips`・`denied_ips` | 同上 | `net_policy.rs` の `IpFilter::from_lists`（trim） | なし | `parse_entry` にそろえた（動きは同じ） |
| ルートの `trusted_proxies` | 同上 | `net_policy.rs` の `is_trusted_proxy`（trim。最初の要求で作る） | なし | 変えていない |
| `conditions.source_ip` | 同上 | `routing/mod.rs` の `add_cidr`・`upstream.rs` の `matches_cidr`（`IpAddr` の解析） | あり（先頭の 0 の IPv4・IPv4 射影の CIDR・`/255` は当たらない。空白は、候補の経路では当たり、キャッシュの当たりの確かめだけが外れて評価し直していた） | 直した（読み込みで表記をそろえる） |
| `[prometheus] allowed_ips` | 無い | `prometheus.rs` の `is_ip_allowed`（要求ごと。trim 無し） | 検査が無い。読めない項目は許可されない（閉じる側） | 直していない（検査を足すと通っていた設定が断られる） |
| `[admin] allowed_ips` | 無い | 同上（管理 API の側） | 同上 | 直していない |

xDS（メッシュ）の CIDR は設定の文字列でなく protobuf の値なので対象外。

## 指示書の前提との違い

タブ・改行・全角の空白は「読めないまま」ではない。`str::trim` はどれも落とすので、直す前から検査を通っていた
（`blocked_ips` では検査だけを通って効かなかった）。断る側には倒さず、適用でも同じに読む。空白でないゼロ幅の文字
（U+200B）や、`/` の前後の空白は、検査も適用も断る。

## 確かめ

- 赤（直しの前の木 05d22ad9）: dev-check 51053984800（単体 2 件）・51053976159（E2E 3 件）。
- 直した後: 足した試験を両バックエンドで 20 回（単体 51054807386・51055276898、E2E 51054814562・51055458279）。
  `config::`・`vds::` の単体 268 件（51057592698）。Windows の単体（51056741297）。clippy は `full`（51054800529）・
  `full,epoll`（51055154223）・feature なし（51055649129）・1.96.0（51056284610）。`cargo doc`（51057025056）。
- 変異（適用の側の空白落としと `source_ip` の表記そろえを外す。`probe/b781-mut`）: E2E 3 件が赤（51055527655）、単体 2 件が
  赤（51056276449。`203.0.113.5` が遮断されない・`padded blocked_ips entries are not in effect`）。
- 既存の B-779 の試験は、`blocked_ips` の値がエスケープされて誤りの文に出ることを期待していたので、値が出ないことを
  確かめる形に直した。

## 確かめていないこと

macOS・BSD、性能（要求・受理の経路のコードは変えていない）。空白の付いた項目での HTTP/3・L4 の遮断の E2E（一覧は全部の
リスナーで同じ 1 つ）。F-339 の表の (b) の「`[::]` で受けた IPv4 の接続元には当たった」は v0.11.0 のコードの読みによる（`CidrMatcher::get_candidates`
が接続元を `to_canonical` しない。直しは未リリースの B-379）。v0.11.0 を動かしての確認はしていない。

## 2 巡目（独立の見直しと、設計の決定）

見直しで、1 巡目の直しが `conditions.source_ip` に「前は不一致 → 後は一致」を作ると分かった（先頭の 0・`+`・`/255`・
IPv4 射影の CIDR・`::ffff:0:0/96`）。この条件を許可に使うルートでは、更新だけで通る接続元が増える。

決めたこと: 読み手で解釈が割れる書き方（先頭の 0・符号・長すぎる接頭辞・`/255`）は、そろえて読まず、読み込みで断る。
先頭の 0 は 8 進と読む実装があり、`/255` は内部の印との衝突で、書いた人の意図が定まらない。IPv4 射影の CIDR は意味の
とおり IPv4 の範囲として読み、文書に書く。

- `CidrRange::parse`: IPv4 は std の `Ipv4Addr` の解析、接頭辞の長さは数字だけ（1〜3 桁・先頭の 0 なし）でアドレスの長さ
  以下。全部の IP の一覧に掛かる。上の「同じ形の点検」の表の `source_ip` の「先頭の 0・`/255` は当たらない → そろえる」は、
  「設定の誤り」に変わった。ルートの 3 つの一覧と `blocked_ips` で 10 進として効いていた先頭の 0 の項目も誤りになる。
- `IpFilter::from_lists`: `denied_ips` に読めない項目が 1 つでもあれば全部拒否する（`allowed_ips` は `::/128`）。
- 読む関数の製品の呼び出し元は、`parse_ip_list`（検査と `set_global_blocked_ips`）・`normalize_ip_list`（`resolve_routes`）・
  `IpFilter::from_lists`・`is_trusted_proxy`。`IpFilter`・`trusted_proxies` は検査（`validate_config`）を通った一覧から作る。
  メッシュの `CidrRange` は protobuf の別の型。
- リポジトリの中の設定の例・試験の治具・E2E・Helm の値・文書に、断られる書き方は無い（`git grep`。今回の試験の断る表を
  除く）。
- 大域の一覧を書く単体は `trust_store::DEFAULT_TEST_LOCK` を取る。
- 2 巡目の確かめ（8f19dfb3）: 足した・直した単体 8 件 × 20（51063155537）、`config::`・`trust_store` × 20（51063161493）、
  `config::`・`vds::`・`net_policy` の単体（`full` 51064129974・`full,epoll` 51063624319）、E2E 13 件（51063631567）、Windows
  の単体（51064139965）、clippy `full`（51063166985）・feature なし（51064209004）・1.96.0（51064559041）、doc
  （51064569492）。文法を元へ戻す変異（`probe/b781-mut2`。51063641293）は 4 件が赤。
- 回していない: `source_ip` を使う `tests/e2e_tests`（`e2e_setup.sh` の環境が要る）、macOS・BSD、性能。

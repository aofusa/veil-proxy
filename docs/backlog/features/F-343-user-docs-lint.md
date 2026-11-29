# F-343: 利用者向けの文書の検査（チケット番号・リンク・アンカー・日英の対）を足す

**状態: 完了（2026-11-29、feat/v0120-docs-cleanup。2026-11-27 起票。親は [F-339](F-339-v0120-user-docs-review.md)）**

## 背景

- Rust の文字列は `tools/lint/check-messages.py`、rustdoc と Python の文書は `tools/release/check-docs.sh`、ガイドの設定の例は
  `tools/lint/check-guide-configs.py`（CI は移行ガイドの英日だけ）が見ている。Markdown の文書そのもの（リンク・アンカー・
  チケット番号・日英の対）を見るものは無い。
- そのため、無いファイル・無い見出しへのリンク（[B-505](../bugs/B-505-user-docs-factual-errors.md) の 6 件）と、利用者向けの文書の
  チケット番号（2026-11-27 の main で `docs/guide/` の 58 本に 458 個、`SECURITY.md` に 8 個、`examples/config.toml` に 136 個、
  `contrib/config/config.toml` に 31 個。合わせて 633 個）が入り込んだ。
- 外部の指摘の C-18（直した後の横断の検証）を、手で 1 回やるのではなく CI に置く。

## 改修案

1. `tools/lint/check-user-docs.py`（Python 3 の標準ライブラリだけ。cargo もビルドも要らない）。
   - 対象: `README.md`・`docs/readme/*.md`・`SECURITY.md`・`docs/guide/**/*.md`・`examples/config.toml`・`contrib/config/config.toml`
     （F-341 で残すと決めたとき）。公開・配布される文書（crates.io に出る `crates/README.crates-io.md`・`crates/veil-build/README.md`・
     `crates/veil-kit/README.md`、配布物と登録所に出る `packaging/archive/README.md`・`packaging/container/dockerhub.md`・
     `packaging/homebrew/tap-README.md`・`packaging/defaults/www/quickstart.html`。今はどれも番号 0）と、F-339 の決めること 5 で直した文書も、
     検査 1・5 の対象にする（`check-docs.sh` は rustdoc と Python の README・docstring だけを見る。`crates/veil-python*/README.md` はそちらに任せる。
     Gemini の ans-02）。相対リンクだけは、利用者向けの文書から指される開発者向けの文書（`tools/*/README.md`・
     `crates/*/README.md`・`packaging/README.md`・`docker/README.md`）も見る。
   - 検査:
     1. チケット番号（`(?<![A-Za-z0-9_])[FB]-[0-9]+(?![0-9])`。設定の例のコメントも利用者に見えるので、コードブロックの中も見る）。
     2. 相対リンクの先が **git の追跡下に**ある（`git ls-files` で見る。`docs/artifacts/` は手元にはあるが `.gitignore` で除かれ、
        GitHub に無いので、ファイルがあるかだけを見ると手元で通ってしまう）。ディレクトリへのリンク（例: `../../tools/perf/`。利用者向けの
        文書に 65 本）は、その下に追跡下のファイルがあれば在るとみなす。`http(s):`・`mailto:` は見ない（下の 7 を除く）。
     3. `#アンカー` が、GitHub の見出しの規則（小文字にし、Unicode の L・M・Nd・Nl・Pc〈`_`〉と空白・`-` 以外を落とし、空白を `-` にする。
        全角の `（）`・`「」`・`・` は落ち、`ー` は残る。同じ見出しの 2 つ目からは `-1`・`-2`。インラインのコードは中身を残す〈`<n>` は `n`〉）か
        `<a id="…">` で、先の文書にある。GitHub と合わせるための細かい規則（Gemini の ans-02 と Claude Code の検証）: 見出しの文字列は先に
        Markdown のインラインを展開する（`[文字](URL)` は文字だけ、強調の `*`・語の境界の `_` は外す。`tcp_proxy` の `_` は残す。今ある例:
        `migration-nginx.md:143,171,274`・`migration-envoy.md:108` の `*(tested)*`、日 `*（試験済み）*`）。コードの外の HTML のタグ（`<a id>`・
        `<kbd>` 等）は除く。記号を落とした後の空白は 1 文字ずつ `-` にし、続いた `-` を 1 つにまとめない（`A — B` は `a--b`）。見出しを集める
        ときはコードブロックの中の `#` の行を除く。リンクの側の `#…` は `urllib.parse.unquote` で戻してから比べる。
     4. `docs/guide/X.md` と `docs/guide/ja/X.md` が対になっている（片方だけのファイルが無い）。
     5. 利用者向けの文書が `docs/artifacts/`（git の管理外で GitHub に無い）・`docs/backlog/` を指さない。リンクの先だけでなく本文・
        コードの表記のパスも見る（今の 26 行はどちらもリンクではなく表記）。台本の出力先として残す表記（F-340 で「手元に書く」と書き換える
        `library.md:823,1421` 等）は許可リストに置く。
     6. （報告だけ。厳しいモードでも失敗にしない）設定の例のキーの置き場所: ガイドの ```toml（断片を含む。`tomllib` で読めたもの）の
        「表とキー」の組が、`examples/config.toml` に出てくるか（コメントの `# [表]`・`# キー =` も数える）。veil は知らないキーを
        黙って無視し、`veil -t` も通るので、置き場所の誤り（B-505 の `[wasm.defaults]` の表）は他の検査では見つからない。
        ヒューリスティックなので、出たものは人が確かめる。誤検出を減らす規則（Gemini の ans-02 の試走では、これが無いと 137 組が出て本当の
        誤りが埋もれる）: (a) `[package]`・`[dependencies]`・`[patch.*]`・`[lib]`・`[profile.*]` を含む ```toml（`Cargo.toml` の例。`library.md`・
        `library-kit.md`・`wasm.md`）は除く。(b) 利用者が名前を付ける表（`[upstreams."<名前>"]` とその下の表）は `upstreams.*` にまとめ、キーが
        自由なマップ（`[route.conditions.header]`・`query`・`[route.jwt.require_claims]`・`[route.security.add_request_headers]`・
        `add_response_headers`・`[route.module_configuration.<名前>]`・`[wasm.modules.configuration]`・`[wasm.modules.data_files]`）は親の表までを見る。(c) `examples/config.toml`
        から組を集めるときは、`#` の重なり（`#   # キー =`）・引用符の付いた表の名前（`# [upstreams."weighted-pool"]`）・インラインの表
        （`split = [{ upstream = …, weight = … }]`。`servers = [` のように複数の行にまたがるものも）を読み、同じ型の表（`[compression]`・`[route.compression]`・`[http3.compression]`）は同じ
        キーの組として扱う。(d) `examples/config.toml` 自身も見る: 同じキーが他の所では親の表にあるのに、子の表の見出しの後ろに置かれているもの
        （コメントを外すと子の表に入って黙って無視される。Gemini の ans-03 の試走で B-505 の 3 か所〈`gso_gro_enabled`・`https-pool` の
        `health_check`・`[wasm.modules.configuration]`〉が出た）を報告する。
     7. リポジトリのどこか（`src/`・`deploy/`・`packaging/`・`tools/`・`crates/`・`docs/releases/` 等。記録の `docs/backlog/`・`docs/history/` は除く）にある
        `https://github.com/aofusa/veil-proxy/(blob|tree)/main/…` の絶対 URL の先のファイル（git の追跡下）とアンカーがある（2026-11-27 に 65 個〈`docs/guide` 47・`examples` 9・`packaging` 6・`docs/perf` 2・`LICENSE-MIT` 1〉、2026-11-28 の F-340・F-341 の後は 64 個〈`docs/guide` 46〉。
        すべて解決する。相対リンクの検査では見えず、F-339 の「外から指される見出し」をここで守る）。変数で組み立てた URL
        （`$REPO/blob/main/…`）は見ない（今それが指すアンカーは他の URL も指すので困らない）。
     8. （報告だけ）経緯の言い回しを出す。大文字と小文字を区別せず、段落（箇条書きは 1 項目、表は 1 行）を 1 行につないでから照合する
        （`Earlier` / `versions always did this.` のように改行で分かれる句を拾う。`performance.md:203-204`）。言い回しは手元の `docmetrics.py` の
        HIST_EN・HIST_JA（F-339 の「経緯」の列を出した正規表現）に揃える。英: `(before|until|since|up to|prior to) v?[0-9]+\.[0-9]`・
        `(before|after) [FB]-[0-9]`・`pre-v?[0-9]`・`as before [0-9]`・`versions? before`・`earlier versions?`・`older versions?`・`no longer`・
        `used to `。日: `v?[0-9]+\.[0-9]+(\.[0-9]+)?\s*(より前|以前|まで|から)`・`以前の版`・`以前は`・`以前の`・`までは`・`より前`・`かつて`・`従来`。
        版の付かない言い方（`before 0.11.0`〈`wasm.md:318`〉・`as before 0.10`〈`library.md:274`〉・`pre-v0.8.0`〈`configuration.md:174`・
        `routing.md:702`〉）も拾う。誤検出（`より前段`・`より前に適用`・`クエリより前`・`32 バイトまでは`・`used to resolve`・`works on earlier
        versions`〈カーネルの版。`tls.md:107`〉・一般の言葉としての「従来の」）と、残す廃止の注記（`routing.md:669` の「Deprecated since v0.11.0
        and ignored」・`protocols.md:330` の「options of older versions are deprecated and ignored」）は許可リストに置き、試験にも同じ例を足す。
     9. （報告だけ）日本語の文末の数（敬体・常体・体言止めを段落・箇条書き・表のセルに分けて数える。数え方は F-342 の
        `ja_style_count.py`〈手元の試作。`docs/artifacts` は git に無いので、この検査に取り込む〉）。F-342 の受け入れに使う。
     10. （報告だけ）英日の構成: ファイルの対ごとの見出しの数と並び（今ずれているのは `protocols.md` だけ。日 22・英 18。F-341 の 4 で揃える）、
        `configuration.md` の既定値の表のキーの組（1 列目のバッククォートの中のキー名だけで比べる。今は日本語版が 2 行少なく、欠けは B-505 の
        `[logging] app_file_path`・`error_file_path` の 2 行。キーの無い説明の行〈英 `:56`・日 `:54`〉は比べない）。外部の指摘の C-18 の手順 4（見出しの構成と
        既定値の表が英日で 1 対 1）を CI で見る。
   - `--report` は見つけた数をファイルごとに出して終了コード 0（F-340 の途中で使う）。既定は見つかれば `ファイル:行: 理由` を出して 1。
   - `--headings <git の参照>`: 日本語版の見出しの文言がその参照から変わっていないかを出す（F-342 の文体の回で見出しを変えないため。
     F-340・F-341 で見出しを変えたものは、そのコミットを参照にして確かめる）。
2. `tools/lint/test_check_user_docs.py`（`test_check_messages.py` と同じ形）: 見出しの slug（全角の括弧・`・`・インラインのコード・
   重複の `-1`・強調の `*(tested)*`・リンクの見出し・続いた `-`・コードの外の HTML のタグ・パーセントで符号化したアンカー）、`<a id>`、
   コードブロックの中のリンクと `#` の行を見ないこと、チケット番号の境界（`GHSA-…`・`B-tree`・`UTF-8` を拾わない）、検査 8 の誤検出と許可リストの例。
3. CI: `.github/workflows/ci.yml` の `messages` の job（`check-messages.py` が走る job）に試験と検査を足す。最初は `--report` で入れ、
   B-505・F-341・F-340 が終わった後に厳しいモードへ切り替える（F-339 の子の表の順）。

## 受け入れ条件

- 今の main（a8d0cccc）で `--report` が B-505 のリンク切れ 6 件と、上の数のチケット番号を出す（手元の試作:
  `docs/artifacts/v0120-docs/verify/linkcheck-before.txt` と同じ結果）。検査 6 は、置き場所を
  誤ったキーの ```toml（例: `[wasm.defaults]` の下の `interpreter`）を試験で出す（B-505 の `wasm.md` の誤りは Markdown の表の中なので
  この検査では見つからない。表は B-505 で人が直す）。
- B-505・F-341・F-340 の後に既定（厳しい）のモードが通り、CI で回る（報告だけの検査 6・8・9・10 は失敗にしない。検査 8 は許可リストの外で 0）。
- 試験が通る。

## 関連

- 親: [F-339](F-339-v0120-user-docs-review.md)。同じ考えの検査: [F-241](F-241-docsrs-english-only.md)（`check-docs.sh`）、
  [F-242](F-242-english-only-log-messages.md)（`check-messages.py`）、[F-255](F-255-migration-guides-nginx-envoy.md)（`check-guide-configs.py`）。

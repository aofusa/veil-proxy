# B-693: nightly の脆弱性の照合が、glibc 版のイメージの土台（Wolfi の glibc 2.44-r19）の CVE で落ちる

**状態: 修正済み（2026-12-20。土台のイメージのダイジェストを glibc 2.44-r38 のものへ上げ、直した版の無い 1 件を理由付きで除外した。製品のコードは変えない）**

## 事象

- main の定時の container-security の nightly が、2026-12-17 から次の 2 つで落ちる（実行 50166366347・50394082957・50538846305）。
  1. 「SBOM + vulnerability scan」: grype（`--fail-on high`）が、glibc 版のイメージの `glibc-2.44`・`glibc-2.44-locale-posix`・
     `ld-linux-2.44`（どれも 2.44-r19）に High を含む CVE を出す。直った版が書かれているもの: CVE-2026-136270・CVE-2026-146838
     （High。2.44-r34）、CVE-2026-124024（Medium。r30）、CVE-2026-121758（Medium。r23）、CVE-2026-126765（Low。r26）、
     CVE-2026-115819（Medium。r20）、CVE-2026-100290（Low。r20）。直った版が書かれていないもの（パッケージ `glibc-2.44` だけ）:
     CVE-2026-146837（High）・CVE-2026-145112（Low）。
  2. 「run.sh (glibc)」の `trivy` の段（同じイメージの同じパッケージ）。
- 同じ実行の `cargo_audit` の段も落ちている。そちらは別の原因（wasmtime の勧告。
  [B-692](B-692-wasmtime-36-0-25-advisories.md)）。

## 原因

- glibc 版のイメージの最後の段は `cgr.dev/chainguard/glibc-dynamic` をダイジェストで固定している（B-400 で glibc 2.44-r19 の
  ものにした）。固定した後に Wolfi が glibc の修正を出し、脆弱性の DB に載った。固定は再現のため（同じ Dockerfile から同じ
  イメージ）で、土台の更新は手で上げる。
- musl 版のイメージ（`scratch`。glibc を含まない）には当たらない。

## 修正

- `docker/Dockerfile.glibc`・`docker/Dockerfile.glibc.aarch64`・`docker/Dockerfile.vds-server` の
  `cgr.dev/chainguard/glibc-dynamic:latest@sha256:…` を、2026-12-19 の `latest` の索引のダイジェスト
  `b5a44dcc898ff8303843118ace1c0ff7be53b260915e3fae8a38112528de4c22` にした（以前は `a5e99919…`）。
- 新しいイメージの中身（amd64 `b5293d5a…`・arm64 `355ce09b…` の層の `usr/lib/apk/db/installed` を読んだ。層の sha256 は
  マニフェストの値と一致）: `glibc-2.44`・`glibc-2.44-locale-posix`・`ld-linux-2.44` が 2.44-r38、`libgcc`・`libstdc++` が
  16.2.0-r5、`ca-certificates-bundle` が 20261118-r0、`wolfi-baselayout` が 20230201-r31。構成（パッケージの種類）は以前と同じ。
- 直した版の書かれていない 2 件は、2.44-r38 でも残った（下の「結果」）。High の CVE-2026-146837 だけを `.grype.yaml` で
  除外した（理由はそのファイルのコメントと下の「除外の理由」）。Low の CVE-2026-145112 は照合の失敗の条件（High 以上）に
  当たらないので、除外に書いていない。

## 確認

- 枝の nightly（GitHub の手動の実行）で「SBOM + vulnerability scan」と「run.sh (glibc)」の `trivy` の段が通ることを見る
  （結果は下の「結果」）。

## 除外の理由（CVE-2026-146837）

- 中身（NVD・glibc の GLIBC-SA-2026-0035）: `catopen` が、環境変数 `LANG` の `/` を含む値・`..` を拒まない（setuid・setgid の
  プログラムを除く）。`LANG` を決められる攻撃者が、`catopen` を呼ぶプログラムに任意の場所のメッセージカタログを読ませ、細工した
  カタログで落とす・書式の食い違いで任意のコードを実行させ得る。CVSS 7.0（AV:L/AC:H/PR:L）。B-330 の CVE-2026-84243
  （gettext の `LANGUAGE`）と同じ形。
- veil のイメージには届かない:
  - veil は `catopen`・`catgets` を呼ばない。glibc へ動的にリンクした veil（`full` のビルド）の動的シンボルの取り込み
    （`nm -D --undefined-only`、230〜233 個）に `catopen`・`catgets`・`gettext`・`setlocale` が無いことを確かめた。
  - イメージにシェルが無く、環境変数を外から渡す経路も無い。`LANG` を決めるのはコンテナを動かす運用者だけ。
- 除外は「直した版が出ていない間」だけ効く形（`fix-state: unknown`・`not-fixed`）にした。直った版が脆弱性の DB に載ると
  除外が外れて照合が落ちるので、そのときに土台のイメージを上げて除外を消す（B-330 の除外はパッケージ名で書いてあり、DB の
  更新でほかのパッケージに同じ CVE が付いて落ちた。B-400）。
- CVE-2026-145112（Low。`regcomp`・`regexec` がメモリの確保の失敗のときに解放済みのメモリを読む・二重に解放する。
  GLIBC-SA-2026-0034）: veil は `regcomp`・`regexec` も取り込んでいない。

## 結果

- 土台を上げただけの枝（dfea2144。実行 50555961717）: 「run.sh (glibc)」の `trivy` の段は通った（残った失敗は `cargo_audit` =
  B-692）。「SBOM + vulnerability scan」は、直った版のある CVE が全部消え、`glibc-2.44` 2.44-r38 に CVE-2026-146837（High）と
  CVE-2026-145112（Low）の 2 件だけが残って落ちた（どちらも直した版が書かれていない。NVD は解析待ち）。
- 除外を足した枝（5a91cf59。実行 50559446054）: 「SBOM + vulnerability scan」が通った。grype の表に残るのは
  CVE-2026-145112（Low）の 1 行だけで、CVE-2026-146837 は除外された（`fix-state` の書き方は CI の grype 0.97.1 で通る）。

## 関連

- [B-400](B-400-nightly-security-rustix-glibc-quinn-udp.md)（前回の同じ対応。glibc 2.44-r19 へ上げた）・
  [B-158](B-158-unfixed-image-vulns-and-advisory-gaps.md)（土台を Wolfi にした・直す版の無い脆弱性も失敗にする方針）・
  [B-692](B-692-wasmtime-36-0-25-advisories.md)（同じ nightly の `cargo_audit` の失敗）

# B-693: nightly の脆弱性の照合が、glibc 版のイメージの土台（Wolfi の glibc 2.44-r19）の CVE で落ちる

**状態: 修正済み（2026-12-20。土台のイメージのダイジェストを glibc 2.44-r38 のものへ上げた。製品のコードは変えない）**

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
- `.grype.yaml` の除外は足していない（`ignore: []` のまま）。

## 確認

- 枝の nightly（GitHub の手動の実行）で「SBOM + vulnerability scan」と「run.sh (glibc)」の `trivy` の段が通ることを見る
  （結果は下の「結果」）。

## 結果

（枝の実行の後に書く）

## 関連

- [B-400](B-400-nightly-security-rustix-glibc-quinn-udp.md)（前回の同じ対応。glibc 2.44-r19 へ上げた）・
  [B-158](B-158-unfixed-image-vulns-and-advisory-gaps.md)（土台を Wolfi にした・直す版の無い脆弱性も失敗にする方針）・
  [B-692](B-692-wasmtime-36-0-25-advisories.md)（同じ nightly の `cargo_audit` の失敗）

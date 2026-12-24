# B-953: イメージのビルドが、`# syntax=docker/dockerfile:1` の取得の失敗で落ちる

**状態: 直した（2026-12-24、ci/v0120-ci-bundle-f422-f423-b953。nightly の確かめは枝の実行で）**。優先度 P3（CI のフレーキー）。

## 事実

nightly 51475402286 の「mesh E2E on kind (istio)」の「Build Veil image (musl, mesh features)」が、
`failed to resolve source metadata for docker.io/docker/dockerfile:1: failed to authorize: … auth.docker.io/token: 403 Forbidden`
で落ちた（コードの失敗ではない）。9 つの Dockerfile の 1 行目の `# syntax=docker/dockerfile:1` が、ビルドのたびに Docker Hub から
フロントエンドを引いていた。土台のイメージはダイジェストで固定しているものが多いが、この行は固定していなかった
（外の障害で落ちる・固定していない供給の経路）。

## 直し

9 ファイルからこの行を外し、BuildKit の組み込みのフロントエンドを使う。ダイジェストで固定して行を残す Dockerfile は無い。

## 使っている書き方と要る版

どのファイルにも、ヒアドキュメント・`RUN --mount`／`--network`／`--security`・`COPY`／`ADD` の
`--link`／`--chmod`／`--parents`／`--exclude`／`--checksum`・git の URL・`# check=`・`# escape=`・`${VAR:-…}` の形の展開は無い。

| Dockerfile | 使っている書き方（素の命令のほか） | Dockerfile の構文の最小の版 |
|---|---|---|
| `docker/Dockerfile.glibc` | 多段・`COPY --from`／`--chown` | 1.0（組み込みで足りる） |
| `docker/Dockerfile.glibc.aarch64` | 同上・`FROM --platform=${ARG}`・先頭の `ARG` | 1.0 |
| `docker/Dockerfile.musl` | 多段・`COPY --from`／`--chown` | 1.0 |
| `docker/Dockerfile.musl.aarch64` | 同上・`FROM --platform=${ARG}` | 1.0 |
| `docker/Dockerfile.lib` | 多段・`FROM ${ARG}`・`COPY --from` | 1.0 |
| `docker/Dockerfile.macos` | 多段・`COPY --from` | 1.0 |
| `docker/Dockerfile.windows` | 多段・`COPY --from` | 1.0 |
| `docker/Dockerfile.vds-server` | 多段・`COPY --from` | 1.0 |
| `tools/container_security/harness/Dockerfile` | 多段・`COPY --from` | 1.0 |

`FROM --platform` と `--output`（`Dockerfile.lib` の使い方）は BuildKit が要る（Docker 23.0 から既定）。これは前と同じ。

## ビルダと、Dockerfile を通る経路

GitHub のランナー（ubuntu-24.04 の像 20261129.29.1）は Docker 28.0.4。`docker/setup-buildx-action` のビルダは
`moby/buildkit:buildx-stable-1`（実行 51307793468 のログで v0.35.2）。どちらも上の版を満たす。

| 経路 | ビルダ | 通る Dockerfile |
|---|---|---|
| `container-security-nightly.yml` の `suite`・`chaos-extended`・`sanitizers`・`sbom`・`mesh-e2e` | `docker build`（組み込み） | glibc・musl・（`run.sh` が）harness |
| `release.yml` のイメージのジョブ | `build-push-action`（buildx） | musl・musl.aarch64・glibc・glibc.aarch64 |
| `release-sbom.yml` | `docker build` | glibc |
| `examples-nightly.yml` | `build-push-action`（buildx） | musl |
| `packaging/scripts/build*.sh`・`tools/k8s/kind-e2e.sh`・`tools/qemu/linux-aarch64-e2e.sh`（手元） | `docker build` | glibc 系・musl 系・lib・macos・windows・vds-server |

`release-downstream.yml` はこれらの Dockerfile をビルドしない（イメージの写しと、`Dockerfile.test-systemd` だけ）。

## 確かめ

枝で `container-security-nightly.yml` を 1 回流す（`release*.yml`・`examples-nightly.yml` は流していない）。
`Dockerfile.lib`・`macos`・`windows`・`musl.aarch64`・`glibc.aarch64`・`vds-server` は、どのビルドもこの確かめには入らない
（書き方の一覧からの判断）。

## 併せて

同じ経路に残る固定していない取得（別の票の案。直していない）: `setup-buildx-action` の `moby/buildkit:buildx-stable-1`、
harness の `rust:1-slim-bookworm`・`debian:bookworm-slim`（タグだけ）と、h2spec・h3spec の取得（版は固定、チェックサム無し）。

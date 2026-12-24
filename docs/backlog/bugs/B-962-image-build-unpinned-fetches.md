# B-962: イメージのビルドの経路に固定していない取得が残る

**状態: 未着手（2026-12-24 起票）**。優先度 P3（CI の供給の経路）。

- 場所・領域: ツール・CI

## 事実

イメージのビルドの経路に残る、固定していない取得: `docker/setup-buildx-action` が立てるビルダの `moby/buildkit:buildx-stable-1`（`release.yml`・`examples-nightly.yml`・`release-downstream.yml`・`ghcr-page.yml`）、`tools/container_security/harness/Dockerfile` の土台 `rust:1-slim-bookworm`・`debian:bookworm-slim`（タグだけ）と h2spec・h3spec の取得（チェックサム無し）。B-953（`# syntax=` を外した）の続き。

## 確かめ方・案

ダイジェスト・チェックサムで固定する。CI の束の担当の案

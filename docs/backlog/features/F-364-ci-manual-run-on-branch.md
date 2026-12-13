# F-364: `ci.yml` を手動で枝に対して回せるようにする

**状態: 実装済み（2026-12-13）**

## 背景

- `ci.yml` は main への push と main 向けの PR でだけ走る。main へ入れる前の枝（積んだ波）を同じ検査に掛けるには、
  共有の計測機（aofish の WSL2）で同じコマンドを 1 つずつ回すしかなかった。計測機はビルドと計測を 1 つのロックで直列に
  しているので、検証が担当の作業・計測の列に並び、1 つの波の検証（clippy 4 種・文書・単体・統合・ビルド 3 種）だけで
  ロックを 2 時間あまり使った（2026-12-13 は 5 つの列が並び、止まったジョブ 1 つで全部が 2 時間止まった）。
- `container-security-nightly.yml` と `bindings.yml` は以前から手動で枝に対して回せる（`workflow_dispatch`）。

## 変更

- `ci.yml` の `on:` に `workflow_dispatch:` を足す。`gh workflow run ci.yml --ref <枝>` で、その枝のファイルの検査が走る。
  push・PR のときの動き、ジョブの中身、権限は変えない（同じ枝の古い実行を取り消す `concurrency` もそのまま効く）。
- `docs/dev/workflow-and-testing.md` に、main へ入れる前の枝を GitHub のランナーで検査する 3 つのコマンドを書いた。

## 確認

- main に入った後、枝に対して `gh workflow run ci.yml --ref <枝>` が受け付けられ、全ジョブが走ること（手動のトリガーは
  既定の枝のファイルに無いと受け付けられないので、main に入れてから確かめる）。

## 関連

- F-57（PR・push の CI）・F-346（nightly の Windows・macOS の単体試験）・F-350（E2E でない残りの試験ターゲット）

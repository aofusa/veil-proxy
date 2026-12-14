# B-689: GitHub のランナーの第三者の apt ソースが 403 を返すと、`apt-get update` の失敗で CI の段階が落ちる

**状態: 修正済み（2026-12-14。CI の補助スクリプトとワークフローの側。製品のコードは変えない）**

## 事象

- `sudo apt-get update -y && sudo apt-get install -y <packages>` の段階が、次の行を出して終了コード 100 で落ちる。

  ```
  E: Failed to fetch https://packages.microsoft.com/... 403 Forbidden
  E: The repository ... is no longer signed
  ```

- 見えた所: 枝への手動の実行（ci・nightly・bindings）で 4 回、main の定時の nightly（実行 49235253325、ジョブ
  「standalone e2e (epoll)」）で 1 回。同じ実行をやり直すと通った。

## 原因

- GitHub が用意する Ubuntu のランナーのイメージには、第三者の apt ソース（packages.microsoft.com）が入っている。そのソースが
  数分間 403 を返すことがあり、`apt-get update` は一部のソースの取得に失敗しただけでも終了コード 100 で終わる。
- Ubuntu のアーカイブの一覧は取れていて、こちらが入れるパッケージ（cmake・nasm・clang・protobuf-compiler・jq・minisign など）は
  Ubuntu のアーカイブだけから来る。`&&` でつないでいたため、使わないソースの失敗で install まで落ちていた。

## 修正

- `tools/release/apt-install.sh [-q] <package>...` を足した。`apt-get update` を 3 回まで（15 秒おき）試し、最初に成功した所で
  止める。3 回とも失敗したら `::warning::` の注釈と、失敗した出力の末尾（どのソースが落ちたか）を出し、取れた一覧のまま
  `apt-get install -y` へ進む。install の失敗はスクリプトの失敗にする（Ubuntu のアーカイブの一覧が無ければ apt が明確に失敗する）。
  root でなければ `sudo` を通す。`-q` は両方の apt-get に `-qq` を渡す。
- 次の段階を、このスクリプトを呼ぶ形に置き換えた（どれも `actions/checkout` の後の段階）。
  - `ci.yml`（7 か所）、`container-security-nightly.yml`（3 か所）、`bindings.yml`・`examples-nightly.yml`・`release.yml`（各 1 か所）
  - `release-downstream.yml`（2 か所。`-q`）、`dist.yml` の署名付きリポジトリを作る段階（`-q`。警告を見えるように
    `>/dev/null` は外した。`-qq` で install の出力は少ない）
- 手を入れなかったもの:
  - `release.yml` の maturin のビルドコンテナの中（`before-script-linux`）の行: コンテナの中ではリポジトリのスクリプトの
    パスが保証されず、行はすでに `|| true` で終わる。
  - `dist.yml` の `docker run ... debian:13 bash -c '...'` の中の行: `dist/` だけをマウントしたコンテナの中で動く。
  - `ci.yml` の docs ジョブの `sudo apt-get install -y appstream`: `update` を伴わない単独の install で、この失敗の形ではない。

## 確かめ

- `bash -n tools/release/apt-install.sh`。変えたワークフローが YAML として読める。
- `apt-get`・`sudo`・`sleep`・`id` の代用品を PATH の先頭に置いた乾式の実行: 初回で成功／2 回失敗して 3 回目で成功／3 回失敗して
  警告を出し install は成功（終了コード 0）／install の失敗で非 0／`-q` が `-qq` になる／root 以外は `sudo`、root は `sudo` なし。
- GitHub での実行（ci・nightly・bindings の手動の実行）は統合の担当が行う。

## 関連

- F-364（枝を GitHub のランナーで検証する手順）・[docs/dev/workflow-and-testing.md](../../dev/workflow-and-testing.md)

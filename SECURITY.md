# Security Policy

[English](#english) | [日本語](#日本語)

## English

### Reporting a vulnerability

Please report security problems privately. Do not describe them in public issues or pull requests.

- **GitHub private vulnerability reporting**: open the **Security** tab of this repository and choose
  **Report a vulnerability** (<https://github.com/aofusa/veil-proxy/security/advisories/new>).
- **Private contact with the maintainer**: if you cannot use GitHub's private reporting, open an issue that only
  asks the maintainer for a private contact. Do not include any details of the problem in that issue.

### What to include in a report

- Steps to reproduce the problem (if possible, a minimal configuration and the requests that trigger it).
- The veil version (the output of `veil --version`).
- Your OS and CPU architecture, and how you installed veil: an OS package, a container image, a release archive,
  or a build from source (with the Cargo features you enabled).
- The relevant part of your configuration, with secrets such as private keys, tokens and passwords removed.

### Automated security checks

Automated security checks run before every release (dependency advisories and container image vulnerability
scans) and nightly (also fuzzing, protocol conformance and chaos tests). See
[tools/container_security/README.md](tools/container_security/README.md) (in Japanese) for details.

## 日本語

### 脆弱性の報告

セキュリティ上の問題は非公開で報告してください。公開の issue やプルリクエストには書かないでください。

- **GitHub の非公開の脆弱性報告**: このリポジトリの **Security** タブを開き、**Report a vulnerability** を選んでください（<https://github.com/aofusa/veil-proxy/security/advisories/new>）。
- **メンテナへの非公開の連絡**: GitHub の非公開の報告を使えないときは、メンテナに非公開の連絡先を尋ねるだけの issue を開いてください。問題の中身はその issue に書かないでください。

### 報告に書いてほしいこと

- 再現の手順（できれば、問題が起きる最小の設定と要求）
- veil の版（`veil --version` の出力）
- OS と CPU のアーキテクチャ、veil の入手経路（OS のパッケージ・コンテナイメージ・リリースのアーカイブ・ソースからのビルド。ソースからビルドしたときは有効にした Cargo の feature も）
- 関係する部分の設定（秘密鍵・トークン・パスワードなどの秘密は除いてください）

### 自動のセキュリティ検査

リリースの前（依存の勧告とコンテナイメージの脆弱性の検査）と毎晩（加えてファジング・プロトコル準拠・カオスの試験）に、自動のセキュリティ検査を回しています。詳しくは [tools/container_security/README.md](tools/container_security/README.md) を参照してください。

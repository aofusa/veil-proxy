# B-519: FreeBSD の `jail_name` は、設定の読み込みと ACME の準備の後に jail へ入るので、起動時とリロード・発行でパスの指す先がずれる（要確認）

**状態: 未着手（要確認。2026-11-30 起票。[B-513](B-513-acme-storage-unreadable-after-privilege-drop.md) の計画でコードを読んで見つけた。
FreeBSD の VM では動かしていない）**

## 事象（コードの読み。推測を含む）

- `[security] jail_name` を書くと、veil は起動の途中で `jail_attach(2)` する（`src/entry.rs` の「FreeBSD: jail_name が設定されていれば
  起動最初期に jail_attach する」）。`jail_attach` はプロセスのルートを jail のルートへ変える。
- その前に、ACME の準備（`acme::bootstrap`。仮の証明書・`storage_dir` を書く）、設定の読み込み（`load_config`。証明書・鍵・
  信頼ストア・静的ルートの解決）、静的ルートの dirfd の登録（`register_static_roots`）が済んでいる。これらはホストの側のパスで
  読み書きする。コメントの「起動最初期」とも合わない（jail の名前が設定にあるので、設定を読む前には入れない）。
- jail へ入った後に動くもの（設定のリロード・証明書のリロード・ACME の発行・VDS）は、同じパスの文字列を jail のルートから辿る。
  jail の中に同じパスで同じ物が無ければ、リロードは失敗し、ACME は起動時に作った置き場所と別の場所（または無い場所）を見る
  （推測）。

## 改修案（確かめてから決める）

- まず FreeBSD の VM で、`jail_name` を書いた構成の起動・SIGHUP・証明書のリロードを確かめる（jail の中と外に同じパスがある場合・
  無い場合）。
- 起動の最初（ログの初期化の前）に `[security]` を先読みする仕組み（B-512 の `load_early_sections`）ができたので、`jail_attach` を
  その段へ動かせる。そうすると、設定のファイルを含めて全部が jail の中のパスになる（設定のファイルを jail の中に置く必要がある。
  挙動の変更）。どちらを採るかを決め、文書（`platforms.md`・`security.md` の FreeBSD の節。英日）に、どのパスがどちらの側で
  読まれるかを書く。
- 試験: `tools/qemu/bsd-security-e2e-guest.sh` に jail の段を足す。

## 関連

- F-120（jail_attach）・[B-512](B-512-sandbox-namespaces-after-threads.md)（`[security]` の先読み）・
  [B-513](B-513-acme-storage-unreadable-after-privilege-drop.md)

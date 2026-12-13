# B-663: 起動を途中でやめると、ACME の準備が root で作った置き場所・仮の証明書が root の持ち物のまま残る

**状態: 修正済み（2026-12-13、fix/v0120-startup-sandbox。wave14 のレビューで見つけた。基点 45544cf7 より前からある）**

## 事象

- root で起動して `drop_privileges_user` で降格する構成で、`[acme] enabled = true` かつ置き場所・証明書がまだ無いと、
  `acme::bootstrap`（`src/entry.rs` の起動の初め、root のまま）が `storage_dir`（0700）・証明書のディレクトリ・仮の証明書と鍵（0600）・
  目印 `placeholder` を作り、`CREATED` に控える。
- 控えた物を降格先へ渡す `acme::hand_over_created` は、降格の直前（`run_server` の後半）でしか呼ばれない（B-513）。その前に起動を
  やめると（VDS の最初のスナップショットの待ちの間の停止〈B-597 で終了コード 0 の経路になった〉、bind の誤り、設定の誤りなど）、
  作った物は root の持ち物のまま残る。`StartupAbort`（B-560）の後始末も渡していなかった。
- 次の起動は、置き場所も証明書も既にあるので何も控えず、渡す物が無い。降格の後の発行のスレッド（`veil-acme`）は目印を読めず
  （`cannot check …` の警告）、アカウントの鍵・証明書を書けず、手で chown するまで発行が EACCES で失敗し続ける。
- B-597 の前は、バイナリは待ちの間の SIGTERM で既定の動作で終わっていて、同じ物が残っていた（新しく増えた経路はライブラリの
  `veil::shutdown()` だけ）。

## 修正

- `src/acme/mod.rs`: `hand_over_on_abandoned_start(owner)` を足した。降格先が分かっていれば `hand_over_created` で渡し、
  分からない（降格先を解決する前にやめた）ときは控えを手放し、root で作った物があれば持ち主を直すよう警告する
  （`ACME: the start ended before the user to drop privileges to was known, …`）。降格先の型を `DropTarget` にした。
- `src/entry.rs`: `StartupAbort` が降格先を持つ（`resolve_privilege_ids` の直後に `set_acme_owner`）。外さずに落ちる
  （起動の失敗・待ちの間の停止）と、`hand_over_on_abandoned_start` を呼ぶ。降格の直前に渡した後なら控えが無く、何もしない。
- 残る形: 降格先を解決する前（`load_config` の誤り・降格先の名前を引けない）にやめたときは、渡す先が分からないので渡さない
  （上の警告を出す）。この間に作った物を消す案（次の起動が作り直して渡す）は、fd で控えていてパスを持たないので採らなかった。

## 確認

- 単体テスト `acme::tests::an_abandoned_start_hands_the_created_files_over`（root でなくても回る。降格先は自分自身）: 降格先が分かって
  いれば控えた 3 つ（置き場所・証明書のディレクトリ・鍵）を渡して控えを手放す、降格しない構成・降格先が分からないときは控えを
  手放すだけ、降格の直前に渡した後なら何もしない。
- 自己完結型 E2E `privileged_acme_files_are_handed_over_when_the_start_is_abandoned`（`tests/standalone/privilege_tests.rs`、Linux・
  `acme`・`vds`）: root で `drop_privileges_user = "nobody"`・ACME・VDS の待ちの構成を起動し、待ちの間に SIGTERM を送り、終了コード 0 の
  後に `acme`・`acme/placeholder`・`tls`・`tls/cert.pem`・`tls/key.pem` の持ち主が nobody であることを確かめる。root でないと飛ばす。
  nightly の `privileged-e2e`（`container-security-nightly.yml`。root・新しいネットワーク名前空間・`VEIL_E2E_REQUIRE_ROOT=1` で
  `privileged_` の試験を io_uring と epoll で回す）が回す。aofish は root で回せないので、ここでは飛ばす形だけを確かめた。

## 関連

- B-513（降格の直前に渡す）・B-560（`StartupAbort`）・B-597（待ちの間の停止で起動をやめる）

# B-513: 降格と ACME を組み合わせ、`storage_dir` を先に用意しないと、veil が root で作った置き場所を降格の後に読めず、発行が要らないと判断して仮の自己署名の証明書のまま黙って動く見込み

**状態: 未着手（2026-11-30 起票。[B-507](B-507-privileged-port-bind-after-privilege-drop.md)・[B-508](B-508-landlock-cert-dir-note-unverified.md) の
確かめ〈2026-11-29〉の批評で見つけ、コードで確かめた。推測を含む。root で起動して確かめる必要がある）**

## 事象

- `acme::bootstrap`（`src/acme/mod.rs:91-135`）は、降格の前（`src/entry.rs:208`）に root で動く。
  - `storage_dir`（既定 `/var/lib/veil/acme`。`:53`）を `create_dir_all` で作り、`O_NOFOLLOW` で開いて 0700 にする（`:109`・`:152-165`）。
    持ち主は root のまま（`src/acme` に chown は無い）。
  - `[tls] cert_path`・`key_path` が無ければ、仮の自己署名の証明書（0644）と鍵（0600）と、仮であることの目印（`storage_dir/placeholder`）を
    書く（`:110-125`。`write_atomic` は親のディレクトリが無ければ root で作る。`:249-267`）。
  - 同梱のパッケージ・unit・マニフェストは `/var/lib/veil` を作らない（`packaging/`・`contrib/`・`deploy/` に `/var/lib/veil` は無い）。
    deb・rpm の unit は `ProtectSystem=strict`（`contrib/systemd/veil.service:83`）で `/var/lib` に書けないので、`create_dir` が失敗して
    `ACME setup error` で終了コード 1 になる見込み（推測。下の黙って動く形にはならない）。黙って動くのは、root で起動して降格し、veil が
    置き場所を作れる構成（コンテナのイメージ〈`nonroot` へ降格〉・BSD のパッケージ・自前の unit）。
- 発行・更新のスレッド（`veil-acme`。`src/acme/mod.rs:138-148`）は、`src/entry.rs:581-582` で降格（`:756`）の前に作られ、降格の後は降格後の
  利用者で動く（glibc・musl の `setuid` は全スレッドへ配られる）。
  - 発行が要るかの判断（`needs_issue`。`:338-347`）は、目印を `Path::exists` で見る。`Path::exists` は metadata を読めないとき（権限の
    誤りを含む）false を返す（std の文書）。0700 の root のディレクトリの中の目印は、降格後の利用者から stat できないので false になる。
  - 次に証明書の期限を読む（`:343-345`）。仮の証明書は 0644 で読めるが、`rcgen`（0.14.8）の `CertificateParams::new` の既定の期限は
    4096-01-01 なので、更新の期限（`renew_before_days`）に入らず、発行は要らないと判断する。
  - その結果、警告を出さずに仮の自己署名の証明書のまま動き続ける見込み（`run_loop`〈`:398-422`〉は、`needs_issue` が false なら何も出さずに
    `check_interval_secs` 眠る）。
- `veil-acme` が main の降格より先に `needs_issue` を root のまま見ると（スレッドの起動と降格は競争）、発行を始める。途中で降格すると、
  `account.key` の読み書き（`:349-357`）、鍵・証明書の書き換え（`:375-376`）、目印の削除（`:377`）を降格後の利用者で行うので、置き場所の
  持ち主が root なら EACCES で失敗し得る。失敗すると `issuance failed (retry in …)` の警告を出して待ち（5 秒から倍にして最大 1 時間）、
  次の `needs_issue` は上と同じく false になる見込み。CA の側で注文が通った後に書き込みで失敗すると、同じ名前の証明書の発行の上限
  （Let's Encrypt は週に 5 枚）を使い得る（推測）。
- 文書（`docs/guide/acme.md:86-87`・ja `:77`）は、`cert_path`・`key_path` のディレクトリと `storage_dir` に降格の後の利用者が書き込めることを
  求めている。先に用意すれば起きない（既にあるディレクトリは持ち主を変えずに 0700 にするだけで、root が書いた目印・仮の証明書も、利用者の
  ディレクトリの中なら stat・置き換え・削除できる）。起きるのは、用意しなかったときに veil 自身が root で作った場合で、失敗が表に出ない。
  `docs/guide/acme.md:40` の `storage_dir` の行は「must be writable」とだけ書く。
- 降格しない構成（root のまま、または非 root で起動）では起きない。

## 改修案

- 降格する設定なら、bootstrap が作った `storage_dir`・証明書のディレクトリと、書いたファイル（仮の証明書・鍵・目印）の持ち主を、降格後の
  利用者・グループ（`drop_privileges_user`・`drop_privileges_group`）にする（開いた fd への `fchown`。既にあるディレクトリは変えない。
  シンボリックリンクを辿らない B-398 の形を保つ）。または、降格の後の利用者が置き場所を読み書きできるかを起動のときに確かめ、できなければ
  起動を止めて理由を出す。
- `needs_issue` の目印の確かめを `Path::exists` から `metadata` の結果を見る形にし、NotFound 以外のエラーは警告して発行が要ると判断する。
- `veil-acme` のスレッドを降格の後（Landlock の前。ACME は Landlock の外に置く）に作るか、最初の `needs_issue` を降格の後まで待たせ、root の
  まま発行を始める競争を無くす。
- 仮の証明書の期限を短くする（例 7 日）。目印を読めなくても、期限で発行に入る。
- 文書: `acme.md`（英日）の `storage_dir` の行と「Requirements and operations」に、降格する構成では veil が作った置き場所の持ち主をどうするか
  （直した後の挙動）を書く。
- 試験: root で起動する E2E（B-507 の root の E2E と同じ置き場所）で、`drop_privileges_user` と `[acme]`（Pebble。`docs/guide/acme.md` の
  「Testing with Pebble」）を組み合わせ、`storage_dir` を用意しないまま起動して、本物の証明書に替わることを確かめる。

## 関連

- [B-507](B-507-privileged-port-bind-after-privilege-drop.md)（降格の後に bind する）
- [B-508](B-508-landlock-cert-dir-note-unverified.md)（降格する構成では、リロードと ACME のスレッドも降格後の利用者で動く）

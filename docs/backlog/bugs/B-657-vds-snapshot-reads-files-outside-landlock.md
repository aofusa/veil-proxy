# B-657: VDS のスナップショットのルートで、Landlock の外のスレッドに任意のファイルを読ませて配信させられる

**状態: 修正済み（2026-12-13 起票。F-345 の調査〈fix/v0120-startup-sandbox〉でコードを読んで見つけ、同じ日に F-345 と一緒に直した。下の「修正」。2026-12-14 にレビューで 2 点を直した。下の「見直し」。同じ日の 3 回目のレビューで、身元・起動の失敗・確かめる所を直した。下の「見直し（3 回目）」。2026-12-20 の 4 回目のレビューで、限りを
設定の読み込みそのものへ移した〈適用の間のほかのスレッドのリロードも、受け入れた後のローカルのリロードも限る〉。下の「見直し（4 回目）」。Linux 以外の残りは [B-664](B-664-vds-initial-snapshot-read-as-root-on-non-linux.md)）**

## 事象

- VDS のスナップショットのルート・upstream は、そのまま設定の `route` 配列・`upstreams` 表へ当てる（`src/vds.rs:176-227`。
  キーの絞り込みは無い）。適用は VDS のスレッド（`veil-vds`）が `reload_config` を呼んで行う（`src/vds.rs:715`）。
- VDS のスレッドは Landlock の外で動く（起動の待ちのためにサンドボックスより前に作る。`src/entry.rs:651`）。
- `type = "File"`・`mode = "memory"` のルートは、設定を読むとき（起動・リロード）に本体を読んでメモリに持ち、ワーカーはそれを返す
  （`src/config/loaded.rs:2093` 以降の `"memory"`、本体の読み込みは `:2123`〈FreeBSD は `:2116`〉、圧縮済みの兄弟は `:2135` の `load_precompressed`）。この読み込みは Landlock の外のスレッドで行うので、
  `landlock_read_paths` に無いファイルでも読める。
- そのため、制御プレーン（またはそれになりすませる者）は、`mode = "memory"` の File のルートで、veil を動かす利用者が読める任意の
  ファイル（Landlock が守るはずのもの。例: 許可から外した秘密鍵）を読ませ、クライアントへ配信させられる。`sendfile` の File のルートは
  ワーカーが開くので Landlock が止める。

## 影響

- 制御プレーンはもともとルーティングを全部決められるが、Landlock は「ワーカーが乗っ取られてもファイルを守る」ための層で、
  制御プレーンからの設定がその外を通る。F-344 で同梱の設定から鍵のディレクトリを外しても、この経路では読める。
- ローカルの設定のリロード（SIGHUP）も同じ経路で読むが、ローカルの設定は管理者が書くもので、こちらは前提どおり。

## 案（決めること）

- VDS から来たルートの `mode = "memory"` を、Landlock が有効なら `landlock_read_paths` の下のファイルに限る（外なら、そのスナップショットを
  NACK する）。
- または、`mode = "memory"` の読み込みを offload のプール（Landlock の中）で行う（ローカルのリロードも同じ制限になる。起動は
  サンドボックスの前に読むので、起動とリロードで通る設定が変わる点を決める）。
- 他のパスのキー（`jwks_path`・上流の `tls_ca`・`tls_client_cert`・`tls_client_key`）も同じ経路で読む。内容をクライアントへ返さない
  （鍵は上流への TLS の認証に使う）が、制御プレーンが選んだ上流へ、許可から外した鍵で署名させられる点も合わせて決める。
- 試験: Landlock 付きで、VDS（参照の制御プレーン）から許可の外のファイルを指す memory のルートを送り、配信されないこと。

## 関連

- F-345（Landlock の外のスレッド）・F-344（同梱の設定の鍵のディレクトリ）・B-508・B-514

## 修正（2026-12-13）

決めたこと（依頼の決定）: Landlock を掛ける設定（Linux の `enable_landlock = true`）では、VDS のスナップショットの `mode = "memory"` の File の
ルート（と在る事前圧縮の兄弟）は、`landlock_read_paths`・`landlock_write_paths`（ワーカーが読める場所）の下だけを指せる。外を指すスナップショットは
全体を拒む（NACK。動いている設定はそのまま）。ローカルのリロード（SIGHUP）と Landlock を掛けない設定は変えない。鍵・証明書・JWKS のパスは
限らないが、その中身が NACK の文・ログに載って制御プレーンへ返らないこと（中身を読み出す手段にならないこと）を確かめ、載るものは直す。

- 確かめ（`config::vds_memory_files_outside_landlock`、`src/config/sandbox_paths.rs`）: スナップショットの `route` 配列を、読み込みと同じ
  `BackendConfig` の解析で見て、`File` で `mode = "memory"` のものだけを確かめる。パスは Landlock と同じくシンボリックリンクを辿った先
  （`landlock_real_path`。`..` も解く）で、許可のどれかの下か。兄弟（`Precompressed::extension`）は在るときだけ読むので、在るものだけ。
  起動の `[security]` を使う（`[security]` はリロードで変わらない）。Landlock を掛けない設定・Linux 以外は何もしない。カーネルが Landlock を
  持たなくても、設定が掛けるなら確かめる（設定と同じ結果にする）。
- 置き場所: VDS のファイルの手伝いのスレッド（F-345 の `veil-vds-files`）が、オーバーレイを差し替える前に確かめる（`src/vds.rs` の
  `apply_overlay_file_side`）。誤りは NACK の文になる（`route[<添字>]: the memory file <パス> is outside landlock_read_paths; …`）。
- 中身が返る経路の読み（オラクル）:
  - PEM の誤り: `rustls::pki_types::pem::Error` の `Display`・`Debug` は、壊れた BEGIN の行（`IllegalSectionStart { line }`）・期待した END の行
    （`MissingSectionEnd { end_marker }`）をバイトの並びで、base64 の誤り（`Base64Decode`）を誤りの文字と位置で含む（rustls-pki-types 1.14.1 の
    `src/pem.rs`）。上流の `tls_ca`（`src/trust_store.rs` の `pem_store`）・`tls_client_cert`・`tls_client_key`（`src/upstream_tls.rs` の `build`）は
    スナップショットが任意のパスを書けて、`{:?}` で誤りの文に入れていたので、制御プレーンは veil の利用者が読めるファイルの 1 行目などを NACK で
    受け取れた。`tls_reload::pem_error_text` を足して、種類だけを言う文（`a PEM BEGIN line is malformed` 等）にした。VDS・ACME の CA と
    クライアントの証明書（`ctrl_http::client_config`。設定のファイルからしか来ないが、同じ型）も同じにした。
  - 中身を載せないもの（読んで確かめた）: JWKS（`[route.jwt] jwks_path`。UTF-8 でない・使える鍵が無いの 1 ビットずつ。JSON の誤りの位置も
    載せない）、ファイルの I/O の誤り（パスと OS の誤りだけ）、rustls・webpki の証明書・鍵の誤り（種類だけ）、設定の解析（`Value::try_into`
    なので元の文の抜き出しは無い）。メッシュの ID の `{e:?}` はスナップショットから届かない。
- 試験:
  - 単体 `config::sandbox_paths::vds_memory_route_tests::memory_files_must_be_readable_by_the_workers`: 許可の下（相対パス・書き込みの許可も）は
    通り、外（在る・無い）・許可の下のリンクで外を指す・`..` で出る・`type` を省いた File・外を指す `.gz` の兄弟は拒む。`sendfile`・Landlock を
    掛けない設定・upstream だけのオーバーレイは通す。
  - 単体 `tls_reload::tests::pem_error_text_carries_no_file_bytes`: 元の誤りの `Debug` がファイルのバイト（`115, 51, 99` = `s3c`）を含むこと
    （直す前の状態）と、`pem_error_text` が含まないこと。
  - 自己完結型 E2E `b657_vds_memory_route_outside_landlock_is_rejected`（Landlock だけを掛け、参照の制御プレーン〈Rust〉から配る）: 許可の下の
    memory のルートは配信する。外のファイル・許可の下のリンクで外を指すファイルを指すスナップショットは NACK され（制御プレーンの
    `/v1/status` の `last_nack` に `is outside landlock_read_paths`）、前の本文のまま、秘密の文字列はどこにも出ない。上流の `tls_client_cert`・
    `tls_client_key` に壊れた BEGIN の行のファイルを指させると NACK されるが、その行の文字列もバイトの並びも NACK の文とログに出ない。
  - 結果（2026-12-14、WSL2 の Linux 6.6。Landlock が効く）: E2E は io_uring・epoll の両方で、続けて 20 回ずつ回して 20/20。直す前（`src`
    だけを 59064655 に戻す）は、`secret/key.pem` を指すスナップショットがそのまま適用された（制御プレーンの `acked_version` が進み、
    `nacks` は 0）。単体の 2 本は `--features full` と `--no-default-features --features vds` で通った（PEM の 1 本は
    `--no-default-features --features acme` でも）。
- 残る点（文書に書いた）: 確かめと読み込みの間に、許可のディレクトリへ書ける者がリンクを付け替える競合は残る（ローカルの書き手の話で、
  制御プレーンだけではできない）。鍵・証明書は限らないので、制御プレーンは veil の利用者が読めるクライアント証明書と鍵を、自分の選んだ
  上流へ示させられる（`vds.md` に「使わせてはいけない鍵はその利用者から読めないように」と書いた）。

## 見直し（2026-12-14）

統合の前のレビュー（2 回目）の指摘を直した。

### 降格の前に届いたスナップショット

- 事象: root で起動して降格する構成では、最初のスナップショットの待ち（`initial_fetch_timeout_ms`）は特権の降格の前にある
  （`src/entry.rs` の `spawn_if_enabled` は `drop_privileges` より前）。待ちの間に届いたスナップショットは、まだ uid 0 の手伝いのスレッド
  （`veil-vds-files`）が適用するので、Landlock の許可の下にある root だけが読めるファイル（0600 の鍵など）を memory のルートで読ませて
  配信させられた（上の確かめは Landlock の許可を見るだけで、利用者の権限は見ない）。降格の後のスナップショットは降格先として読むので、
  スナップショットに読ませられる範囲が「降格先が読めるもの」より広かった。
- 直し方（Linux）: 手伝いのスレッドが、始めに降格先のファイルの身元になる（`src/vds.rs` の `take_drop_file_identity`）。補助グループを
  `SYS_setgroups` を直に呼んで外し（libc の `setgroups` は全スレッドへ広げる）、`setfsgid`・`setfsuid` で降格先にし、`getgroups` と `-1` を
  渡した `setfsgid`・`setfsuid` の返り値で確かめる。どれもスレッドごとの資格なので、ほかのスレッド（起動を続ける main）は root のまま。
  fsuid が 0 以外になると、カーネルはこのスレッドの実効のファイルの権限（`CAP_DAC_OVERRIDE`・`CAP_DAC_READ_SEARCH` 等）も外す。降格
  （glibc・musl は `setgroups`・`setgid`・`setuid` を全スレッドへ広げる）の後も同じ値なので、降格の前後でスナップショットに読ませられる
  範囲が同じになる。身元になれなければ、スナップショットを適用せずに拒む（NACK。`error!` を 1 回出す）。降格先は起動が
  `PrivilegeIds::drop_target` で決め（降格の名前の解決は VDS を始める前に済んでいる）、`spawn_if_enabled` に渡す。グループだけを指定した
  構成は降格の後も uid 0 なので、fsgid と補助グループだけを変える（降格の後と同じ）。
- 選んだ理由（依頼の第一案は「降格の後にオーバーレイを降格先として当て直す」）: 当て直しでは、待ちの間の適用は root のまま読み、その
  結果（root だけが読めるファイルのバイト）を一度は動いている設定に入れてしまう。当て直しで失敗したときは、既に ACK したスナップショットを
  取り消して NACK し直す手順と、ファイルの設定へ戻す手順が要る。スレッドの身元を変える方は、root だけが読めるファイルのバイトが一度も
  設定に入らず、拒むときは今までの NACK の経路（待ちを続け、期限が来たらファイルの設定で始める）をそのまま使える。代わりに、待ちの間の
  適用も、設定のファイル・`token_file`・スナップショットが指すファイルを降格先が読める必要がある（降格の後の適用とリロードは前から
  そうだった）。
- Linux 以外（FreeBSD・OpenBSD・NetBSD・macOS）にはスレッドごとのファイルの身元が無い（資格はプロセスごと）ので、待ちの間の適用は今までどおり
  降格の前の利用者で読む。[B-664](B-664-vds-initial-snapshot-read-as-root-on-non-linux.md) に分けた。

### 上書きを当てた後のルートで確かめる

- 事象: 環境変数・CLI の上書き（`VEIL_OVERRIDE_*`・`--override`）は、設定の読み込みで VDS のオーバーレイの上に当たる
  （`config_override::apply_to_toml_str`）。確かめはスナップショットのルートだけを見ていたので、`route.0.action.mode = "memory"` のような
  上書きがあると、スナップショットの sendfile のルートが memory になって確かめを通らずに読まれた。
- 直し方: スナップショットが `route` を持つとき、設定のファイルに、候補のオーバーレイと環境変数・CLI の上書きを読み込みと同じ順で当てた値木
  （`config_override::value_with_vds_overlay`。当てる順は `apply_layers` 1 か所にまとめ、`apply_to_toml_str` も使う）のルートを確かめる
  （`config::vds_snapshot_files_outside_landlock`）。`route` は丸ごと置き換わるので、当てた後のルートは全部スナップショットから来たもの。
  ライブラリのフック（`veil::api`）は当てない: 呼ぶたびにライブラリの状態（ハンドラの登録・設定の値）を書き換えるので確かめには呼べず、
  フックが足す・変えるのはアプリのコードが決めたルート。

### 試験と文書

- 単体 `config::sandbox_paths::vds_memory_route_tests::overrides_applied_on_top_of_the_snapshot_are_checked`: スナップショットだけなら通る
  sendfile のルートが、`route.0.action.mode = "memory"` の上書きを当てると拒まれる。設定のファイルを読んで当てる入口も確かめる。
- 自己完結型 E2E `privileged_b657_initial_snapshot_reads_files_as_the_drop_user`（root で起動して `nobody` へ降格し、Landlock だけを掛ける。
  root で cargo を回さないよう Python の参照の制御プレーンを使う。nightly の `privileged-e2e` が回す）: 最初のスナップショットが Landlock の
  許可の下にある root の 0600 の鍵を memory のルートで指すと、降格の前に拒まれ（ログの `[VDS] rejected snapshot` が
  `Dropped user privileges` より前）、待ちの期限でファイルの設定で始まり、鍵は配信されず、制御プレーンの `last_nack` に
  `Permission denied` が載る。降格の後に、降格先が読めるファイルを指すスナップショットは配信する。鍵の文字列は NACK とログに出ない。
- 文書: `vds.md` の「Files a snapshot can make veil read」（英日）に、降格する構成では最初のスナップショットも降格先として読むこと
  （Linux）と、上書きを当てた後で確かめることを書いた。`security.md`（英日）の「手伝いはパスを自分で決める」を、VDS の手伝いについては
  スナップショットが決めるファイルを読むと直し、`vds.md` のその節へリンクした。
- 結果（2026-12-14、aofish の WSL2 の Linux 6.6。root ではない）: fmt・clippy `--all-targets -D warnings`（`full`・`--no-default-features`・
  `vds` だけ・`acme` だけ）・rustdoc が通った。単体の `overrides_applied_on_top_of_the_snapshot_are_checked` と
  `vds::tests::drop_file_identity_fails_closed_without_privileges`（root でないと補助グループを外せず、誤りを返す）が `--features full` と
  `--no-default-features --features vds` で通った。`privileged_b657_…` は root でないので飛ばした（コンパイルは通る。root での実行は
  nightly の `privileged-e2e` が初めて）。`b657_vds_memory_route_outside_landlock_is_rejected` は io_uring・epoll の両方で続けて 20 回ずつ 20/20。

## 見直し（3 回目、2026-12-14）

統合の前のレビュー（3 回目）の指摘を直した。2 回目の「降格の前に届いたスナップショット」の身元（fsuid・fsgid だけ）と「上書きを当てた後の
ルートで確かめる」（差し替えの前の下見）は、下の形に置き換えた。

### 手伝いのスレッドは降格先の利用者の実効の身元になる

- 事象: 2 回目の直しは fsuid・fsgid と補助グループだけを降格先にし、実効の uid は 0 のままだった。ファイルの権限のうち fsuid で決まらない
  ものは root のまま通った: `/proc/sys` のエントリ（0600 で root の物がある）は実効の uid・gid で判定し（`proc_sys_permission`）、
  `/proc/<pid>/maps` などは ptrace の判定（fsuid に加えて実効の `CAP_SYS_PTRACE`）で、`/proc/kallsyms` などは `CAP_SYSLOG` で決まる。
  待ちの間のスナップショットは、これらを memory のルートで読ませて配信させられた。
- 直し方（`src/vds.rs` の `take_drop_identity`。Linux）: syscall を直に呼ぶ（libc の資格の関数は全スレッドへ広げる。32 ビットの id の番号が
  ある x86・arm ではそちら）。順に、
  1. `setgroups(0, NULL)` → `getgroups(0, NULL)` が 0。
  2. `setresgid(-1, gid, -1)` → `getresgid` で実と保存は前のまま・実効が gid、`setfsgid(-1)`（変えずに今の値を返す）が gid。
  3. `setresuid(-1, uid, -1)` → `getresuid` で実と保存は前のまま（0）・実効が uid、`setfsuid(-1)` が uid。実効の uid が 0 から外れたので、
     カーネルは実効のケイパビリティを全部外す（`cap_emulate_setxuid`。実と保存が 0 なので許可の集合は残る）。
  4. `capset`（版 3 のヘッダ）で実効を `{CAP_SETUID, CAP_SETGID} ∩ 許可` にする（許可・継承は変えない）→ `capget` で 3 つの集合が全部
     望んだ値。
  どれかが違えば誤り。降格先の uid が無い（グループだけ）か 0 のときは 3・4 を行わない（降格の後も uid 0 のままなので、降格の後と同じ）。
- `system::drop_privileges`（`src/system.rs`）を 1 つずつ辿った（手伝いの資格は ruid 0・euid U・suid 0・fsuid U、rgid 元・egid G・
  sgid 元・fsgid G、補助グループ無し、実効 `{CAP_SETUID, CAP_SETGID}`、許可は始めのまま）:
  1. `libc::getuid()`: 呼ぶ main の実の uid（0）で、広げない。続ける。
  2. `libc::setgroups(0, NULL)`: glibc・musl は全スレッドへ広げる。手伝いでは `may_setgroups` が `CAP_SETGID` を見るので通る（既に空）。
  3. `libc::setgid(G)`: 広げる。手伝いは `CAP_SETGID` を持つので、実・実効・保存・ファイルの gid が全部 G になる。
  4. `libc::setuid(U)`: 広げる。手伝いは `CAP_SETUID` を持つので、実・実効・保存・ファイルの uid が全部 U になる。前の 3 つの uid に 0 が
     あり、後は全部 0 でないので、カーネルは許可・実効・ambient のケイパビリティを全部外す（`cap_emulate_setxuid`）。ほかのスレッドと同じ。
  5. `libc::getuid()`・`libc::getgid()`: main の値をログに出すだけ。
  6. `libc::setuid(0)`（戻れないことの確かめ）: 広げる。どのスレッドもケイパビリティが無く、実・保存の uid も 0 でないので、全部 EPERM。
     glibc はスレッドの結果が揃っているか（`__nptl_setxid_error`）を見て、揃っているので -1 を返す。musl は最初のスレッドの失敗で残りを
     呼ばない。確かめは通る。
  手伝いの実効のケイパビリティを全部外していたら、2 の `setgroups` が手伝いだけ EPERM になり、glibc は abort、musl はプロセスを
  SIGKILL で止める（ほかのスレッドは成功しているので）。`CAP_SETUID`・`CAP_SETGID` を残すのはそのため。降格の後の
  `apply_sandbox_lockdown`（ケイパビリティを全スレッドで落とす。`caps::drop_on_all_threads`）は、どのスレッドも既に何も持たないので、
  bounding set の削除が揃って EPERM、`capset` は通る（前と同じ）。降格の前の `apply_sandbox_setup`（マウント・ホスト名）と ACME の準備の
  `chown` は main だけで行い、広げない。手伝いが実効の uid を変えた時点で、カーネルはプロセスを dump できないものにする（`commit_creds`。
  降格の後は前からそう）。
- 待ちの間の手伝い: 実効の uid・gid とファイルの uid・gid が降格先、補助グループ無し、実効のケイパビリティは `CAP_SETUID`・`CAP_SETGID`
  だけ（どちらもファイルの読み取りの権限にはならない）、実と保存の uid は 0。降格の後は 4 つの uid・gid が降格先でケイパビリティは無い
  （ほかのスレッドと同じ）。

### 身元になれなければ起動を失敗にする

- 事象: 2 回目の直しは、身元になれないと手伝いがスナップショットを拒み続け、veil はファイルの設定で動き続けた（VDS が黙って効かない）。
- 直し方: `FileHelper::spawn` が、手伝いが身元を取れたかの結果をチャネルで待ってから返す（上限 10 秒。syscall だけなのですぐ返る）。
  取れなければ手伝いは終わり、`spawn_if_enabled` は `error!`（`VDS is enabled and veil drops privileges, but the VDS file thread cannot take the
  identity of the privilege drop target (…); veil does not start`）を出して `InitialSnapshot::Failed` を返し、`run_server` は起動の失敗
  （false）にする。身元を取るのはサンドボックスの前（seccomp の前）なので、`setgroups` などを seccomp の一覧に足さない。root でない起動は
  降格先を持たない（`resolve_privilege_ids` が既定を返す）ので、何も変わらない。

### 読む所で確かめる

- 事象: 2 回目の下見（`value_with_vds_overlay` で候補の値木を作ってルートを見る）は、ライブラリのフック（`veil::api` の `compose()` の
  `set_override`・`set_value`）を当てられなかった。アプリが route 0 を memory にすると、スナップショットの sendfile のルートが下見を
  通ってから memory で読まれた。また、下見の関数は Linux 以外で使われず、macOS・Windows の clippy が落ちた。
- 直し方: 下見をやめ、クライアントへ返すために読むファイルを開く 1 つの入口（`config::open_served_file`。調べる前の
  `config::check_served_file`）で断る。スナップショットが `route` を持つ適用の間だけ（Linux・Landlock を掛ける設定）、手伝いが
  `config::with_served_file_roots` でスレッドローカルの根（`landlock_read_paths`・`landlock_write_paths` の実体のパス）を置いて設定を
  読み直す（戻ったら panic でも外す）。読み直しは上書きとフックを全部当てた後の値でルートを組むので、値がどこから来ても同じ所で断る。
  根の外は、`stat` の前に断り（在る・無い・ディレクトリかで文を変えない）、開いた記述子の実体（`/proc/self/fd`）でも確かめる（実体が
  分からなければ断る）。ルートの検査（`validate_route_config`）はルートのパスが在るかを読み込みの前に調べる（無ければ
  `File/directory not found for route …`）ので、memory のルートはその前でも `check_served_file` を呼ぶ（最初の試験で、無い外のファイルが
  この文になって分かった）。読み込み（`load_backend`）の側の検査も残す。誤りの文は前と同じ（`the memory file <パス> is outside
  landlock_read_paths; …`。ルートの検査の誤りなので `route 'route[<添字>]': ` が前に付く）。事前圧縮の兄弟は `the precompressed file <兄弟> of the memory file <パス> is outside …` で、
  外の兄弟は読み込みを失敗にする（前は読めない兄弟を黙って使わなかった。根の外でない開けない兄弟は今も黙って使わない）。読み込みが
  失敗すると何も差し替えず、オーバーレイを戻して NACK する。起動とローカルのリロードは根を置かない。
- 読むスレッド: `reload_config` → `load_config_without_tls` → ルートごとの `load_backend` は、呼んだスレッド（手伝い）で同期に読む
  （ルートを組むのを別のスレッド・offload へ渡さない。`src/config/loaded.rs` に spawn・offload は無い）。
- 設定が名指すファイルで、中身をクライアントへ返すもの（数え上げ）: memory のルートの本体（`loaded.rs`）と事前圧縮の兄弟
  （`static_response.rs` の `load_precompressed`）だけ。読むが返さないもの: `[route.jwt] jwks_path`（鍵の検証に使う）、上流の `tls_ca`
  （検証）・`tls_client_key`（署名に使い送らない）、`tls_client_cert`（スナップショットの上流へ TLS のハンドシェイクで送る。PEM の証明書として
  解析できるものだけ。2 回目の「残る点」に書いた）、Proxy-Wasm のモジュール（設定のファイルの `[wasm]` だけが名指す）。`Respond` の本文は
  設定に直に書く。sendfile のルートと静的配信のキャッシュは、ワーカーが Landlock の中で要求のときに開く。
- 残る点: sendfile のルートは今も、ルートの検査（`file_route_path_exists`）がパスが在るかを調べ、無ければ
  `File/directory not found for route …` で NACK する。スナップショットはこの文で、降格先の利用者が `stat` できるパスが在るかを
  知り得る（Landlock は `stat` を扱わないので、前から同じ。中身は読まない）。sendfile のルートはワーカーが要求のときに Landlock の
  中で開くので、ここでは変えない。
- 取り除いたもの: `config::vds_snapshot_files_outside_landlock`・`vds_memory_files_outside_landlock`・`config_override::value_with_vds_overlay`・
  `value_with_vds_overlay_and`・`apply_layers`（`config_override.rs` は 59064655 に戻した）と、その単体試験。

### 待ちの間の適用が読むファイル（文書）

- 待ちの間の適用は設定の全体を読み直すので、設定のファイルが名指すファイル（Proxy-Wasm のモジュール・上流の TLS のファイルなど）を全部、
  降格先が読める必要がある。読めないと、待ちの間はどのスナップショットも NACK になり、期限の後にファイルの設定で始まる（ログに
  `[VDS] no snapshot within initial_fetch_timeout_ms` が出る）。`vds.md`（英日）と `examples/config.toml` の `[vds]` に書いた。

### 試験と結果（3 回目）

- 単体: `config::sandbox_paths::served_file_tests`（根が無いとき・根の下・書き込みの根・外の在る／無いファイル〈同じ文〉・外を指すリンク・
  `..`・中の無いファイル、戻ったら根が外れること〈panic でも〉。読み込みは外の memory のルート〈在る・無い〉・種類を書かないルート・外を指す
  事前圧縮の兄弟を断り、使わない兄弟・無い兄弟・sendfile のルートを断らない）、`vds::tests::drop_identity_fails_closed_without_privileges`
  （root でないと補助グループの段で失敗し、`FileHelper::spawn` が身元の誤りを返す）、root だけの
  `vds::tests::drop_identity_as_root_keeps_the_later_drop_working`（手伝いの Uid・Gid が `0 65534 0 65534`、補助グループ無し、CapEff が
  `c0`、0600 のファイルを読めず、その後の libc の `setgroups`・`setgid`・`setuid` が通って全部 65534・ケイパビリティ無し）、子プロセスの
  `vds::tests::overrides_and_the_library_hook_cannot_bypass_the_served_file_roots`（ライブラリのフックの場合は handler feature のときだけ。
  `full` に入っていないので、CI の unit の job に `--features full,api` でこの試験を回す手順を足す workflow の差分を別に出した）。
- 特権の E2E `privileged_b657_initial_snapshot_reads_files_as_the_drop_user`: 待ちの間に root の 0600 の鍵・`/proc/sys` の root だけの
  エントリ（aofish では `/proc/sys/kernel/cad_pid`。無い核では NOTE を出してその場合を飛ばす）・`/proc/1/maps` を順に指し、どれも降格の前に
  NACK され配らない。待ちの間の手伝いの資格（Uid・Gid が `0 <降格先> 0 <降格先>`、補助グループ無し、CapEff `00000000000000c0`、main は
  まだ root）、期限の後にファイルの設定で始まること、降格の後の全スレッドの 4 つの uid・gid が降格先で CapEff が 0、許可の中のファイルは
  配れることを確かめる。
- 最初の検証で落ちた所: 外の無いファイルを指す memory のルートは、ルートの検査（`validate_route_config` の `file_route_path_exists`）が
  先に `File/directory not found for route …` で断っていた（在る・無いで文が変わる）。「読む所で確かめる」に書いたとおり、その前でも
  `check_served_file` を呼ぶようにした。
- 結果（2026-12-14、aofish の WSL2 の Linux 6.6、Landlock が効く）: fmt・clippy・rustdoc・単体・自己完結型 E2E は F-345 の 3 回目の結果の
  とおり（同じ木。B-657 の単体 5 本も io_uring・epoll・`full,api` で 20 回ずつ 20/20）。root の単体 2 本が通った。特権の E2E は io_uring・
  epoll とも 5/5、`privileged_b657_` を io_uring で 20 回続けて 20/20（root の回は nightly と同じく `VEIL_E2E_REQUIRE_ROOT=1`。
  `VEIL_E2E_REQUIRE_LANDLOCK=1` は付けていないが、Landlock が効く核で、試験は Landlock が掛かったことを確かめてから降格の後を見る）。
- 戻した証拠: 手伝いを 2 回目の形（補助グループ・fsgid・fsuid だけ）に戻すと、特権の E2E の待ちの間に `/proc/sys/kernel/cad_pid` が
  配られ（GET /page が 200 と `0`）、`/proc/1/maps` から指す回は `/proc/1/maps` が配られた（200 と対応表の先頭）。2 回目の木（下見）で
  handler 込みでフックの試験を回すと、フックが memory にした route[0] の外のファイルが通り（`Ok(())`）、断られたはずのオーバーレイが
  残った（`--features full` ではフックの場合が無いので通ってしまう。CI に足す理由）。

## 見直し（4 回目、2026-12-20）

統合の前のレビュー（4 回目）の指摘を直した。3 回目の「読む所で確かめる」の、根を置く所（適用の手伝いのスレッドだけ）を、設定の読み込み
そのものへ移した。

### 適用の間に別のスレッドが読み込むと、限られずに外を読んだ

- 事象: 3 回目は、適用の手伝いのスレッド（`veil-vds-files`）だけがスレッドローカルの根を置いた。適用（`vds::apply_overlay_file_side`）は
  プロセスで 1 つのオーバーレイ（`config_override::VDS_OVERLAY`）を差し替えてから手伝いのスレッドで設定を読み直し、失敗なら前の
  オーバーレイへ戻す。差し替えから戻すまでの間に、SIGHUP・管理 API の `POST /__admin/reload` のリロードのスレッド
  （`server::spawn_reload_thread`。サンドボックスの前に作るので Landlock の外）が `reload_config` を呼ぶと、その読み込みは同じ
  オーバーレイ（外の memory のルート）を当てて、根の無いまま許可の外のファイルを読み、動いている設定（`CURRENT_CONFIG`）を替えた。
  手伝いが NACK してオーバーレイを戻しても、リロードのスレッドが替えた設定は残る。また 3 回目は、受け入れたスナップショットの後の
  ローカルのリロードを「ローカルの設定は管理者が書く」として限らなかったが、そのルートはスナップショットのものなので、受け入れた
  memory のルートのリンクを後で許可の外へ付け替えると、次のリロードが外を読んで配信した。
- 守る性質: スナップショットからルートが来る設定を読み込む間は、どのスレッドも（適用の間でも、受け入れた後のローカルのリロードでも）、
  クライアントへ返すために許可の外のファイルを読まない。
- 直し方:
  - 限りを入れるのは読み込みそのもの。オーバーレイを当てる唯一の所 `config_override::apply_to_toml_str`（`VDS_OVERLAY.load_full()` を
    読み込みごとに 1 回だけ読む）が、当てたオーバーレイが `route` を当てたら（`vds::apply_overlay` が真を返すようにした）
    `config::limit_served_files_in_this_load` を呼び、この読み込みの残りをこのスレッドで限る。決めるのは、この読み込みが当てた
    オーバーレイそのもの（別に読み直したグローバルの値でない）。
  - 読み込みの守り `config::ServedFileLoad`: 読み込みを始める関数（`load_config`・`load_config_without_tls`・`test_config_file`・
    `test_config_for_startup`）が始めに作り、作るときと落とすとき（戻る・誤り・panic のどれでも）に限りを外す。入れ子の守りは何もしない
    （外側の守りが持つ）。
  - 根はプロセスで 1 つの値（`config::sandbox_paths` の `SERVED_FILE_ALLOW`。`OnceLock`）。起動（`entry.rs`）が、Landlock を掛ける設定
    （Linux・`vds` feature）で、VDS の手伝いのスレッドを作る `vds::spawn_if_enabled` の直前に 1 回だけ置く
    （`config::set_served_file_allow_lists`）。値は起動の設定の `landlock_read_paths`・`landlock_write_paths`（Landlock の
    `SecurityConfig` に渡すのと同じ値）の実体のパス。
  - `vds::apply_overlay_file_side` は差し替え・読み直し・失敗なら戻すだけで、何も切り替えない。`vds::spawn_if_enabled`・
    `FileHelper::spawn`・`apply_overlay_file_side` から `security` の引数を外し、`config::with_served_file_roots` を取り除いた
    （`veil::vds::spawn_if_enabled` は公開の関数だが、v0.11.0 の後の未公開の版で 3 回目が足した引数を外すだけ）。
  - 限られている間の動き（読む前に断る・在る無いで文を変えない・開いた記述子の実体でも確かめる・事前圧縮の兄弟・誤りの文）は 3 回目と同じ。
    受け入れた後のローカルのリロードが断られると、リロードのスレッドが `Failed to reload configuration: route '…': the memory file … is
    outside landlock_read_paths; …` を出し、動いている設定のまま。
- 指示の設計から変えた所:
  1. 守りは落とすときだけでなく、作るときにも限りを外す。限りを入れる呼び出し（`apply_to_toml_str`）は守りの有る無しを見ないので、守りの
     外の解析（下の数え上げの 5〜8）が限りを残し得る。始めに外せば、限るかは常にその読み込み自身が当てたオーバーレイが決める（残った
     限りは、次の読み込みまでの間、クライアントへ返すファイルを読む所をより狭くするだけ。今の数え上げでは残ることも無い）。
  2. 根は起動のときに 1 回だけ実体のパスへ解決して持つ（3 回目は適用ごとに解決した）。Landlock の規則も起動のときに 1 回だけ付く。
  3. veil が書き込みの許可へ自分で足すディレクトリ（ログのファイルの親・Unix ソケットの上流のパス・アップロードの置き場。VDS の後で
     計算する）は根にしない。配信のための許可でないので、狭い方を取った（3 回目と同じ。Landlock の許可より狭いだけ）。

### スナップショットは `[security]` を変えられるか

変えられない。`vds::resources_to_overlay` は `route` と `upstreams` の資源しか作らず（ほかの `@type` は拒む）、`vds::apply_overlay` は
値木へ `route` と `upstreams` だけを当てる（オーバーレイにほかの表があっても当てない。単体 `resources_become_overlay` に、`[security]` を
当てないことを足した）。Landlock の一覧・`enable_landlock`・降格先（`system::resolve_privilege_ids`）・ここの根は、起動が手伝いの
スレッドを作る前の `load_config` の値（`loaded_config`。オーバーレイはまだ無い）から作り、`entry.rs` は後で `CURRENT_CONFIG` から
読み直さない。後のリロードが `CURRENT_CONFIG.global_security` を替えても、Landlock（掛けたら外せない）・降格・根は変わらない。ルートの
`security`（ルートごとの要求の制限）は `[security]` と別のもの。

### オーバーレイを読む所と、読み込みの入口の数え上げ

`VDS_OVERLAY` を読むのは `apply_to_toml_str` だけ（`load_full`）。書くのは `swap_vds_overlay` だけで、呼ぶのは
`apply_overlay_file_side`（差し替えと戻し）と試験。`apply_to_toml_str` を呼ぶ所:

| # | 呼ぶ所 | 入口・スレッド | オーバーレイ | クライアントへ返すファイルを読むか・限り |
|---|--------|----------------|--------------|------------------------------------------|
| 1 | `load_config_without_tls` | `reload_config` ← リロードのスレッド（SIGHUP・`POST /__admin/reload` は同じ `RELOAD_FLAG`）・適用の手伝い（`veil-vds-files`）・試験 | 有り得る | 読む（検証の memory の確かめ・ルートの組み立ての本体と兄弟）。守りの中で、当てたオーバーレイが `route` を持つときだけ限る |
| 2 | `load_config` | 起動（main。`entry.rs` で 2 回。VDS の前）・試験 | 起動では無い | 読む。守りの中で 1 と同じ |
| 3 | `check_config_file` | `test_config_file`（ライブラリの起動の前の確かめ〈`api::app`〉・試験）・`test_config_for_startup`（`veil -t`。VDS を動かさない） | 普通は無い | 読む（検証の memory の確かめ。`-t` はルートの組み立ても）。2 つの公開関数の守りの中で 1 と同じ |
| 4 | `landlock_config_warnings_in` | 2・3 の中（その守りの中） | 2・3 と同じ | 読まない |
| 5 | `load_early_sections` | 起動（`entry.rs`。VDS の前） | 無い | 読まない（`route` を持たない型） |
| 6 | `vds::load_vds_config` | `spawn_if_enabled`（起動・main・手伝いを作る前） | 無い | 読まない（`[vds]` だけ） |
| 7 | `acme::bootstrap` | 起動（VDS の前） | 無い | 読まない（`[acme]` だけ） |
| 8 | `collect_unveil_paths`・`collect_macos_sandbox_paths`（2 か所） | OpenBSD・macOS の起動 | — | 読まない。限りは Linux だけ |

クライアントへ返すファイルを読む所（`check_served_file`・`open_served_file`・`load_precompressed`）は、`validate_route_config`
（← `validate_config` ← 1・2・3）と `build_backend` の memory の腕（← `resolve_routes` ← 1・2・`test_config_for_startup`、NetBSD だけの
`reresolve_routes_after_chroot`、試験の `resolve_route_for_test`）だけで、Linux ではどれも 1〜3 の守りの中で走る（`upstream.rs` の
`load_backend` は組み立て済みの値を複製するだけ）。守りの中では、始めに限りが外れ、限りを入れるのは当てたオーバーレイが `route` を
当てた後の `apply_to_toml_str` だけなので、限りはちょうど「この読み込みが当てたオーバーレイがルートを持つ」とき効く。5〜8 は VDS の
手伝いを作る前か Linux でないので、オーバーレイを見ず限りを入れない。

### 手伝いが `reload_config` の成功の後に断ることはあるか

無い。`apply_overlay_file_side` は `reload_config` が `Ok` なら `Ok(())` を返すだけで、`FileHelper::apply` はそれを VDS のスレッドへ渡し、
`apply_snapshot` は `Ok((version_info, nonce))` を返し、REST（`handle_response`）・gRPC（`vds_grpc::handle`）は `record_applied`（ACK）
する。断る確かめ（`type_url`・`resources_to_overlay`）は差し替えの前にある。前からある例外: `reload_config` が `CURRENT_CONFIG` を
差し替えた後（`cache::root::after_store`・`cache::watch::after_reload`・ログ）で panic すると、手伝いのスレッドは終わり、オーバーレイは
差し替えたまま残り（ローカルのリロードはそれを当てるので限られる）、この回と後の適用は `the VDS file thread has stopped` の NACK になる。
外を読まない性質はそのまま。

### 残る点

- 読み込みの直列化は [B-622](B-622-concurrent-config-reloads-not-serialized.md) のまま（この回でロックを足さない）。手伝いとリロードのスレッドが同じ
  オーバーレイで同時に読み込み、手伝いだけが別の理由で失敗すると、手伝いは NACK してオーバーレイを戻すが、リロードのスレッドが
  そのオーバーレイで組んだ設定（許可の下のファイルだけで組んだもの）は残り得る。外を読まない性質は保たれる。
- sendfile のルートの、パスが在るかの文（3 回目の「残る点」）はそのまま。
- 起動の途中（降格の前）に SIGHUP が届くと、リロードのスレッドは root のまま読み込む。当てている途中のスナップショットを
  拾うと、許可の下にあって root しか読めないファイルを root として読み得る（4 回目の差分の見直しで見つかった。
  [B-696](B-696-reload-thread-acts-before-privilege-drop.md)）。

### 試験（4 回目）

- 単体（子プロセス。オーバーレイと根はプロセスで 1 つなので）`vds::tests::every_load_is_limited_while_the_overlay_supplies_routes`:
  - 適用の窓（外の memory のルートのオーバーレイを `swap_vds_overlay` で入れた状態。手伝いが差し替えた後と同じ）で、別のスレッドの
    `reload_config` が外の誤りで断り、`CURRENT_CONFIG` を替えない（外のファイルが無くても同じ文）。同じ状態で、別のスレッドの
    `load_config`・`test_config_file`・`test_config_for_startup` も断る。
  - 受け入れたスナップショット（許可の下を指すリンク）の後、リンクを外へ付け替えると、別のスレッドと同じスレッドのローカルの
    `reload_config` が断り、動いている設定のまま。戻せば通る。
  - `route` を持たないオーバーレイでは、ローカルの設定の外の memory のルートを限らない（同じスレッドで直前に断った読み込みの限りも
    残らない）。
  - 読み込みが確かめるもの（3 回目の `served_file_tests` の読み込みの試験をここへ移した）: 外の memory のルート（在る・無い、何番目かが
    付く）・種類を書かないルート・外を指す事前圧縮の兄弟を断り、使わない兄弟・無い兄弟・sendfile のルートを断らない。
- 単体（子プロセス）`vds::tests::overrides_and_the_library_hook_cannot_bypass_the_served_file_roots`: 許可を置く前（Landlock を掛けない
  設定）は限らない。置いた後、適用（手伝いの関数）で、ライブラリのフックが memory にした route[0]（handler のときだけ）・環境変数の上書きが
  memory にした route[1] の外を断り、断ったオーバーレイを戻す。加えて、適用の窓に別のスレッドが `reload_config` しても、同じ 2 つを断って
  動いている設定を替えない。
- 単体 `config::sandbox_paths::served_file_tests::served_files_must_be_below_the_landlock_paths_while_the_load_is_limited`: 限りの間の
  開き方（3 回目と同じ確かめ）と、守り（読み込みが終われば外れる・panic でも・入れ子の守りは外さない・守りの外に残った限りを次の
  読み込みが始めに外す・限りはスレッドごと）。
- 単体 `vds::tests::resources_become_overlay`: `route` を当てたかを返すこと、`[security]` を当てないこと。
- 自己完結型 E2E `privilege_tests::b657_local_reload_keeps_snapshot_routes_below_landlock`（実際の経路）: Landlock を掛けた veil が
  スナップショットの memory のルート（許可の下のリンク）を配った後、リンクを外の鍵へ付け替えて SIGHUP すると、ログに
  `Failed to reload configuration` と `the memory file … is outside landlock_read_paths` が出て、配る中身は前のまま（鍵の中身はログにも
  応答にも出ない）。許可の下の別のファイルへ付け替えて SIGHUP すると、それを配る。待ちには上限（20 秒）がある。
- 競り合いそのもの（手伝いの差し替えと戻しの間に SIGHUP のスレッドが読み込む）を E2E で決まって起こすには、手伝いを止める仕掛けを本体に
  足す必要があるので作らない（窓は手伝いの読み込みの数ミリ秒、リロードのスレッドは 500 ミリ秒ごとに見る）。単体の 1 つ目が、窓の状態
  （手伝いと同じ `swap_vds_overlay` で入れたオーバーレイ）でリロードのスレッドと同じ関数（`reload_config`）を別のスレッドで呼んで、
  決まって再現する。限りを決めるのは読み込みの中の同じコードなので、E2E は受け入れた後のリロード（実際の SIGHUP の経路）で確かめた。

### 結果（4 回目、2026-12-20）

aofish の WSL2 の Linux 6.6（Landlock が効く）で、F-345 の 4 回目と合わせた木を確かめた。

- `cargo fmt --check`、clippy `--all-targets -D warnings`（`full`・`full,epoll`・`--no-default-features`・`full,api`）、rustdoc
  （`--no-default-features --features full,api`、`-D warnings`）が通った。B-657 だけの差分・F-345 だけの差分をそれぞれ 5f1e379b に当てた木でも
  clippy（`full`・`--no-default-features`）が通った。
- 単体（`VEIL_E2E_REQUIRE_LANDLOCK=1`）: ライブラリの全部が io_uring 1693 本・epoll 1651 本・`full,api` 1863 本通った。変えた・新しい試験
  （`config::sandbox_paths::served_file_tests::`・`vds::tests` の `overrides_and_the_library_hook…`・`every_load_is_limited…`・
  `resources_become_overlay`・`drop_identity` の 2 本、F-345 の `security::landlock_resolver_tests::` の 4 本）を io_uring・epoll・`full,api` で
  20 回ずつ回して 20/20。root でも `vds::tests::drop_identity`・`vds::tests::every_load_is_limited` の 3 本が通った（root はファイルの権限で
  読めないことが無いので、限りがパスで効くことの確かめにもなる）。
- 自己完結型 E2E（`VEIL_E2E_REQUIRE_LANDLOCK=1`）: `f345_`・`b657_`・`b508_`・`b522_`・`static_root_reload_tests::` の 42 本が io_uring・
  epoll とも通り（飛ばし無し）、変えた・新しい E2E（`b657_` の 2 本・`b582_routes_added_and_removed_by_reload_under_seccomp_and_landlock`・
  `b583_watch_follows_a_link_above_the_last_component_under_seccomp_and_landlock`）を 20 回ずつ回して両方とも 20/20。
- 特権の E2E（root・新しい netns・`VEIL_E2E_REQUIRE_ROOT=1`・`VEIL_E2E_REQUIRE_LANDLOCK=1`・`--test-threads=1`。nightly の形）:
  io_uring・epoll とも 5/5、`privileged_b657_` を io_uring で 20 回続けて 20/20。
- 戻した証拠:
  - 3 回目のコード（5f1e379b）に、単体の 1 つ目と同じ確かめ（適用の窓の別のスレッドの読み込み・受け入れた後のローカルのリロード）だけを
    足すと落ちた: 別のスレッドの `reload_config` が `Ok(())` を返して動いている設定を替え、リンクを外へ付け替えた後のローカルのリロードも
    `Ok(())` で設定を替えた。
  - 3 回目のコードに新しい自己完結型 E2E を足すと、Landlock を掛けた veil が SIGHUP の後に外の鍵を配った（`GET /page` が 200 と鍵の中身
    `PRIVATE-KEY-MATERIAL-4567`）。
  - 4 回目の木から、読み込みが限りを入れる 1 行（`apply_to_toml_str` の `limit_served_files_in_this_load` の呼び出し）だけを外すと、
    新しい単体の 2 本が落ちた: 適用の窓の別のスレッドの `reload_config`・`load_config`・`test_config_file`・
    `test_config_for_startup` が `Ok(())` を返して（外のファイルが無いときは `File/directory not found …` と文が変わる）動いている設定を
    替え、受け入れた後のローカルのリロードと、環境変数の上書きが memory にした外のルートも通った。限りを入れる所がそこだけであることの
    確かめ。

# B-657: VDS のスナップショットのルートで、Landlock の外のスレッドに任意のファイルを読ませて配信させられる

**状態: 修正済み（2026-12-13 起票。F-345 の調査〈fix/v0120-startup-sandbox〉でコードを読んで見つけ、同じ日に F-345 と一緒に直した。下の「修正」。2026-12-14 にレビューで 2 点を直した。下の「見直し」。Linux 以外の残りは [B-664](B-664-vds-initial-snapshot-read-as-root-on-non-linux.md)）**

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

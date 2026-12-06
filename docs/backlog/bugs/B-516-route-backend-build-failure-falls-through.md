# B-516: ルートのバックエンドを組み立てられない設定（存在しない upstream の名前・ルートに書いた上流の mTLS のファイルの誤り）が `veil -t`・起動・リロードで弾かれず、要求は黙って次のルートへ流れ、要求ごとに組み立て直して warn・info を出す

**状態: 修正済み（2026-12-06、fix/v0120-startup-config。2026-11-30 起票。[B-508](B-508-landlock-cert-dir-note-unverified.md) の確かめ〈2026-11-29〉で
見つけた端のケース（読み込みで組み立てられなかったルートの上流 TLS を、要求ごとにワーカーで読み直す）から、コードと release ビルドの実験で確かめた。
ルートの mTLS の kTLS の値は [B-520](B-520-route-mtls-ktls-from-previous-config.md) で直す）**

## 事象

- 設定の読み込み（起動の `load_config` と、リロードの `load_config_without_tls`）は、ルートのバックエンドを組み立てられなくても読み込みを
  失敗にせず、エラーを捨てる（`src/config/loaded.rs:667`・`:1016` の `build_loaded(..).ok()`。chroot の後の解決し直しも同じ。`:1342-1343`）。
  ログも出さない。
  - 存在しない upstream の名前（`type = "Proxy"` と `upstream = "…"`）: 検査は空の名前だけを見て、「存在は load_backend で確かめる」とする
    （`src/config/validate.rs:600-608`）が、その `load_backend` のエラーは上で捨てられる。
  - ルートの action に書いた上流の mTLS（`tls_ca`・`tls_client_cert`・`tls_client_key`。[F-217](../features/F-217-mesh-workload-mtls.md)、v0.8.0）の
    ファイルが無い・読めない・中身が誤り: 検査されない。`[upstreams.<名前>]` に書いた同じキーは読み込みで失敗にする（`src/config/loaded.rs:970-974` の
    `intern(..)?`）ので、書く場所で扱いが違う。
  - File のルートの `mode = "memory"` で、パスがディレクトリ・読めないファイル（`path.exists()` だけの検査〈`src/config/validate.rs:609-617`〉は通る）。
- 要求を受けると、ルートを選ぶたびに組み立て直す（`src/config/loaded.rs:1571-1581` の `load_backend` は、組み立て済みが無ければ `build_backend` を呼ぶ）。
  ワーカーの表（`WORKER_ROUTES`）は成功したものしか覚えない（`src/upstream.rs:1037` の `?`）。失敗すると warn を出して次の候補のルートへ進む
  （`src/upstream.rs:1171-1177`、線形の照合も `:1328-1334`）。この「エラーでも次のルートを試す」は 49aac9db（2025-12-31、最初の版は v0.4.0）から、
  読み込みで捨てる形は F-159（8d82bbd8、v0.7.0）から。
  - 要求は、組み立てられなかったルートより後の、合う候補のルート（多くは `/*` の受け皿）へ流れ、そのルートのバックエンド・`[route.security]` で
    処理される。別のアプリへの中継なら、要求のヘッダ（Cookie・Authorization）と本文がそのアプリへ届く。502 などの失敗にはならない（後に合うルートが無ければ、ルートが無いときと同じ 404
    になる。HTTP/1.1 は `src/proxy/h1.rs:608-614`）。
  - 前の候補が外れたので、ルートのキャッシュにも入れない（`dynamic_before = true`）。そのパスの要求は毎回キャッシュの無い照合になる。
  - ホットパスの規則に反する: 要求ごとに warn（action の Debug の表示を含む）と、組み立ての途中の info（`src/config/loaded.rs:1804-1825` の
    「Response compression enabled for backend」等）を出す。外から要求を送るだけでログを増やせる。上流の mTLS の誤りでは、ワーカーのスレッドで
    PEM のファイルを同期で開いて読み（`src/upstream_tls.rs:117-127`、`crate::tls_reload::read_pem` は `std::fs::read`）、中身の誤りなら全ワーカー共有の
    `INTERNED` のロックを握ったまま、もう一度開いて解析する（`:134`・`:139` → `src/trust_store.rs:266-269`）。File の `mode = "memory"` で読めないファイルでは、
    要求ごとにワーカーのスレッドで `fs::read` が同期でファイルを開く（`src/config/loaded.rs:1974-1977`。`is_dir` は `fs::metadata` が通るので
    メモに残り〈`:1222-1232`〉、ディレクトリはメモの後は同期の I/O 無しで `:1948-1953` の誤りになる）。

## 確かめたこと（2026-11-30）

- 2026-11-26 の release ビルド（`target/release/veil`。ルーティング・設定の読み込み・`upstream_tls` のファイルはその後変わっていない）に、
  `/api/*` → `upstream = "real-pooll"`（`[upstreams."real-pool"]` の綴りの誤り）と `/*` → Respond 200 `fallback` の 2 つのルートの設定を渡した。
  - `veil -t` は「test is successful」で終了コード 0。起動のログにも誤りは出ない。
  - `GET /api/x` を 5 回送ると、5 回とも `fallback`（200）が返り、`Route[0] load_backend failed: Upstream 'real-pooll' not found (action=…)` の
    warn が 5 行出た。
- ルートの action に `url = "https://…"` と `tls_ca = "/nonexistent/upstream-ca.pem"` を書き、`[route.compression] enabled = true` を足した設定:
  - `veil -t` は終了コード 0。`GET /secure/x` を 3 回送ると 3 回とも `fallback` で、warn が 3 行（`No such file or directory (os error 2)`。
    ファイルの名前が無い）、「Response compression enabled for backend」の info が読み込みの 1 行と要求ごとの 3 行で 4 行出た。
- `tls_ca` を中身の誤ったファイル（PEM でない 1 行）にして `strace -f -e trace=openat,read` で見ると、読み込みで main のスレッドが 2 回、
  要求ごとに要求を受けたワーカーのスレッドが 2 回（3 要求で 6 回）そのファイルを開いた。warn は `tls_ca <path>: no certificates`。
- 設定と記録（veil のログ・`veil -t` の出力・strace の抜き出し・端末に出た応答の写し `responses.txt`）は
  `docs/artifacts/v0120-docs/verify-tickets/B-516/`。

## 改修案

- 読み込みで組み立てられないルートは、設定の誤りにする（起動は止め、リロードは今の設定のまま拒否する。ほかの検査の誤りと同じ）。エラーには
  ルートの番号と名前、ファイルのパスを入れる（`intern` の `read_pem(f)?` はパスを付けない）。`validate.rs` の upstream の名前の検査も、
  読み込みの upstream の表で確かめる形にする。ただし `veil -t`（`src/config/cli.rs:137-150` の `test_config_for_startup`）は `validate_config` だけで
  `load_config` を呼ばず、ルートのバックエンドを組み立てない。`-t` でも組み立てる（監視を付けない `build_backend`）か、同じ検査を `validate.rs` に
  置けば、mTLS のファイル・`memory` の誤りも `veil -t` で見つかる。
  - 起動の後でないと組み立てられない構成（chroot の後の解決し直し〈`src/config/loaded.rs:1342-1343`〉）は、起動を止めるか、組み立てられないルートを失敗として持つ。
- 要求の時に組み立てられないルート（上の後も残る経路）は、次のルートへ流さず、そのルートの要求として 502（か 500）で終える。失敗もワーカーの表に
  覚え（設定の世代が変わるまで組み立て直さない）、warn は世代ごとに 1 回にする。
- `build_backend` の中の info（圧縮・バッファリング・キャッシュが有効）は、読み込みの経路（`build_backend_loaded`）へ移すか debug にする。
- 試験: 単体で、存在しない upstream の名前・ルートの `tls_ca` の誤り・`mode = "memory"` のディレクトリの設定を `load_config` が拒み、
  `veil -t` が 1 で終わること、
  リロードが拒んで前の設定のまま動くこと（自己完結型 E2E）。要求の時の失敗が 502 になり、次のルートへ流れないこと。
- 文書: `examples/config.toml` と `docs/guide/`（英日）の upstream・上流の mTLS の節に、誤りは読み込みで失敗になることを書く（外部契約の変更。
  今まで動いていた誤った設定が起動しなくなるので、リリースノートにも書く）。

## 修正

- 起動（`load_config`）とリロード（`load_config_without_tls`。SIGHUP・管理 API・VDS が通る）のルートの解決を 1 つの関数にした
  （`src/config/loaded.rs` の `resolve_routes`。`LoadStage` の `Startup`・`Reload`・`Test` でログの文と監視の有無だけが変わる）。
  - 組み立てられないルートは読み込みの誤り（`?`）。文は `route[N] (host "…", path "…", method A|B): <理由>`（条件の無いルートは
    `any host, path and method`）。`[route.traffic]` の解決の誤りにも同じ接頭辞を付けた。起動は終了コード 1、リロードは拒否して
    今の設定のまま（拒否したリロードは既定の信頼アンカー・キャッシュの全体設定を変えない。単体で確かめた）。
  - 上流の TLS のファイルの誤りの文にキーとパスを付けた（`src/upstream_tls.rs` の `intern`。`tls_ca <path>: …`・`tls_client_cert …`・
    `tls_client_key …`）。`[upstreams.<名前>]` の誤りは `[upstreams.<名前>]: …`。
  - `mode = "memory"` のディレクトリの文にパスを付け、読めないファイルは `fs::read` の誤りをパス付きで返す（FreeBSD の分岐は変えていない）。
- `veil -t`（`src/config/cli.rs` の `test_config_for_startup`）は、`[tls_client] ca` を起動と同じく解決し（コミットはしない。
  `PendingGuard`）、TLS の組み立ての後に同じ `resolve_routes`（`LoadStage::Test`。監視を付けず、ログも出さない）を呼ぶ。
  `validate.rs` も `[route.action] upstream` と `[route.traffic] split` の全部の分割先（重み 0 を含む）の名前を `[upstreams]` で確かめる
  （I/O 無し）。ルートの `handler` の登録の検査は F-188 から既にあった。
- 要求の経路は組み立てない（`load_backend(route)` は `resolved_backend` の複製か誤りだけ）。ワーカーの表を作るとき（ワーカー・表の世代ごとに 1 回）に
  組み立て済みの無いルートは 502 の固定応答（`text/plain`・`Bad Gateway`）を表に置き、次のルートへ流さない（`src/upstream.rs` の
  `route_match` は失敗しない。`select_route`・`find_backend_linear` の誤りの分岐〈warn・`dynamic_before`・`continue`〉を消した）。警告は全ワーカーで
  表の世代ごとに 1 回（`UNBUILT_ROUTE_WARNED_GEN`）。読み込んだ設定ではこの経路を通らない（読み込みを通さずに作ったルートの安全網）。
- `build_backend` の中の info（H2C・圧縮・バッファリング・キャッシュが有効）を読み込みの経路（`build_backend_loaded` の
  `log_backend_features`）へ移した（`veil -t` と chroot の後の解決し直しでは出さない）。
- NetBSD の chroot の後の解決し直し（`reresolve_routes_after_chroot`）は、組み立てられないルートがあれば起動を止める（`src/entry.rs`。
  `Config load error inside chroot("…"): …`）。組み立て直すのは File のルートだけ（B-520 の作業で絞った。ルートの上流の mTLS を
  chroot の中で読み直さない）。

## 確認

- 単体（`cargo test --lib --features full`、1570 件成功）:
  - `config::loaded::b516_route_resolution_tests`: 存在しない upstream・ルートの `tls_ca` が無い・PEM でない・`memory` のディレクトリ・`memory` の
    読めないファイル（mode 000 でも読める root では飛ばす）を起動とリロードの両方が拒む、`[upstreams.X]` の TLS の誤りに上流とファイルの名前が付く、
    拒否したリロードが既定の信頼アンカーとキャッシュの全体設定を変えない、chroot の後の解決し直しが組み立てられないルートを報告する。
  - `config::cli::tests::b516_*`: `veil -t` の関数が上の誤り・`[upstreams.mesh]` の `tls_ca`・split の誤った名前・`[tls_client] ca` の無いファイルで失敗し、
    既定の信頼アンカーをコミットしない。`test_config_file`（構文だけ）は今どおり通す。
  - `config::validate::b516_tests`（upstream・split の名前。`full,handler` で handler も）。
  - `upstream::tests::test_b516_*`: 組み立て済みの無いルートが 502 で次の `/*` へ流れない（候補の経路・キャッシュに当たった経路・線形の安全網）、
    同じ世代で同じ値・`clear_cache` の後に作り直す、警告が世代ごとに 1 回。`test_b172`・`test_f321` は読み込みと同じく組み立てたルートで今どおり通る。
  - `config::f159_resolved_backend_tests::load_backend_never_builds_at_request_time`。
- 自己完結型 E2E `route_build_tests`（`full` と `full,epoll` で各 2 件成功）: 上の 4 つの設定で `veil -t` と起動が理由を出して終了コード 1、
  動いている veil へ SIGHUP したリロードが拒まれて前のルートで応え続け、その後の正しいリロードは通る。
- `veil -t` を起票時の設定（`docs/artifacts/v0120-backlog/b516/configs/`）に掛けた出力は `docs/artifacts/v0120-backlog/b516/veil-t-outputs.txt`
  （4 つとも終了コード 1 と理由）。
- `tools/release/render-defaults.sh --check`（12 の入手経路の既定の設定が `-t` を通る）。
- 回帰（2026-12-06、この端末）: `cargo clippy --all-targets -- -D warnings`（`full` と `full,epoll`）、`cargo check`（`--no-default-features`・
  `--no-default-features --features http2`・`--features full,handler`）、`cargo test --lib --bins --test integration_tests --features full`
  （単体 1572・統合 63）、自己完結型 E2E（`full`・`full,epoll` とも 103 件成功。B-520 の前の版の `full` の 1 回目は `f271_…` が
  ポートの取り合い〈`Bind error … Address already in use`〉で 1 件落ち、単独で回し直して成功）、`./tests/e2e_setup.sh test`
  （`ktls` 597 件・`VEIL_E2E_FEATURES="full,epoll"` 597 件。kTLS 無しの io_uring の 597 件は B-520 の前の版で回した）。CI の `check-guide-configs.py` は Docker を使うので回していない
  （移行の頁の完全な設定 22 個の upstream の名前は静的に照らして誤り 0）。

- 2026-12-06 レビューの指摘（`[upstreams]` に定義があるのにルートが「Upstream '…' not found」になり得るか）: 起きない。
  `resolve_routes` で `UpstreamGroup::new` が `None` になるのは「サーバーが 0 件」か「`ProxyTarget::parse` で読めない URL
  だけ」のときで、`validate_config` は同じ条件（サーバー 0 件・読めない URL が 1 つでもあれば）を起動・リロード・`veil -t` の
  すべてで先に断るため、検査を通った設定では `None` の枝に来ない。動作は変えず、枝に理由のコメントを残し、
  `b516_validated_upstream_always_builds`（`src/config/loaded.rs`）で「検査を通ればグループになる・通らないものは検査が断る」を固定した。

## 残り

- NetBSD の chroot の後の解決し直しの起動の停止は Linux でコンパイルされない（`cfg(target_os = "netbsd")`）。VM では確かめていない。
- 誤った設定で今まで動いていた環境は、アップグレードで起動しなくなる（リリースノートに書く。F-339 の表）。

## 関連

- [F-159](../features/F-159-route-resolution-zero-alloc.md)（読み込みで組み立て、要求ごとの組み立てを無くした。失敗は従来どおり要求の時へ回した）
- [F-217](../features/F-217-mesh-workload-mtls.md)（ルート・upstream に書く上流の mTLS）
- [F-321](../features/F-321-core-path-per-request-shared-writes.md)（要求ごとのルートの値をワーカーの表から借りる）

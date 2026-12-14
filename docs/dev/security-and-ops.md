# セキュリティ・API ライブラリ・配布

[AGENTS.md](../../AGENTS.md) の憲章（設計哲学・ホットパス絶対規則・基本境界ガードレール）の下で守る、サンドボックスと脆弱性の検査・API ライブラリと制御プレーン・配布の現役の不変条件。
括弧内はチケット番号で、経緯は `docs/backlog/` の各チケットと [docs/history/](../history/README.md) にある。
新しい規則や教訓は、この文書の合う節へ追記する（書き方は [README.md](README.md) の「追記の運用」）。

## サンドボックス・脆弱性検査

- seccomp の `ALLOWED_SYSCALLS` に syscall を足すときは番号を `libc::SYS_*` で確かめ、
  `test_allowed_syscalls_match_libc_numbers` にも足す（コメントと番号のずれで x86_64 の prctl が拒否されていた。B-103）。
- Landlock は、掛けたスレッドと、その後にそのスレッドが作るスレッドにしか掛からない（seccomp は TSYNC で全スレッド）。外からの
  入力を読むスレッド（ACME の HTTP-01 の応答）は、サンドボックスの後に起動のスレッドが作る。先に作るスレッドのうちファイルを
  使わないもの（ヘルスチェック・Proxy-Wasm の tick・gRPC・エポック）と offload の FS のプール（誰が先に作るか決まらない）は、
  `security::landlock_restrict_current_thread` を自分に掛ける。外に残すスレッドは `docs/guide/security.md` の表に書く（B-219/B-514）。
- 遠くのサーバの応答を解析する制御のスレッド（VDS・ACME の発行）は、`security::landlock_deny_files_current_thread` でファイルを
  何も許さない ruleset を自分に掛け、ファイルの仕事は Landlock の外の手伝いのスレッド（`veil-vds-files`・`veil-acme-files`）へ
  決まった種類の頼み（enum）で渡す。頼みに読み書きするパスを載せない（パスは手伝いが持つ。閉包を渡す形にしない）。手伝いは
  サンドボックスの前に作る（後で作ると Landlock を継ぐ）。新しい ruleset は `apply_landlock` の中（seccomp の前）でしか作れない
  （seccomp の許可は `landlock_restrict_self` だけ）。この ruleset が止めるのはファイルを開く・作る・消す・名前を変える・切り詰める
  ことで、権限・時刻・拡張属性の変更（`chmod`・`utimensat` など）・`stat`・既に持っている記述子は Landlock の対象外（文書に
  「ファイルに一切触れない」と書かない。スレッドごとの seccomp で塞ぐ案は F-369）。
- そのスレッドが使うものを、そのスレッドが最初に作らない。プールやスレッドは作ったスレッドの Landlock を継ぐので、ファイルを
  何も許さないスレッドが offload のプールを最初に作ると、プールのスレッドが ruleset を継いでワーカーのファイル操作が全部失敗する。
  掛ける前に `offload::warmup` でプールを作り、制御プレーンの名前解決のスレッド（`veil-ctrl-dns`、`ctrl_http::start_resolver`）も
  サンドボックスの前（`vds::spawn_if_enabled`・`acme::spawn_file_thread`）と掛ける前に作る。制御プレーン（VDS・ACME）の名前解決は
  offload のプールでなくこのスレッドで行い（`ctrl_http::resolve`。ワーカーのファイル操作の列に並ばない）、答えは接続の
  タイムアウトの内だけ待つ（詰まった名前解決が VDS・ACME・終了を止めない）。このスレッドは全体の ruleset の中なので、
  `landlock_read_paths` が名前解決のファイルを覆わないと引けない。制御プレーンのホスト名を引く設定では、起動時と `veil -t` が
  警告する（`config::landlock_config_warnings_in`。F-345）。
- VDS のスナップショットは Landlock の外で適用するので、ワーカーに渡すためにファイルを読むルート（`mode = "memory"` の File と
  事前圧縮した兄弟）は、Landlock を掛ける設定では許可の下に限る（`config::vds_memory_files_outside_landlock`）。確かめるのは
  スナップショットだけでなく、環境変数・CLI の上書きを読み込みと同じ順で当てた後の値（`config::vds_snapshot_files_outside_landlock`。
  当てる順は `config_override::apply_layers` の 1 か所）。設定のロードで
  ファイルの中身を読む新しいキーを足すときは、その中身がクライアントへ返らないか・限るかを決める。設定の読み込みの誤りの文は
  NACK として制御プレーンへ返るので、ファイルのバイトを載せない（PEM の誤りは `tls_reload::pem_error_text` を通す。B-657）。
- スナップショットに読ませられる範囲は、降格の前後で同じにする。最初のスナップショットの待ちは降格の前なので、Linux の VDS の
  ファイルの手伝いは始めに降格先のファイルの身元（fsuid・fsgid・補助グループ無し）になる（`vds::take_drop_file_identity`）。
  スレッドの資格だけを変えるときは syscall を直に呼ぶ（glibc・musl の `setgroups`・`setgid`・`setuid` は全スレッドへ広げる。
  `setfsuid`・`setfsgid` はスレッドごと）。Linux 以外は B-664（B-657）。
- FreeBSD capability mode 下の上流接続は `connect_broker`（サンドボックス外の子プロセス）経由。本体が渡すのは
  起動時に確定した許可リストの **添字だけ**（アドレス・ホスト名・パスの文字列を受け付けるプロトコルにしない）。
  新しい接続経路を足すときは reactor の `connect*` か `connect_broker::connect_std_*` を通す（F-182）。
- container_security の判定は「本当に走ったか」を見る。h3spec の打ち切り・testssl の常時スキップ・サニタイザの
  起動失敗・h2spec の full の失敗（B-503）を ok と報告していた（B-100〜B-103 はすべてハーネスを直して初めて見つかった）。LeakSanitizer は
  終了時にしか走らず、veil の seccomp・Landlock・特権降格があると ptrace できずに落ちる（B-116）。
- 脆弱性の検査（grype・Trivy・cargo-audit・cargo-deny）は、直す版の無いもの・保守終了・yanked も失敗にする
  （`only-fixed`・`--ignore-unfixed` を戻さない）。直せないものは土台のイメージや依存を替えて取り除き、やむを得ず残すときは
  理由付きの ignore にする。cargo-audit はリポジトリ内の全 Cargo.lock を見る（B-158）。
- OS ごとのセキュリティ機構の分岐（Linux = seccomp / Landlock / CBPF、FreeBSD = capsicum、OpenBSD = pledge / unveil、
  NetBSD = chroot と特権の降格、macOS = Seatbelt）と、capability mode の下の `openat`・`server::cap_safe_sleep` の規則は
  [runtime-and-platforms.md](runtime-and-platforms.md) の「ランタイム・プラットフォーム」にある。

## API ライブラリ・制御プレーン（F-188〜F-196・F-04・F-05）

- ライブラリ用コード（`src/api/`、`handler`・`macro`・`openapi`・`tokio-compat`・`tokio-compat-bridge`・`l4-handler`・`grpc-handler`・`api-core`・`api`）は
  default・`full*` に入れない。本体側への追加は `cfg(feature = "handler")` の分岐だけにする（`tests/api/library_e2e.sh nonregression`
  が full バイナリに `veil::api`・inventory・async-graphql・tokio・pyo3 が無いことを検査する）。`handler` 時は `#[global_allocator]` を定義しない。
- ライブラリの設定は `config_override::apply_to_toml_str` のフックで合成する（既定 < ファイル < VDS < 環境変数 < インライン < ビルダ、
  ルート注入・具体性ソート・衝突検査）。リクエスト時にレジストリを引かない（`Backend::Handler` に解決済みの `Arc`）。
- ハンドラ・tokio の完了は `runtime::offload::await_completion`（結果スロット + 通知 fd）で受ける。スレッド越しに Waker を呼ばない。
  ブロッキングなハンドラ（同期 fn・C・Python）はハンドラ専用プール（`offload_handler`）で動かし、FS 用プールを使わない。
- 完了の受け口はワーカーごとに 1 つ（`offload::Inbox`）。通知 fd を叩くのは前回の取り出しの後の最初の 1 件だけで、常駐の 1 タスクが
  積まれた分の Waker を呼ぶ。`offload` の通知 fd と分ける（`offload` の待機はシグナルを読み捨てる）。`WakeFlag` を待てるのは 1 タスクだけ。
  常駐タスクの「動いている」印を下ろす guard は `async` の外で作る（一度も poll されずに捨てられると中の guard は作られない。F-299）。
- Python のハンドラは `crates/veil-python/src/lane.rs` のスレッドで動かす。走者 1 本が GIL を握ったまま続けて処理し、控え 1 本が GIL を
  待ち、残りは眠る（全スレッドに GIL を奪い合わせない）。状態のロックを握ったまま GIL を待たない。スレッド状態は残したままにして
  （要求ごとの作り直しは `mmap`・`munmap` を伴う。B-334）、要求は毎回新しい `contextvars.Context` で呼ぶ（F-299）。
- 応答の br は本文の全量を 1 回で渡す（`compress_stream`）。`BrotliCompress` は 8 MiB のリングバッファを `mmap` する（B-331）。
  ライブラリの既定の順は gzip → br（既定の品質で gzip の方が速くて同じ大きさ。F-296）。
- VDS・ACME の通信は専用スレッドの `ctrl_http`（ブロッキング）で行い、データプレーンに触れない。ACME の HTTP-01 は専用リスナー。
- crates/（veil-macros・veil-capi・veil-python）はワークスペースメンバー。Dockerfile の cacher 段と `.dockerignore` に `crates/`・`benches/` が要る。
- Kubernetes の Service に `appProtocol` を付けない（Linkerd は `http` を HTTP/1.1 固定と解釈し h2c が壊れる。F-196）。

## 配布（F-247〜F-256）

- 設定ファイルは `-c` → 環境変数 `VEIL_CONFIG` → 既定のパス（`config::default_config_path`。ビルド時の
  `VEIL_DEFAULT_CONFIG_PATH`、Windows は `%ProgramData%\veil\config.toml`）で決める。**設定を内蔵しない**（無ければ止まる）。
- 既定の設定とページの正本は `packaging/defaults/`（`tools/release/render-defaults.sh` が入手経路ごとに作る）。
  `packaging/container/config.toml` は生成物（`render-defaults.sh --check` が一致を確かめる）。各パッケージは既定の設定と
  ページを OS の場所に置き、上げても利用者の設定を上書きしない。バイナリだけの入手経路は設定を入れない（文書に書く）。
- 公開は GitHub Release の **draft** まで（`release.yml`）。本文は `docs/releases/v<版>.md`（git で管理。無ければ止まる）。
  ページの公開は人が行い、その契機で `release-downstream.yml` が下流の配布先を更新する。

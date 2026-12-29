# セキュリティ・API ライブラリ・配布

[AGENTS.md](../../AGENTS.md) の憲章（設計哲学・ホットパス絶対規則・基本境界ガードレール）の下で守る、サンドボックスと脆弱性の検査・メッシュの安全上の設定・API ライブラリと制御プレーン・配布の現役の不変条件。
括弧内はチケット番号で、経緯は `docs/backlog/` の各チケットと [docs/history/](../history/README.md) にある。
新しい規則や教訓は、この文書の合う節へ追記する（書き方は [README.md](README.md) の「追記の運用」）。

## サンドボックス・脆弱性検査

- seccomp の `ALLOWED_SYSCALLS` に syscall を足すときは番号を `libc::SYS_*` で確かめ、
  `test_allowed_syscalls_match_libc_numbers` にも足す（コメントと番号のずれで x86_64 の prctl が拒否されていた。B-103）。
- seccomp の許可リストを変える変更は、チケットに「なぜ新しい能力を足さないか（足すなら何を足すか）」を書き、写しの全部を
  同じ変更で揃える: `src/security.rs` の 4 つの表（x86_64・aarch64 × io_uring・epoll）、`docker/assets/security/seccomp*.json`、
  `SYSTEMD_SYSCALL_FILTER` と `contrib/systemd/veil.service` の `SystemCallFilter`、`docs/guide/security.md`（英日）の
  syscall とその条件を書いた段落。どれが前から許していて、どれを変えたかもチケットに書く（B-621 の 3 回目: x86_64 の表だけ
  `readlinkat` が無く、aarch64 の表・コンテナのプロファイル・systemd の集合は前から許していた。`strict` ではプロセスごと落ちる）。
- 静的配信のルートの下のリンクは fd から解決する（`cache::resolve::resolve_beneath`: ディレクトリの fd に対する `openat`・
  `fstatat`・`readlinkat` だけ。絶対の先はルートの正規化したパスを字句のまま外すだけで引かない）。要求の経路に、パスで解決する
  呼び出し（`canonicalize`・`realpath`・絶対パスの `open`）を戻さない。設定の読み込みの確かめも同じ関数で行い、要求と結論を
  揃える（B-621 の 3 回目: パスで `canonicalize` した手掛かりの経路は、名前ごと差し替えたディレクトリのリンクを読んで、
  古いディレクトリの別のファイルを配った。capability mode の中では使えず、絶対リンクの名前が 404 になった）。
- 設定の読み込みがファイルを確かめる・読む関数（capsicum の `open_static_ro`・`stat_static`）は、起動とリロードで同じ結論に
  する。FreeBSD の起動時の静的配信のディレクトリの表は capability mode を使わない設定でも作るが、引くのは capability mode の
  中だけ（`with_resolved_root`）。外では `None` を返し、呼び出し側は起動と同じくパスで確かめ・読む（起動の読み込みは表を作る
  前）。表の fd は起動のときに開いたディレクトリなので、外でも引くと、起動の後に付け替えたリンク（`current -> releases/6`）の
  下を前のディレクトリから答える（B-621 の 5 回目: 4 回目は外でも表を引き、`ENOTCAPABLE` だけをパスへ任せたので、付け替えた
  先にだけあるファイルのルートを足すリロードを `ENOENT` で断り続け、`mode = "memory"` のファイルを前のリリースから読んだ。
  3 回目は外でも fd から解決し、ルートの外へのリンクを含む、起動する設定を SIGHUP で断った）。capability mode の中で登録した
  ディレクトリの外へ出るルートと、読めず検索だけ許すディレクトリの下でたどれないリンク（fd の経路の `EACCES`。
  `capsicum::UnreadableOnTheWay`。B-621 の 6 回目。どの段の `EACCES` かは見分けないので、ファイルそのものが読めないときも
  これになり、メッセージはどれにも当てはまる言い方にする。そうしたディレクトリの下では外へ出る相対リンクもリンクを読む前に
  断られるので、外へ出る断りの代わりにこれになる。7 回目）を通るルートは、検証（`check_capability_mode_reload`。グローバルな値を
  書き換える前。B-682）で capability mode の断り（`capability mode: ...; restart veil to apply this change`）にする。先が確かめられないので、起動の検査の
  メッセージを推して返さない（4 回目はディレクトリのルートにも 1 つのファイルのルートの検査の誤りを返した）。
- capability mode の中でリロードが足したルートは、それを含む起動時のディレクトリのうち最も深いもの（裸の名前のための `.` は
  最後）の下に、1 回の `openat(O_RESOLVE_BENEATH | O_DIRECTORY)` で開く（途中のディレクトリは検索の権利だけで通れる）。fd の
  経路（`cache::resolve::resolve_dir_beneath`）は、実体のパス（絶対リンクの前置き）を知るためだけにたどり、同じディレクトリ
  （`st_dev`・`st_ino`）に着いたときだけ、起動時のディレクトリの実体のパスに実際にたどった名前をつないだものにする。たどれない
  （FreeBSD の途中の段は `O_RDONLY` で開くので、読めず検索だけ許すディレクトリ〈0711〉で `EACCES`）・違う所に着いたときは、
  実体のパスを空（分からない）にし、そのルートは絶対リンクをたどらない（前置きが無い。相対リンクはたどる）。fd の経路で
  開くのは `openat` が `ENOTCAPABLE` で断ったときだけ（B-621 の 4〜6 回目: 4 回目は fd の経路で開いたので、検索だけ許す
  ディレクトリの下のルートは、リロードは通るのに再起動まで 404 だった。5 回目は分からないときに設定に書いた残りを字句の
  ままつないだので、起動時のディレクトリがリンクを通ると文書と違う前置きになり、残りにリンクがあると次の起動〈パスを
  正規化する〉が断る絶対リンクを受け付けた）。capability mode のリロードは、起動が受け付けるものを断ってよいが、起動が
  断るものを受け付けない（分からないことは断る側に倒す）。断りのメッセージは、確かめた起動時のディレクトリを名指す
  （確かめるのは `path` を含む最も深い 1 つの下だけで、先が別の起動時のディレクトリの中でも断るため）。
- Landlock は、掛けたスレッドと、その後にそのスレッドが作るスレッドにしか掛からない（seccomp は TSYNC で全スレッド）。外からの
  入力を読むスレッド（ACME の HTTP-01 の応答）は、サンドボックスの後に起動のスレッドが作る。先に作るスレッドのうちファイルを
  使わないもの（ヘルスチェック・Proxy-Wasm の tick・gRPC・エポック）と offload の 2 つのプール（ファイルの操作・名前解決。誰が先に作るか決まらない）は、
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
  掛ける前に `offload::warmup` でプールを作り、制御プレーンの名前解決のスレッド（`veil-ctrl-dns-1`〜`4`、`ctrl_http::start_resolver`）も
  サンドボックスの前（`vds::spawn_if_enabled`・`acme::spawn_file_thread`）と掛ける前に作る（プロセスで 1 回。ファイルを開けなくした
  スレッドからは作らない）。制御プレーン（VDS・ACME）の名前解決は offload のプールでなくこのスレッドで行い（`ctrl_http::resolve`。
  ワーカーの名前解決の列に並ばない）。スレッドは 1 つの列を分け合う 4 本で、1 本が止まった名前解決（応答の無い DNS で約 10 秒）を
  抱えても、ほかの頼みは空いたスレッドが引く（1 本だと、REST の VDS が次のサーバへ移れず、止まった VDS の後ろの ACME も失敗した）。
  呼び手は `ctrl_http::LOOKUP_TIMEOUT`（30 秒。glibc は 5 秒ごとに問い直すので、接続の上限と同じ 5 秒だと 1 回の再送が要る名前解決が
  必ず失敗した）まで待ち、諦めた頼みはスレッドが引かずに捨てる。待つのは VDS・ACME のスレッドだけで、終了は待たない。
- 名前を引くスレッドに全体の ruleset を掛けない。Landlock は許可のパスを辿った先の inode に規則を付けるので、`/etc` を許しても
  systemd-resolved の `/etc/resolv.conf`（`/run/systemd/resolve/stub-resolv.conf` へのリンク）は読めず、ファイルそのものを許すと
  名前の付け替えで置き換わったファイルを読めない。libc は読めない `resolv.conf` を無いものとして `127.0.0.1` へ問い合わせるので、
  誤りの理由が見えない。制御プレーンの名前解決のスレッドは、最初の名前解決の前に専用の ruleset を自分に掛ける
  （`security::landlock_confine_resolver_thread`。`apply_landlock` が seccomp の前に作る）。許すのは読み取り（ファイルを読む・
  ディレクトリを読む）だけで、`/etc`・`/usr`・`/lib`・`/lib64`、名前解決のファイルの実体がその外にあれば実体を置くディレクトリ
  （作るときに 1 回解決する。ファイルでなくディレクトリに許すので、付け替えの後も読める。`/` の直下の実体はそのファイルだけ。先の
  無いリンクは鎖を字面で辿り〈`security::dangling_link_target_dir`〉、最後の先を置くディレクトリが在って `/` でなければそこを許し、
  許せなければ起動で警告する。黙って飛ばさない）、`landlock_read_paths` の項目。扱うアクセスは
  その ABI が知る全部（許さないものは全部拒む）。掛けられなければそのスレッドは引かない。上流とヘルスチェックの名前解決は今も全体の
  ruleset の中（B-688）。
- VDS のスナップショットは Landlock の外で適用するので、ワーカーに渡すためにファイルを読むルート（`mode = "memory"` の File と
  事前圧縮した兄弟）は、Landlock を掛ける設定では許可の下に限る。確かめるのはスナップショットの値でなく、読む所
  （`config::open_served_file`・`config::check_served_file`。クライアントへ返すファイルを開く唯一の入口）。限りを入れるのは読み込み
  そのもの: オーバーレイを当てる唯一の所（`config_override::apply_to_toml_str`）が、この読み込みの当てたオーバーレイが `route` を
  持てば（`vds::apply_overlay` が真）、読み込みの残りをそのスレッドで限り（`config::limit_served_files_in_this_load`）、読み込みを
  始める関数（`load_config`・`load_config_without_tls`・`test_config_file`・`test_config_for_startup`）の守り
  `config::ServedFileLoad` が始めと終わり（誤り・panic でも）に外す。根は、起動が VDS の手伝いのスレッドを作る前に 1 回だけ置く
  Landlock の許可（`config::set_served_file_allow_lists`。プロセスで 1 つ。設定の `landlock_read_paths`・`landlock_write_paths`）。
  だから受け入れた後のローカルのリロード（SIGHUP・管理 API）も限られる（差し替えから戻すまでの間は、下の設定の入れ替えの錠で
  ほかの読み込みが走らないが、限りはその窓でも読み込みそのものに効く）。限るかを、読み込みを頼む側（スレッド・呼び出し元）で
  決めない（以前は適用の手伝いのスレッドだけが根を置いたので、同じオーバーレイを当てた別のスレッドの読み込みは外を読んだ）。
  読み込みは上書き（環境変数・CLI・ライブラリのフック）を全部当てた後の値でルートを組むので、どこから来た値でも同じ所で断る。
  ルートがローカルの設定から来る読み込み（起動・ルートを持つ
  スナップショットが無い間のリロード）は限らない。クライアントへ返すファイルを読む読み込みの入口を足すときは、守りを置く。
  根の外は、ファイルを調べる前に断り（在る・無いで文を変えない。ルートのパスが在るかを調べる
  `validate_route_config` もその前に `check_served_file` を呼ぶ）、開いた記述子の実体（`/proc/self/fd`）でも確かめる。設定のロードでファイルの中身を読む新しいキーを足すときは、その中身がクライアントへ返らないか・
  返るなら `open_served_file` を通すかを決める。設定の読み込みの誤りの文は NACK として制御プレーンへ返るので、ファイルのバイトを
  載せない（PEM の誤りは `tls_reload::pem_error_text` を通す。B-657）。
- スナップショットに読ませられる範囲は、降格の前後で同じにする。最初のスナップショットの待ちは降格の前なので、Linux の VDS の
  ファイルの手伝いは、作るときに降格先の利用者の実効の身元になり（`vds::take_drop_identity`。補助グループ無し・実効の gid と uid・
  実効のケイパビリティは `CAP_SETUID`・`CAP_SETGID` だけ。実と保存の id は 0 のまま）、各段を読み返す。`FileHelper::spawn` はそれを
  待ってから返し、なれなければ起動を失敗にする。fsuid・fsgid だけでは足りない（`/proc/sys` は実効の uid・gid、`/proc/<pid>/maps`
  などはケイパビリティで判定する）。スレッドの資格だけを変えるときは syscall を直に呼ぶ（glibc・musl の `setgroups`・`setgid`・
  `setuid`・`setresuid` などは全スレッドへ広げ、1 本でも失敗すると glibc は abort、musl はプロセスを止める）。手伝いに残す
  `CAP_SETUID`・`CAP_SETGID` は、後の降格（`system::drop_privileges`）が全スレッドで通るためのもの。降格の手順を変えるときは、
  手伝いの資格でも各段が通るかを確かめる（B-657 のチケットに 1 段ずつの流れがある）。Linux 以外は B-664（B-657）。
- 設定を入れ替える読み込み（`config::reload_config`。SIGHUP・管理 API のリロード）と VDS の適用（`vds::apply_overlay_file_side`。
  オーバーレイの差し替えから、読み直し、断ったときの戻しまで）は、設定の入れ替えの錠（`config::lock_config_install`）を握る。
  入れ替える経路を足すときは `reload_config` を呼ぶか、錠を握って `reload_config_locked` を呼ぶ（錠を 2 度握らない・別の錠を
  足さない）。錠は制御プレーンのスレッドだけが握り、要求の経路・ワーカーでは握らない。読み込みの途中の panic で毒になっても
  外して握る（錠が無いと、読み込みの番号が入れ違って入れた設定の静的配信のハンドルが退き、差し替えてから戻すまでの
  スナップショットをほかの読み込みが拾った。B-622）。
- 降格とサンドボックスの前に作る制御プレーンのスレッドは、起動の途中に起動の身元（root）で設定・スナップショットが指す
  ファイルを読まない。リロードのスレッドは起動を終えた印（`server::mark_startup_complete`。降格・lockdown・Landlock・seccomp の後、
  プロセス全体のサンドボックス〈capability mode・pledge・sandbox_init〉を掛けるスレッドの終わりの後）までリロードを始めず、
  届いた要求は旗に残して起動の後に 1 回処理する（B-696）。起動の途中に読む必要のあるスレッドは降格先の身元になる（VDS の
  手伝い。上）。証明書のリロードのスレッドは、起動が既に読んだ `[tls]` の証明書・鍵（ACME なら置き場所）だけを読み、リロード・
  スナップショットではそのパスが変わらないので対象外。
- FreeBSD capability mode 下の上流接続は `connect_broker`（サンドボックス外の子プロセス）経由。本体が渡すのは
  起動時に確定した許可リストの **添字だけ**（アドレス・ホスト名・パスの文字列を受け付けるプロトコルにしない）。
  新しい接続経路を足すときは reactor の `connect*` か `connect_broker::connect_std_*` を通す（F-182）。
- container_security の判定は「本当に走ったか」を見る。h3spec の打ち切り・testssl の常時スキップ・サニタイザの
  起動失敗・h2spec の full の失敗（B-503）を ok と報告していた（B-100〜B-103 はすべてハーネスを直して初めて見つかった）。LeakSanitizer は
  終了時にしか走らず、veil の seccomp・Landlock・特権降格があると ptrace できずに落ちる（B-116）。
- 脆弱性の検査（grype・Trivy・cargo-audit・cargo-deny）は、直す版の無いもの・保守終了・yanked も失敗にする
  （`only-fixed`・`--ignore-unfixed` を戻さない）。直せないものは土台のイメージや依存を替えて取り除き、やむを得ず残すときは
  理由付きの ignore にする。cargo-audit はリポジトリ内の全 Cargo.lock を見る（B-158）。
- OS のサンドボックスがプロセスに読ませる範囲（unveil・Seatbelt の許可、capability mode の起動時の静的配信のディレクトリの表）を
  変える変更は、利用者の文書（`docs/guide/security.md` の英日）に範囲と「Changed in」を書き、その OS の security-e2e
  （`tools/qemu/bsd-security-e2e-guest.sh`）に、広げた範囲が要る場面（リロードの後・名前の付け替えの後）と、範囲の外を開かない
  ことの確かめを足す（B-621 の 2 回目: 1 つのファイルのルートの許可をファイルからファイルのあるディレクトリへ広げた）。
- OS ごとのセキュリティ機構の分岐（Linux = seccomp / Landlock / CBPF、FreeBSD = capsicum、OpenBSD = pledge / unveil、
  NetBSD = chroot と特権の降格、macOS = Seatbelt）と、capability mode の下の `openat`・`server::cap_safe_sleep` の規則は
  [runtime-and-platforms.md](runtime-and-platforms.md) の「ランタイム・プラットフォーム」にある。

## メッシュの安全上の設定

- 制御プレーンの TLS の一覧（`tls_params`）の扱い: 許す一覧は、対応づけられない要素を捨てても許す範囲が広がらない。除く指定（`!`・`-`）は
  捨てると広がるので拒否する。結果が空になる形も拒否する（B-1027）。
- 型で読まない欄のうち、安全の指定を強める物（例: `compliance_policies`）は `#[wire(deny(番号, …))]` で宣言する。宣言の無い番号と範囲の外の
  列挙値は、当てた版が在れば残る側になり、同じ更新で強めた指定が 1 つも効かない。範囲の外の値も閉じる側にする列挙は `values(any, …)` にして
  変換で断る（B-1027）。
- rustls の `ignore_client_order` は版ごとに分けられない。TLS 1.3 を許す構成では立てず、スイートの一覧は許す集合としてだけ効かせる。
  「一覧で絞った」の判定に、この印を使い回さない（B-1027）。
- ほかの xDS の値の読み方と、閉じる単位の規則は、[protocols-and-proxy.md](protocols-and-proxy.md) の「HTTP/1.1・HTTP/2・HTTP/3・静的配信・
  プロキシ」にある。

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
- VDS を始める準備（`[vds]` の読み込み・URL・TLS の CA・クライアント証明書・鍵の読み込み）は、`vds::spawn_if_enabled` の中で
  main が VDS のスレッドを作る前に終える（transport によらない）。失敗したら `error!` を出して `NotWaited`（待たずにファイルの
  設定で起動を続ける）。最初のスナップショットの待ちに入った後で失敗し得るものを VDS のスレッドへ置かない。VDS のスレッドは
  `spawn_vds_thread` で作り、本体の終わり（panic も）を待ちへ知らせる（`ThreadEndNotice`。待ちは `ThreadStopped` ですぐに
  抜ける）。gRPC だけ TLS の準備をスレッドの始めで行い、失敗すると起動が `initial_fetch_timeout_ms` いっぱい待った（B-658）。
- VDS で配れる全体の値（`Runtime`）は、コードの表 `vds::RUNTIME_KEYS` とローカルの `[vds] runtime_keys`（起動時だけ読む）の両方にある
  キーだけにする。表に足してよいのは、リロードで本当に効き（ワーカーが読む所まで辿って確かめる）、サンドボックス・権限・待ち受け・
  TLS・制御の境界（`[vds]`・`[admin]` など）・ファイルのパスに関わらないキーだけ。足すときは
  `runtime_key_table_is_fixed_and_safe` の一覧と `every_runtime_key_takes_effect_on_apply_and_reverts` のキーごとの確かめを一緒に
  直す（無いと落ちる）。ガイド（英日）・`vds-schema.json`・`examples/config.toml` のキーの表も同じ変更で直す（F-391）。
- リソースの種類を足したら `vds::SUPPORTED_TYPES` にも足す（`Node.supported_types` で制御プレーンへ伝える）。知らない `@type` は
  スナップショットの全体を拒否するので、制御プレーンはこれを見て送り分ける（F-391）。
- VDS の規則は「配られていない種類は、ファイルの値」。Route が 1 つも無く、ほかのリソースがあるスナップショットはファイルの
  ルートに戻り、空のスナップショットだけが「ルート無し」になる。新しい種類を足すときも同じにする（F-391）。
- 制御プレーンが送った名前を NACK・ログに出すときは、数と長さの上限を掛ける（`vds::MAX_NAMED_KEYS`・`config::MAX_SHOWN_BYTES`。F-391・B-779）。
- crates/（veil-macros・veil-capi・veil-python）はワークスペースメンバー。Dockerfile の cacher 段と `.dockerignore` に `crates/`・`benches/` が要る。
- Kubernetes の Service に `appProtocol` を付けない（Linkerd は `http` を HTTP/1.1 固定と解釈し h2c が壊れる。F-196）。
- 設定の toml の誤りは `config_override::apply_to_toml_str_at` を通し、`toml::de::Error` の `Display` をそのまま文にしない（原文の行を
  含む）。VDS の外（NACK・管理 API）へ返すのは `ConfigTextError::external`。ファイルから来る `message()` は入れない。理由を返すのは、
  オーバーレイだけを読んで同じ誤りになる（スナップショットの値だけで決まる）ときに限る（B-779）。
- 制御プレーンが送った文字列を誤りの文に入れるときは `config::shown`（64 バイト・制御文字と双方向の制御文字と `\` のエスケープ）を
  通す。NACK と管理 API の最後の誤りは `record_rejected`・`record_connection` が 1 行・1,024 バイトにする（B-779）。
- URL を文に入れるときは `config::without_userinfo` を通す。authority を切り出さず最後の `@` まで伏せる（パスワードは `/?#` を
  含み得る。B-779）。
- PEM の誤りは `tls_reload::pem_error_text` で文にする（`Display`・`Debug` はファイルのバイトを含む。B-779）。
- serde の誤りの文（`toml::de::Error::message()`・`serde_json::Error` の `Display`）は値を写す。ログ・誤りの文に入れる前に
  `config::without_values`（serde_json は `config::json_without_values`）を通す。誤りどうしの比較は生の文のまま。
  `Deserialize` の手書きの実装の `custom` の文には値を入れない（B-801）。
  serde の後の検査の文は `without_values` を通らないので、値を入れないことは、文を書く側が守る。
- 設定・VDS 由来の URL をログ・誤りの文に出すときは `config::shown_url`（伏せ字 + `shown`）、管理 API の JSON へは
  `config::without_userinfo` を通す（`shown_url` は 256 バイトまで）。名前は `shown`（64 バイト）、パスを含む読み込みの誤りの文は全体を `config::load_text`（1 行・4,096 バイト。
  `\` は Windows のパスのためにそのまま）に通す。ホスト名にも URL の userinfo と改行が入り得る（`ProxyTarget::parse`・
  `ctrl_http::parse_url` は userinfo をホスト名の一部にする）ので、ホスト名を出す所も同じ（B-806）。
- 設定の IP・CIDR の項目は `CidrRange::parse_entry` で読む（検査と適用で同じ）。適用の側は、読めない項目を黙って
  捨てない: `blocked_ips`・`source_ip` は誤り、`IpFilter::from_lists` は閉じる側へ倒す（B-781）。
- 読み手で解釈が割れる書き方（先頭の 0・符号・長すぎる接頭辞）は、そろえて 1 つの読み方にせず、設定の誤りにする
  （更新しただけで許可が広がる。先頭の 0 は 8 進と読む実装がある。B-781）。
- 設定の文字列を別の読み手が解析する一覧（`source_ip`）は、読み込みで `normalize_ip_list` を通して表記をそろえる。
  表記をそろえて当たる項目が増える変更は、許可に使う一覧で通る接続元が増えるので、利用者に見える変更に書く。
- 制御プレーンから受けた秘密（証明書の鍵など）を持つ型は、`Debug` を手で書き（名前・長さ・指紋だけ。derive しない。
  `prost::Message` の derive は `Debug` も作るので、そのまま使わない）、`Clone` を付けず、受けたバッファを全部 `Drop` でゼロにする
  （証明書の欄に鍵が混ざって届くことがある。`vds_secrets::WipeOnDrop`。新しい `unsafe` を書かず `system::secure_zero` を使う）。
  誤りの文は「秘密の名前 + 種類」にし、PEM・DER のバイトも、解析のライブラリの誤りの文もそのまま入れない（NACK・ログ・管理 API
  へ出る。PEM の誤りは `tls_reload::pem_error_text`）。形の検査を通っていない名前も入れない。秘密の項目を足したら、PEM の一部が
  `Debug`・誤り・状態に出ないことを見る試験（`vds_secrets::tests::assert_no_pem`）に足す（F-390）。
- 1 つの応答の秘密は、全部を組み立てて検査してから入れる。今の値と中身が同じ再送は、期限を見ず差し替えもしない（制御プレーンは
  毎回全部を送るので、期限の切れた 1 件が、ほかの秘密の更新を止める）。参照の外れた秘密は、表が `Weak` で持ち、最後の持ち主が
  離れた時点で捨てる。ハンドシェイクから読む口では、共有の `Arc` を外側から複製しない（`SecretSlot::certified_key`。
  `load_full` は管理用。F-390）。

## 配布（F-247〜F-256）

- 設定ファイルは `-c` → 環境変数 `VEIL_CONFIG` → 既定のパス（`config::default_config_path`。ビルド時の
  `VEIL_DEFAULT_CONFIG_PATH`、Windows は `%ProgramData%\veil\config.toml`）で決める。**設定を内蔵しない**（無ければ止まる）。
- 既定の設定とページの正本は `packaging/defaults/`（`tools/release/render-defaults.sh` が入手経路ごとに作る）。
  `packaging/container/config.toml` は生成物（`render-defaults.sh --check` が一致を確かめる）。各パッケージは既定の設定と
  ページを OS の場所に置き、上げても利用者の設定を上書きしない。バイナリだけの入手経路は設定を入れない（文書に書く）。
- 公開は GitHub Release の **draft** まで（`release.yml`）。本文は `docs/releases/v<版>.md`（git で管理。無ければ止まる）。
  ページの公開は人が行い、その契機で `release-downstream.yml` が下流の配布先を更新する。

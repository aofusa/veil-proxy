# B-512: サンドボックスの名前空間（`sandbox_unshare_*`）を背景のスレッドを作った後に main のスレッドで作るので、`sandbox_unshare_user`・`sandbox_unshare_pid` は起動を止め、ほかの名前空間は先に作ったスレッドに効かない

**状態: 実装済み・確かめの途中（2026-11-30、fix/v0120-startup-config。Linux の非 root の試験まで。root での確かめ〈nightly の
`privileged-e2e`〉が残る。2026-11-30 起票。[B-507](B-507-privileged-port-bind-after-privilege-drop.md) の確かめ〈2026-11-29〉の批評で
`sandbox_unshare_user` を見つけ、2026-11-30 に PID の名前空間の実験を足した）**

## 事象

- `src/entry.rs:716` の `apply_sandbox_setup`（`src/security.rs:2129`）→ `apply_namespaces`（`src/security.rs:2211-2262`）は、設定の
  `sandbox_unshare_*` のフラグを 1 回の `unshare(2)` にまとめ、main のスレッドで呼ぶ。この時点で、ログ（ftlog。`src/entry.rs:191` の
  `init_logging`）、ACME の HTTP-01 の応答（`:208`）、OpenTelemetry のエクスポータ（`:464-468`）、設定・証明書のリロード、VDS、ACME の発行、
  アクセスログの書き出し（`:659`）、シグナル、ヘルスチェック、キャッシュの掃除、Wasm の tick・gRPC のスレッドが既に動いている（ほかは
  `:511`・`577`・`582`・`663-680`）。
- `sandbox_unshare_user = true`: `unshare(CLONE_NEWUSER)` は、呼んだプロセスが複数のスレッドを持つと EINVAL になる（unshare(2)。カーネルは
  `CLONE_NEWUSER` に `CLONE_THREAD` を足して確かめる）。
  - 非 root の veil に `enable_sandbox = true`・`sandbox_unshare_user = true` を与えると、`Failed to apply sandbox restrictions: Failed to
    unshare namespaces: EINVAL` → `Server startup aborted` で終了コード 1 になった（既定の `allow_security_failures = false`。
    `src/entry.rs:742-746`）。`allow_security_failures = true` なら、名前空間も bind mount も掛けないまま起動を続ける（`:736-741`）。
  - EINVAL はカーネルが権限の検査より先に返すので、root でも同じ見込み（root では動かしていない）。
  - 添えるヒント「may require root or CAP_SYS_ADMIN」（`src/security.rs:2255`）と「Sandbox may require root privileges or CAP_SYS_ADMIN」
    （`src/entry.rs:741`・`745`）は、この場合は的外れ。
- `sandbox_unshare_pid = true`: `unshare(CLONE_NEWPID)` の後、呼んだスレッドは新しいスレッドを作れない（カーネルの `copy_process` は、子の
  PID の名前空間が自分と違うときの `CLONE_THREAD` を EINVAL で断る）。root ではこの `unshare` が通るので、その後の main のスレッドの作成が
  失敗し、ワーカー（`src/listener_workers.rs:36-44` の `expect("failed to spawn I/O worker thread")`）で起動の途中で panic する見込み
  （veil では動かしていない。静的配信の監視〈`src/entry.rs:912`〉は作れなくても `src/cache/watch.rs:196-204` で警告を出すだけ）。
- マウント・UTS・IPC・ネットワークの名前空間は、呼んだ main のスレッドと、その後に作るスレッド（ワーカー・静的配信の監視）にしか効かない
  見込み（推測。名前空間はスレッドごとに持ち、`unshare` は呼んだスレッドの分を変える）。先に作った背景のスレッドは元の名前空間に残る。
  - `sandbox_unshare_mount` の bind mount（`sandbox_ro_bind_mounts` 等）は、背景のスレッドには見えない。
  - `sandbox_unshare_net = true` では、ワーカーは新しい空のネットワークの名前空間で listen し、ヘルスチェック・VDS・ACME は元の名前空間で
    動く（文書は「ネットワークを使えなくする」とだけ書く）。
  - `sandbox_unshare_mount`・`sandbox_unshare_uts`・`sandbox_unshare_ipc` は既定で true（`src/config/compression.rs:640-667`）なので、
    `enable_sandbox = true` にするだけでこの形になる。[B-219](B-219-seccomp-landlock-worker-threads-only.md) の Landlock と同じ形の空白。
- 同梱の設定は全部 `enable_sandbox = false`（`packaging/defaults/security/*.toml`、helm、container_security の固定の設定）。v0.5.0〜v0.8.0 の
  deb・rpm の既定の設定は `enable_sandbox = true` だった。`enable_sandbox = true` を使う試験は無い（`examples/config.toml` のコメントの例だけ）。

## 確かめたこと

- 2026-11-29（批評）: 1 本のスレッドの Python では `unshare(CLONE_NEWUSER)` が通り、スレッドを 1 本作った後は `CLONE_NEWUSER` だけでも、veil と
  同じ `NEWUSER|NEWNS|NEWUTS|NEWIPC` でも EINVAL になった。このカーネル（6.8）で、スレッドの検査で EINVAL になるのは `NEWUSER` だけ
  （`NEWPID`・`NEWNS`・`NEWUTS`・`NEWIPC`・`NEWNET` は非 root で EPERM）。非 root の veil で上の終了コード 1 を確かめた。
- 2026-11-30: 子プロセスで `unshare(CLONE_NEWUSER | CLONE_NEWPID)` の後に `pthread_create` を呼ぶと 22（EINVAL）を返し、対照の
  `unshare(CLONE_NEWUSER)` だけでは作れた（Python から libc を直接呼んだ。台本は `docs/artifacts/v0120-docs/verify-tickets/ns2/pthread_rc.py`、同じ日に回し直した出力は
  `ns2/pthread_rc.out`）。
- スレッドごとの名前空間（先に作ったスレッドが元の名前空間に残ること）は、この端末では試せなかった（`kernel.apparmor_restrict_unprivileged_userns = 1`
  のため、特権の無い user namespace の中で `unshare(CLONE_NEWNET | CLONE_NEWNS)` が EPERM になる）。root か VM で確かめる。

## 改修案

- 名前空間を作るのを、最初のスレッドを作る前へ動かす。最初のスレッドは `src/entry.rs:191` の `init_logging` で ftlog が作り、ACME の
  HTTP-01 の応答（`:208`）と OpenTelemetry のエクスポータ（`:464-468`）も `:511` より前にスレッドを作るので、ログの初期化より前に置く
  （設定は `:224` で読むので、`:183` のログの設定と同じように、サンドボックスの設定だけを先に読む。そこでの誤りは標準エラーへ書く）。
  背景のスレッドは名前空間の中で作られ、同じ名前空間と bind mount を見る。`sandbox_unshare_user` も 1 本のスレッドのうちに呼べる（その後の
  資格情報の扱い〈uid の写像〉は別に決める）。ACME の HTTP-01 の bind（`:208`）・B-507 の降格の前の bind との順を確かめる。
- `sandbox_unshare_pid` は、veil がスレッドを作る形とは合わない（呼んだスレッドがスレッドを作れなくなる）。設定から外すか、指定されたら起動を
  止めて理由を出す（PID の名前空間には fork した子を入れる必要がある）。
- EINVAL のときのヒントを直す（権限ではなく、スレッドの数か設定の組み合わせが原因であることを出す）。
- `sandbox_unshare_net` の文書に、名前空間の中のリスナーには外から届かないこと（ワーカーは空のネットワークの名前空間にいる）を書く。
- 試験: root で起動する E2E（B-507 の root の E2E と同じ置き場所）で、`enable_sandbox = true` の既定（mount・UTS・IPC）で起動でき、
  `/proc/<pid>/task/*/ns/mnt` が全スレッドで同じであることを確かめる。`sandbox_unshare_user`・`sandbox_unshare_pid` の扱いも確かめる。

## 対応（2026-11-30）

- 名前空間の作成（`unshare(2)` だけ）を、起動の最初、ログの初期化（最初のスレッド）より前へ動かした
  （`security::unshare_sandbox_namespaces`。`src/entry.rs` の先読みの直後）。`[logging]` と `[security]` は 1 回の解析で先読みする
  （`config::load_early_sections`）。ログより前なので、失敗は標準エラーへ書き、成功の文はログの初期化の後に出す。
- **改修案の「名前空間を作るのを最初のスレッドの前へ動かす」は、`apply_sandbox_setup` ごと動かすと壊れる**: マウントまで
  `load_config` より前になり、既定の `sandbox_tmpfs_mounts = ["/tmp"]` と最小の `/dev` が、設定・証明書・静的ルートの読み込みより前に
  掛かる。早めたのは `unshare` だけで、マウントとホスト名は今の位置（設定の読み込みの後、bind・降格の前）に残した。後から作った
  スレッドも同じマウントの名前空間を指すので、後のマウントも全スレッドから見える。
- マウントとホスト名は、最初の段で名前空間を作れたときだけ適用する（作れていない名前空間に適用すると、ホストのマウント・ホスト名を
  書き換える）。先読みと読み込みで `sandbox_unshare_*` が食い違えば起動を止める。
- スレッドが 2 本以上あるプロセス（スレッドを起動済みのプログラムへのライブラリの組み込み）では、名前空間を作らずにエラーにする。
  `allow_security_failures = true` なら警告して、名前空間・マウント・ホスト名なしで続ける。
- `sandbox_unshare_user = true`・`sandbox_unshare_pid = true` は設定の検証で止める（`veil -t` と起動。Linux で `enable_sandbox = true` の
  とき。`config::validate::validate_sandbox_namespaces`）。先読みの段も同じ検証を通してから作る（通らない設定では `unshare` を試みず、
  `load_config` の検証に設定の誤りとして報告させる）。
  - `sandbox_unshare_user`: 1 本のスレッドのうちに呼べても、uid の対応付けを書かないので名前空間の中で root でなくなり、降格が黙って
    飛ばされ、/proc のマウントと 1024 未満の bind が失敗する（推測。動かしていない）。今も EINVAL で起動しないので、壊れる利用者は
    いない。
  - `sandbox_unshare_pid`: 呼んだスレッドがその後スレッドを作れない（2026-11-30 の実験）。
- `unshare` の失敗のヒントを errno で分ける（EPERM は root か CAP_SYS_ADMIN、EINVAL はスレッドの数か組み合わせ）。
- `sandbox_unshare_net = true` のときは、起動時に警告を出す（リスナーに外から届かず、上流・ACME・VDS・OpenTelemetry にも届かない）。
- 試験: 単体（検証・フラグ・スレッドの数・複数スレッドの拒否・ヒント）、自己完結型 E2E（`tests/standalone/privilege_tests.rs` の
  `b512_`: `-t` と起動での設定の誤り、非 root で作れないときの標準エラーと終了コード 1・`allow_security_failures` での継続）、
  root の E2E（`privileged_sandbox_namespaces_cover_every_thread`: 既定の mount・UTS・IPC と降格で、全スレッドの
  `/proc/<pid>/task/*/ns/{mnt,uts,ipc}` が同じで試験のプロセスと違う）。
- 文書: `security.md`（英日。順・表・マウントの共有・ライブラリ）、`examples/config.toml`。
- 挙動の変更（リリースノートに書く）: 名前空間が全スレッドに効く（`sandbox_tmpfs_mounts` の下の設定・証明書はリロードで読めない。
  `sandbox_unshare_net` では ACME・VDS・OpenTelemetry・ヘルスチェックも通信できない）。`sandbox_unshare_user`・`sandbox_unshare_pid` は
  設定の誤りになる。

残り（確かめ）:

- [x] root の E2E を実際に走らせる（nightly の `privileged-e2e`）: run 46524869437・46527522427・46531333712（io_uring・epoll）で
  `privileged_sandbox_namespaces_cover_every_thread` が通った（root で `enable_sandbox = true` と降格を組み合わせ、veil の全スレッドが
  同じ新しい mount・UTS・IPC の名前空間にいる）。
- [ ] Windows・macOS・BSD のビルド（Linux だけの分岐の cfg）

## 関連

- [B-507](B-507-privileged-port-bind-after-privilege-drop.md)（降格の前に bind する案の置き場所。名前空間の準備の後に置く）
- [B-219](B-219-seccomp-landlock-worker-threads-only.md)（seccomp・Landlock を背景のスレッドにも掛けた。Landlock は TSYNC が無いので一部だけ）
- [B-250](B-250-sandbox-capabilities-bounding-set-only.md)（サンドボックスの capability の削除）

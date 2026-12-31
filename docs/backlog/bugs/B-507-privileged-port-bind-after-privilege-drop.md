# B-507: 特権の降格の後にリスナーを bind するので、root で起動して `drop_privileges_user` で降格すると 1024 未満のポートを開けない（しかも起動の失敗にならない）

**状態: 完了（2026-12-31。確かめの箱が全部閉じた。これより後ろの文は完了の前の記録）。実装済み・確かめの途中（2026-11-30、fix/v0120-startup-config。案 A と案 C。Linux の非 root の試験〈io_uring・epoll〉まで通した。
root・Docker・BSD・Windows・macOS の確かめは済み。残りはライブラリの E2E の箱だけ（[B-1402](B-1402-library-e2e-rust-modes-not-in-any-gate.md)。
下の「対応」の「残り」）。2026-11-28 起票、feat/v0120-docs-cleanup。
[F-341](../features/F-341-user-docs-structure.md) で `[security]` の説明を `security.md` へ移した後の独立のレビューの指摘を、コードで確かめた。
2026-11-29 に、降格の後と同じ状態〈非 root・capability 無し〉の release ビルドで、443 の bind が EACCES になり、全リスナーが失敗すると
終了コード 0 で終わることを確かめた）**

## 事象

- veil は降格の後でリスナーを bind する。降格の前に bind するのは ACME の HTTP-01 のリスナー（`src/entry.rs:208` の `acme::bootstrap` →
  `src/acme/challenge.rs:83`。既定は `0.0.0.0:80`）だけ。
  - `src/entry.rs:756` で `drop_privileges` を呼ぶ。
  - HTTP の TCP: `src/entry.rs:1097` の `listener_workers::spawn_tcp_listener` の各ワーカーのスレッドが、`WorkerListenerSource::obtain`
    （`src/listener_workers.rs:93-104`）→ `server::create_listener` → `TcpListener::bind_reuse_port`（`src/runtime/uring/tcp.rs:189-238` で
    socket・`SO_REUSEPORT`・bind・listen を続けて行う）を呼ぶ。
  - HTTP/3 の UDP: `src/entry.rs:1406` の `spawn_http3_listener` で、main のスレッドが全ワーカーの分を続けて bind する
    （`src/listener_workers.rs:573-579`）。
  - `[[l4]]` の TCP・UDP: `src/entry.rs:1434` の `spawn_l4_listeners`（TCP は各ワーカーの `create_listener`〈`src/l4/server.rs:201`〉、UDP は
    `src/l4/udp.rs:93`）。
  - UDS: `spawn_tcp_listener` の中の prepare（`src/listener_workers.rs:66-80`）で main のスレッドが 1 回 bind する。
- `drop_privileges`（`src/system.rs:580-637`）は `setgroups(0)`・`setgid`・`setuid` だけで、`PR_SET_KEEPCAPS` も capability の付け直しもしない
  （`git log -S KEEPCAPS -- src/` は 0 件）。root から全 UID を非 0 にすると、カーネル（`security/commoncap.c` の `cap_emulate_setxuid`）は
  permitted・effective・ambient の capability を全部消す。glibc・musl の `setuid` は全スレッドへ配られる。systemd の `AmbientCapabilities` で
  入れた `CAP_NET_BIND_SERVICE` もここで消える。
- 設定の `sandbox_keep_capabilities`（`src/system.rs:677-737` で `SandboxConfig` へ写す）は降格の後の締め付け（`src/entry.rs:761-789` →
  `src/security.rs:2163` の `apply_sandbox_lockdown` → `apply_capabilities`〈`:2550-2593`〉。落とすだけ）なので、消えた capability は戻らない。
  `src/security.rs:2830` の `keep_capabilities = ["CAP_NET_BIND_SERVICE"]` は、試験だけが使う `recommended_sandbox_config()` の値。
- カーネルの `inet_bind`（`net/ipv4/af_inet.c:515-520`、IPv6 は `af_inet6.c:286-288`）は、ポートが `net.ipv4.ip_unprivileged_port_start`
  （既定 1024）未満で、netns の持ち主の user namespace で `CAP_NET_BIND_SERVICE` が無ければ `EACCES` を返す。
- **bind の失敗が起動の失敗にならない。** HTTP の TCP の失敗はそのワーカーのスレッドを終えるだけ（`src/listener_workers.rs:292-302`。
  ERROR の `Bind error` が 1 行）、HTTP/3 は 1 本も開けなくても `workers=0` で続け（`:573-580`）、`[[l4]]` もログを出すだけ。`src/entry.rs:1468`
  で `STARTUP_COMPLETED` を立ててから `:1470-1479` でワーカーを join するので、全リスナーが失敗すると `Server shutdown complete`（`:1496`）で
  **終了コード 0** になり、一部なら残りのリスナーで黙って動き続ける（1 で終わるのは `STARTUP_COMPLETED` の前に戻ったときだけ。`:117-121`）。
  `veil -t`（unit の `ExecStartPre`、BSD の rc の configtest）は bind しないので通り、`contrib/systemd/veil.service:38` の `Restart=on-failure`
  は終了コード 0 では働かない。B-507 に限らず、ポートの重複やアドレスの誤りでも同じ（[B-161](B-161-startup-failure-exit-zero.md) の修正は
  `STARTUP_COMPLETED` の前の return だけが対象）。
- 誰に出るか（今の既定の設定は全入手経路が 8080 の平文〈コンテナは `0.0.0.0:8080`、ほかは `127.0.0.1:8080`。`tools/release/render-defaults.sh:16-28`〉なので、そのままでは出ない）:
  - 出る: root で起動して降格する入手経路で、1024 未満のポートを足したとき。deb・rpm（`packaging/defaults/security/linux-package.toml:5`。
    unit は root で起動し `AmbientCapabilities=… CAP_NET_BIND_SERVICE` を付ける）、FreeBSD の port（`www`。`freebsd-package.toml:4`）・
    OpenBSD の port（`_veil`。`openbsd-package.toml:5`）・NetBSD の pkgsrc（`veil`。`netbsd-package.toml:4`）。BSD は capability が無いので、
    root から降格すると 1024 未満を bind できない（FreeBSD の `mac_portacl(4)` や `sysctl net.inet.ip.portrange.reservedhigh` 等の OS の設定を
    除く。OpenBSD・NetBSD に同じような設定があるかと、BSD で 443 が実際に失敗するかは、VM でまだ確かめていない）。
  - 出る見込み（推測。動かしていない）: コンテナのイメージ（root で起動して `nonroot` へ降格。`linux-container.toml:3`）を `--network host`
    か、sysctl を置かないランタイム（Podman は既定で置かない見込み〈`default_sysctls` の組み込みの既定は空で、同梱の `containers.conf` も `net.ipv4.ping_group_range` しか置かない〉、containerd 1.7 の CRI
    も置かない）で動かして 443 にしたとき。
  - 出ない: Docker 20.10 以降の私的な netns（bridge 等）。moby の `daemon/oci_linux.go` の `withCommonOptions` が
    `net.ipv4.ip_unprivileged_port_start=0` を置く（moby PR #41030。`--privileged` とは関係なく、`--sysctl` で上書きできる）。
    `tools/release/image-smoke.sh` は `drop_privileges_user = "nonroot"` で 80・443 を確かめて通る。containerd 2.0 の CRI も既定で Pod の
    netns に 0 を置く（hostNetwork の Pod を除く。user namespace の Pod を除くのは `ping_group_range` の方だけ）。同梱の Kubernetes のマニフェスト（uid 65532 の非 root で起動するので、
    降格は何もしない）、archive-*・winget（降格を設定しない）、Windows（降格はスタブ）、ACME の HTTP-01（降格の前に開く）、mesh の入口
    （`drop_privileges` を呼ばない）。
- 案内が 443 を勧めている: 雛形（`packaging/defaults/config.toml.in:33-40`。全入手経路の生成物に入る）、既定のページ
  （`packaging/defaults/www/quickstart.html:130-145`）、`docs/guide/configuration.md:108-170`（英日。443 と `nobody` への降格の例）。
  `render-defaults.sh linux-package` の生成物の中でも、36 行（`linux-package.toml:1-3` から来た「降格してから bind するので 1024 以上のポートを
  使う」）と 63・70 行（`config.toml.in` から来た「`[server]` に `listen = "0.0.0.0:443"` を足す」）が食い違う。
- いつから: `drop_privileges` を入れた c983b26a（2025-12-18。最初のタグは v0.1.0）から「降格 → bind」の順（v0.1.0 は `src/main.rs:3724` で
  降格 → `3748`・`3765` のスレッドで `create_listener`、v0.5.0 は `entry.rs:454` → `631`・`954`・`1063`、v0.11.0 は `749` → `1088`・`1376`・
  `1405`）。c98f3176（2026-07-06、v0.5.0）で unit を root で起動して veil へ降格する形にし、そのコメントに「降格後は
  `sandbox_keep_capabilities` で `CAP_NET_BIND_SERVICE` だけを残す」と書いたが、一度も成り立っていない（今の unit の注記〈`veil.service:70-75`〉は
  直っている）。v0.5.0・v0.6.0・v0.8.0 の deb・rpm は、既定の設定が `listen = "127.0.0.1:443"` と 80 番の平文（v0.5.0・v0.6.0 は
  `http = "127.0.0.1:80"` のリダイレクト、v0.8.0 は `listen_cleartext = "127.0.0.1:80"`。v0.8.0 は `[http3] enabled = true` も）・`drop_privileges_user = "veil"`・`enable_sandbox = true` だったので、ホストに入れると起動直後に終了コード 0 で
  終わっていたとみられる（推測。古い版は動かしていない。当時のパッケージの試験〈v0.8.4 までの `packaging/scripts/test-deb.sh`〉は
  `--privileged` の bridge の Docker で 80・443 を見て通っていた）。[F-247](../features/F-247-distribution-foundation.md) で既定が 8080 になり
  （最初の公開は v0.9.1）、既定の設定では隠れた。
- 同じ根から来る守りの穴（Linux。実験はしていない）: 今は降格した利用者の uid でリスナーのソケットを作る（ソケットの uid は作ったときの
  fsuid。`net/socket.c:718`）ので、同じ uid の別のプロセスが同じアドレス・ポートの `SO_REUSEPORT` のグループに入り、新しい接続の一部を
  受け取れる（`net/ipv4/inet_hashtables.c:766`・`775` の `uid_eq`）。FreeBSD の `www` や例の `nobody` のように共有されがちな利用者で意味が
  ある。平文のリスナーなら要求も読める。FreeBSD の `SO_REUSEPORT_LB` の規則は確かめていない。

## 確かめたこと（2026-11-29）

- 起動の経路が HEAD と同じ release ビルド（2026-11-26 のビルド。起動の経路のファイルの最後の変更は 2026-11-25 で、ログの行番号も HEAD と合う）を
  uid 1000（`net.ipv4.ip_unprivileged_port_start=1024`）で動かした。降格の後の状態（非 root・capability 無し）は、bind の検査では非 root の
  起動と同じ。
  - `127.0.0.1:443` だけ: `[cleartext 0]`・`[cleartext 1]` の `Bind error: Permission denied (os error 13)` がワーカーごとに 1 行ずつ → `Server shutdown complete` → 終了コード 0。
    `veil -t` は 0。
  - 443 と 38080: 38080 で 200 を返し続け、SIGTERM で終了コード 0。
  - HTTP/3 の 443: `[tls HTTP/3 0] Server error: Permission denied (os error 13)` の後、`workers=0` のまま 38080 を配り続けた。
- root で起動して `drop_privileges_user` で降格する形そのものは動かしていない。BSD・Podman・`--network host` も動かしていない。
- 確かめの全文と実験の設定は `docs/artifacts/v0120-docs/verify-tickets/`（`b507.txt`・`B-507/run/`・`critic.txt`）。

## 改修案

- 案 A（推奨）: 降格の前に、main のスレッドで INET のリスナー（HTTP の TCP・HTTP/3 の UDP・`[[l4]]` の TCP・UDP。特権ポートに限らず全部）を
  bind・listen し、fd をワーカーへ渡す。置き場所はサンドボックスの準備（`src/entry.rs:707-750`）の後、`drop_privileges`（`:756`）の前
  （`sandbox_unshare_net` の挙動は今と変わらない。`sandbox_unshare_user` は別の理由で起動できない。[B-512](B-512-sandbox-namespaces-after-threads.md)）。
  - HTTP の TCP: `WorkerListenerSource`（`src/listener_workers.rs:57-61`）に、事前に開いた fd の列を足す。main で thread_id = 0..workers の順に
    今の `server::create_listener`（`SO_REUSEPORT`・FreeBSD の capsicum の権限の制限・worker 0 の振り分けの CBPF をそのまま使う）を呼ぶ。TCP の
    ソケットは `listen()` のときに reuseport のグループへ入るので、順に作ればグループの添字とワーカーの順が一致したまま保て（AGENTS.md の
    接続の集約。[F-303](../features/F-303-concentrate-connections.md)）、`wait_bind_turn` は要らなくなる。`ActiveSet::on_bound(0)` →
    `register_group`（`src/active_workers.rs:826-868`）も main で呼べ、ワーカーは `attach_current_worker`（`:872`）と fd からの `TcpListener` の
    作成だけにする（UDS の `OwnedListenerFd::dup_listener` と同じ形）。fd から runtime の `TcpListener` を作る関数を `runtime/uring/tcp.rs`・
    `reactor/tcp/unix.rs`・`reactor/tcp/windows.rs` に足す（AGENTS.md の B-69。Windows は降格しないので `cfg(unix)` の分岐でもよい）。
  - HTTP/3: `spawn_http3_listener` の bind のループ（`src/listener_workers.rs:573-579`。[B-402](B-402-http3-udp-bind-race-at-startup.md) で既に
    main で順に bind している）を関数に切り出して降格の前へ移す。
  - `[[l4]]`: `spawn_l4_listeners` の TCP（`src/l4/server.rs:201`）と UDP（`src/l4/udp.rs:93`）も同じように分ける。
  - bind の失敗は main で `STARTUP_COMPLETED` の前に return し、終了コード 1 にする（案 C が自然に付く）。
  - UDS は降格の後のまま（ソケットのファイルの持ち主と既定の 0660。`src/config/mod.rs:1546-1548`）。
  - 同じ reuseport グループのソケットは全部降格の前に作る（同じ uid でないと同じグループに入れない）。リロードはリスナーを開き直さない
    （`src/config/loaded.rs:292`・`524` の `same_listener_set`）ので困らない。グループの uid が root になるので、上の守りの穴も塞がる。
  - capsicum（`create_listener` の権限の制限は `CURRENT_CONFIG` を読むが `src/entry.rs:572` で保存済み。`cap_enter` はワーカーの開始の後）、
    pledge・unveil、NetBSD の chroot、connect_broker（リスナーは `SOCK_CLOEXEC` なので exec する子へ渡らない）と両立する見込み（BSD の VM では
    動かしていない）。
  - 手間: 中（3 つの経路と runtime の 3 実装、root の E2E・epoll の E2E・BSD の VM で数日）。
- 案 B（勧めない）: `setuid` の前に `prctl(PR_SET_KEEPCAPS, 1)` を呼び、降格の直後（ワーカーを作る前）に `capset` で permitted・effective を
  `CAP_NET_BIND_SERVICE` だけにする（effective は euid が 0 から非 0 になると必ず消えるので、戻す必要がある）。変更は小さい（1 日程度）が、
  直るのは Linux だけで、BSD の 3 つの入手経路は直らない。プロセスが生きている間 capability を 1 つ残す（乗っ取られたワーカーが 1024 未満の
  任意のポートを開ける）か、落とすために seccomp の後で `capset` を許すことになる。bind の失敗の黙った縮退は別に直す必要がある。
- 案 C（A・B のどちらとも併せて行う）: ワーカー・HTTP/3・`[[l4]]` の bind の失敗を起動の失敗（終了コード 1）にする。B-507 以外の bind の
  失敗（ポートの重複・アドレスの誤り）にも効く。一部のリスナーだけで動かしていた利用者には挙動が変わる（今の縮退は意図した仕様ではない）。
- 案 D（勧めない）: 降格をワーカーの bind の後へ動かす。ワーカーが root のまま接続を受け始める時間ができ、seccomp が `setuid` を禁じる
  （`docs/guide/security.md:104`）ので、「降格 → 締め付け → seccomp・Landlock」の順と capsicum・pledge・macOS の待ち合わせを全部組み直すことに
  なる。
- 試験（`tests/security` は無い。置き場所から決める）:
  - Linux のホストの netns で root で起動する E2E（GitHub Actions の ubuntu のランナーは sudo が使え、`ip_unprivileged_port_start` は 1024）。
    設定は `drop_privileges_user = "nobody"`、`listen = "127.0.0.1:443"`、`listen_cleartext = "127.0.0.1:80"`（`enable_secure_redirect = false`）、
    `[http3] enabled = true`、`[[l4]]` の TCP・UDP を 1024 未満（例 853）、`threads` を 3 以上（集約の CBPF の経路も通す）。確かめること:
    プロセスが生きている、`ss -ltnp`・`ss -lunp` で 443・80・853 が開いている、HTTPS・h2・HTTP/3（試験の quinn のクライアント）が 200 を返す、
    `/proc/<pid>/status` の `Uid` が nobody で `CapEff`・`CapPrm` が 0（案 A）、先にポートの 1 つを塞いでおくと終了コードが 1（案 C）。
    io_uring と `--features epoll` の両方で回す。
  - Docker の中の試験に `--sysctl net.ipv4.ip_unprivileged_port_start=1024` を付けた段を足す（`tools/release/image-smoke.sh` の `run_case`、
    `packaging/scripts/test-package.sh` の systemd のコンテナに 443 を足した段）。Docker の既定の 0 を打ち消して、ホストと同じ条件にする。
  - root のときだけ走る単体試験を、`capabilities_b250_tests`（`src/security.rs:6060-`）と同じく子プロセスで行う。子で `unshare(CLONE_NEWNET)`
    してから（新しい netns は 1024 から始まるので、外の Docker の 0 に左右されない）事前に bind し、`drop_privileges` を呼び、ループバックから
    接続して受理できることを確かめる。権限が無ければ飛ばすので、コンテナのビルドの `cargo test --lib` でも落ちない。
  - BSD の VM の試験（`tools/qemu/bsd-security-e2e-guest.sh` は `PORT=9443`）に、443 と `drop_privileges_user` を組み合わせた段を足す
    （FreeBSD は `www` + capsicum、OpenBSD は `_veil`、NetBSD は `veil`）。
- 今の試験で見つからなかった理由: イメージ・パッケージ・container_security の試験は全部 Docker の私的な netns で走る（moby が sysctl を 0 に
  する。`tools/container_security/fixtures/veil-config.toml` も 443・8443 と `nonroot` への降格の組み合わせ）。既定の設定は v0.9 から 8080。
  `veil -t` は bind しない。bind の失敗が終了コード 0 になる。BSD の security の E2E は 9443。[B-250](B-250-sandbox-capabilities-bounding-set-only.md)
  の確認は降格しない構成（root のまま keep で 0x400）だった。`tests/` に `drop_privileges` を使う試験が無い。

## 対応（2026-11-30）

案 A（降格の前に起動のスレッドが bind する）と案 C（bind の失敗は終了コード 1）を入れた。

- 起動の順: サンドボックスの準備の後、`drop_privileges` の前に、起動のスレッドが INET のリスナーを全部 bind する（`src/entry.rs` の
  「INET のリスナーの bind」）。HTTP の TCP は `listener_workers::bind_tcp_workers`（ワーカーの順に `server::create_listener`）、HTTP/3 の UDP は
  `listener_workers::bind_http3_sockets`、`[[l4]]` は `l4::server::bind_l4_listeners`（TCP はワーカーの順、UDP は 1 本。ネイティブハンドラの
  リスナーはハンドラの種類に合わせる）。1 本でも失敗したら `Bind error on …` を出して戻る（`STARTUP_COMPLETED` の前なので終了コード 1）。
  解析できない `[[l4]] listen` も同じ扱いになった（以前は L4 のスレッドがログを出すだけ）。
- ワーカーは bind 済みのリスナーを受け取る（`WorkerListenerSource::Tcp(Vec<TcpListener>)`）。**改修案の「fd から runtime の `TcpListener` を
  作る関数を 3 つの実装に足す」は要らなかった**: `TcpListener` は fd と印だけの値（Windows は fd と共有ソケットの `Arc`）で、起動のスレッドで
  作ったものをそのままワーカーへ move できる（HTTP/3 の `QuicUdpSocket` は B-402 から同じ形）。既存の `from_raw_fd_unix` は UDS の印を
  立てるので TCP には使えない。reactor の fd 表はワーカーの `block_on` が作るので、作ったスレッドに縛られない。
- 接続の集約（F-303）: グループの全部のソケットを起動のスレッドがワーカーの順に作るので、添字とワーカーの番号が一致する。
  `ActiveSet::register_group` は起動のスレッドが 1 回呼ぶ。`wait_bind_turn`・`on_bound`・`bind_turn` は消した。`WorkerEnv::balancing` も消した
  （ワーカーは bind しない）。
- UDS は今までどおり降格の後に bind する（ファイルの持ち主を降格先にする）。BSD・macOS の待ち合わせ（`listeners_ready`）は数え方を
  変えていない（数えるのは「ワーカーがリスナーを受け取った数」）。
- 試験（`tests/standalone/privilege_tests.rs`）:
  - どこでも回るもの: 塞いだポートで起動が終了コード 1 と `Bind error on …` で止まり、残りのリスナーも受けない（HTTP の TCP・HTTP/3 の
    UDP・`[[l4]]` の TCP と UDP）。接続の集約の回帰（4 ワーカーで起動し、振り分けが付き、64 接続が全部応答を受ける）。直す前の
    release ビルド（2026-11-26）は同じ条件で動き続けた（`[second 0] Bind error` を出して残りのリスナーで受ける）。
  - root で回るもの（Linux。`privileged_`）: 443・80・853 と `drop_privileges_user = "nobody"` で、HTTPS（HTTP/1.1・h2）・平文・HTTP/3・
    `[[l4]]` の TCP と UDP が通り、`/proc/<pid>/status` の Uid が全部 nobody、CapPrm・CapEff が 0、リスナーのソケットの持ち主が root。
    塞いだ 80 番では降格に進まず終了コード 1。root でない・1024 未満が特権でない netns では飛ばし、`VEIL_E2E_REQUIRE_ROOT=1` では失敗させる。
  - 改修案の「root のときだけ走る子プロセスの単体試験」は足していない（同じ環境でしか走らず、E2E が配線と仕組みの両方を見る）。
- CI・道具: nightly に `privileged-e2e`（io_uring・epoll。試験のバイナリを root で新しい netns の中で走らせる）。`image-smoke.sh` の
  `container` に `--sysctl net.ipv4.ip_unprivileged_port_start=1024` の段。`test-package.sh` に 80 番の段（コンテナの中で sysctl を 1024 に戻す）。
  `bsd-security-e2e-guest.sh` に 443 番と降格の段（FreeBSD・OpenBSD は `www`、NetBSD は `nobody`）。
- 文書: `security.md`（英日。Privilege Dropping・確かめ方の例・トラブルシュート）、`configuration.md`（英日）、`container.md`（英日）、
  `examples/config.toml`、`packaging/defaults/security/*.toml` と生成物の `packaging/container/config.toml`、`quickstart.html`、
  `contrib/systemd/veil.service`・`packaging/README.md` の注記、AGENTS.md（リスナー・ワーカーの節）。
- 挙動の変更（リリースノートに書く）: bind の失敗で起動が止まる（今までは残りのリスナーで動き続けるか、全部失敗すると終了コード 0）。
  起動のログの `[name id] Bind error` と HTTP/3 の bind の `Server error` は、`Bind error on listener …` の 1 行になる。

残り（確かめ）:

- [x] root の E2E を実際に走らせる（nightly の `privileged-e2e`）: run 46524869437 で 3 本のうち 2 本が通り、1 本は試験の期待値の
  誤り（`[server] listen` は `http2_enabled = true` を書かないと ALPN に h2 を出さない・待ち受け以外のソケットの持ち主まで
  数えていた）。直した版（run 46527522427・46531333712、io_uring・epoll）で 3 本とも通った: 443・80・`[[l4]]` の 53 を root で
  bind して nobody へ降格し、全プロトコルで応答する／bind の失敗は降格の前に終了コード 1 で止まる／（B-512）全スレッドが同じ
  新しい名前空間にいる。
- [x] `image-smoke.sh container`・`test-package.sh`（aofish の Docker、2026-11-30、a4cef160）: full-container のイメージの
  image-smoke は 14 項目とも ok（足した `container-privileged-ports`〈1024 未満を特権に戻したコンテナ〉で HTTP/1.1・HTTP/2・HTTP/3 が
  応答する）。そのバイナリで作った deb の test-package（debian:13）は 22 項目とも ok（足した「privileged port: GET / on port 80」
  「runs as the veil user」を含む）。
- [x] BSD の VM（`bsd-security-e2e` の 443 番の段。FreeBSD・OpenBSD・NetBSD）: 2026-12-30、main（fcff5168）の木で 3 つの OS とも
  通った。FreeBSD = `LOW-PORT http=200 user=[www]`・`SECURITY_E2E=PASS`、NetBSD = `LOW-PORT http=200 user=[nobody]`・`SECURITY_E2E=PASS`、
  OpenBSD = `LOW-PORT http=200 user=[www]`・`SECURITY_E2E=PASS`（3 つとも終了コード 0）。
- [x] Windows・macOS の実機（`cargo test` と自己完結型 E2E。起動のスレッドが作ったリスナーをワーカーへ渡す経路）: 2026-12-30、main
  （fcff5168）の dev-check。Windows = 自己完結型 E2E 52748250679 が 235 本とも通過（`b507_*` の 4 本を含む）。macOS = 自己完結型
  E2E 52748237598 で `b507_*` の 4 本が ok（全体は 416 本通過・赤 3 本。赤は B-507 と無関係 = B-1399・B-1400）。単体は macOS
  52624461751・Windows 52624475029 が成功。
- [x] ライブラリの E2E（`tests/api/library_e2e.sh all`。l4-handler の引数の変更）: 2026-12-31、bindings（52969478025）の
  Linux の 4 行で、`all` に当たる全部のモードが成功（`autobahn` は docker の像が無いので飛ばす）。`rust` の
  `tests/l4_handler_shutdown.rs`（`full,l4-handler`）を含む（[B-1402](B-1402-library-e2e-rust-modes-not-in-any-gate.md)）。
  ログで `ok   L4 handler connections are drained on SIGTERM (tests/l4_handler_shutdown.rs)` を確かめた（ジョブ `bindings linux-x86_64-rust`）。

## 文書の今の扱い（直す前の記録）

`docs/guide/security.md`（英日）は今の挙動を書く（feat/v0120-docs-cleanup）: veil は降格の後でリスナー（HTTP の TCP・UDS・HTTP/3 の
UDP と `[[l4]]` の TCP・UDP）を bind する（降格の前は ACME の HTTP-01 のリスナーだけ）。1024 未満のポートには、Linux では次のどれか。
(1) 非特権のユーザーで `CAP_NET_BIND_SERVICE` を持たせて起動する（バイナリへの `setcap`、または systemd の `User=` と
`AmbientCapabilities=`。`drop_privileges_user` は設定しない。systemd では `CapabilityBoundingSet=`・`AmbientCapabilities=` を
`CAP_NET_BIND_SERVICE` だけにする〈同梱の unit の `CAP_SYS_ADMIN`・`CAP_SETUID`・`CAP_SETGID` が残るため〉。seccomp・Landlock は
使えるが、`enable_sandbox` は `CAP_SYS_ADMIN` が要るので使えない）。(2) root のまま動かす（`enable_sandbox` で
`sandbox_keep_capabilities` を指定するなら `CAP_NET_BIND_SERVICE` を入れ、`sandbox_drop_capabilities` には入れない）。
(3) 1024 以上のポート。BSD は降格しないか、1024 以上のポートか、OS の予約ポートの設定。

まだ合わない・誤解を招く所（直すときに一緒に直す。案 C と一緒に文書だけ先に直してもよい）:

- `src/entry.rs:752-755` のコメント（「特権ポートには CAP_NET_BIND_SERVICE を付与するか、権限降格を無効にする」。root で起動して降格する
  構成では、付けても消える）。
- `examples/config.toml:1128-1130`（リバースプロキシの推奨設定の `sandbox_keep_capabilities = ["CAP_NET_BIND_SERVICE"]`）と `:1142-1190`
  （`enable_sandbox`・keep・`drop_privileges_user = "veil"` を組み合わせた推奨例）。降格の後も capability が残るように読める（`[security]`
  の冒頭の `:725-735` は 09ca3e89 で今の順に直った）。
- `docs/guide/configuration.md:108-170`（英日。443 と `nobody` への降格の例）。`:165` の「Privilege dropping settings (Linux only)」と ja
  `:163` の「権限降格設定（Linux専用）」も古い（`drop_privileges` は `cfg(unix)` で、BSD の入手経路も使う）。
- `packaging/defaults/config.toml.in:33-40` と `packaging/defaults/www/quickstart.html:130-145` の 443 の案内（降格する入手経路への注意が無い）。
- `docs/guide/security.md:536`・ja `:520` の確かめ方の例「`CapBnd: 0000000000000c00` # Only CAP_NET_BIND_SERVICE」。
  `CAP_NET_BIND_SERVICE` は bit 10 で 0x400、0xc00 は bit 11 の `CAP_NET_BROADCAST` も含む。同梱の unit
  （`CapabilityBoundingSet=CAP_SYS_ADMIN CAP_SETUID CAP_SETGID CAP_NET_BIND_SERVICE CAP_NET_RAW`）では 0x2024c0 になり、`CAP_SETPCAP` が
  無いので veil は bounding set を縮められない（`src/security.rs:2630-2636`）。

「リスナーを bind してから降格する」と書いていた所も、同じブランチで今の順（降格してから bind する）に直した。直したら、これらも
元に戻すかを見る: `packaging/defaults/security/{linux-package,linux-container,freebsd-package,openbsd-package,netbsd-package}.toml` の
先頭のコメント（生成物の `packaging/container/config.toml` も）、`packaging/defaults/www/quickstart.html`、`docs/guide/container.md`（英日）、
`contrib/systemd/veil.service` のケイパビリティの注記、`packaging/README.md` の「systemd ユニットの設計上の注意」、`docs/guide/configuration.md`
（英日）の HTTP から HTTPS へのリダイレクトの注意事項（80 番）、`examples/config.toml` の `[security]` と `src/entry.rs:752-755` の特権の降格の
コメント。

## 関連

- [B-250](B-250-sandbox-capabilities-bounding-set-only.md)（サンドボックスの capability の削除）
- [B-161](B-161-startup-failure-exit-zero.md)（起動の失敗の終了コード。ワーカーの bind の失敗は対象外で、終了コード 0 のまま）
- [F-247](../features/F-247-distribution-foundation.md)（既定を 8080 にしたので隠れた）
- [B-402](B-402-http3-udp-bind-race-at-startup.md)（HTTP/3 の UDP は既に main で順に bind する）
- [F-303](../features/F-303-concentrate-connections.md)（接続の集約の順序）
- [B-512](B-512-sandbox-namespaces-after-threads.md)（名前空間を背景のスレッドの後に作る）
- [B-513](B-513-acme-storage-unreadable-after-privilege-drop.md)（降格と ACME）

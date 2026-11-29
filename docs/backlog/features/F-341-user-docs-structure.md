# F-341: 利用者向けの文書の構成を見直す（重複の一本化・開発者向けの手順の移動・目次）

**状態: 完了（2026-11-29、feat/v0120-docs-cleanup。2026-11-27 起票。同日に利用者が決めた: `library.md` は分けない・`SECURITY.md` は英語を先・
日本語を後に併記・`contrib/config/config.toml` は消す。親は [F-339](F-339-v0120-user-docs-review.md)）**

## 背景

- 外部の指摘の C-04・C-05・C-10・C-12・C-13・C-14 と、C-09 のうち開発の台本の部分: 同じ話題が複数のガイドに書かれて食い違い
  （seccomp の strict の終わり方・Landlock の ABI の表。[B-505](../bugs/B-505-user-docs-factual-errors.md) で先に直す）、
  利用者向けのガイドにメンテナの手順（版の上げ方・アイコンの作り直し・セキュリティの監査の回し方・k8s の試験の台本）があり、
  目次は 1 枚の平らな表で、冒頭に開発の経緯の文（「トップレベルの README から分割した。各ページは元の節の本文をそのまま収録」）がある。

## 改修案

### 1. サーバ全体の `[security]` を security.md へ（C-12）

- `routing.md:671-832`（日 `ja/routing.md:659-819`）の「Global Security Configuration」（特権と接続数の上限・
  `allow_security_failures`・seccomp・Landlock・サンドボックス）を `security.md` へ移す。`security.md` の「Self-Sandboxing」は
  仕組みの説明だけで設定の表が無いので、各機能の節（Landlock・seccomp・特権の降格）の下に設定の表と例を置く。
  Landlock の ABI の表は、B-505 で両方（`security.md:31-36` の v4 と `routing.md:778` の v4）を直した後の表を 1 つにして使う。
- `routing.md` には見出し「Global Security Configuration」と 1〜2 文のリンクだけを残す（見出しのアンカーを保つ）。
  「Per-Route Security Configuration」（`[route.security]`。ルートごとのアクセス制御）は `routing.md` に残す。
- `security.md` に今は無く、移すと初めて載るキー（2026-11-27 に数えた）: `max_concurrent_connections`・`blocked_ips`・
  `allow_security_failures`・`enable_sandbox` とサンドボックスの 15 個（`sandbox_drop_capabilities`・`sandbox_hostname`・
  `sandbox_keep_capabilities`・`sandbox_mount_dev`・`sandbox_mount_proc`・`sandbox_no_new_privs`・`sandbox_ro_bind_mounts`・
  `sandbox_rw_bind_mounts`・`sandbox_tmpfs_mounts`・`sandbox_unshare_{ipc,mount,net,pid,user,uts}`）。`path_normalization`・
  `escaped_slashes` の既定値と意味も移す。ほかに routing.md にしか無い事実: `seccomp_mode` の既定（3 つのモードと strict の SIGSYS は `security.md:50-55` にもう
  ある。routing.md の方は SIGKILL と誤る）、`allow_security_failures` の意味（失敗したときに起動を止めるか。true は開発用）、Landlock の
  既定のパスと ABI の v4・v5 の行、サンドボックスの既定値（`src/config/compression.rs:595-720,887-950`）。移した後に、この全部が
  `security.md` にあることを確かめる。`security.md:152-158` の名前空間の注記（非推奨）は、移すサンドボックスの節と食い違わないように揃える。
- `routing.md` に残すもの: 「Per-Route Security Configuration」に加え、確かめの順と IP の評価の順（`routing.md:900-938`）。
- `configuration.md` の表（キー・既定値・1 行）は全キーの早見表として残す。説明の本文は `security.md` だけにする。
- 移す設定の例は断片なので `check-guide-configs.py` は当てられない（`veil -t` に通らない）。キーの名前と置き場所の表を
  `examples/config.toml`・`src/config/` で確かめる（F-339 の決まり 8）。
- 分けて置く断片のそれぞれの先頭に `[security]` を書く（無いと、写した人がトップレベルや `[[route]]` の下に貼り、veil は知らないキーを
  黙って無視する。Gemini の ans-02）。

### 2. 重複の一本化（C-13）

- 3 と同じく、1 行とリンクに縮める前に、正本に同じ事実があるかを確かめ、無い事実だけを先に正本へ足す（その文書の読み手にだけ要る事実は残す）。

| 話題 | 正本 | 他の文書に残すもの |
|---|---|---|
| seccomp・Landlock・特権の降格 | `security.md` | 他（acme・tls・vds・compression-cache・container・library-production・kubernetes・mesh 等）は「`landlock_write_paths` に X を足す」のような 1 行の注意とリンク（運用に要る事実なので消さない）。`routing.md` の重複は 1 で消える |
| サーバのバイナリのアロケータ（veil-alloc・mimalloc・jemalloc・システムの表・調整値・環境変数・アイドル時の返却） | `performance.md` の「Memory Allocators」の節（今のアンカーは `#memory-allocators-f-183`。F-341 で足すリンクは今のアンカーで書き、F-340 で見出しの番号を外すときに一緒に直す） | `building.md`（feature の一覧）・`features.md`・`platforms.md` は 1 行とリンク。**`library.md:1108-1130` の「Memory allocator」（ライブラリは `#[global_allocator]` を宣言せずアプリが選ぶ・宣言の例・C と Python は宿主のアロケータを置き換えない）と `library-production.md:224-250`（FreeBSD・NetBSD の宿主の `MALLOC_CONF`）はライブラリだけの事実なので残す**（`performance.md` には無い。`library.md#memory-allocator` は `library.md:36,91`・`library-production.md:236` から指される。`library.md` はライブラリの zip に入る） |
| Pulley・wasmtime | `wasm.md` | `platforms.md` は「OpenBSD・NetBSD・FreeBSD aarch64 の Wasm は Pulley で動く（遅い）・NetBSD は `paxctl +m`」だけ。vendoring の名前と理由は消す（`third_party/wasmtime/README.veil.md` にある） |
| `AWS_LC_SYS_NO_PREFIX`・`boringssl-boring-crate` | 利用者向けの文書から消す（AGENTS.md と `.cargo/config.toml` にある） | `building.md` に「環境変数は要らない（ライブラリとして使うときも）」と「cargo はリポジトリの中で実行する」の 2 文。`library.md:103-107`（依存先のプロジェクトに `[env]` は要らない・ビルドに C のコンパイラ・CMake・libclang が要る）は利用者の事実なので残す（「earlier versions」の括弧だけ消す） |
| `VEIL_H3_BUFRING`・`VEIL_H3_MULTISHOT` | `protocols.md`（今は `VEIL_H3_MULTISHOT` だけが `:249` にある。`VEIL_H3_BUFRING` は `features.md:13` と `examples/config.toml:1442` にしか無いので隣へ移す。実験的と書く） | `features.md` から消す |

### 3. 開発者向けの手順を移す（C-04・C-05・C-09・C-10）

移す前に、移す先に同じ事実があるかを確かめ、無い事実だけを足す（消えた事実が無いことを Gemini が差分で確かめる）。

| 今の場所 | 内容 | 移す先 |
|---|---|---|
| `building.md:186-201`「Versions and releases」（日 `:189-`） | `bump-version.sh` の使い方・タグとリリース | `packaging/README.md:572-`「公開（リリース）」（使い方と「タグと版が違えば止まる」はもうある。無いので足す: 版の正本はルートの `Cargo.toml` の `[workspace.package] version` 1 か所で、`crates/*` は `version.workspace = true`、Python の wheel は `pyproject.toml` の `dynamic = ["version"]` で引き継ぐ。台本はワークスペースの外〈`examples/api/*`・`tools/*`〉の `Cargo.lock` と `veil-macros` の依存の版も直す。同じ版で 2 回目は何も変えない。計測の基準の版は書き換えない。Gemini の ans-02） |
| `building.md:144-151`（日 `ja/building.md:129-` の節の後半） | `render-icons.sh` でアイコンを作り直す手順 | `packaging/README.md:504`（台本と CI の `--check` はもうある。無い 2 点〈WebP に対応した ImageMagick〈`magick` か `convert`〉が要る・`--check` は AppStream のメタデータも確かめる〉を足す。Gemini の ans-02）。消すのはこの段落だけで、どの成果物にアイコンが入るかの表（`:123-134`）・RC の探し方・`VEIL_REQUIRE_WIN_RESOURCES=1`（`:136-142`）は残す |
| `building.md:103-106` の `AWS_LC_SYS_NO_PREFIX` の注記（日も） | 仕組みと経緯 | 消す（上の 2）。「cmake と libclang は常に要る、nasm は Windows x86_64 向けだけ」（B-505 で `:100` を直した文）は残す |
| `building.md:168-182`「Build profiles」 | LTO の計測・FreeBSD のビルド時間 | 数と経緯を消し、`release` と `dist` の違いと `panic = "abort"` を使わない理由の 1 文を残す |
| `security.md:449-468`「Security Audit」（日 `ja/security.md:440-458`） | claude-security の回し方・トリアージ | `packaging/README.md` の公開の節（リリースの前の確かめ）。続く「監査で入った防御」の箇条書き（`:470-`）は `security.md` に「組み込みの要求・プロトコルの防御」として残す（「監査で入った」という経緯の言い方は外す。GHSA の番号はスキャナの指摘の説明に要るので残す） |
| `SECURITY.md:7-50` | container_security の表・HIGH/CRITICAL の対応の流れ（5 段階）・例外の基準・定期実行のコマンド | `tools/container_security/README.md`（フェーズの表は `:110-` にもうある。`wasm_abi` のファズの回し方も `:165,209` にある）。順を守る: (1) 対応の流れ・例外の基準・定期実行（`SECURITY.md:30-51`）を README の `:327` の付近へ移す、(2) README の `:327`・`:372`（どちらも SECURITY.md を指す）を直す、(3) SECURITY.md を窓口だけにする。移す前に、例外の基準を AGENTS.md の今の方針（直す版の無いもの・保守終了・yanked も失敗にする。直せないものは土台や依存を替えて取り除き、やむを得ず残すときは理由付きの ignore）に、古い名前と道具を今の形に揃える（本番を `veil:glibc` と呼ぶが `latest` は musl〈`release.yml:8`〉。フェーズの表に h3spec・toxiproxy・gitleaks〈既定で回る〉と syscall のカオス・libFuzzer の TSAN・E2E の ASAN/TSAN〈既定で飛ばす〉が無い〈`tools/container_security/run.sh:10-32`〉。対応の流れの「検知」に grype〈SBOM のフェーズ `security/run_sbom.sh` と nightly・リリースのワークフロー〉が無い）。SECURITY.md には「リリースの前にスキャンしている」の 1 文を残してよい |
| `mesh.md:191-210`「Tests」（日 `ja/mesh.md:179-197`）・`kubernetes.md:91-104`「End-to-end test (kind)」（日 `ja/kubernetes.md:90-`）・`kubernetes.md:42` の `tools/release/helm-kind-test.sh` | `tools/k8s/*.sh` の使い方 | `testing.md` の今の表「Feature-specific end-to-end scripts」（`:132-147`、日「機能別の E2E スクリプト」`:139-154`。`tools/k8s/`・`tools/grafana/` に README は無い）。`kind-e2e.sh`・`mesh-e2e.sh`・`linkerd-e2e.sh`・`mesh-gateway-conformance.sh`・`mesh-fixtures.sh`・`mesh-bench.sh` はもう載っているので、新しい節は作らない。載っていない台本（`linkerd-bench.sh`・`mesh-syscalls.sh`・`helm-kind-test.sh`）だけを表に足してから消す。利用者向けの側は「試験の回し方は testing.md」の 1 行 |
| `observability.md:364-366`（日 `ja/observability.md:358-360`） | `tools/k8s/mesh-e2e.sh <mode> observe`・`tools/k8s/linkerd-e2e.sh <mode> viz` で確かめる、の文（C-09） | 消す（2 本とも `testing.md:143-144`〈日 `:150-151`〉にもう載っている）。直前の「ラベルは要求ごとではなく接続ごとに決まる」は残す |
| `observability.md:122-` | `tools/grafana/test-dashboard.sh`・`gen_dashboard.py` で確かめる・作り直す手順 | `testing.md`（どちらもまだ載っていないので足す）。JSON の場所と Grafana への入れ方（Helm の `grafanaDashboard.enabled` を含む）は残す |
| `performance.md:384-423`（計測のハーネスの段落。日は `ja/testing.md:43-69` にある） | `tools/perf/` の使い方 | 英日とも `testing.md`。`performance.md` は「自分の環境で測るには」（wrk・h2load の例）と `docs/perf/README.md` へのリンクを残す |
| `library.md:1525-1545`「## Testing」（日 `ja/library.md:1439-`） | `library_e2e.sh` の回し方（段・環境変数・要るもの）とライブラリの単体テストの回し方 | `testing.md:139`（日 `:146`）の表の行に、無いものを足す: 段の `upgrade`・`websocket`・`c-kit`、`WS_E2E_CONNS`・`PY_E2E_SLEEPERS`・`PY3`、Autobahn TestSuite（docker と `crossbario/autobahn-testsuite` があるとき）、要るもの（cargo・C のコンパイラ・make・HTTP/2 の curl・openssl・protoc・python3）、単体テスト（`cargo test --lib --features full,api`・`cargo test -p veil-capi-core -p veil-capi-helpers`・`tests/test_binding.py`・`tests/test_aio.py`）。`library.md` は見出し「## Testing」（`:42` の目次から指される）を残し、「回し方は testing.md」の 1 行にする（F-340 の library の行。Gemini の ans-03） |
| `performance.md:76-104`（日も） | `alloc_ab.sh`・`alloc_soak.sh`・`leak_check.sh` の結果と使い方（`:102-104` の既定の 100000 → 16384・−7 MB の経緯、`alloc_bench` の 18〜60%、FreeBSD の RSS の 102 MB → 52 MB も含む） | 結果の数は消し、環境変数（`VEIL_ALLOC_*` 等）と選び方を残す（この範囲は F-341 で直す。F-340 は残った番号・経緯だけを消す）。使い方は `tools/perf/README.md` へ（今は `leak_check.sh` だけが `:485-496` にあり、`alloc_ab.sh`・`alloc_soak.sh`・`alloc_bench` は無いので足す） |

### 4. 目次（C-14 の前半）と英日の構成

- `docs/guide/README.md`・`ja/README.md`: 冒頭の開発の経緯の文を消し、目的別の 5 群に分ける（各行に 1 行の説明）。
  案: はじめる（running・container・configuration・migration-nginx・migration-envoy）／ルーティング・プロトコル・トラフィック
  （routing・load-balancing・protocols・l4-proxy・compression-cache・tls・acme・wasm・vds）／運用とセキュリティ（security・observability・
  admin-api・kubernetes・mesh）／API ライブラリ（library・library-kit・library-production）／プラットフォーム・ビルド・性能・開発
  （platforms・building・performance・features・testing・references）。
- `README.md`・`docs/readme/README.ja.md` の表も同じ群・同じ順にする（B-505 で先に 28 本に揃える）。
- C-14 の案の「困りごと別」の入口（トラブルシューティング）は当てない。今のガイドに無い文書を新しく書くことになり、整理の範囲を超える
  （作るなら v0.12.0 の後に別のチケットで）。
- 英日で構成が違う所を揃える: `protocols.md` の H2C の節（日は「特徴・有効化・使用方法・注意事項」の 4 つの小見出し、英は平ら。
  日にだけある「プロトコルの判別は接続の最初の数バイトで行う」は英にも足す）、計測の段落（上の 3。英は `performance.md`、日は `testing.md`）。

### 5. `library.md`（C-14 の後半。決めること）

`library.md`（英 1,560 行・日 1,461 行。指摘の 1,618 行は古い）を Rust の応用・C と Python に分ける案がある。

- **推奨: 今回は分けない。** 冒頭に言語ごとの入口（Rust・C・Python の節へのリンク）を足す。F-340 で経緯と計測の記録を消すと短くなる。
  分けると、外から指されるアンカー（`crates/veil-build/README.md` の `library.md#grpc`〈crates.io に出る〉、`README.md:143` の
  `library.md#cargotoml`）・`bump-version.sh` の DOC_FILES（`library.md` の英日）・ライブラリの zip に `library.md` を写す
  `packaging/scripts/assemble-lib-zip.sh:24-25`・トップの README のガイドの表と、文書の中から `library.md#…` を指す約 30 本のリンクを
  動かすことになり、v0.12.0 の前に危険を増やす。crates.io の README の相対リンクは公開の後も main の HEAD で解決されるので、
  節を動かすと公開済みの版のリンクも切れる。
  分けるなら v0.12.0 の後に別のチケットで行い、元のアンカーを `<a id>` で残す。

### 6. `SECURITY.md`（C-10。決めること）

- 中身を報告の窓口（GitHub Security Advisories・非公開の連絡）と、報告に書いてほしいこと（再現の手順・版・秘密を除いた設定）だけにし、
  メンテナの手順は上の 3 で移す。対応する版の方針（どの版を直すか）は今は決まっていないので書かない（決めるなら利用者が決める）。
- **推奨: 英語を先に、日本語を後に併記する。** GitHub の Security タブは言語を選べず、今は日本語だけなので英語の読者に窓口が伝わらない。

### 7. `contrib/config/config.toml`（決めること）

- 事実: 2,089 行。中身が最後に変わったのは 2026-10-12（03368023）。設定の置き場所は 0.8.x の `/var/etc/veil`。どのパッケージの台本も
  入れない（`packaging/scripts/build.sh` が入れるのは `contrib/systemd/veil.service` と `packaging/defaults/` から作る設定）。
  指しているのは `security.md:261`（日 `:252`）の手動インストールと `packaging/README.md:696` だけ。全キーの正本は
  `examples/config.toml`（`src/config/` と同期）で、パッケージの既定は `packaging/defaults/`。
- 古い記述（2026-11-27）: monoio（`:114`）、ログの `channel_size = 100000` と「既定 100」（`:131-134`。今の既定は 16384）、
  seccomp の strict を SIGKILL（`:463`）、Landlock の v4 を ioctl（`:477`）、`max_udp_payload_size = 1350`（`:885`。今は 1452）、
  `cc_algorithm = "bbr"`（`:917`。今は cubic）、廃止した `websocket_poll_*`（`:1493-1502`）、`veil-wasmtime` と警告の条件（`:1071`）、
  0.8.x の `/var/etc/veil` のパス（`:207-208,491,562`）。残すなら全部を `examples/config.toml` に揃える必要がある。
- 選択肢: (a) **消す（推奨）**。手動インストールの設定は、deb・rpm と同じ設定を `tools/release/render-defaults.sh linux-package <dir>`
  （配信のディレクトリは `--www-dir` で替えられる）で作って使う、と書く。`security.md` の手順にも、その設定の `[security]`
  （`drop_privileges_user`・`drop_privileges_group` = `veil`、`enable_seccomp`・`seccomp_mode = "filter"`、`enable_landlock` と Landlock のパス。
  `packaging/defaults/security/linux-package.toml:1-25`）が要ることを書く。手順が入れる unit（`contrib/systemd/veil.service:44-46`）は
  root で起動し、特権の降格を設定に任せるので、`running.md` の最小の設定（`:166-182`。`[security]` が無い）や `examples/config.toml`
  （降格はコメントのまま）を指すと、veil は root のままサンドボックス無しで動く。`packaging/README.md:696` の行を消す。(b) `examples/config.toml` と同じ内容に揃えて残す（2 本を同期し続ける）。
  (c) D-09・D-12 の 2 か所だけ直す（古いパスと古い説明は残る）。
- `contrib/systemd/veil.service` は残す（パッケージが使う）。

## 受け入れ条件

- 移した内容が移した先にある（消えた事実が無い。Gemini が差分で確かめる）。
- 移した節を指すリンクが直っている（F-343 の検査）。外から URL で指される見出しとファイル名（F-339 の表）が残っている。
- `README.md`・`docs/readme/README.ja.md` の目次と `docs/guide/README.md`・`docs/guide/ja/README.md` が同じガイドを同じ順で並べる。
- 英日の見出しの構成が揃っている（`protocols.md` の H2C の節を含む）。
- `check-guide-configs.py`（全体の設定の例を持つ文書）・`render-defaults.sh --check` が通る。移した断片の例のキーと表が
  `examples/config.toml` と合う。1 の移したキーの全部が `security.md` にある。

## 関連

- 親: [F-339](F-339-v0120-user-docs-review.md)、先に直す誤り: [B-505](../bugs/B-505-user-docs-factual-errors.md)、
  同じ回に行う削り: [F-340](F-340-user-docs-remove-tickets-history-internals.md)

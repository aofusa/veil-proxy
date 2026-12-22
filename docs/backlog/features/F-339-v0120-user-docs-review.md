# F-339: v0.12.0 の前に利用者向けの文書を見直す（親）

**状態: 完了（2026-11-29、feat/v0120-docs-cleanup。2026-11-27 起票、同日に利用者が「決めること」を決めた〈下〉。子の B-505・F-340〜F-343 も完了。見直しの中で起票した [B-506](../bugs/B-506-container-security-summary-misses-phases.md)・[B-507](../bugs/B-507-privileged-port-bind-after-privilege-drop.md)・[B-508](../bugs/B-508-landlock-cert-dir-note-unverified.md) は未着手。下の「結果」）**

## 背景

- 2026-11-27、利用者が外部の指摘 2 本を貼った。写しは `docs/artifacts/v0120-docs/input/`（git の管理外）。
  - `checklist-1-facts.md`（D-01〜D-15）: 目次の欠け、無いファイルへのリンク、削除した依存（monoio）・古い既定値・古い版の記述、
    同じ文書の中の数の食い違い。
  - `checklist-2-cleanup.md`（C-01〜C-18）: 利用者向けの文書からチケット番号・経緯・内部実装の記述を除く、構成の再編
    （routing ↔ security、重複の一本化、目次）、日本語の文体、直した後の検査。
- 指摘は一部が古い版の文書に基づく（例: D-05 の「ディスクキャッシュに monoio」はもう無い、D-13 の wasmtime は 36.0.21、
  C-01 が引いた migration-nginx の表の文は F-257 の後の今の文と違い、示された直した後の文は今の実装と合わない）。
  そのまま当てずに、項目ごとに確かめてから起票した（下の「検証」）。
- 利用者の予定: この見直しの後にセキュリティスキャン・ベンチマークを回し、問題が無ければ v0.12.0 として出す。
  このチケットはリリースを含まない。

## 目的

- 初めて使う人と、運用中に設定・エラーを調べる人が、**今の版の使い方・既定値・制約**だけを短く正確に読めるようにする。
- 事実の誤り・リンク切れ・日英の食い違いを無くし、再発を検査で止める。

## 範囲（直す文書）

利用者向けの文書: `README.md`・`docs/readme/README.ja.md`・`SECURITY.md`・`docs/guide/`（英 29・日 29 の md）・
`examples/config.toml`・`contrib/config/config.toml`。事実の誤り（B-505）は、利用者向けの文書が指している開発者向けの文書
（`packaging/README.md` 等）も直す。ファイルごとの対象は下の「文書の一覧」。

### 文書の一覧（2026-11-27、main a8d0cccc で数えた）

「番号」はチケット番号、「経緯」は `before v0.` 等の前の版との比較の言い回し、「内部」は関数・型・`src/` の候補（機械的に数えた概数。「日の敬体/常体」は本文の文末で、数え方は F-342。
`library`・`library-kit` の値の大半はライブラリの公開 API の名前で、利用者の契約なので消さない）。F-340（番号・経緯・内部を除く）は
番号か経緯か内部が 0 でないすべての文書、F-342（文体）は日本語版のすべてに当たる。数え方の台本と出力は `docs/artifacts/v0120-docs/verify/`（`docmetrics.py`・`linkcheck.py`・`ja_style_count.py`。git の管理外の手元の記録）。

| ガイド | 行（英/日） | 番号（英/日） | 経緯（英/日） | 内部（英/日） | 日の敬体/常体 | B-505 | F-341 |
|---|---|---|---|---|---|---|---|
| `README`（索引） | 43/43 | 0/0 | 0/0 | 0/0 | 2/0 |  | 5 群に・冒頭の経緯の文を消す |
| `running` | 399/389 | 5/5 | 0/0 | 0/0 | 88/9 |  |  |
| `container` | 144/137 | 0/0 | 1/1 | 0/0 | 32/0 |  |  |
| `configuration` | 639/623 | 10/11 | 5/5 | 0/0 | 42/3 | Server の既定 |  |
| `migration-nginx` | 471/468 | 4/4 | 0/0 | 0/0 | 13/6 | リンク切れ（日） |  |
| `migration-envoy` | 326/324 | 6/6 | 0/0 | 0/0 | 16/8 | リンク切れ（日） |  |
| `routing` | 1153/1132 | 12/13 | 5/6 | 0/0 | 147/40 | strict・websocket_poll | `[security]` を移す |
| `load-balancing` | 309/287 | 1/1 | 0/2 | 0/0 | 22/4 |  |  |
| `protocols` | 356/352 | 9/9 | 0/2 | 0/0 | 57/2 |  | H2C の英日 |
| `l4-proxy` | 166/151 | 4/4 | 1/3 | 3/3 | 33/0 |  |  |
| `compression-cache` | 464/449 | 1/1 | 0/1 | 0/0 | 48/22 |  |  |
| `tls` | 381/369 | 14/14 | 2/0 | 10/10 | 49/47 | monoio・kTLS の既定と対象 |  |
| `acme` | 137/121 | 0/0 | 0/0 | 0/0 | 41/0 |  |  |
| `wasm` | 573/543 | 16/16 | 5/7 | 11/11 | 14/124 | Pulley の対象 |  |
| `vds` | 367/347 | 3/3 | 0/0 | 0/0 | 81/14 |  |  |
| `security` | 524/509 | 6/6 | 5/3 | 5/5 | 63/41 | monoio・Landlock・手動インストール | `[security]` を受ける・監査を移す |
| `observability` | 366/360 | 2/2 | 1/1 | 4/2 | 61/8 |  | 試験を移す |
| `admin-api` | 115/116 | 1/1 | 1/1 | 0/0 | 13/0 |  |  |
| `kubernetes` | 110/108 | 1/1 | 0/0 | 0/0 | 13/16 |  | k8s の試験を移す |
| `mesh` | 210/197 | 7/7 | 1/1 | 1/1 | 0/68 | リンク切れ | 試験を移す |
| `library` | 1560/1461 | 24/24 | 9/8 | 177/177 | 443/23 |  | 入口（分割は要確認） |
| `library-kit` | 385/367 | 0/0 | 0/0 | 92/92 | 101/5 |  |  |
| `library-production` | 266/256 | 0/0 | 0/0 | 12/12 | 98/0 | Swagger UI | 重複 |
| `platforms` | 100/92 | 34/36 | 1/1 | 20/20 | 0/19 | NetBSD・名前 | 重複 |
| `building` | 201/203 | 10/11 | 0/1 | 3/3 | 25/34 |  | メンテナの手順を移す |
| `performance` | 443/390 | 18/11 | 2/2 | 6/6 | 86/8 | results_raw・kTLS の比較 | ハーネスを移す |
| `features` | 120/120 | 38/38 | 10/11 | 16/16 | 6/74 | WebSocket のポーリング | 重複 |
| `testing` | 247/253 | 1/7 | 0/0 | 6/6 | 3/16 | 数・`--lib`・パス・results_raw（日） | 移された節を受ける |
| `references` | 74/74 | 0/0 | 0/0 | 2/2 | 0/0 | monoio・ctrlc |  |
| `README.md` / `docs/readme/README.ja.md` | 199/200 | 0/0 | 0/0 | 7/7 | 16/3（日） | 目次の 7 本・ラベル | 5 群に |
| `SECURITY.md` | 50 | 8 | 0 | 0 | — |  | 窓口だけに・言語（要確認） |
| `examples/config.toml` | 3090 | 136 | 0 | 8 | — | monoio の行 |  |
| `contrib/config/config.toml` | 2089 | 31 | 0 | 2 | — | monoio・Server（残すなら） | 扱い（要確認） |

B-505 は他に `third_party/wasmtime/README.veil.md`・`packaging/README.md:696` を、F-341 は移す先の `packaging/README.md`・
`tools/container_security/README.md` を変える。

範囲の外（書き換えない）:

- 経緯の記録: `docs/history/`・`docs/releases/`・`docs/backlog/`・`docs/perf/` の計測の記録。
- 開発者向けの文書のチケット番号（`AGENTS.md`・`tools/*/README.md`・`packaging/README.md`・`third_party/*/README.veil.md`・
  `tools/api-bench/README.md`・`crates/veil-tokio/README.md` 等）。番号は開発者には要る。事実の誤りだけ直す。
  `docker/README.md`・`deploy/kubernetes/README.md`・C の README 等の利用者が読む文書は「決めること」の 5 で決める。
- コードのコメント・rustdoc（rustdoc と Python の文書は `tools/release/check-docs.sh` が別に見ている）。
- 外部の契約（設定のキー・既定値・CLI・メトリクス名）。この親と子は文書だけを変える。

## 共通の決まり（子チケットすべてに効く）

1. **今の版のことだけを書く。** 「v0.x より前は」「F-xxx の前は」「以前は」などの経緯、過去の既定値・過去の測定との比較は消す。
   版をまたいで上げる人に要る注意はリリースノート（`docs/releases/`、v0.9.0 から。v0.8.0 までは GitHub Releases）に任せる
   （消す前にそこにあることを確かめる）。ガイドに「上げるとき」の節は無く、上げる作業の手順そのもの（`running.md:99` の 0.8.x の
   設定の置き場所）だけを残す。**まだ出していない変更**（v0.11.0 の後）の注意は、下の「v0.12.0 のリリースノートへ渡すもの」に
   写してから消す。
2. **チケット番号（F-xxx・B-xxx）を書かない。** AGENTS.md のコーディング規約（利用者に見える文字列に番号を入れない）と同じ考え。
   番号は git の履歴とチケットの側にある。まだ無い機能は「まだ無い」とだけ書き、計画の番号を書かない。
3. **内部実装を書かない。** 関数名・型名・ソースの場所（`src/…`）、開発機の事情（カーネルの版・使った負荷ツール・測った機械）、
   開発の検証の台本の使い方は消すか開発者向けの文書へ移す（F-341）。設定のキー・環境変数・メトリクス名・ログの文言・ファイルの
   パスは利用者の契約なので残す。
4. **運用に要る事実は消さない。** 制約（例: ハードウェアのオフロードの無い FreeBSD ではソフトウェアの kTLS を無効のまま、
   自分で作った NetBSD のバイナリには `paxctl +m`、Windows の HTTP/3 はリスナーに 1 ワーカー）・既定値・再起動が要るか・
   エラーになる条件は残す。消す前に「これが無いと利用者が困るか」を確かめる。ファイルごとの「残す事実」は F-340 の表。
5. **見出しのアンカーを保つ。** 外から URL で指されている見出し（下の表）は変えない。外から指されない見出しを変えるときは、
   文書の中のリンクを同じ変更で直す（`<a id="…"></a>` で旧アンカーを残すのは、外から指される見出しをやむを得ず変えるときだけ）。
6. **日英を揃える。** 同じ構成・同じ事実にする（新しい方の内容をもう一方へ移す）。片方だけ直さない。
7. `tools/release/bump-version.sh` が書き換える「今の版の例」（`building.md`・`vds.md`・`library.md` の英日。表は同台本の DOC_FILES）
   の形を崩さない。ファイルを分けるときは DOC_FILES も直す。この台本は正規表現（`:112-122`。`veil_<版>_amd64.deb`・
   `"user_agent_version": "<版>"`・`リリースのタグ（例: v<版>）` 等）が 1 つも当たらなくても何も言わずに終わる（`:128`）ので、周りの文言を
   変えたら正規表現も同じ変更で直し、当たるファイルの数が減っていないことを確かめる（Gemini の ans-02）。
8. `tools/lint/check-guide-configs.py` が検査する設定の例（CI は移行ガイドの英日）を壊さない。この検査は `<!-- not-a-full-config -->` の
   無い ```toml を全部 `veil -t` に通すので、断片の例しか無い文書（routing.md は 28 個、security.md は 5 個）には当てられない。
   全体の設定の例を触ったら手元でこの検査を通し、断片の例を触ったらキーの名前と置き場所（どの表か）を `examples/config.toml` と
   `src/config/` で確かめる（`[wasm.defaults]` の表のように、置き場所を誤ったキーは黙って無視される。B-505）。
9. **試験・配布物が読む文書の形を保つ。** `library-production.md`（英日）の最初の ```toml は `examples/api/production/config.toml` と
   1 バイトも違わないことを `tests/api/library_e2e.sh:1226-1235` が確かめる（変えるなら両方を同じ変更で）。`library.md`（英日）と
   `crates/veil-capi/README.md`・`crates/veil-capi-helpers/README.md` はライブラリの zip に入る（`packaging/scripts/assemble-lib-zip.sh:24-25,33-34`。`crates/veil-python/README.md` も `:110` で入る）。
10. 文体のコミットと内容のコミットを分ける（F-342）。

外から URL で指されている見出し（変えない）:

| 見出し（アンカー） | 指している所 |
|---|---|
| `running.md#configuration-file` | `src/config/cli.rs`・`src/entry.rs`（バイナリが出す文言）・`tools/release/release-notes.sh`・`packaging/archive/README.md`・`Cargo.toml`・`docs/releases/v0.9.0.md:29`・`v0.9.1.md:36`・`v0.9.2.md:26`・`v0.10.0.md:30`（公開済みのリリースノート。書き換えない）・`README.md:56`・`migration-nginx.md:442` |
| `running.md#installing` | `packaging/README.md` |
| `running.md#apt-and-dnf-repositories` | `tools/release/build-repos.sh`（リポジトリの案内のページ）・`README.md:46` |
| `kubernetes.md#helm` | `deploy/helm/veil/templates/NOTES.txt`（Helm が利用者に出す文言） |
| `tls.md#certificates-and-keys-in-containers` | `docker/README.md`・`examples/container/README.md` |
| `library.md#grpc` | `crates/veil-build/README.md`（crates.io に出る） |
| `wasm.md#default-settings` | `docs/releases/v0.10.0.md`・`v0.10.1.md`（GitHub Release の本文。記録なので書き換えない） |
| `library.md#cargotoml`、日 `running.md#設定ファイル`・`running.md#aptdnf-のリポジトリ`・`library.md#cargotoml` | `README.md:143`・`docs/readme/README.ja.md:48,57,144`（利用者向けの文書の中なので、変えるなら同じ変更で直す） |

ファイル名も変えない。GitHub の絶対 URL で、`running.md`・`README.md`・`container.md`・`observability.md`・`security.md`・`routing.md`・
`migration-nginx.md`・`migration-envoy.md`・`configuration.md`・`tls.md`・`protocols.md`・`library-production.md`・`library-kit.md`・
`kubernetes.md`・`wasm.md` が、リリースノート・パッケージの文言（`quickstart.html`・`pkg-message`・`veil.wxs`・winget・AppStream）・
Helm・Grafana のダッシュボード・crates の README・バイナリの文言（`src/config/cli.rs`・`src/entry.rs`）から指されている
（`git grep 'github.com/aofusa/veil-proxy/(blob|tree)/main/docs/guide/'`、2026-11-27。リポジトリのファイルを指す絶対 URL は 65 個〈`docs/guide` 47・`examples` 9・`packaging` 6・`docs/perf` 2・`LICENSE-MIT` 1〉で、今はすべて解決する。相対リンクの検査では見えないので [F-343](F-343-user-docs-lint.md) の検査 7 で守る）。

見出しにチケット番号を含む見出しは英日で 22 個あり、文書の中から 12 本のリンクが指す（英 7・日 5。外からは指されていない。F-340 の表）。

### v0.12.0 のリリースノートへ渡すもの

まだ出していない変更（v0.11.0 の後。2026-11-27 の main で 185 コミット、どのタグにも入っていない）について、ガイドが「以前は」と
書いている注意。F-340 で消す前にここへ写し、リリースの作業で `docs/releases/v0.12.0.md` に書く（そのファイルはリリースの作業で作る。
このチケットでは作らない）。F-340 の作業で見つけたら足す。

**セキュリティの修正の知らせ方（2026-12-19 に利用者が決めた）**: この表の「セキュリティの修正」の行（B-600・B-626・B-648・
B-616・B-550 など）は、個別のセキュリティ勧告（GHSA・CVE）を出さず、v0.12.0 のリリースノートに書くだけにする。この後に
見つけて直すものも同じ（表に行を足す）。

| 変更 | 今の書き場所 |
|---|---|
| ワーカーを CPU に固定しなくなった（HTTP・HTTP/3・L4 のワーカー。v0.11.0 には `cpu_affinity` のキーが無く、常に固定していた。前と同じにするには `[performance] cpu_affinity = "cores"`） | `configuration.md:40`・`performance.md:203-204`・`examples/config.toml:489`（日本語版も） |
| Proxy-Wasm の AOT のキャッシュの名前が中身の印付き（`<module>.wasm.<hash>.cwasm`、Pulley は `<module>.wasm.<hash>.pulley.cwasm`）になった。旧名の `<module>.wasm.cwasm` と `<module>.wasm.pulley.cwasm` は読まず消さない（設定で名指ししていなければ消してよい） | `wasm.md:12`（日本語版も。今は Pulley の旧名が無い。B-505） |
| `[http3] gso_gro_enabled` の既定が true になった | `examples/config.toml:1549` |
| Python のハンドラで `threading.local` の値がハンドラのスレッドに残り、同じスレッドの後の要求から見える（v0.11 までは要求ごとに空だった）。要求ごとの状態は `contextvars` を使う | `library.md:1316-1317`、`ja/library.md:1247` |
| VDS で実行時の値を配れるようになった（F-391。新しいリソース `type.veil.dev/veil.v1.Runtime` と設定のキー `[vds] runtime_keys`）。配れるのは `security.blocked_ips`・`security.path_normalization`・`security.escaped_slashes`・`prometheus.enabled` のうち、ローカルの `runtime_keys` に書いたものだけ（既定は空 = 何も配れない）。それ以外のキーを含むスナップショットは、キーの名前を挙げて全体を NACK する。配られなくなった値はファイルの値へ戻り、`VEIL_OVERRIDE_<n>`・`--override` が勝つ。`runtime_keys` に配れないキーを書くと起動と `veil -t` が誤りにする。`runtime_keys` を書き換えたリロードは警告を出し、起動時の一覧のまま。`/__admin/vds` に `runtime`・`overridden` を足した。制御プレーンへの要求の `node` に `supported_types`（veil が解釈できるリソースの種類）を足した（gRPC は新しいフィールド 5、REST は新しい JSON のキー。前からあるものは変えていない） | `docs/guide/vds.md`・`configuration.md`・`admin-api.md`・`security.md`・`migration-envoy.md`・`features.md`（英日）・`vds-schema.json`・`examples/config.toml`・README（直し済み） |

修正として書くもの（2026-11-30 から。fix/v0120-startup-config で直した分をここへ足していく）:

| 変更 | 今の書き場所 |
|---|---|
| root で起動して `drop_privileges_user` で降格する構成でも 1024 未満のポート（HTTP の TCP・HTTP/3 の UDP・`[[l4]]`）を開けるようになった（リスナーを降格の前に bind する。v0.11.0 までは降格の後に bind して EACCES。[B-507](../bugs/B-507-privileged-port-bind-after-privilege-drop.md)） | `security.md` の Privilege Dropping（英日） |
| リスナーを bind できないとき、`Bind error on …` を出して終了コード 1 で終わる（v0.11.0 までは残りのリスナーだけで動き続けるか、全部失敗すると終了コード 0 で終わった。解析できない `[[l4]] listen` も起動の失敗になる。B-507） | `security.md` の Privilege Dropping・トラブルシュート（英日）、`examples/config.toml` の `[security]` |
| `enable_sandbox = true` の名前空間が、プロセスの全部のスレッドに効くようになった（起動の最初に作る。v0.11.0 まではワーカー等の後から作るスレッドだけで、ログ・リロード・VDS・ACME・ヘルスチェックのスレッドは外に残っていた）。マウントも全スレッドで共有するので、`sandbox_tmpfs_mounts`（既定 `/tmp`）の下の設定・証明書はリロードで読めない。`sandbox_unshare_net` では ACME・VDS・OpenTelemetry・ヘルスチェックも通信できない（[B-512](../bugs/B-512-sandbox-namespaces-after-threads.md)） | `security.md` の Namespace Sandbox（英日） |
| `sandbox_unshare_user = true`・`sandbox_unshare_pid = true`（`enable_sandbox = true` のとき）は設定の誤りになる（`veil -t` と起動。v0.11.0 までは検証を通り、起動の途中で止まった。B-512） | `security.md` の表（英日）、`examples/config.toml` |
| ACME: root で起動して降格する構成で、veil が起動時に作った `storage_dir`・証明書のディレクトリ・仮の証明書が降格先の利用者の持ち物になる（v0.11.0 までは root の 0700 のまま残り、発行に進まず仮の証明書のまま動き続けた）。仮の証明書の有効期間は 7 日になった（[B-513](../bugs/B-513-acme-storage-unreadable-after-privilege-drop.md)） | `acme.md` の How it works・Requirements and operations（英日） |
| ACME の HTTP-01 の応答・offload のプール（ワーカーのファイル操作と名前解決）・Proxy-Wasm のエポックのスレッドが、Landlock の中で動くようになった（v0.11.0 までは、起動の順によって Landlock の外にいた）。名前解決（上流のホスト名）は Landlock の下で `/etc/resolv.conf`・`/etc/hosts`・`/etc/nsswitch.conf` を読める必要がある（既定の `landlock_read_paths` の `/etc` に入っている。[B-514](../bugs/B-514-landlock-outside-threads-offload-pool.md)。ホスト名で書いた VDS のサーバは、F-345 の行の専用の名前解決のスレッドが引くので要らない） | `security.md` の「サンドボックスが掛かるスレッド」の表（英日）、`examples/config.toml` |
| HTTP/3: 停止（SIGTERM）の猶予の間、処理中の応答が最後まで届くようになった（v0.8.0〜v0.11.0 は、ワーカーが 3 本以上のとき、接続の無くなったワーカーが先にソケットを閉じて、ほかのワーカーの処理中の応答が途中で止まり、猶予の期限で切られることがあった。[B-524](../bugs/B-524-http3-graceful-shutdown-closes-reuseport-sockets-early.md)）。起動の直後（ワーカーの UDP ソケットを bind している間）に届いた QUIC の接続が止まることも無くなった（[B-523](../bugs/B-523-http3-initial-during-reuseport-bind-loop.md)） | ガイドに経緯の文は無い（`running.md` の Graceful shutdown は今の挙動のとおり） |
| `[tls] session_resumption = "off"` で、起動の後の最初の TLS ハンドシェイク（HTTP/3 は最初の接続）が約 150ms 以上待たされることが無くなった（乱数生成器の最初の利用を起動時に済ませる。代わりに、待ち受けが開くのが約 150ms 遅くなり、既定の構成と同じになる。起動のログに `Random number generator ready (N ms)` が出る。[B-525](../bugs/B-525-rng-first-use-on-worker.md)） | ガイドに経緯の文は無い |
| SIGHUP と管理 API の `POST …/tls/reload` が、`auto_reload = false`（ACME 無し）でも証明書と秘密鍵を読み直すようになった（v0.11.0 までは、`auto_reload` か ACME のときだけリロードのスレッドがあり、それ以外では管理 API が成功を返しながら何も替えなかった）。`auto_reload` は定期のファイル確認だけを切り替える。TLS を設定していないサーバは `/tls/reload` に `409` を返す。特権を降格する構成で降格先のユーザーが鍵を読めない（root しか読めない）と、SIGHUP のたびにリロードの失敗をエラーのログに出し、読み込み済みの証明書を使い続ける（[B-511](../bugs/B-511-tls-reload-ok-without-reloader.md)） | `admin-api.md`・`configuration.md`・`running.md`・`tls.md`・`security.md`（英日）、`examples/config.toml` の `[tls]` |
| 管理 API の HTTP/1.1 の応答の `Content-Length` が本文どおりになった（`/reload`・`/tls/reload` は 10 と書いて `}` が欠けていた）。アクセスログ・メトリクスには管理 API の応答の実際の状態コードが載る（200・401・403 以外は 400 と書いていた）。キャッシュの PURGE の成功の応答が HTTP/2・HTTP/3 でも `content-type: application/json` を持つ（[B-510](../bugs/B-510-admin-reload-content-length-short.md)・[B-521](../bugs/B-521-admin-early-response-access-log-status.md)） | ガイドに経緯の文は無い |
| Proxy-Wasm の wasmtime を 36.0.21 から 36.0.24 へ上げ（2026-12-04 公開の 9 件の勧告。[B-528](../bugs/B-528-wasmtime-36-0-24-advisories.md)）、さらに 36.0.25 へ上げた（2026-12-17 公開の 2 件の勧告。[B-692](../bugs/B-692-wasmtime-36-0-25-advisories.md)。veil には届かないが、同じ LTS の修正版へ揃えた）。critical の 2 件（Cranelift の spill slot の番号の折り返し・飛び先の距離の桁あふれ）は極端に大きい関数・モジュールをコンパイルさせたときだけ起きる誤コンパイルで、veil がコンパイルするのは運用者が置いたモジュール（設定のファイル・Istio の WasmPlugin）だけなので要求を送る側からは届かず、悪意のあるモジュールを読み込ませた場合に限って Pulley を含む全部のターゲットで届いた。自動の AOT キャッシュは版の違いでコンパイルし直す（設定に明示した `.cwasm` は読み込めなくなる。別の版の wasmtime で作った `.cwasm` は読み込めないので、36.0.25 で作り直す） | ガイドは wasmtime の版を書いていない（`wasm.md` の AOT キャッシュの段落〈英日〉が版の違うキャッシュのコンパイルし直しを書いている） |
| HTTP/3 のセッションの再開・0-RTT が、壁時計が戻るホスト（NTP の step・VM の時刻同期・WSL2）でも落ちなくなった（v0.11.0 までは、壁時計が戻る直前に出したセッションチケットで再開できず、完全なハンドシェイクになって 0-RTT も断っていた。要求そのものは成功する。[B-526](../bugs/B-526-http3-session-ticket-wall-clock-step.md)） | ガイドに経緯の文は無い |
| Windows で待ち受けの列が 1024 本になった（v0.11.0 までは `listen` に渡した 1024 を Windows が 200 本で切り、受理を待つ接続が 200 本を超えると溢れた分の SYN にリセットが返って、クライアントは約 2 秒送り直してから接続に失敗した。[B-534](../bugs/B-534-windows-listen-backlog-capped-at-200.md)） | `performance.md` の System Configuration（英日） |
| Windows で上流への新しい TCP 接続のたびに、ワーカーが約 15 ms 止まることが無くなった（v0.11.0 までは接続の完了を確かめる `getsockopt(SO_ERROR)` が 3〜7 割の接続でスケジューラの刻みまで戻らず、その間ワーカーの全部の接続が止まった。[B-535](../bugs/B-535-windows-connect-so-error-blocks-worker.md)） | ガイドに経緯の文は無い |
| **破壊的な変更**: 組み立てられないルートは設定の誤りになった。`[upstreams]` に無い `upstream`（`[route.action]` と `[route.traffic] split` の分割先〈重み 0 を含む〉）、ルートまたは `[upstreams.<名前>]` の上流の mTLS のファイル（`tls_ca`・`tls_client_cert`・`tls_client_key`）が無い・読めない・PEM でない、`mode = "memory"` の `path` がディレクトリか読めないファイル、のどれかがあると、`veil -t` は理由（`route[N] (...): ...`）を出して終了コード 1、起動は終了コード 1、リロード（SIGHUP・管理 API・VDS〈NACK〉）は拒否されて以前の設定のまま動く。v0.11.0 までは `-t` が成功と報告し、起動もリロードも通って、そのルートへの要求は黙って後ろの合うルート（`/*` の受け皿など）へ流れた。**アップグレードの前に `veil -t` で今の設定を確かめる**。`veil -t` は `[upstreams]`・全ルート・`[tls_client] ca` も起動と同じく組み立てる（`"system"` を指定してストアの無いホストでは `-t` も失敗する）。`mode = "memory"` のファイルの読めない理由・上流の TLS のファイルの誤りの文に、ルートか上流とファイルの名前が付く（[B-516](../bugs/B-516-route-backend-build-failure-falls-through.md)） | `running.md` の Configuration Validation・Graceful Reload、`configuration.md` の「Routes and upstreams are built when the configuration is loaded」、`routing.md` の File Serving Mode と Load Balancing、`tls.md` の Client certificates towards upstreams、`vds.md` の NACK（英日）、`examples/config.toml` の上流の mTLS・memory・Upstream 参照 |
| `[tls] ktls_enabled = true` の veil で、ルートの action に書いた上流の mTLS（`tls_client_cert`・`tls_client_key`・`tls_ca`・`expected_san`）の上流への要求が通るようになった（ルートの mTLS が入った v0.8.0 から v0.11.0 まで。修正の前のコードで確かめた。起動時のルートの mTLS の TLS の設定が kTLS へ鍵を渡せず、`kTLS fatal error: Failed to extract secrets` で全部 502 になった。`ktls_fallback_enabled` に関わらない。`[upstreams.<名前>]` に書いた同じキーは起動では影響を受けない）。kTLS を使う veil で、設定ファイルの `ktls_enabled` を true から false へ変えて SIGHUP（管理 API・VDS のリロードも）しても、`[upstreams.<名前>]` の mTLS の上流への要求が 502 にならなくなった（kTLS の設定はリロードで変わらないのに、上流の TLS の設定だけ新しい値で作っていた。[B-520](../bugs/B-520-route-mtls-ktls-from-previous-config.md)） | ガイドに経緯の文は無い（`running.md` のホットリロードの表〈英日〉に kTLS の設定は再起動が要ることを足した） |
| Windows でライブラリの tokio 互換層（`veil::tokio::net`）の `TcpStream::connect` が、接続のたびに約 15 ms 止まることが無くなった（v0.10.0〜v0.11.0 は接続の完了を確かめる `getsockopt(SO_ERROR)` が、続けて張った 100 本のうち 26〜51 本でスケジューラの刻みまで戻らず、その間そのスレッドのタスクが止まった。[B-536](../bugs/B-536-windows-tokio-compat-connect-so-error-stall.md)） | ガイドに経緯の文は無い |
| `[security] seccomp_mode = "strict"` で `unix:<path>` のリスナーを持つ veil が起動できるようになった（v0.11.0 までは、UDS のリスナーの bind で使う `umask(2)` が seccomp の許可リストに無く、起動の途中で SIGSYS で終わった〈終了コード 159〉。[B-541](../bugs/B-541-unix-socket-bind-umask-race.md)） | ガイドに経緯の文は無い |
| File のルートの `path` のシンボリックリンク（`current -> releases/N`）を付け替えて設定をリロード（SIGHUP・管理 API・VDS）すると、新しい先を配信するようになった（v0.11.0 までは、Linux では起動時に開いたディレクトリから再起動するまで古い先を返し続け、リロードで足したルートでは 2 回目の付け替えのリロードの後に 403 を返した。キャッシュにある古い先のエントリもそのリロードで捨てる。`mode = "memory"` は前から読み込みのたびに読み直していた。FreeBSD は今も再起動まで古い先〈[B-547](../bugs/B-547-freebsd-static-root-dirfd-not-reopened-on-reload.md)〉。Linux の io_uring・epoll で確かめた。[B-522](../bugs/B-522-static-root-symlink-switch-not-picked-up-on-reload.md)） | `routing.md` の「Symbolic Links in `path`」（新設）、`running.md` の Graceful Reload の対応表と capability mode の段落（英日）、`examples/config.toml` の File のルートの `path` |
| HTTP/2 で本文を HEADERS の後から送る要求（大きな POST 等）が、`[route.conditions.header]` に疑似ヘッダの名前（`":method"` 等）を書いたルートがあるとき、拒否するはずのルートへ `[route.security]`（IP 制限・`allowed_methods`・レート制限）を通らずに届くことが無くなった（v0.11.0 にもある。`git show v0.11.0:src/proxy/h2.rs` の下見は疑似ヘッダを含めて経路を解決し、本番は疑似ヘッダを除いて解決し直して検査しない。本番は下見で検査したルートで中継する）。**破壊的な変更**: header 条件の名前が `:` で始まる設定（`":method"`・`":path"`・`":authority"`・`":scheme"` 等）は設定の誤りになり、`veil -t` は理由（`route[N] (...) conditions.header: ":method" is a pseudo-header, ...`）を出して終了コード 1、起動は終了コード 1、リロードは拒否されて以前の設定のまま動く（v0.11.0 は検証を通り、HTTP/2 の下見のほかでは当たらない条件だった。`git show v0.11.0:src/config/validate.rs` に検査は無い。method・path・host の条件を使う。[B-550](../bugs/B-550-h2-streaming-preview-matches-pseudo-header-conditions.md)） | `routing.md` の Unified Routing の `header`（英日）、`examples/config.toml` の `header` の説明 |
| `[route.traffic] split` のルートで、HTTP/3 の本文を待たずに中継する要求（本文の無い GET を含む）が重みどおりに分かれるようになった（v0.10.0〜v0.11.0 は全部最初の分割先へ行った。`git show v0.11.0:src/route_traffic.rs` は下見で分割を引かない。[B-551](../bugs/B-551-traffic-split-not-drawn-in-preview.md)） | ガイドに経緯の文は無い |
| API ライブラリ: サーバが起動の途中で止まると（ポートが使用中・証明書が読めない・サンドボックスや特権の降格の失敗など）、`App::run`・`veil::serve`・`serve_blocking`・`serve_with_router` は `Err`（`the server failed to start; ...`。理由はログ）を返し、C の `veil_run` は `VEIL_ERR_RUNTIME`、Python の `veil.run()`・`app.run()` は `RuntimeError` になる。成功が返る前提で書いた呼び出し元も、起動の失敗ではエラーを受ける（結果を返す `main` は終了コード 1 で終わる。v0.11.0 までは起動に失敗しても成功を返し、`main` は 0 で終わり、Python は例外にならなかった。[B-517](../bugs/B-517-library-run-returns-ok-on-startup-failure.md)）。C の停止の関数は、起動時の関数が成功していれば起動の失敗の後も呼ばれる（前からの動き。文書を合わせた）。Rust の `veil::run_server` は起動を終えて止まったかを `bool` で返す（以前は `()`。`#[must_use]`） | `library.md` の Minimal program の後の段落・C API・Python（英日）、`crates/veil-capi/include/veil.h` の `veil_run` と Lifecycle、`App::run`・`run_server` の rustdoc、Python の `App.run` の docstring |
| 停止（SIGTERM・SIGINT）の猶予の間、開いている `[[l4]]` の TCP の接続を中継し続けるようになった（クライアントか上流が閉じるまで、`[server] graceful_shutdown_timeout_secs` まで待ち、期限で残りを閉じて終了コード 0 で終わる。v0.11.0 までは L4 のスレッドを待たず、HTTP のワーカーが終わるとプロセスごと終わって、開いていた L4 の接続はその場で切れた〈接続を 6 本張ったまま SIGTERM → 0.4〜0.5 秒で終了〉）。L4 の TCP のリスナーは停止で待ち受けのソケットを閉じるので、停止の後の新しい接続は拒否される。UDP はセッションを待たずに止まる。ライブラリのネイティブハンドラ（`l4-handler`）の TCP のリスナーも同じで、`App::run` は接続を待ってから戻る。停止の猶予の期限はシグナルの時刻から数え、HTTP・HTTP/3・L4 の全ワーカーで 1 つ（以前はワーカーごとに停止に気づいた時刻から数えていた。[B-518](../bugs/B-518-l4-workers-not-joined-no-graceful-shutdown.md)） | `running.md` の Graceful Shutdown、`l4-proxy.md` の Notes（英日）、`examples/config.toml` の `graceful_shutdown_timeout_secs` と L4 の節 |
| API ライブラリ: 起動の途中で失敗して `App::run`・`veil::serve` 等が `Err`（C の `veil_run` は `VEIL_ERR_RUNTIME`、Python は `RuntimeError`）を返した後、そのサーバは何も動いていない（開いたポートは閉じ、作った Unix ソケットのファイルは消え、ワーカーは無く、起こした背景のスレッド〈リロード・ヘルスチェック・キャッシュの掃除・アクセスログ・OpenTelemetry 等〉は停止の後と同じく止まる）。v0.11.0 までは、後ろのリスナー（`unix:<path>`）の bind で起動が止まっても、先のリスナーのワーカーが動き続けて要求に答え、先の UDS のソケットファイルも残った（v0.11.0 のライブラリは起動の失敗でも成功を返した）。1 つのプロセスで動かせるサーバは 1 つ・1 回で、起動に失敗した後の 2 回目の `run` もエラーになる（前からの動き。文書に書いた）。停止の後もホストのプロセスに残るスレッド（`veil-signal` 等 4 本）は [B-566](../bugs/B-566-library-threads-outlive-shutdown.md) で未修正（[B-560](../bugs/B-560-library-failed-start-leaves-workers-running.md)） | `library.md` の Minimal program の後の段落と Limitations（英日）、`App::run`・`run_server` の rustdoc |
| プロキシのキャッシュの `[route.cache] max_memory_size` が、そのルートのキャッシュのメモリの上限として効くようになった（v0.11.0 までは全ルートが 100 MB の 1 つのキャッシュを共有し、ルートの値は保存する応答 1 つの大きさの上限にだけ使っていた）。同じ値のルート（既定のままのルートを含む）は 1 つのキャッシュと上限を分け合うので、メモリの合計の上限はルートに書いた値の種類ごとの合計になる（既定のままなら今までどおり 100 MB）。リロードは値の変わらないルートのキャッシュを引き継ぎ、値を変えたルートは空から始まる。管理 API の PURGE は全部のキャッシュに当たり、キャッシュを有効にしたルートが無いときは `{"purged":0}`（[B-494](../bugs/B-494-proxy-cache-storage-settings-not-applied.md)） | `compression-cache.md` の Configuration Options と Notes、`features.md`・`migration-nginx.md`・`migration-envoy.md`（英日）、`examples/config.toml` の `[route.cache]` |
| プロキシのキャッシュの上限を、応答を保存するときに守るようになった（v0.11.0 までは 60 秒ごとの掃除で減らすだけで、その間はクエリを変えた要求を送り続けるだけで上限を超えて保存させられた）。入らない応答はクライアントへは返すが保存せず、`veil_proxy_cache_evictions_total{reason="full"}` に数える。1 秒ほどの内に古いエントリから上限の 90% まで減らして、また保存する。キャッシュの大きさは最大で「上限 + ワーカー数 × 応答 1 つ」。上限にはキーと管理用の情報も数えるので、同じ上限で置ける応答は少し減る。`veil_proxy_cache_size_bytes`・`veil_proxy_cache_entries` は全部のキャッシュの合計（[B-570](../bugs/B-570-proxy-cache-memory-limit-only-enforced-by-sweep.md)） | `compression-cache.md` の Notes、`observability.md` のキャッシュの系列（英日）、`examples/config.toml` の `max_memory_size` |
| `[route.cache] disk_path` を書いたルートは、設定を読むとき（起動・リロード・`veil -t`）に警告を出す（`route[N] (...): [route.cache] disk_path "..." is not used: ...`）。ディスクのキャッシュはまだ使えず、応答はメモリに置く（v0.11.0 までも使われていなかったが、何も出さなかった）。設定は拒まない。`max_disk_size`・`memory_threshold` は効かない（[B-494](../bugs/B-494-proxy-cache-storage-settings-not-applied.md)） | `compression-cache.md` の Configuration Options と Notes（英日）、`examples/config.toml` の `[route.cache]` |
| HTTP/2 で本文を HEADERS の後から送る要求（大きな POST・PUT 等）がルートの `[route.security]`（IP 制限・`allowed_methods`・`max_request_header_size`・レート制限）で断られるとき、本文を待たずに 403・405・431・429 を返すようになった（v0.11.0 までは本文の終わりまで受けてから断った。届いた本文は捨て、同じ接続の次の要求はそのまま通る）。レート制限（`rate_limit_requests_per_min`）は 1 要求を 1 回だけ数えるようになった（v0.11.0 までは、gRPC の要求を HTTP/1.1 の上流のルートへ送る構成〈HTTP/2・HTTP/3〉と HTTP/2 の上の断る要求を 2 回数え、上限の約半分で 429 になった。`git show v0.11.0:src/proxy/h2.rs` の下見は検査の後で gRPC の上流を見て溜める経路へ回し、溜める経路がもう一度検査する。[B-552](../bugs/B-552-preview-then-buffered-counts-rate-limit-twice.md)） | `routing.md` の Check order（英日。書いてある動きに合うようになっただけで、文は変えない） |
| **破壊的な変更**: Proxy-Wasm の `proxy_get_property` が数値と時刻のプロパティを Envoy と同じ形で返す。`request.total_size`・`response.code` は 8 バイトのリトルエンディアンの整数（v0.11.0 までは 10 進の文字列）、`request.time` は要求の開始時刻の Unix ナノ秒を 8 バイトのリトルエンディアンの符号付き整数にしたもの（v0.11.0 までは呼んだときの秒の 10 進の文字列）。`response.code` は応答の前（要求の段）と応答トレーラの段では `0` ではなく NotFound（Rust の SDK の `get_property` は `None`。応答本文の段と `on_log` では送った応答のステータス。次の行）。`request.url_path` はクエリ文字列を含まない（`request.path`・`request.query` は変わらない）。10 進の文字列として読むフィルタは 8 バイトとして読むように直す（Rust では `i64::from_le_bytes(value.as_slice().try_into()?)`）。Envoy 向けのフィルタと Go の SDK の `properties` パッケージはそのまま読める。ローカル応答が Wasm の応答の段を通らない違いは残る（[F-338](F-338-wasm-envoy-local-reply-and-request-time.md) 段階 A） | `wasm.md` の Property Values と Filter Phases の後の段落、`migration-envoy.md` の `envoy.filters.http.wasm`（英日） |
| **破壊的な変更**: Proxy-Wasm の `proxy_on_log` の中で、ヘッダ・トレーラの表への書き込み（設定・追加・置き換え・削除）が `Ok` ではなく `BadArgument` を返す（Envoy と同じ。v0.11.0 までも書いた値は捨てていた。Rust の SDK のフィルタは panic してトラップし、Wasm の失敗として数えてログに出す。応答はそのまま送る）。`on_log` から、送った応答のステータス（`response.code`・応答ヘッダの表の `:status`）・ローカル応答（`send_local_response`）のヘッダ・クライアントのアドレス（`source.address`）が、どのルート・プロトコルでも読める（v0.11.0 までは `response.code` が `0`、`:status` と応答ヘッダは無く、`source.address` は空）。応答本文の段からも `response.code`・`source.address` が読める。ローカル応答の要求では `on_log`（`instance_reuse` なら `proxy_on_delete` も）が応答を書く前に走る（v0.11.0 までは書いた後）。`on_log` から要求ヘッダとプロキシした応答のヘッダは見えない（Envoy は見せる）。メッシュ（Istio の WasmPlugin）は `on_log` を呼ばない（[F-336](F-336-wasm-on-log-response-values.md)・[F-348](F-348-mesh-wasm-on-log-and-body-phases.md)） | `wasm.md` の What `on_log` Sees（新設）・Filter Phases の後の段落・Property Values・`instance_reuse`、`migration-envoy.md` の `envoy.filters.http.wasm`（英日） |
| 依存の `serde_json` を 1.0.157 へ上げた（勧告 RUSTSEC-2026-0649・RUSTSEC-2026-0650 の修正。信頼できない JSON を `Value` として読むとスタックが溢れ得る、等）。veil は JWT のトークンと API ライブラリの要求本文をこのクレートで読む。マニフェストの下限も 1.0.157（[B-576](../bugs/B-576-serde-json-rustsec-2026-0649-0650.md)） | ガイドの変更は無い |
| HTTP/2 で本文を HEADERS の後から送る要求の本文が `max_request_body_size` を超えるとき、413 を返すようになった: `content-length` が上限を超えていれば本文を待たずに 413 を返して上流へつながず、`content-length` の無い本文が転送の途中で上限を超えれば（応答を始める前なら）413 を返してから `RST_STREAM(NO_ERROR)` で残りの送信を止める（v0.11.0 までは、どちらも上流へ中継を始めてから、上限を超えたところで応答の無い `RST_STREAM(ENHANCE_YOUR_CALM)` で切った。`git show v0.11.0:src/proxy/h2.rs` の下見は本文の大きさを渡さずに検査し、メインループは `EnhanceYourCalm` で切る。[B-554](../bugs/B-554-h2-streaming-declared-length-over-limit-not-413.md)） | `protocols.md` の Streaming Requests and Responses の Uploads と `routing.md` の Check order（英日。書いてある動き〈413 と `RST_STREAM`〉に合うようになっただけで、文は変えない） |
| **破壊的な変更**: `[route.cache] bypass_patterns` に glob として組み立てられないパターン（`"[z"` 等）を書くと、キャッシュを有効にしたルートは設定の誤りになる（`veil -t`・起動・リロードが `route[N] (...): invalid cache bypass_patterns entry "[z": ...` で拒む。v0.11.0 までは、そのパターンは黙ってどのパスにも当たらず、除外したつもりのパスがキャッシュされていた）。パターンは設定を読むときに 1 回だけ組み立てる（以前は要求ごとに組み立てていた）。あわせて、バックグラウンド更新（`stale_while_revalidate`）の「更新した」ログを `info` から `debug` にした（[B-573](../bugs/B-573-cache-bypass-patterns-compiled-per-request.md)・[B-572](../bugs/B-572-background-revalidation-logs-info-per-request.md)） | `compression-cache.md` の Configuration Options（英日）、`examples/config.toml` の `[route.cache]` |
| HTTP/1.1 の `Transfer-Encoding: chunked` の要求本文が `max_chunked_body_size` を超えるとき、502 `Bad Gateway` ではなく 413 `Request Entity Too Large`（`Connection: close`）を返すようになった（HTTP/1.1 の上流への Proxy のルート。平文・TLS の上流、応答の圧縮・`buffering = "full"` の有無を問わない）。アクセスログ・メトリクス・Proxy-Wasm の `on_log` も 413 で、上流のサーキットブレーカ・異常検知の失敗には数えない（v0.11.0 までは 502 で数えた）。本文が見出しと一緒に届いたときも、上限を超える本文は上流へ送らない（v0.11.0 までは終端まで上流へ送ってから 502 を返した。`git show v0.11.0:src/proxy/compress.rs` は `initial_body` を上限の検査の前に上流へ書き、`SizeLimitExceeded` を `None` にする。[B-555](../bugs/B-555-h1-chunked-over-limit-502.md)） | `routing.md` の Per-Route Security Configuration の `max_chunked_body_size`（英日） |
| **動きの変更**: HTTP/2・HTTP/3 の要求の `content-length` を検査するようになった。数字だけでない値（`abc`・`+5`・`1, 2`）・値の食い違う重複・u64 を超える値の要求と、本文の長さが `content-length` と合わない要求（短い・長い・本文が無い）は、応答を返さずにストリームのエラーで断る（HTTP/2 は `RST_STREAM(PROTOCOL_ERROR)`、HTTP/3 はそのストリームだけ `H3_MESSAGE_ERROR`。接続は続く）。同じ値の重複・並び（`5, 5`）は 1 つの値として受ける。v0.11.0 までは、HTTP/2 は読めない値を宣言なしとして、HTTP/3 は何も検査せずに上流へ中継した（`git show v0.11.0:src/http2/connection.rs` は最初の値だけを `parse::<u64>` で読み、`git show v0.11.0:src/http3_server/mod.rs` は `trim().parse().unwrap_or(0)`）。壊れた `content-length` を送るクライアントの要求は通らなくなる（[B-556](../bugs/B-556-h2-h3-malformed-content-length-accepted.md)） | `security.md` の Built-in Request and Protocol Defenses（英日。項目を足した） |
| HTTP/1.1 で veil が断った要求がアクセスログと `veil_proxy_http_requests_total` に載るようになった: `[route.security]` の断り（403・405・413・429・431）、veil 全体の上限（ヘッダ・要求先の 8 KB の 431・414、本文の 10 MB の 413）、Proxy-Wasm の本文の段の 413・400、ハンドラの 413。HTTP/2・HTTP/3 は以前から載る。v0.11.0 までは、HTTP/1.1 は既製の応答を書いて記録せずに閉じた（`git show v0.11.0:src/proxy/h1.rs` の `check.http1_response()` の枝は `log_access` を呼ばない）。ダッシュボード・アラートの 4xx が増えて見える（[B-557](../bugs/B-557-h1-security-rejections-not-logged.md)） | `observability.md` の Structured Access Log（英日。記録する断りと、記録しない HTTP/2・HTTP/3 の中継の途中の 413・リセットを書いた） |
| `watch = true`（`open_file_cache_watch`・`[static_file_cache] watch`）の File のルートで、`path` のシンボリックリンク（`current -> releases/N`）を付け替えると、Linux ではリロード無しで新しい先を配信するようになった（v0.11.0 までは、監視はキャッシュを作り直しても起動時か最後のリロードで開いたディレクトリから読み、リロードか再起動まで古い先を返した。新しい先を開けない〈まだ無い・`landlock_read_paths` の外〉ときは前のディレクトリのまま警告を 1 回出し、先が現れたら追う。静的配信のキャッシュは、大きさと更新時刻が同じでも別のファイル〈装置と inode〉の本体・fd を使い回さなくなった。FreeBSD は今も再起動まで古い先〈[B-547](../bugs/B-547-freebsd-static-root-dirfd-not-reopened-on-reload.md)〉、macOS・OpenBSD・NetBSD・Windows はリロードまで 403。Linux の io_uring・epoll で確かめた。[B-546](../bugs/B-546-watch-symlink-switch-without-reload-linux.md)） | `compression-cache.md` の「Static File Caches Follow Disk Changes」の **Swapping `path`**（新設）、`routing.md` の「Symbolic Links in `path`」、`security.md` のスレッドの表、`running.md` の Graceful Reload の表（英日）、`examples/config.toml` の `open_file_cache_watch` と File のルートの `path` |
| HTTP/1.1 で `Content-Length` が veil 全体の本文の上限（10 MB）を超える要求と、h2c の上流へ中継する gRPC の要求（`content-type: application/grpc`）の `Content-Length` が 1 MB を超える要求の 413 が、本文を送り続けるクライアントにも届くようになった（送られてくる本文を上限付きで読み捨ててから閉じる。v0.11.0 までは未読の本文を残して閉じ、RST でクライアントが 413 を読めないことがあった。`git show v0.11.0:src/proxy/h1.rs`・`src/proxy/forward.rs` の 413 の枝は書いてすぐ閉じる。[B-580](../bugs/B-580-h1-grpc-413-close-without-drain.md)） | ガイドに経緯の文は無い |
| HTTP/1.1 で veil が返すエラーの応答がアクセスログと `veil_proxy_http_requests_total` に載るようになった: 不正な要求の 400（要求行の前の空行が多すぎる・要求先の形・`[security] escaped_slashes` で断るパス・`Content-Length` の重複と不正な値・`Content-Length` と `Transfer-Encoding` の併用・Host が無い・チャンクの形の誤り・見出しを解析できない）、合うルートが無いときの 404、WebSocket のアップグレードで健全な上流のサーバが無いときの 502。HTTP/2・HTTP/3 はルートの無い 404 を以前から記録する。v0.11.0 までは、HTTP/1.1 は既製の応答を書いて記録せずに閉じた（`git show v0.11.0:src/proxy/h1.rs` の `ERR_MSG_BAD_REQUEST`・`ERR_MSG_NOT_FOUND` の枝は `log_access` を呼ばない）。ダッシュボード・アラートの 4xx が増えて見える（[B-579](../bugs/B-579-h1-400-404-ws502-not-in-access-log.md)） | `observability.md` の Structured Access Log（英日。記録するエラーの応答を書き足した） |
| HTTP/2 で `content-length` の無い要求の本文が中継の途中で `max_request_body_size` を超えたときに返す 413（[B-554](../bugs/B-554-h2-streaming-declared-length-over-limit-not-413.md) で入った）が、アクセスログと `veil_proxy_http_requests_total` に 1 回ずつ載るようになった（B-554 の後も記録していなかった。v0.11.0 は 413 を返さずにリセットした）。HTTP/3 の同じ 413 は [B-588](../bugs/B-588-h3-streamed-proxy-requests-not-in-access-log.md) で記録するようになった（次の行。[B-586](../bugs/B-586-h2-h3-midstream-413-not-in-access-log.md)） | `observability.md` の Structured Access Log（英日。記録しないものから HTTP/2 を外した） |
| **動きの変更**: `Host` ヘッダが必須なのは HTTP/1.1 だけになった。`Host` の無い HTTP/1.0 の要求（ヘルスチェッカー）は 400 にせず、空のホストで経路を選ぶ（host 条件のあるルートには当たらない。v0.11.0 までは 400）。HTTP/1.0 の接続は `Connection: keep-alive` を付けた要求だけ続け、付けない要求は応答の後に閉じる（v0.11.0 までは付けなくても続けていた。[B-590](../bugs/B-590-h1-http10-without-host-rejected.md)） | `features.md` の Host Validation・`routing.md` の `host` 条件（英日） |
| 平文のリスナーが HTTP/1.1 に返す 301（`enable_secure_redirect = true`）と 426（`allow_http = false`）が、アクセスログと `veil_proxy_http_requests_total` に載るようになった（HTTP/2 の平文の 301 は以前から載る。v0.11.0 までは書いて閉じるだけで記録しなかった。ダッシュボードの 3xx・4xx が増えて見える。[B-591](../bugs/B-591-h1-cleartext-301-426-not-in-access-log.md)） | `observability.md` の Structured Access Log（英日） |
| HTTP/1.1 で veil が本文を読まずに断る 400（不正な要求）と 404（合うルートが無い）が、本文を送り続けるクライアントにも届くようになった（送られてくる本文を上限付きで読み捨ててから閉じる。v0.11.0 までは未読の本文を残して閉じ、接続のリセットで応答が消えた。[B-592](../bugs/B-592-h1-400-404-close-without-draining-body.md)） | ガイドに経緯の文は無い |
| HTTP/1.1 で本文を読まずに答えるルート（Respond・File・Redirect 等）に、本文を送り終えない・壊れた chunked の本文の要求が来たとき、400 を返してから閉じるようになった（v0.11.0 までは何も返さずに閉じ、アクセスログには 400 が載った。[B-593](../bugs/B-593-h1-drain-failure-400-recorded-but-not-sent.md)） | ガイドに経緯の文は無い |
| HTTP/3 で本文を待たずに上流へ中継する要求（Proxy-Wasm のモジュールの無い Proxy のルートの既定の経路。本文の無い GET も、h2c・h2 の上流への gRPC も）が、アクセスログと `veil_proxy_http_requests_total`・処理時間のヒストグラムに 1 回ずつ載るようになった。ステータスはクライアントが受けたもの（上流の応答、上流へつなげないときの 502・504、中継の途中で本文が上限を超えたときの 413）。v0.5.0〜v0.11.0 はこの経路の要求を成功の応答も含めて一切記録しなかった（`git show v0.11.0:src/http3_stream.rs` に `log_access` は無い）。ダッシュボード・アラートに、今まで見えていなかった HTTP/3 の Proxy の通常の要求が現れ、HTTP/3 の要求数・エラー率・処理時間が増えて見える（[B-588](../bugs/B-588-h3-streamed-proxy-requests-not-in-access-log.md)） | `observability.md` の Structured Access Log（英日。HTTP/3 の 413 を記録しないという例外を消し、中継した要求を記録すると書いた） |
| 応答の見出しを受けた後でクライアントがストリームをリセットした要求が、送ったステータスとそこまでの本文の大きさで 1 回記録されるようになった（HTTP/1.1 は前から）: HTTP/2 で本文を HEADERS の後から送る要求を HTTP/2 の上流（h2c・h2）へ中継する構成（gRPC の双方向ストリーミング、長いアップロードへの早い応答。v0.10.1〜v0.11.0 は記録しなかった。`git show v0.11.0:src/proxy/h2.rs` の `h2_relay_h2_streaming` は本文が切れると状態 0 を返す）と、API ライブラリのハンドラのストリーミング応答（SSE 等）の HTTP/3（v0.11.0 は `?` で返して記録しなかった）。サーキットブレーカー・外れ値の排除も、この HTTP/2 の要求を上流のステータスで数えるようになった（[B-589](../bugs/B-589-requests-reset-after-response-head-not-logged.md)） | `observability.md` の Structured Access Log（英日。見出しの後で切れた要求の記録を書いた） |
| gRPC のヘルスチェックが、完結した応答（END_STREAM まで）の後に RST_STREAM(NO_ERROR) が続いても、そのバックエンドを不健全としなくなった（v0.11.0 までは、応答と同じ読み取りで RST_STREAM が届くと、健全な応答でも不健全になることがあった。[B-596](../bugs/B-596-macos-unit-grpc-health-check-tls-alpn-flaky.md)） | ガイドに経緯の文は無い（今の挙動のとおり） |
| **動きの変更**: HTTP/3 の要求を HTTP/1.1 の上流（平文・TLS）へ本文を待たずに中継するとき、本文が 1 バイトも届く前に切れた要求（見出しの後のクライアントのリセット・接続の終わり・`client_body_timeout_secs` の期限・最初に届いた本文が `max_request_body_size` を超えた 413）を、上流へ送らずに終えるようになった。v0.11.0 までは（`git show v0.5.0:src/http3_stream.rs` の `run_backend_task` にも同じ分岐がある）本文の無い完全な要求として上流へ送り、取りやめた・断った POST・PUT が上流で空の本文で実行された（本文の途中で切れた場合は前から送らなかった。h2c・h2 の上流と HTTP/2 のクライアントは前から送らなかった。[B-616](../bugs/B-616-h3-h1-upstream-cut-off-request-forwarded-as-bodyless.md)） | ガイドに経緯の文は無い（上流から見た切れた要求の扱いはガイドに書いていない） |
| HTTP/3 で本文を待たずに中継する要求に veil が返す決まった応答（上流へつなげない・応答しない 502・504、本文の上限の 413）が、同じ接続の別の大きな応答が接続の送信の枠を使い切っている間も、枠が空いてから届くようになった（アクセスログ・メトリクスにも 1 回載る）。v0.11.0 までは何も送らずにストリームを片付け、クライアントは自分の期限まで待った（記録も無かった）。送れない誤りのときはストリームをリセットする（[B-617](../bugs/B-617-h3-canned-error-dropped-when-stream-blocked.md)） | `observability.md` の Structured Access Log（英日）の「502・504・413 も記録する」は前から書いてあり、直す文は無い |
| HTTP/3 の応答の見出しが接続の送信の枠を待って送り直しになったとき、`remove_response_headers = ["Server"]` のルートでも veil の `server` ヘッダ（`[server] server_header_enabled = true`）が付いていたのを直した（送り直しでも付けない。本文の無い応答は見出しでストリームを閉じる。[B-618](../bugs/B-618-h3-blocked-head-retry-drops-own-server-and-fin.md)） | ガイドに経緯の文は無い |
| **動きの変更**: HTTP/3 でクライアントが要求の本文を送る途中で取りやめた（RESET_STREAM が DATA フレームの途中で届いた。本文の 0 バイト目も含む）要求を、本文の終わりとして扱わなくなった。上流（HTTP/1.1 の平文・TLS、h2c・h2）へ完全な要求を送らず、溜める経路（`[route.buffering] mode = "full"`）では要求を処理しない。v0.11.0 までは（`git show v0.5.0:src/http3_server.rs` の Finished の枝が `req_eof_seen = true`）、途中までの本文（または空の本文）の完全な要求として上流へ送り、その応答を返した（[B-648](../bugs/B-648-h3-reset-inside-data-frame-treated-as-end-of-body.md)） | ガイドに経緯の文は無い（上流から見た切れた要求の扱いはガイドに書いていない） |
| HTTP/3 で、接続の送信の枠（クライアントの MAX_DATA）を使い切ったまま読まないクライアントに対して、veil がパケット（DATA_BLOCKED）を出し続けて CPU を使い続けることが無くなった（送り直しのたびでなく、送れない応答が残る間 1 秒に 1 つ〈RFC 9000 §4.1〉。失えば送り直す）。枠を返さないクライアントへの結末は v0.11.0 までと同じで、送れないままの期限でストリームを打ち切る（接続はアイドルの期限で閉じない。[B-649](../bugs/B-649-h3-data-blocked-per-retry-spins-main-loop.md)） | ガイドに経緯の文は無い |
| HTTP/3 でクライアントが要求の側だけをリセットしたとき、応答の側を `H3_REQUEST_INCOMPLETE` でリセットするようになった（応答を送り終えた要求は除く）。v0.11.0 までは応答の側を開いたまま残し、ストリームは接続の終わりまで片付かなかった（[B-650](../bugs/B-650-h3-request-reset-leaves-response-side-open.md)） | ガイドに経緯の文は無い |
| VDS の最初のスナップショットを待つ間（`[vds] initial_fetch_timeout_ms`）に停止（SIGTERM・SIGINT、API ライブラリの `veil::shutdown()`）を受けると、待ち受けを開かずに通常の停止として終わる（終了コード 0。ライブラリの `App::run` 等は `Ok`）。v0.11.0 までは、バイナリは待ちの後にシグナルのハンドラを入れていたので、待ちの間の SIGTERM・SIGINT・SIGHUP はシグナルの既定の動作でプロセスを終わらせ（終了コードはシグナルによる終了）、ライブラリの停止は期限切れと同じ警告を出して待ち受けを開いてから止まった（[B-597](../bugs/B-597-stop-signal-during-vds-initial-wait-opens-listeners.md)） | `vds.md` の `initial_fetch_timeout_ms`（英日）・`examples/config.toml` の `[vds]` |
| 起動の途中（VDS の最初のスナップショットを待つ間など。特権の降格とサンドボックスの前）に届いた SIGHUP を、起動を終えてから（降格とサンドボックスの後に）1 回だけ処理するようになった（何度届いても 1 回）。v0.11.0 までは、設定のリロードのスレッドが降格とサンドボックスの前から働き、起動の途中の SIGHUP を起動の身元（root で起動する構成では root）のまま処理し得た（[B-696](../bugs/B-696-reload-thread-acts-before-privilege-drop.md)） | `running.md` の設定ファイルの段落（英日） |
| root で起動して降格する構成で ACME を使い、起動を途中でやめた（VDS の最初のスナップショットを待つ間の停止、bind の誤りなど）とき、起動の準備が作った `[acme] storage_dir`・仮の証明書と鍵を降格先の利用者の持ち物にしてから終わるようになった。v0.11.0 までは root の持ち物のまま残り、次の起動の発行が書けずに失敗し続けた（降格先の名前を引く前にやめたときは、持ち主を直すよう警告する。[B-663](../bugs/B-663-acme-files-root-owned-after-abandoned-start.md)） | ガイドに経緯の文は無い |
| **動きの変更**: 同梱の設定の `landlock_read_paths` から、設定・証明書・秘密鍵を置くディレクトリを外した: Linux のパッケージ（`packaging/defaults/security/linux-package.toml`）とコンテナイメージの既定の設定（`linux-container.toml`・`packaging/container/config.toml`）・Kubernetes のマニフェスト（`deploy/kubernetes/base/config.toml`）・Helm チャートの既定の設定から `/etc/veil`、`examples/container/config.toml` から `/etc/veil` と `/run/secrets`。ワーカーは秘密鍵を読めなくなる（証明書と鍵は起動ではサンドボックスの前に、リロードでは Landlock の外のスレッドが読むので、TLS とリロードは変わらない）。これらのディレクトリから静的ファイルを配信していた構成は、そのディレクトリを `landlock_read_paths` に足す必要がある（足さないとワーカーが開けない）。また、Landlock が有効で、秘密鍵（`[tls] key_path`・`tls_client_key`・`[vds] client_key`・ACME を有効にしたときの `[acme] storage_dir`）が `landlock_read_paths`・`landlock_write_paths` のパスの下にあると、起動（ログ）と `veil -t`（`veil: warning:`）が鍵のディレクトリごとに 1 回警告する（誤りにはしない。v0.11.0 までは何も出さなかった。[F-344](F-344-bundled-config-landlock-exclude-key-dir.md)） | `security.md` の Landlock の節と Linux のパッケージの節・`tls.md`・`container.md`・`kubernetes.md`（英日）・`packaging/README.md`・`examples/config.toml` の `[security]` |
| **セキュリティの修正**: HTTP/1.1 でプロキシのキャッシュの当たり（新しい当たり・期限切れの当たり・304・HEAD）を返す要求に、まだ届いていない本文（`Content-Length` の残り・chunked の終端まで）があると、当たりを `Connection: close` で返して接続を閉じるようになった（送られてくる本文は読み捨てる）。v0.3.0〜v0.11.0 は接続を続け、後から届いた本文（`Expect: 100-continue` の後の本文を含む）を次の要求として処理した（1 つの要求に 2 つの応答。前段のプロキシが接続を使い回すと、要求の密輸・応答の取り違えの種になる）。当たるのは `[route.cache] enabled = true` の Proxy のルートだけ（HTTP/2・HTTP/3 は当たらない。[B-600](../bugs/B-600-h1-cache-hit-leaves-request-body-unread.md)） | ガイドに経緯の文は無い |
| **セキュリティの修正**: HTTP/1.1 でプロキシのキャッシュの当たり（新しい当たり・期限切れの当たり・304）を返す要求に、まだ届いていない本文（`Content-Length` の残り・chunked の終端まで）があると、当たりを `Connection: close` で返して接続を閉じるようになった（送られてくる本文は読み捨てる）。v0.3.0〜v0.11.0 は接続を続け、後から届いた本文（`Expect: 100-continue` の後の本文を含む）を次の要求として処理した（1 つの要求に 2 つの応答。前段のプロキシが接続を使い回すと、要求の密輸・応答の取り違えの種になる）。当たるのは `[route.cache] enabled = true` の Proxy のルートだけ（HTTP/2・HTTP/3 は当たらない。[B-600](../bugs/B-600-h1-cache-hit-leaves-request-body-unread.md)） | ガイドに経緯の文は無い |
| HTTP/1.1 の TLS の接続（`ktls_enabled = false`）で、veil が断った要求の送られてくる本文を読み捨てている間も、同じワーカーのほかの接続の要求に答えるようになった（v0.11.0 までは、読み捨ての相手が速く送り続けると、そのワーカーの全部の接続が最長 2 秒止まった。[B-601](../bugs/B-601-h1-lingering-drain-never-yields-on-userspace-tls.md)） | ガイドに経緯の文は無い |
| HTTP/1.1 で veil が応答を書いて閉じるとき、まだ届いていない要求の本文・後ろに続く要求を読み捨ててから閉じるようになった経路を足した: Proxy-Wasm のローカル応答（`send_local_response`。`Connection: close`・HTTP/1.0 の要求、本文を読み捨てられなかった要求）、メトリクス・管理 API の応答、平文のリスナーの 301（`enable_secure_redirect = true`）、上流へつなげない・中継に失敗したときの 502・504、パイプラインで次の要求が届いている 404・`[route.security]` の断り・ハンドラの 413。v0.11.0 までは未読のデータを残して閉じ、接続のリセットで応答が消えることがあった。本文を読まないルート（Respond・File・Redirect 等）へ `Transfer-Encoding: chunked` の本文が veil 全体の上限（10 MB）を超えて送られたときは、400 でなく 413 を返す（Proxy のルートと同じ。アクセスログ・メトリクスも 413。v0.11.0 は何も返さずに閉じ、アクセスログには 400 が載った）（[B-599](../bugs/B-599-h1-remaining-close-without-drain-paths.md)） | ガイドに経緯の文は無い |
| HTTP/1.1 の `[route.buffering] mode = "full"` のルートで、上流の応答が `max_memory_buffer`（`disk_buffer_path` があれば `max_disk_buffer`）を超えたとき、507 だけを返すようになった（v0.11.0 までは 507 の直後に同じ接続へ 502 も書いた。アクセスログ・メトリクスは前後とも 507）。上流の応答をクライアントへ書けなかったときも、502 を続けて書かずに閉じる（[B-602](../bugs/B-602-h1-buffering-507-followed-by-502.md)） | ガイドに経緯の文は無い |
| **セキュリティの修正**: HTTP/1.1 で上流へ本文を中継する要求の直後に、次の要求がパイプラインで同じ読み取りに入ったとき、その次の要求を正しく次の要求として扱うようになった。v0.11.0 までは本文の終わりより後ろのバイトを捨てて接続を続け、次の要求の本文を新しい要求として解析した（本文に隠した要求が veil の経路の解決と上流へ届く＝要求の密輸。`Transfer-Encoding: chunked` の本文と、TLS のクライアント〈`ktls_enabled = false`〉の `Content-Length` の本文。平文・kTLS のクライアントの `Content-Length` の本文も、TLS の上流へのルート・圧縮・buffering・Proxy-Wasm・CORS のあるルート・キャッシュの外れで当たり、Linux 以外のビルド〈macOS・Windows・FreeBSD・OpenBSD・NetBSD〉ではすべてのルートで当たる。当たらないのは Linux で splice の経路を通る要求〈`http://` の上流で、それらの無いルート〉だけ。`git show v0.11.0:src/proxy/transfer.rs` の `n.min(remaining)` と chunked の終端の後ろの `dropping … bytes`。[B-626](../bugs/B-626-h1-relay-drops-pipelined-bytes-after-request-body.md)） | ガイドに経緯の文は無い |
| HTTP/1.1 の `[route.buffering] mode = "adaptive"` のルートで、溜めずに流す大きな上流の応答を Proxy-Wasm のモジュールが応答ヘッダの段で `send_local_response` に置き換えたとき、上流の接続をプールへ戻さなくなった（v0.11.0 までは本文を読まないまま戻し、同じワーカーの次の要求がその接続で本文の残りを応答として読んで 502 になった。冪等な要求は新しい接続へ送り直すので `veil_retry_total` が増えるだけだったが、POST 等は 502。TLS の上流ではいつでも、平文の上流ではすぐ次の要求が来たときだけ。[B-628](../bugs/B-628-h1-wasm-local-response-pools-unread-streamed-upstream.md)） | ガイドに経緯の文は無い |
| HTTP/1.1 の `[route.buffering]` に `disk_buffer_path` があるルートで、ディスクへ溢れた上流の応答のファイルを、応答を送らずに終わる場合（Proxy-Wasm のモジュールが応答ヘッダの段で `send_local_response` に置き換えた・`stale_if_error` で保存した応答を返した）も消すようになった（v0.11.0 までは Proxy-Wasm の場合にファイルが残り、繰り返すと退避先のディスクを埋めた。stale-if-error の場合は v0.11.0 の後に足した経路で、リリース済みの版には無い。[B-628](../bugs/B-628-h1-wasm-local-response-pools-unread-streamed-upstream.md)） | ガイドに経緯の文は無い |
| HTTP/1.1 で上流へ本文を中継している途中に `client_body_timeout_secs` が切れて返す 408 が、本文を送り続けるクライアントにも届くようになった（送られてくる本文を上限付きで読み捨ててから閉じる。v0.11.0 までは未読の本文を残して閉じ、接続のリセットで 408 が消えることがあった。[B-632](../bugs/B-632-h1-body-timeout-408-closes-without-drain.md)） | ガイドに経緯の文は無い |
| API ライブラリのハンドラのルートで、HTTP/1.1 の要求の本文を読めなかった（上限超過の 413・途中で止まった・壊れた本文の 400）要求のアクセスログの所要時間に、閉じる前の本文の読み捨ての時間（最大 2 秒）が入らなくなった（v0.11.0 は読み捨ててから記録した。v0.11.0 の後に読み捨てるようにした中継の chunked の 413・h2c の上流の 413・400 も同じく記録の後に読み捨てる。[B-613](../bugs/B-613-h1-chunked-413-recorded-after-the-drain.md)） | ガイドに経緯の文は無い |
| 静的配信の圧縮結果のキャッシュ（`[static_file_cache]` と `[route.compression]`）が、大きさと更新時刻が同じでも別のファイル（装置と inode）の圧縮結果を返さなくなった（v0.11.0 までは、本体が `max_file_size_bytes` を超えるファイルを同じ大きさ・同じ更新時刻の別のファイルに差し替えると〈一時ファイルに書いて更新時刻を写してから `rename` する配置・更新時刻を揃える再現可能なビルド〉、`valid_duration_secs` まで前のファイルの圧縮結果を返した）。`watch = true` のルートでは、付け替えと重なった要求の圧縮結果を、ファイルを開く前に読んだ世代で残す。監視が追った付け替えの後のリロードは、同じ付け替えを数え直さない（静的配信のキャッシュを捨て直さず、info も出さない）（[B-584](../bugs/B-584-static-compressed-cache-generation-read-after-body.md)） | `compression-cache.md` の「Static Content Cache and Compressed Variants」と **Swapping `path`**（英日） |
| 静的配信のキャッシュ（本体・圧縮結果・事前圧縮の兄弟の有無）が、消して同じ名前で作り直したファイルを、前のファイルの inode の番号を受け継ぎ（ext4 は受け継がせる）大きさと更新時刻も同じでも、前のファイルと見なさなくなった（同一性に変更時刻〈ctime〉を足した。Windows は作成時刻を比べるが、NTFS は消えてから 15 秒たたない名前に前の作成時刻を引き継がせるので、その間の置き換えは前と同じく大きさと更新時刻だけで比べる。v0.11.0 の圧縮結果のキャッシュは大きさと更新時刻の秒だけで比べた）（[B-624](../bugs/B-624-file-ident-reused-inode-after-delete-and-create.md)） | `compression-cache.md` の「Static Content Cache and Compressed Variants」（英日） |
| 静的配信の圧縮結果のキャッシュの件数と大きさの数えが、並行する挿入・無効化でずれなくなった（v0.11.0 は、同じファイルの同じ符号化を 2 つのワーカーが同時に入れると 1 つ分多く数え、置き換えと無効化が重なると大きさを 2 度引いた。ずれが溜まると上限で断られ、長く動くプロセスが圧縮結果を溜めなくなって要求ごとに圧縮し直した。中身の誤りは無い）（[B-690](../bugs/B-690-compressed-cache-counters-updated-outside-the-map-lock.md)） | 無し（ガイドは前から上限の中で溜めると書いている） |
| **動きの変更**: 静的配信の 4 つのキャッシュ（open_file_cache・本体・圧縮結果・事前圧縮の兄弟の有無）は、ワーカーごとの索引を持ち、ヒットは錠を取らない。上限（件数・大きさ）はプロセス全体の値のままで、並行して入れても超えなくなった（v0.11.0 は並行する挿入で一時に超え得た）。キャッシュから外れたエントリのメモリと open_file_cache の fd は、使ったワーカーがそれぞれ手放すまで残る（その名前を次に求めたとき・静的配信の要求を受けている間は 1 秒ほどの中・アイドルになったとき〈HTTP/1.1・HTTP/2 は新しい接続が 1 秒来ない、HTTP/3 は読むパケットが無い〉。静的配信をせずアイドルにもならないワーカーは各キャッシュの上限まで持ち続け得る。v0.11.0 は外した時に閉じた〈配信中の要求が持つ分を除く〉）（[F-361](F-361-per-worker-static-caches.md)） | `compression-cache.md` の「Static Content Cache and Compressed Variants」（英日）、`configuration.md` の open_file_cache の注意（英日）、`examples/config.toml` |
| Linux の `watch = true` の File のルートが、`path` の途中の段のシンボリックリンク（`path = "/var/www/current/public"` の `current -> releases/N`）とリンクの先の中のリンクの付け替えもリロード無しで追うようになった（v0.11.0 には監視がリンクの付け替えを追う動き自体が無い。B-546 の後も最後の段のリンクだけで、上の段のリンクはリロードまで前の先を返した）（[B-583](../bugs/B-583-watch-only-last-path-component.md)） | `compression-cache.md` の **Swapping `path`**、`routing.md` の「Symbolic Links in `path`」（英日）、`examples/config.toml` の `open_file_cache_watch` |
| リロードで足した File のルートも `path` のシンボリックリンク（`current -> releases/N`）の付け替えを追うようになった（`watch` が無ければ次のリロードで、`watch = true` ならリロード無しで。付け替えてから追うまでの間も前の先を返す）。v0.11.0 までは、リロードで足したルートはリンクを付け替えると次のリロードまで 403 を返し（Linux は全プロトコル。macOS・OpenBSD・NetBSD・Windows は全部のルートが同じ）、`watch = true` でも変わらなかった。リロードで外した入れ子のルート（`/srv/site/b` と `/srv/site`）の下も、外した後は外側のルートから今のファイルを返す（v0.11.0 までは Linux の HTTP/1.1 だけ、外したルートを外したときのディレクトリから返し続けた）（[B-582](../bugs/B-582-static-root-added-by-reload-not-in-dirfd-table.md)。直したのは [B-621](../bugs/B-621-static-root-handles-owned-by-routes.md)） | `compression-cache.md` の **Swapping `path`**、`routing.md` の「Symbolic Links in `path`」（英日）、`examples/config.toml` の `open_file_cache_watch` |
| **セキュリティの修正**: 入れ子の File のルートの内側（`/srv/public`）の要求に、外側のルート（`/srv`）の要求が開いたファイルを返さなくなった。v0.11.0 の Linux は、起動時に開いたルートの表（`OnceLock`）に無い内側のルート（起動時にディレクトリを開けなかったルートと、リロードで足した全部のルート）の下を外側のルートの HTTP/2・HTTP/3 の要求が外側の dirfd で開くと、共有のキャッシュへ入れ、その後の内側のルートの要求（HTTP/1.1・HTTP/2・HTTP/3）がヒットして 200 で返した。内側のルートの外（外側のルートの中）を指すシンボリックリンク（`public/shared -> ../private`）の先の、外側のルートだけが配る場所（IP 制限・認証付き）のファイルが、外側のルートで先に求められていれば内側の公開のルートから読めた。今はキャッシュのエントリを開いたディレクトリごとに分け、ルートは自分のディレクトリの下だけを開く（[B-595](../bugs/B-595-outer-route-entry-shared-under-unregistered-inner-root.md)。直したのは [B-621](../bugs/B-621-static-root-handles-owned-by-routes.md)） | `compression-cache.md` の「Static Content Cache and Compressed Variants」（英日。キャッシュのエントリが開いたディレクトリに属すると書いた） |
| **セキュリティの修正**: 静的配信が、ファイルを正規化したパスでルートの封じ込めを確かめた後に名前で開き直さなくなった。v0.11.0 は、Linux で dirfd の表に無いルート（起動時に開けなかった・リロードで足した）の下、FreeBSD で起動時に開いた静的ディレクトリの下に無いルートの下、macOS・OpenBSD・NetBSD の全部のルート、`cache` の feature の無いビルドの全部で、確かめてから開くまでの間に途中の段をルートの外を指すシンボリックリンクへ入れ替える競合に勝つと、ルートの外のファイル（veil の実行者が読めるもの）を返していた（ルートの下に書き込める者が要る）。今は全部の unix で、設定の読み込みで開いたルートのディレクトリの fd の下だけを開く。Windows は変わらない（B-623）（[B-594](../bugs/B-594-nocache-static-reopen-by-name-after-containment-check.md)。直したのは [B-621](../bugs/B-621-static-root-handles-owned-by-routes.md)） | `security.md` の `openat2` の注（英日。`openat2` の無いときもルートのディレクトリから 1 段ずつ開く） |
| File のルートの動きの変更（[B-621](../bugs/B-621-static-root-handles-owned-by-routes.md)）: (1) 要求は、設定の読み込み（起動・リロード）でルートが開いたディレクトリの下だけを開き、始まっていた要求（本文を受け取っている途中のものを含む）は付け替え・リロードの後も始めたときのディレクトリで最後まで応える（索引・事前圧縮の兄弟も同じディレクトリから）。(2) `path` が無いのは起動でもリロードでも設定の誤り（今までどおり）。あるのに読み込みのときに開けないルート（読み取りの権限が無い）は警告を 1 回出して 404 で応え、開けるようになった後の最初の要求が開く（v0.11.0 は名前で開く経路で配信した。探索の権限だけのディレクトリ〈`0711` 等〉をルートにすると 404 になる。途中の段が探索の権限だけなのは今までどおり通る〈[B-604](../bugs/B-604-static-search-only-directory-404-on-stepwise-open.md)〉）。(3) **破壊的な変更**: `path` がファイルのルート（`sendfile`）は、ファイルを置いたディレクトリ（途中のリンクはたどる）のルートを、その 1 つの名前に限ったものになった。名前は要求のたびにそのディレクトリの下で開く（設定の読み込みでは解決しない）。名前が同じディレクトリの別のファイルへのリンクなら要求のたびにたどり、付け替えはリロード無しで反映される（`watch = true` ならすぐ、無ければキャッシュの有効期限で）。ディレクトリの外へ出るリンクは開かない: 読み込みのときなら設定の誤り（`veil -t`・起動・リロードが失敗し、メッセージは `path` を先に書くかリンクをディレクトリの中にとどめるよう示す）、後から付け替えられたら中へ戻すまで 404。あるのに読めないファイルは警告して 404。配るのは通常のファイルだけで、名前がディレクトリ・ディレクトリへのリンクに替わったら 404（索引は返さない）。OpenBSD の `unveil`・macOS の Seatbelt・FreeBSD の capability mode（`capsicum_capability_mode = true`。`enable_capsicum` だけなら対象外）を使うとき、ファイルシステムの根の直下のファイル（`/robots.txt`。`/./`・`/` へのリンクを通したものも）の 1 つのファイルのルートは設定の誤り（サンドボックスが根全体を読ませることになるため。ファイルをディレクトリへ移すか `mode = "memory"`）。v0.11.0 は読み込みのときにリンクを解決し、先がどこにあってもその先を、先の名前の `Content-Type` で配信した。**サンドボックスの範囲の変更**: OS のサンドボックス（OpenBSD の `unveil`・macOS の Seatbelt・FreeBSD の capability mode）の下では、1 つのファイルのルートはファイルを置いたディレクトリ全体を veil のプロセスに読ませる（読み取りだけ。そのディレクトリのディレクトリのルートと同じ。名前を要求のたびにその下で開くため）。v0.11.0 は OpenBSD・macOS ではファイルだけを許し、FreeBSD ではそのルートのディレクトリの fd を開かなかった。veil に読ませてはいけないファイルはそのディレクトリに置かない。(4) `Content-Type` は要求の名前（1 つのファイルのルートは `path` に書いた名前）から決め、事前圧縮の兄弟もその名前の隣を探す（v0.11.0 はリンクの先の名前から）。(5) `watch = true` で、FreeBSD（capability mode の外）・OpenBSD・NetBSD・macOS・Windows も `path` の最後の段の付け替えをリロード無しで追う（v0.11.0 は追わず、macOS・OpenBSD・NetBSD・Windows は付け替えるとリロードまで 403。これらの OS では実行して確かめていない）。FreeBSD（capability mode の外）はリロードで付け替えを追う。(6) ログ: 付け替えを追うと info の `static files: static root ... now refers to ...; new requests are served from there`、開けないと warn の `static files: cannot open static root ...`、後から開けると info の `static files: opened static root ...`（以前の `registered static root`・`could not open static root`・`could not reopen static root`・`now refers to a different directory; reopened`・`now refers to a different directory or file; cached entries are dropped`・`resolving paths inside the kernel`・`resolving paths with canonicalize()` の行は出なくなった）。(7) `watch = true` のルートは、監視が捉えない付け替え（`path` の上の段のディレクトリの名前の変更など）の後のリロードで、監視をそのリロードが開いたディレクトリへ付け直す（Windows は付け直さず、新しいディレクトリの中の変更は `valid_duration_secs` の後に反映される）。(8) 1 つのファイルのルートの監視は、ファイルを置いたディレクトリのルートとして付く（そのディレクトリだけと、その親）。FreeBSD の capability mode では、1 つのファイルのルートのディレクトリも起動時の静的配信のディレクトリに入るので、そのディレクトリの 1 つのファイルのルートをリロードで残せ・足せる（v0.11.0 は、ディレクトリのルートの下に無い 1 つのファイルのルートを含むリロードを断った）。capability mode の中のリロードも 1 つのファイルのルートのリンクを起動と同じに確かめる（中にとどまる絶対リンクも受け付けて配り、外へ出るリンクはリロードの誤り）。capability mode の中のリロードで足したルートは、それを含む起動時のディレクトリのうち最も深いもの（裸の名前のための作業ディレクトリは最後）の下で開き、途中のリンク（`current -> releases/7`）はそのディレクトリの中にとどまるときだけたどる。そのルートの中の絶対リンクは、たどり着いたディレクトリの実体のパス（`.../releases/7/...`）で書く。裸の名前（`path = "robots.txt"`）の 1 つのファイルのルートは作業ディレクトリを起動時のディレクトリにし、それを含むリロードも通る。監視はそのディレクトリの配下を見ないので、リンクの先が別のディレクトリ（Kubernetes の ConfigMap・Secret のボリュームの `..data/`）なら、ディレクトリの中の付け替え（kubelet の `..data` の差し替え）はすぐ、先のディレクトリの中だけの変更は `valid_duration_secs` の後に反映される。kqueue の OS（FreeBSD・OpenBSD・NetBSD・macOS）の中身の監視は設定に書いた名前のファイルだけでリンクをたどらないので、名前がリンクなら、先のファイルのその場の書き換えは同じディレクトリでも `valid_duration_secs` の後（先の差し替え・リンクの付け替えはすぐ）。(9) **破壊的な変更**: ルートのディレクトリの下のリンク（ディレクトリのルートの中のリンク・1 つのファイルのルートの名前）は、ディレクトリの中にとどまるときだけたどる。相対のリンクはディレクトリより上へ出られない（`/var/www` の中の `../www/app.js` は戻ってくるものでも 404）。絶対のリンクはディレクトリの実体のパス（途中のリンクを解決したもの。macOS なら `/private/var/...`）で始まるときだけたどる（別名のパス〈`/var/...`・設定の `path` の途中のリンクを通るパス〉で書いた絶対リンクは 404）。ループ・40 本を超える連なりも 404。リンクはパスでなく開いたディレクトリの fd から読む（どの unix でも、FreeBSD の capability mode の中でも同じ。capability mode の中でも、中を指す絶対リンクを配る）。v0.11.0 はルートの外を指さない限りパスで解決して配った | `routing.md` の「Static File (Exact Match)」と「Symbolic Links in `path`」と「Precompressed Files」、`compression-cache.md` の「Static Content Cache and Compressed Variants」と **Swapping `path`**、`security.md` の `openat2` の注、`configuration.md`・`features.md` の OpenFileCache の説明（英日）、`security.md` の「6. OpenBSD `unveil`, FreeBSD Capsicum and static file routes」と Seatbelt の節（英日）、`examples/config.toml` の `open_file_cache_watch`・`enable_unveil`・`capsicum_capability_mode` と File のルートの例 |
| **動きの変更**: Landlock が有効なとき（Linux）、VDS と ACME の発行の、制御プレーン・CA と話して応答を解析するスレッドは、サンドボックスができた後はファイルを開く・作る・消す・名前を変えることができない（`token_file` の読み直し・スナップショットの適用・証明書とアカウントの鍵の読み書きは Landlock の外の手伝いのスレッドが行う）。ACME の `directory_url` とホスト名で書いた VDS のサーバ（REST・gRPC）の名前は、4 本の制御プレーンの名前解決のスレッドが、名前解決のファイルの読み取りだけを許す専用の Landlock の ruleset の中で引く（`landlock_read_paths` に名前解決のファイルが無くても引ける。v0.11.0 までは REST の VDS と ACME は Landlock の外、gRPC の VDS は全体の Landlock の中のスレッドが引いていた）。名前解決の答えは 30 秒まで待つ。VDS の最初のスナップショットを待つ間に送る要求は、今までどおり Landlock の外で動く（[F-345](F-345-landlock-narrow-ruleset-for-outside-threads.md)） | `security.md` のスレッドの表と「Name resolution under Landlock」（新設）・`vds.md` の Security・`acme.md` の Landlock（英日） |
| **動きの変更**: Landlock が有効なとき（Linux）、VDS のスナップショットの `type = "File"`・`mode = "memory"` のルート（と事前圧縮した `.br`・`.gz`・`.zst`）は、`landlock_read_paths`・`landlock_write_paths` の下のファイル（シンボリックリンクを辿った先）しか指せない。外を指すスナップショットは全体を拒む（NACK。動いている設定はそのまま）。確かめはファイルを読む所で、`--override`・`VEIL_OVERRIDE_*` とアプリが `veil::api` のビルダで置く上書きを当てた後のルートに掛ける。v0.11.0 までは Landlock の外のスレッドが読んでワーカーが配信したので、制御プレーンが veil の利用者に読める任意のファイルを配信させられた。ローカルの設定のリロード（SIGHUP）と Landlock の無い構成は変わらない。**root で起動して降格する構成（Linux）では、最初のスナップショットを待つ間（降格の前）に届いたスナップショットも降格先の利用者として読む**（Landlock の有無によらない。v0.11.0 までは root で読んだ）。VDS の手伝いのスレッドは降格先の利用者の実効の身元になり（実効のケイパビリティは `CAP_SETUID`・`CAP_SETGID` だけ）、なれなければ veil は起動しない。適用のたびに設定の全体を読み直すので、待ちの間の適用にも、設定のファイル・`token_file`・設定が名指すファイル（Proxy-Wasm のモジュール・上流の TLS のファイルなど。`[tls]` の証明書と鍵は除く）・スナップショットが書くファイルを降格先が読める必要がある（降格の後の適用は前からそうだった。読めなければ待ちの間は NACK になり、期限の後にファイルの設定で始める）。また、上流の `tls_ca`・`tls_client_cert`・`tls_client_key` と VDS・ACME の CA・クライアントの証明書の PEM を読めないときの誤りの文が、ファイルの行のバイトを含まない文（`a PEM BEGIN line is malformed` 等）になった（v0.11.0 までは壊れた行をバイトの並びで含み、VDS では NACK として制御プレーンへ返った。[B-657](../bugs/B-657-vds-snapshot-reads-files-outside-landlock.md)） | `vds.md` の「Files a snapshot can make veil read」・`security.md` の Landlock の外のスレッドの段落と名前解決の段落の後（英日） |
| `[vds] transport = "grpc"` で制御プレーンの TLS の準備（`ca_cert`・`client_cert`・`client_key` を読む）に失敗したとき、REST と同じく、`initial_fetch_timeout_ms` を待たずに error（`[VDS] TLS setup failed`）を出してファイルの設定ですぐに始めるようになった。待ちの間に VDS のスレッドが止まった（panic を含む）ときも、期限を待たずに原因をログに出して始める。v0.11.0 までは、gRPC の TLS の準備の失敗は warn を出して VDS のスレッドが終わったまま、起動が `initial_fetch_timeout_ms` いっぱい待ち、期限切れの警告を出した（[B-658](../bugs/B-658-vds-grpc-tls-setup-failure-waits-initial-timeout.md)） | `vds.md` の `initial_fetch_timeout_ms` と困ったときの表の TLS の行（英日） |
| Istio のサイドカー（veil を Envoy の代わりに使う構成）が、Istio の既定のインストールで mTLS を完了できるようになった。**v0.11.0 の Istio のサイドカーは、Istio の既定のインストールでは mTLS を完了できなかった**: istio-agent は `ROOTCA` の秘密に、CA に失効リストが無くても失効リストのファイル（`crl.filename` の `/var/run/secrets/istio/crl/ca-crl.pem`。たいてい空）を付け、v0.11.0 はそれを含む秘密を拒否（NACK）したので、信頼アンカーが入らずに受け側・送り側の mTLS が全部失敗した（ポッドは ready のまま）。空の失効リストは失効リストなしとして受ける（[B-704](../bugs/B-704-istio-rootca-empty-crl-rejected.md)） | `mesh.md` の Differences and limitations（英日） |
| メッシュの mTLS（Istio）が証明書の失効リスト（検証コンテキストの `crl`・`only_verify_leaf_cert_crl`）を、受けたクライアント証明書と上流のサーバ証明書の両方で検査するようになった（v0.11.0 は失効リストを持つ設定・秘密を全部拒否した）。既定は信頼アンカーを除く連鎖の全部（発行者の失効リストが無い証明書は失敗）、使う失効リストは Envoy と同じく証明書ごとに選ぶ（発行者の名前・発行者の鍵の印・issuingDistributionPoint の範囲の合う、今有効な最も新しいもの。範囲の合うものが無い・期限切れかまだ始まっていないものだけなら失敗。配布点の名前に URI の無い失効リストは拒否。[F-379](F-379-mesh-crl-per-certificate-selection.md)）、空のファイルは失効リストなし。SDS の秘密が指すファイルは約 5 秒ごとに見て、変わったら読み直す。結合した検証の既定の側（`default_validation_context`）の中身のある失効リストは拒否する（[F-377](F-377-mesh-certificate-revocation-lists.md)） | `mesh.md` の Differences and limitations（英日） |
| **セキュリティの修正**: メッシュの TLS（Istio・Linkerd のサイドカー）で、信頼アンカー（CA の入れ替え）か失効リストを替えた後は、替える前のセッションの再開（相手の証明書を検証しない）を受けない・使わないようになった。v0.11.0 は、替える前に張ったセッションのチケットを持つ相手を、新しい信頼アンカーでは通らない証明書のまま再開で通した（受け側は veil の表から押し出されるまで、送り側はチケットの寿命〈最大 7 日〉まで）。替えた後 20 秒は、受け側は新しいセッションも再開させない（[B-705](../bugs/B-705-mesh-tls-resumption-skips-new-trust.md)） | `mesh.md` の Differences and limitations（英日） |
| メッシュ（Istio・Linkerd のサイドカー）の外れ値検出（Istio の `outlierDetection`・Linkerd の failure accrual）と再試行が、外した・試したエンドポイントを確かに避けるようになった。**v0.8.0〜v0.11.0 は、使えるエンドポイントがあるのに外した（再試行で除いた）エンドポイントへ要求の一部を送ることがあった**: Linkerd では常に（宛先の重みが全部 10000 のため。2 つのエンドポイントの 1 つを外すと、エンドポイントの並び次第でプロセスの約半分が、外れている間の要求の約 1 割を外した方へ送った）、Istio では EDS の重みが全部 1 でないときと、一貫性ハッシュ（`consistentHash`）のとき。誤った応答を作るのではなく可用性の問題で、セキュリティの勧告は出さない（[B-710](../bugs/B-710-mesh-pick-returns-unusable-endpoint.md)） | ガイドに記述なし（リリースノートだけ） |
| **セキュリティの修正**: HTTP/3 のクライアントが、要求のストリームをリセットするだけで（見出しを送る前・後。PRIORITY_UPDATE を添えればその値も）、1 つの接続の上のサーバのメモリを接続が続く限り増やせなくなった。vendoring の quiche の h3 の層が、ストリームごとの項目（1 件およそ 150〜430 バイト）を、トランスポートがストリームを片付けた後も接続が終わるまで持っていた（256 回のリセットで 260 件）。要求の本文が終わる前に応答を返し終えた要求と、応答を返し終えた後・片付く前に届いた PRIORITY_UPDATE も、1 要求ごとに 1 件を残した。今はトランスポートが片付けたストリームの項目を quiche が消す。v0.11.0 は要求の側のリセットで応答の側を閉じない（B-650 の前）ので、リセットでは quiche がストリームを片付けず、項目はストリームの数の上限（既定 100）で止まる見込み（その先はその接続で新しい要求を開けない）。後の 2 つ（本文の前に終えた応答・応答の後の PRIORITY_UPDATE）は v0.11.0 にもある見込み（どちらもコードの読み。v0.11.0 では確かめていない）。勧告は出さず、この行を記録とする（[B-695](../bugs/B-695-h3-stream-state-kept-for-streams-reset-before-headers.md)） | ガイドに経緯の文は無い |
| HTTP/3 で veil が要求の本文を読むのをやめた（STOP_SENDING）ストリームを、応答の終わりがクライアントに届いた（ACK された）後にクライアントの側が終わると片付けず、クライアントが開けるストリームの数が戻らなかった。そうした要求が `[http3] initial_max_streams_bidi`（既定 100）件に達した接続は、新しい要求を開けなくなった（接続を張り直せば戻る。ほかの接続には効かない）。veil が読むのをやめるのが応答の終わりから往復 1 回以上遅れるとき（上流・ハンドラが要求の本文を応答の後まで受け取り、後でやめる）に起きる。今は vendoring の quiche が片付ける（クライアントが開いた単方向のストリームのうち veil が読み捨てる知らない型のものも片付き、数が戻る）。v0.11.0 にもある見込み（同じ quiche と、上流が本文を要らなくなったときに読むのをやめる経路がある。コードの読み。v0.11.0 では確かめていない）（[B-700](../bugs/B-700-h3-drained-stream-not-collected-after-response-ack.md)） | ガイドに経緯の文は無い |
| **セキュリティの修正**: HTTP/3 で veil が応答を最後まで書いた後、クライアントに届く前にクライアントがその要求を取り消す（STOP_SENDING。ブラウザがページの移動や読み込みの取り消しで要求をやめるとき）と、そのストリームを片付けず、クライアントが開けるストリームの数が 1 つ戻らなかった。そうした取り消しが 1 つの接続で `[http3] initial_max_streams_bidi`（既定 100）件に達すると、その接続は新しい要求を開けなくなった（接続を張り直せば戻る。ほかの接続・ほかのクライアントには効かない。片付かないストリームの状態はストリームの数の上限で止まる）。veil が要求の本文を読むのをやめた後にクライアントが要求を取り消した場合も同じで、応答を書いている途中の取り消しでも、veil が要求の本文を読むのをやめていると片付かないことがあった。今は vendoring の quiche が、こちらの RESET_STREAM が届いた（ACK された）ときに片付ける。v0.11.0 にもある（v0.11.0 のタグの vendoring の quiche〈0.24.9-veil.4〉の STOP_SENDING の処理と ACK の所が同じで、veil の `handle_writable_streams` も書き終えたストリームを見ない。タグのコードを読んで確かめた。v0.11.0 を動かしては確かめていない）。勧告は出さず、この行を記録とする（[B-708](../bugs/B-708-h3-stream-stopped-after-response-fin-not-collected.md)） | ガイドに経緯の文は無い |
| HTTP/1.1 で上流へ本文を中継している要求の本文をクライアントが壊した・止めた・途中で切ったとき、上流の誤りの `502` でなく、クライアントの誤りとして答えるようになった: チャンクの形の誤りは `400`、止まった本文は `408`（ルートの `client_body_timeout_secs` の間、本文が届かない）、接続を閉じたクライアントには何も返さない（アクセスログにも載らない）。サーキットブレーカー・外れ値の排除の失敗に数えず、`stale_if_error` の保存した応答も返さない（v0.11.0 までは `502` を返して上流の失敗に数え、壊れた本文を送るだけで健全なサーバを外させ得た。`408` と上限を超えた chunked の本文の `413` は成功に数えていたが、どちらも数えなくなった）。h2c の上流のルートで本文を読めなかった `400`・`408`・`413`、gRPC の大きすぎる本文の `413` も数えない。Linux の平文・kTLS のクライアントの `Content-Length` の本文（splice の経路）にも、ルートの `client_body_timeout_secs` が「本文が届かなくなってから」の期限として効くようになった（v0.11.0 までは固定の 30 秒だけだった。B-707 の行も見る）（B-627） | `load-balancing.md:260-264`（日本語版は 259-262。この変更で書き足した） |
| HTTP/1.1 の `[route.buffering]`（`full`・`adaptive`、Proxy-Wasm の応答本文の段で溜める場合も）のルートで、上流が応答の見出しを返さないとき、流すルートと同じ 10 秒で `504` を返すようになった（v0.11.0 までは 30 秒で `502` にし、プールの接続なら同じ要求を新しい接続でもう一度送って、さらに 30 秒待った）（B-629） | なし（ガイドは見出しの期限を書いていない） |
| HTTP/1.1 の上流のプールの接続での冪等な要求の 1 回の再送（`veil_retry_total{result="stale_connection"}`）が、要求を書けなかった・応答の最初のバイトの前に接続が切れたときだけになった（v0.11.0 までは、見出しの期限切れ〈溜めるルート〉・上流が答え始めた後の失敗・食い違うフレーミング・大きすぎる見出し・veil 自身のディスクの書き込みの失敗でも送り直し、遅いだけの上流へ同じ要求を 2 回送った）（B-629） | `load-balancing.md:103-104`（日本語版も。ガイドは前から今の動きを書いている） |
| サーキットブレーカーの HalfOpen のプローブは、選んで送ったサーバの、結果を記録する要求だけが使うようになった。クライアントが去った・要求の本文がクライアントの側で終わった要求のプローブは返し、使い切ったプローブの結果が `open_duration_secs` の間に出なければ、HalfOpen のまま新しいプローブを配る（それまでの成功の数は残し、応答が長いプローブの成功も後から数える）（v0.11.0 までは、どのサーバを選ぶときにも全部のサーバのプローブを使い〈選ばれなかったサーバ・WebSocket の要求の分も〉、結果の出ない要求のプローブも返さなかったので、上流が戻ってもそのサーバは HalfOpen のまま二度と選ばれなくなり得た。設定の再読み込みか再起動まで戻らなかった）。待ちを過ぎた Open のサーバは、結果を記録しない要求（WebSocket など）を受けるようになった（B-651） | `load-balancing.md:252-256`（日本語版は 252-255。この変更で書き足した） |
| HTTP/1.1 の chunked の要求の本文にも、ルートの `client_body_timeout_secs`（本文が届かなくなってからの期限）が効くようになった（上流への中継・h2c の上流・Proxy-Wasm の要求本文の段・ハンドラの全部。止まった本文は `408`）。v0.11.0 までは chunked の本文には固定の 30 秒の期限しかなく、ルートの値が効かなかった（h2c の上流・Proxy-Wasm・ハンドラの経路は止まった本文に `400`）（[B-697](../bugs/B-697-h1-chunked-request-body-not-covered-by-client-body-timeout.md)） | `routing.md:793`（日本語版は 770。この変更で「全体の時間の上限ではない」「0 はルートの値なし」を書き足した） |
| **動きの変更（利用者に有利）**: HTTP/1.1 の `Content-Length` の要求の本文が `client_body_timeout_secs` より長くかかっても、届き続けている限り打ち切らなくなった（期限は本文が届かなくなってからの時間。HTTP/2・HTTP/3・ガイド・nginx の `client_body_timeout` と同じ）。v0.11.0 までは splice の経路（Linux の平文・kTLS のクライアントで、上流が平文、圧縮・キャッシュの保存・`[route.buffering]`・Proxy-Wasm・CORS の無いルート）以外の全部（TLS のクライアント・TLS の上流・Linux 以外など）で、本文の全体に期限を掛け、既定の 30 秒より長いアップロードを送り続けている途中で `408` にしていた（成功に数えた）。上流が本文を読まなくなったときも、クライアントの `408` でなく、30 秒の後に上流の失敗の `502`（記録する）になった。`client_body_timeout_secs = 0` はルートの値なし（HTTP/1.1 は 30 秒。v0.11.0 のその経路では、届くのを待たずにすぐ `408` だった）。本文を使わないルート（`Respond`・`File`・`Redirect`）へ送られた本文が止まったときも、ルートの `client_body_timeout_secs` の後に `408`（v0.11.0 は固定の 30 秒の後に `400`）（[B-707](../bugs/B-707-h1-content-length-upload-longer-than-body-timeout-cut-with-408.md)） | `routing.md:793`（日本語版は 770。ガイドは前から「届かなくなってから」と書いていて、今の動きに合う。この変更で「全体の時間の上限ではない」「0 はルートの値なし」を書き足した）、`examples/config.toml` の `client_body_timeout_secs` |
| HTTP/1.1 でも、ルートの `[route.security] max_request_body_size` を 10MB より上げれば、そのルートは 10MB を超える `Content-Length` の本文を受け取るようになった（アップロードの上限をルートごとに 10MB より上げられる。超えた要求は `413`）。v0.11.0 までの HTTP/1.1 は、経路を見る前に veil 全体の 10MB で `413` にしていて、ルートの上限を上げても 10MB を超える本文を受け取れなかった（HTTP/2・HTTP/3 は前からルートの上限。ライブラリのビルドでも、ストリーミング受信のハンドラ以外のルートは 10MB で断っていた）。本文を使わないルート（`Respond`・`File`・`Redirect`）が応える前に読み捨てる chunked の本文の上限も、固定の 10MB でなくルートの `max_chunked_body_size` になった（[B-709](../bugs/B-709-h1-body-above-10-mib-refused-before-routing.md)） | `routing.md:789`（日本語版は 766。この変更で、3 つのプロトコルで効くこと・10MB より上げられること・本文を溜める経路のメモリを書き足した）、`performance.md` の `MAX_BODY_SIZE` の注釈（英日）、`examples/config.toml` の `max_request_body_size`・`max_chunked_body_size` |
| **動きの変更（以前は読み込めた設定が断られる）**: サーキットブレーカーを有効にした upstream（`[upstreams."x".circuit_breaker] enabled = true`）で、`success_threshold` が `half_open_probes` より大きい、または `half_open_probes = 0` の設定は、起動・リロード（SIGHUP・管理 API・VDS）・`veil -t` で誤りになる（`circuit_breaker.success_threshold (N) must be at most circuit_breaker.half_open_probes (M) ...`）。リロードは拒まれ、前の設定のまま動く。v0.11.0 までは受け付け、一度開いたブレーカーは閉じられなかった（そのサーバは戻らなかった）。`enabled = false` のブレーカーの値は見ない（[B-698](../bugs/B-698-circuit-breaker-success-threshold-above-half-open-probes-never-closes.md)） | `load-balancing.md:296-298`（日本語版は 294-296。この変更で書き足した）、`examples/config.toml` の `[upstreams."ch-pool".circuit_breaker]` |
| HTTP/1.1 のクライアントの要求を HTTP/2 の上流（`use_h2c`、`http2 = "on"` の TLS の上流）へ中継して、応答の見出しの後にクライアントが去った・読まなくなったとき、上流の失敗に数えず、上流のステータスで記録するようになった（アクセスログ・`veil_proxy_http_requests_total` にもそのステータスで載る。HTTP/1.1 の上流と同じ）。v0.11.0 までは記録せずに上流の失敗に数え、見出しの後で切るだけで健全な上流のサーキットブレーカーを開かせ・外れ値の排除で外させ得た（[B-699](../bugs/B-699-h1-client-leaving-after-response-head-counted-as-upstream-failure.md)） | `load-balancing.md:264-265`（日本語版は 262-263。この変更で書き足した） |
| Istio のサイドカー・ゲートウェイ（veil を Envoy の代わりに使う構成）は、受け口・クラスタが参照する SDS の秘密（`default`・`ROOTCA`・`credentialName`）が届くまで準備ができた（`/ready`・`server.state`）と答えなくなった（Envoy と同じく参照の `initial_fetch_timeout` まで。istiod はサイドカーの秘密を上限なしで送り、ゲートウェイの `credentialName` は 15 秒）。**v0.8.0〜v0.11.0 は、秘密がまだ届いていない・拒否した間も準備ができたと答え、mTLS の全部失敗するポッドへ流量が来ることがあった**。拒否した秘密は届いていないものとして待つ（Envoy は待つのをやめる。わざと違える）。セキュリティの勧告は出さない（[B-706](../bugs/B-706-mesh-ready-without-sds-secrets.md)） | `mesh.md` の Istio の節と Differences and limitations（英日） |
| **セキュリティの修正**（メモリの安全）: FreeBSD で `--features aio`（POSIX AIO。既定でない・推奨しない。v0.6.0 から）でビルドした veil が、停止（graceful stop）でワーカーを止めるとき、読み書きを待っていた接続の AIO の要求を回収してから止めるようになった。v0.6.0〜v0.11.0 は、取り消した要求を回収せずにワーカーのバッファを解放し、その瞬間にカーネルが処理中で取り消せなかった要求は、ほかのワーカーが動いている間に解放済みのメモリへ書き得た（読みは別の値を壊し、書きは別のデータを送り得た）。回収しなかった要求はプロセスの終わりまで `vfs.aio.max_aio_queue_per_proc` を数え、ランタイムを何度も起こして止めるプロセス（API のライブラリ）では、溜まると AIO を使わずに readiness の経路で読み書きした。今は停止のとき、このビルドのワーカーは実行中の AIO の要求の終わりを最大 500 ms 待つことがあり（停止がその分遅れ得る）、それを過ぎても実行中の要求（バッファと aiocb）は解放せずに残す（漏らす）（[B-730](../bugs/B-730-freebsd-aio-detached-ops-not-reaped-at-worker-exit.md)） | `platforms.md` の FreeBSD POSIX AIO の項（英日） |
| **動きの変更**: Proxy-Wasm の `source.address` がクライアントの接続の相手の `ip:port`（IPv6 は `[ip]:port`）を返す（v0.11.0 までは IP だけ。HTTP/2 では本当のポートを持っていなかった）。`destination.address` は定数の `0.0.0.0:0` ではなく接続の自分の側の `ip:port`（HTTP/3 はワーカーの bind のアドレスで、ワイルドカードなら NotFound）。int の `source.port`・`destination.port` を足した。IP だけとして読むフィルタは、アドレスの部分を取り出すよう直す（[B-562](../bugs/B-562-wasm-source-destination-address-differ-from-envoy.md)・[F-347](F-347-wasm-envoy-attributes-missing.md)） | `wasm.md` の Property Values・`on_log` から見えるもの・0.11 からの変更の箇条（英日） |
| **動きの変更**: Proxy-Wasm の `response.code_details` が定数の `via veil-proxy` ではなく応答の出どころを返す: 上流の応答は `via_upstream`、フィルタのローカル応答は `send_local_response` に渡した details（空白は `_`。後のフィルタと `on_log` も読める）、veil 自身の応答はステータスから選んだ Envoy の値（`upstream_reset_before_response_started`・`no_healthy_upstream`・`response_timeout`・`request_payload_too_large`・`request_overall_timeout`・`wasm_fail_stream`・`direct_response`）。応答の前は NotFound（[B-564](../bugs/B-564-wasm-response-code-details-fixed.md)） | `wasm.md` の Property Values・0.11 からの変更の箇条（英日） |
| **動きの変更**: Proxy-Wasm の `request.total_size` が要求ヘッダ（擬似ヘッダを含む名前と値の長さの和）と本文の大きさの和を、どの段でも返す（v0.11.0 までは `on_http_request_body` でだけ本文の長さ、ほかの段は 0）。`request.size`（本文の大きさ。`Content-Length`、HTTP/1.1 の chunked はフィルタが受けたバイト数）と、`on_log` での `request.duration`（ナノ秒の int64）を足した。`request.time` は変えていない（[B-563](../bugs/B-563-wasm-request-time-and-total-size-differ-from-envoy.md)・[F-347](F-347-wasm-envoy-attributes-missing.md)） | `wasm.md` の Property Values・0.11 からの変更の箇条（英日） |
| **動きの変更**: サービスメッシュのデータプレーン（Istio の WasmPlugin）で、要求の段を通ったフィルタの応答ヘッダの段を、データプレーンが作った応答（認可の拒否・ルートが無い・上流が無い・時間切れ等）とフィルタのローカル応答でも呼ぶ（v0.11.0 までは上流の応答だけ）。そこでの `response.code_details` は応答の出どころ（上流の応答は `via_upstream`、データプレーンの応答は Envoy の値。v0.11.0 までは定数の `via veil-proxy`。応答の前は NotFound）で、フィルタはデータプレーンの応答とプラグインのローカル応答の `content-length`・`content-type`（gRPC は `content-type`・`grpc-status`・`grpc-message`）を読み、`content-type` と gRPC の値を替え・消せる。`content-length` はデータプレーンが送る本文から決め、フィルタが消した・替えた・足した値を使わない（chunked にしない）。プラグインのローカル応答は自分の `content-type` を 1 つだけ持つ（`text/plain` は `content-type` の無いときだけ）。外れ値検出は、フィルタが応答を替えても上流の結果で数える（v0.11.0 までは、応答ヘッダの段でフィルタがローカル応答を返すと上流の 5xx を数えずに連続の数を 0 に戻していた）。HTTP/1.1 のクライアントから HTTP/2 の上流への要求で、上流が応答の前に切れた・リセットしたものを、`consecutive_gateway_failure` にも数える（v0.11.0 までは 5xx としてだけ数えた。ほかの経路と Envoy は両方に数える）（[B-646](../bugs/B-646-mesh-wasm-connection-properties-not-envoy.md)） | `mesh.md` の WasmPlugin の箇条・`wasm.md` の Property Values（英日） |
| **セキュリティの修正**: サービスメッシュのデータプレーン（Istio・Linkerd）が自分で作る応答（ルートが無い 404・RBAC の 403・JWT の 401・使える上流が無い 503・つなげない 503・時間切れの 504・直接の応答・フォルトの注入・Proxy-Wasm のローカル応答等）が、`HEAD` の要求に本文を付けなくなった（`GET` と同じヘッダで本文なし。HTTP/2 は HEADERS でストリームを閉じる）。204 の応答（フォルトの注入・直接の応答を 204 にしたもの）は `content-length` も本文も付けない。v0.8.0〜v0.11.0 は本文を付け、HTTP/1.1 のキープアライブの接続では本文が次の要求の応答の前に残って応答の列がずれた（RBAC で断られるパスへの `HEAD` 等、誰でも送れる要求で起きる。前段が接続を使い回すと応答の取り違えの種になる）。HTTP/2 は 204 に `content-length` と DATA を送った（HEAD の DATA は v0.10.1 から HTTP/2 の接続の層が捨てていた。B-266）。gRPC の形の応答は当たらない（`git show v0.11.0:src/mesh/http1.rs` の `write_local` の末尾が本文をいつも書く。[B-701](../bugs/B-701-mesh-local-reply-body-on-head-and-204.md)） | ガイドに経緯の文は無い（`mesh.md` の WasmPlugin の箇条〈英日〉に今の動きを書いた） |
| **セキュリティの修正**: サービスメッシュのデータプレーン（Istio・Linkerd）が HTTP/1.1 のクライアントの要求を HTTP/2 の上流へ送る経路（Istio の `http2_protocol_options`・`h2UpgradePolicy`・`appProtocol` が `http2`・`grpc` のポート、Linkerd のプロキシの間の HTTP/2 への格上げ）で、`HEAD` への応答・204・304 をヘッダで終えるようになった（`HEAD`・304 は上流の `content-length` を渡す）。v0.8.0〜v0.11.0 はどの応答にも `transfer-encoding: chunked` と終端の `0\r\n\r\n` を付け（上流が付けた DATA もチャンクで書き）、HTTP/1.1 のキープアライブの接続では次の要求の応答の前に余分なバイトが残って応答の列がずれた（誰でも送れる `HEAD`・条件付きの GET の 304 で起きる。前段が接続を使い回すと別の要求が失敗し、本文を付ける上流なら応答の取り違えの種になる）。HTTP/2 のクライアントの経路も 204・304 に上流が付けた DATA を中継しない。Wasm のフィルタが `:method` を書き換えたルートでも、本文の有無はクライアントが送ったメソッドで決める。本文を持たない応答はヘッダを書いたところで終え、上流のストリームの残りを待たない（`HEAD` を `GET` に替えるフィルタの前の流し続ける上流でも、キープアライブの接続の次の要求に答える）（`git show v0.11.0:src/mesh/http1.rs` の `forward_to_h2`〈1498 行目の chunked・1548 行目の終端〉。[B-723](../bugs/B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md)・[B-722](../bugs/B-722-mesh-relay-body-decided-by-rewritten-method.md)） | ガイドに経緯の文は無い（`mesh.md` の WasmPlugin の箇条〈英日〉に今の動きを書いた） |
| **動きの変更**: ローカル応答は 1xx にならない: Proxy-Wasm の `send_local_response` の 200〜599 の外のステータス（1xx も）は 500 で送る（v0.10.1〜v0.11.0 は 100〜199 をそのまま送り、HTTP/1.1 のクライアントは最後の応答を待ち続けた）。メッシュは 200〜599 の外の xDS の `direct_response`・フォルトの注入の abort を Envoy と同じく拒否し（前のルートの設定のまま）、Linkerd の FailureInjector の 200 未満は 500 にする。`send_local_response` のヘッダのうち名前がフィールドの名前でないもの（空白・`:` を含む・`:status` 等の疑似ヘッダ）は捨てる（v0.10.1〜v0.11.0 は CR・LF・NUL だけを捨てた。[B-725](../bugs/B-725-local-reply-1xx-final-status.md)・[B-724](../bugs/B-724-wasm-local-response-header-names-not-checked.md)） | `wasm.md`・`mesh.md`（英日）に今の動きを書いた |
| **動きの変更**: Proxy-Wasm の `send_local_response` のヘッダのうち、枠付けと接続のヘッダ（`content-length`・`transfer-encoding`・`keep-alive`・`proxy-connection`・`upgrade`・`te`・`trailer`・`connection`）は送らず、長さは veil が送る本文から決める（`content-length` に本当の長さを入れていたフィルタから見て、送られるものは変わらない）。`connection` の値に token の `close` があれば、HTTP/1.1 では `Connection: close` を送って応答の後に接続を閉じる（メッシュも。HTTP/2・HTTP/3 では見ない）。v0.11.0 までは、HTTP/1.1 ではモジュールの `content-length` があると veil の値を付けず（本文と違う値でもそのまま。キープアライブの接続では次の応答の区切りがずれた）、`transfer-encoding`・`connection` もそのまま書いた。HTTP/2・HTTP/3 では接続ごとのヘッダを載せた malformed な応答になった（`git show v0.11.0:src/proxy/h1.rs` の `wasm_local_response_h1`。[B-736](../bugs/B-736-wasm-local-reply-framing-headers.md)） | `wasm.md`・`mesh.md`（英日）に今の動きを書いた |
| **動きの変更**: 本文を付けた 204・304 のローカル応答（Proxy-Wasm の `send_local_response`・`Respond` のルート）は、HTTP/2・HTTP/3 でも本文と `content-length` を送らない（HTTP/2 は HEADERS でストリームを閉じる）。v0.11.0 までは HTTP/2・HTTP/3 で DATA を送った（HTTP/1.1 は送らなかった。`git show v0.11.0:src/proxy/h2.rs` の `h2_emit_full`。[B-737](../bugs/B-737-h2-h3-local-reply-204-304-body.md)） | `wasm.md`・`routing.md`（英日）に今の動きを書いた |
| **動きの変更**: `type = "Respond"` の `status` と `[route.traffic.fault]` の `abort_status` は 200〜599 だけを受ける。**1xx（と 600 以上）の設定は読み込めなくなった**（起動・リロード・`veil -t` がキーの名前を示すエラーで拒否する。リロードは前の設定のまま）。v0.11.0 までは 100〜599 を受け、1xx を最後の応答として送った（HTTP/1.1 のクライアントは次の応答を待ち続けた。`git show v0.11.0:src/config/log_config.rs` の 290 行目・`src/route_traffic.rs` の 644 行目。[B-738](../bugs/B-738-config-local-status-1xx.md)） | `routing.md`（英日）・`examples/config.toml` に今の動きを書いた |
| **動きの変更**: Proxy-Wasm の `send_local_response` のヘッダの値は、前後の空白とタブを除いて送り、タブ以外の制御文字（0x01〜0x08・0x0a〜0x1f・0x7f）のある値のヘッダは捨てる（メッシュも）。v0.11.0 までは CR・LF・NUL だけを捨て、前後に空白のある値・ESC 等は HTTP/2・HTTP/3 の malformed な応答になった（HTTP/1.1 はそのまま書いた。[B-745](../bugs/B-745-wasm-local-reply-header-values.md)） | `wasm.md`・`mesh.md`（英日）に今の動きを書いた |
| Linux の静的配信で、`..` を含むシンボリックリンク（`sub/a.txt -> ../a.txt` など）を通るファイルが、同じ機械のどこかでファイルの名前の付け替えやマウントが同時に起きたとき、まれに 404（ディレクトリの索引なら 403）になることが無くなった。v0.11.0 までは、カーネルが一時的に確かめ切れなかっただけの失敗を「開けない」として返した。中身の誤りやルートの外のファイルを返すことは無かった。そのような競合が続いたとき、veil はルートの中にとどまる `..` のリンクも `newfstatat`・`readlinkat` で解決する。veil の許可リスト・同梱のコンテナ用プロファイル・systemd の `@system-service` は前から両方を許しているが、独自の seccomp のプロファイルにこの 2 つが無いと、そのまれな場合に 404（`filter`）またはプロセスの停止（`strict`）になる（[B-753](../bugs/B-753-static-openat2-eagain-not-retried.md)） | 直した: `docs/guide/security.md`・`docs/guide/ja/security.md`（`newfstatat`・`readlinkat` を使うリンクの条件） |
| **破壊的な変更**: `[route.cache] cacheable_statuses` に 206（部分の応答）を書くと設定の誤りになる（`veil -t`・起動・リロードが拒む。文は `route[N]: [route.cache] cacheable_statuses contains 206; partial responses cannot be cached …`）。v0.11.0 までは受け付け、Range の要求への 206 の本文（要求した範囲だけ）を全体のエントリとして保存し、Range の無い要求にも返した。206 を書いていた設定は読み込めない（起動しない。リロードは前の設定のまま）ので、206 を外す（[B-715](../bugs/B-715-cacheable-statuses-accepts-206.md)） | `examples/config.toml` の `cacheable_statuses`、`compression-cache.md`（英日）のキーの表 |
| プロキシのキャッシュの `max_memory_size` を、複数のワーカーが同時に保存しても超えないようにした。その代わり、保存済みの応答の置き換えには新しい応答の全部が入る空きが要る（空きが無ければ新しい応答は保存せず、古い応答が期限まで残る。`reason="full"` に数える）（[F-355](F-355-proxy-cache-disk-tier.md)・[B-570](../bugs/B-570-proxy-cache-memory-limit-only-enforced-by-sweep.md)） | `compression-cache.md`（英日）の上限の段落、`examples/config.toml` の `max_memory_size` のコメント |
| ライブラリの `veil::cache` から、使われていなかった前のディスクキャッシュ（`DiskCache`、`CacheManager::evict_disk`、`CacheKey::to_path_components`、`CacheEntry::disk_path`、`CacheStorage::Disk`）を消した（`veil::cache` は文書に出していない〈`doc(hidden)`〉内部の公開。データプレーンは v0.11.0 でもこれを使っていなかった） | （文書に無い） |
| メッシュの外れ値検出が、外した後の戻し方で参照のプロキシと同じになった。Linkerd の failure accrual は罰の後に探りの 1 要求だけを通し、探りが失敗すると罰を倍にする（max-penalty まで、jitter-ratio のゆらぎ）。Istio の `outlierDetection` は外すたびに外す時間を延ばす（`baseEjectionTime` × 続けて外した回数、Envoy の `max_ejection_time`〈既定 300 秒〉まで、外していない間 `interval` ごとに縮む）。v0.8.0〜v0.11.0 は一定の時間の後に全部の要求の候補へ戻し、壊れたままのエンドポイントへ罰ごとに回数分の要求を送った。`max_ejection_time` が `base_ejection_time` より短いクラスタは Envoy と同じく拒否する（[B-728](../bugs/B-728-mesh-outlier-readmission-differs-from-linkerd-and-envoy.md)） | `mesh.md` の Istio・Linkerd の節と Differences and limitations（英日） |
| **Istio の `outlierDetection` の `maxEjectionPercent` が Envoy と同じに効くようになった**: 外れているものに 1 足した割合が上限を超えるなら外さない（0 は外さない）。Istio の既定（10 %）でエンドポイントが 10 未満のサービスでは、Envoy と同じく 1 つも外さない（v0.8.0〜v0.11.0 はいつも 1 つは外した）。外したいときは `maxEjectionPercent` を上げる（[B-733](../bugs/B-733-mesh-max-ejection-percent-differs-from-envoy.md)） | `mesh.md` の Istio の節（英日） |
| **メッシュで、要求の本文を途中で切ったクライアントを上流の失敗に数えなくなった**: v0.8.0〜v0.11.0 は、本文を途中で切る要求を続けて送るだけで、健全なエンドポイントを外れ値検出（Istio の `outlierDetection`・Linkerd の failure accrual）で外させ得た。応答のステータスも変わる: HTTP/1.1 のクライアントが本文の途中で送信側を閉じると 400、本文が 300 秒止まると 408、上流が HTTP/1.1 ならルートの期限が本文を待つ間に過ぎたときも 408（どれも 503 だった。上流が HTTP/2 のときは、本文を送っている間はルートの期限を見ない）。HTTP/2 のクライアントから HTTP/2 の上流への中継は、本文の途中で期限が過ぎると今までどおり 504 で、上流の失敗には数えなくなった。HTTP/2 の上流への中継は、不正な chunked に 400 を書いてから閉じる（何も書かずに閉じていた）。HTTP/2 のクライアントから HTTP/1.1 の上流への中継で、`content-length` のある本文の途中に上流が切ると 503（400 だった）で、上流の失敗に数える。途中でリセットされた HTTP/2 の要求は、完全な要求として上流へ送らず、上流の側もリセットする（[B-755](../bugs/B-755-mesh-client-body-abort-counted-as-upstream-failure.md)） | なし（ガイドの記述は変わらない） |
| TLS の上流が、長さも chunked も無い応答の後に close_notify を送って TCP の接続を開けたままにしたとき、kTLS を使わない構成（既定）でも応答がすぐに完了するようになった。v0.11.0 までは TCP が閉じるまで待ち、読み取りの期限（30 秒）を過ぎると切れた応答として扱った。上流が GOAWAY 無しで close_notify を送ったアイドルの HTTP/2 の接続も、すぐに使うのをやめる。**動きの変更**: クライアントが close_notify を送ったら、TCP が開いたままでも接続の終わりとして扱う（kTLS を使う構成・TCP の FIN と同じ。HTTP/2 では送っている途中の応答も、HTTP/1.1 の WebSocket のトンネルでは反対側も、L4 の `tls = "terminate"` では両方向を打ち切る。HTTP/2・HTTP/3 のクライアントの WebSocket のトンネルも、TLS の上流の close_notify で両方向が終わる。L4 で要求の後に close_notify だけを送って受け取りを続けるクライアントは、最初の 1 回の読み取り分〈最大 64 KiB〉より後の応答を受け取れない。[B-691](../bugs/B-691-userspace-tls-read-does-not-report-eof-at-close-notify.md)） | `tls.md` の「Control records and the end of a connection」（英日。HTTP/2 と WebSocket の動きを含む）。L4 の動きはガイドに書いていない（`l4-proxy.md` は `tls = "terminate"` を「将来の実装。今はパススルー」と書いていて、コードと合っていない。下の別の問題 6） |
| HTTP/2 の上流（`use_h2c`、TLS の HTTP/2）が応答を送ってすぐ接続を閉じても、応答が途中で切れたまま正常な応答として届くことがなくなった。veil が受け取り終えた応答は、接続が終わった後も渡し切る。途中で切れた応答は、HTTP/1.1 では最後のチャンクを送らずに接続を閉じ、HTTP/2・HTTP/3 ではストリームをリセットし（見出しの前なら 502）、キャッシュに入れない。**v0.11.0 までは、`content-length` の無い応答が短い本文の 200 として完了し、`[route.cache]` のあるルートではそのまま保存されて返ることがあった**。veil のキャッシュはメモリだけなので、更新の再起動で消える。前段に CDN などのキャッシュがある場合は、HTTP/2 の上流の応答を消すことを勧める（[B-771](../bugs/B-771-h2-upstream-end-drops-queued-response-when-channel-full.md)） | `routing.md` の H2C Backend Connection Multiplexing（英日。接続が終わった後に残りを渡すことと、5 分の期限） |

参考（ガイドは経緯として書いていないので F-340 で消える文は無いが、v0.11.0 の後に入った既定の動きの変更。リリースノートの作業では
`git log v0.11.0..HEAD` から全部を拾う。ここは確かめの途中で見つけた分。どれも v0.11.0 には無いキー・動き）: 接続の集約
（`[performance] concentrate_connections`、既定 true。F-303）、QUIC のパケット番号を飛ばす頻度（`[http3] skip_packet_numbers`、既定
`"on_growth"`。F-306）、Proxy-Wasm の計量（`[wasm] metering`、既定 `"clock"`、Pulley は `"fuel"`。F-319）、API ライブラリの応答の圧縮の順
（gzip → br。F-296）、Proxy-Wasm のローカル応答の要求で `proxy_on_log`・`proxy_on_delete` が応答を書き終える前に走り、veil が応答を返して
終える経路（HTTP/1.1 の本文のエラー等）でも `proxy_on_log` が呼ばれる（F-329・B-504）、クライアントの TLS の接続を閉じる前に `close_notify`
を送る（本文が途中で切れた HTTP/1.1 の応答は送らずに閉じる。B-401・F-284）。Gemini の ans-02 が挙げ、Claude Code が
`git log v0.11.0..HEAD --grep` で、どれも v0.11.0 の後のコミットだと確かめた（F-284 の名前が v0.11.0 の前に出るのは起票のコミットだけ）。
2026-12-14 に足した既定の動きの変更: HTTP/3 の応答の優先度（RFC 9218 の要求の `priority` ヘッダ・PRIORITY_UPDATE）に従うようになった。
接続の送信の枠（クライアントの MAX_DATA・輻輳窓）を取り合う応答は、優先度を送るクライアントでは urgency の小さい順に送る。送らない
クライアントでも、veil が返す決まった応答（413・502・504）と枠を待つ応答の見出しは、同じ接続の応答の本文より先に送る。v0.11.0 までは
ストリームの表を回す順（ストリーム ID のハッシュの順）で、先に回った応答が空いた枠を使い切った。設定のキーは無い（ガイドは
`protocols.md` の Response Priority〈英日〉。[F-360](F-360-h3-response-priority-rfc9218.md)）。

## 子チケット（この順に進める）

| 順 | チケット | 内容 | 元の指摘 |
|---|---|---|---|
| 1 | [B-505](../bugs/B-505-user-docs-factual-errors.md) | 事実の誤り・リンク切れ・古い記述・日英の食い違い（文の削り方の方針に関わらず直す） | D-01〜D-15・C-17・検証で見つけた分 |
| 2 | [F-343](F-343-user-docs-lint.md) | 利用者向けの文書の検査（チケット番号・リンク・アンカー・日英の構成）。報告だけのモードで作って CI に入れ、今の数を出す | C-18 |
| 3 | [F-341](F-341-user-docs-structure.md) | 構成の見直し: サーバ全体の `[security]` を routing から security へ、重複の一本化、開発者向けの手順の移動、目次 | C-04・C-05・C-09・C-10・C-12〜C-14 |
| 4 | [F-340](F-340-user-docs-remove-tickets-history-internals.md) | チケット番号・経緯・内部実装の記述を除く（ファイルの対ごとに内容のコミット） | C-01〜C-03・C-06〜C-09・C-11・C-15 |
| 4 | [F-342](F-342-japanese-guide-style.md) | 日本語の文体を揃える（同じ対の F-340 のコミットの直後に、文末だけのコミット） | C-16 |
| 5 | F-343 | CI の検査を厳しいモードへ切り替える | C-18 |
| 6 | — | 全体の確かめ（下の「受け入れ条件」）と Gemini の差分のレビュー | — |

- B-505 は構成の方針（F-341 の決めること）に関わらず、事実の誤りを先に直す。そのため、B-505 で直した段落を F-341 が移し、F-340 が
  縮めることがある（`README.md:166-186`・`README.ja.md:167-187` の目次〈B-505 で 7 本を足し、F-341 で 5 群に組み直す〉・`routing.md` の Global Security・
  `performance.md` の計測のハーネス・`features.md`・`platforms.md` の表のセル）。
  後のチケットは、B-505 で直した事実を持ち越す（直した事実を元に戻さない）。F-340・F-342 の「同じ段落をもう一度開かない」は、
  F-340・F-342 の回の中の決まり。
- F-340 は「決めること」1（文体）が決まってから始める（F-340 で書き直す日本語の文を、決めた文体で書くため）。

## 決めること（利用者に確かめる）

**2026-11-27 に利用者が決めた**: 1 は敬体に揃える。2 は分けない。3 は消す。4 は英語を先・日本語を後に併記する。5 は推奨のとおり
番号と事実の誤りを直し、加えて C の README 2 本を英語にし、日本語の README（`README.ja.md`）も用意する（別のチケットにせず今回の範囲に入れる）。
以下は決める前の選択肢の記録。


1. 日本語の文体（F-342）: 敬体（です・ます）に揃えるか、常体に揃えるか、揃えないか。
2. `library.md` の分割（F-341）: 分けるか、今回は分けずに目次だけ足すか。
3. `contrib/config/config.toml` の扱い（B-505・F-340）: 消すか、`examples/config.toml` と揃えて残すか、指摘の 2 か所だけ直すか。
4. `SECURITY.md` の言語（F-341）: 英日の併記にするか、今の日本語だけのままか。
5. 他の利用者向けの文書を範囲に入れるか。多くは日本語だけで書かれ、チケット番号か経緯の言い回しを含む（2026-11-27）:

   | 文書 | 番号 | 読む人 |
   |---|---|---|
   | `crates/veil-capi/README.md`・`crates/veil-capi-helpers/README.md` | 15・1 | C の利用者（ライブラリの zip に入る） |
   | `docker/README.md` | 18 | コンテナのイメージの利用者 |
   | `deploy/kubernetes/README.md` | 9 | Kubernetes のサイドカーの例の利用者 |
   | `examples/container/README.md`・`examples/wasm-filters/README.md`・`examples/wasm-filters/baseline-filter/README.md` | 2・2・1 | 例の利用者 |
   | `deploy/helm/veil/values.yaml` | 1 | Helm の利用者（コメント） |
   | 例の設定・マニフェスト（`deploy/kubernetes/base/config.toml`・`deployment.yaml`・`vds.yaml`、`examples/container/config.toml`・`compose.secrets.yaml`、`examples/grafana/veil.toml`・`docker-compose.yml`） | 6・3・1・1・2・1・1 | 写して使う利用者（コメント。`tls.md:363`・`vds.md:353`・`observability.md:109` が指す。`deploy/kubernetes/base/config.toml:55` に「長輪詢」も残る） |
   | インストールされるサービスの台本と見本（`contrib/systemd/veil.service`、`packaging/bsd/{freebsd,netbsd,openbsd}/veil.rc`、`packaging/bsd/freebsd/jail.conf.sample`） | 1・1・2・2・1 | パッケージの利用者（コメント） |
   | `packaging/bsd/ports/README.md` | 1（見出しの `(F-253)`。`:8` の例も `v0.9.0`） | BSD の port を自分で作る人（リポジトリの文書。GitHub Release の `veil-<版>-bsd-ports.tar.gz` には入らない〈`release.yml:553-554` は `freebsd`・`openbsd`・`netbsd` だけを固める〉。Gemini の ans-02 は「tarball の案内」と書いたが誤り） |
   | `deploy/helm/veil/templates/_helpers.tpl` | 1 | Helm の利用者（テンプレートのコメント） |
   | `crates/veil-python/docs/*.md`（Read the Docs に出る Python の利用者の文書） | 0（経緯は `async.md:45` の「before 0.10」が 1 行） | Python の利用者（英語。番号は無いので経緯の 1 行だけ） |

   推奨: 上の表の全部で、チケット番号と事実の誤りだけを直す（F-340 の決まり 1〜4 を当てる。構成・言語は変えない）。ライブラリの zip に入る C の
   README 2 本（`assemble-lib-zip.sh:33-34`）は AGENTS.md・F-241 の「利用者が読む API の文書は英語」に合わないので、英語にするチケットを別に起こす
   （v0.12.0 の後でよい）。`examples/wasm-filters` のフィルタのソース・`Cargo.toml` のコメント（24）はコードのコメントとして範囲の外。
   開発者向けの `crates/veil-tokio/README.md`（2）・`tools/api-bench/README.md`（5）と、既定のページの HTML のコメント
   （`packaging/defaults/www/index.html` の 2。表示されない）は範囲の外のまま。ライブラリの zip の `rust/README.md` は台本の中の
   heredoc で作る（`packaging/scripts/assemble-lib-zip.sh:126-139`、`:133` に `F-172`）ので、推奨どおりなら同じ回に番号を消す。

## 受け入れ条件

- B-505 の誤りがすべて直っている（英日とも）。
- F-343 の検査が通る: 利用者向けの文書にチケット番号が無い・相対リンクの先がある・アンカーがある・日英のファイルが対になっている。
  報告だけの検査（英日の見出しと既定値の表・経緯の言い回し・日本語の文末）の出力を見て、残すものに理由がある。
- `python3 tools/lint/check-guide-configs.py <veil> <全体の設定の例を持つ文書>`（今は移行ガイドの英日。`docker run` で debian を動かすので、
  CI か Docker を使える機械で回す）と `cargo test --lib --features full shipped_config_toml_parses_and_validates`（`examples/config.toml`）が通る。
  断片の例しか無い文書は決まり 8 の通り、キーと置き場所を `examples/config.toml`・`src/config/` と突き合わせる（F-343 の検査 6 の報告）。
  `packaging/defaults/` を触ったときだけ `tools/release/render-defaults.sh --check <veil>` も通す。
- `tools/release/check-docs.sh --python` が通る（文書の変更で壊していない）。
- 外から指されているアンカー（上の表）が残っている。
- Gemini が差分を読み、must-fix が残っていない。

## 検証（2026-11-27）

3 通りで確かめた: Claude Code の手元の確かめ、Claude Code のワークフローの 4 本の独立の検証（A: D-01〜D-15、B: C-01〜C-03・C-06〜C-08、
C: C-04・C-05・C-09〜C-15、D: C-16〜C-18 とリンク）、Gemini の独立の検証（`docs/artifacts/v0120-docs/gemini/ans-01-crosscheck-claims.md`）。
判定は「事象（指摘の中身）」と「案（示された直し方の文）」を分けた。行番号のずれ（指摘は古い版の行を引いている）は数えていない。
食い違ったのは判定の付け方だけで（Gemini は事象が正しくても漏れがあれば「一部誤り」にした）、事実の食い違いは無かった。

| 項目 | 事象 | 案 | 主な違い・漏れ（確かめた事実） | 載せた先 |
|---|---|---|---|---|
| D-01・D-02 | 正しい | 正しい | 目次が 21 本で 7 本欠ける。ラベルのずれも | B-505 の 1 |
| D-03・D-04 | 正しい | 一部誤り | 「過去の計測は docs/perf」「gRPC・WebSocket・L4 を含む」は誤り | B-505 の 2・当てないもの |
| D-05 | 誤り | 誤り | F-257（1f8468dd）で消えている。案はディスク層を機能として載せ直す | B-505 の当てないもの |
| D-06 | 正しい | 正しい（漏れ） | 同じ節の「既定のビルドは kTLS 非対応」（`tls.md:107-110,120-122`）と `:27-36` も古い | B-505 の 3・4 |
| D-07 | 正しい | 一部誤り | パニックを捕るのは `spawn_with_panic_catch` 系の接続のタスクだけ（素の `runtime::spawn` は捕らない） | B-505 の 3 |
| D-08 | 正しい | 一部誤り（行ごと消す） | 案は独自のランタイムの説明に置き換えるが、参考文献の一覧に自分の実装を載せる意味が無いので行ごと消す。同じ文書の ctrlc も古い（Windows だけ） | B-505 の 3 |
| D-09 | 正しい | 誤り | 行ごと消す | B-505 の 3・当てないもの |
| D-10〜D-12 | 正しい | 正しい | D-12 は contrib を残すときだけ | B-505 の 3・F-341 の 7 |
| D-13 | 一部誤り | 一部誤り | 版は 36.0.21、`:40` は直っている。`:113`・`:170`・パッケージの名前・差分の数（3）が古い | B-505 の 3・当てないもの |
| D-14 | 正しい | 正しい（漏れ） | 冒頭の表の数、`--bin veil`（0 件を走らせる。`--lib`）、ツリーの `main.rs` | B-505 の 3 |
| D-15 | 正しい | 正しい | 開発の環境の文と番号を消し、`paxctl +m` は残す | B-505 の 3 |
| C-01 | 正しい（数は古い） | 一部誤り | 番号は 458 + SECURITY.md 8、リンクは英 7・日 5。`proxy_cache`・`auth_request`・`proxy_next_upstream` の案が誤り | F-340 |
| C-02 | 正しい | 一部誤り | kTLS（FreeBSD のソフトウェアは逆）・0-RTT（要求はハンドシェイクの後）・GSO（Linux だけ）・pacing・アロケータの案 | F-340・B-505 |
| C-03 | 正しい | 一部誤り | kTLS の条件（ハードウェアのオフロードが無いとき）、`paxctl` は自分で作ったバイナリに要る | F-340 |
| C-06 | 正しい | 一部誤り | mimalloc の対象のビルド、CBPF はカーネルの classic BPF、3 タプルの誤り、集約が有効な間は効かない | F-340・B-505 |
| C-07 | 正しい | 一部誤り | `cc_algorithm` の選び方・圧縮のキャッシュの無効化・Windows の `recv_drain_max` を落とす。`cpu_affinity` の変更は未リリース | F-340・この親の「リリースノートへ渡すもの」 |
| C-08 | 正しい | 一部誤り | 鍵のゼロ化は HTTP/3 だけ、capsicum は HTTP/1.1・2 だけ、`.pulley.cwasm`、`tickets` が既定の理由 | F-340・B-505 |
| C-04 | 正しい | 一部誤り | 案も「既定のビルドは cmake が要らない」を残す（cmake・libclang は常に、nasm は Windows x86_64 だけ）。同じ節の `full` の列挙が 7 つ欠ける、移す先の `packaging/README.md:510` も FreeBSD を誤る。アイコンの表・`VEIL_REQUIRE_WIN_RESOURCES` は残す | F-341 の 3・B-505・F-340 |
| C-05 | 正しい | 一部誤り | 監査の手順の移す先が無いと手順が消える（移す先を決めた）。`openat2` の案の文が不正確、`:82-83` の版の履歴が漏れ、GHSA の番号と `forwarded_headers = "passthrough"` は残す | F-341 の 3・F-340 |
| C-09 | 正しい | 一部誤り | `kubernetes.md:4` の `appProtocol` の注意は残す。`tools/k8s`・`tools/grafana` に README は無く、他に書かれていない台本がある。`tools/vds` は利用者の参照用のコントロールプレーン（消さない）。不正な `websocket_poll_mode` は今もエラー | F-340・F-341 の 3・B-505 |
| C-10 | 正しい | 一部誤り | `SECURITY.md:30-51` と `tools/container_security/README.md:327,372` が指し合う（両方を消すと対応の流れが無くなる）。例外の基準が AGENTS.md の今の方針と合わず、`veil:glibc` も古い | F-341 の 3・6 |
| C-11 | 正しい（行数は古い） | 一部誤り | 1,560・1,461 行。GraphQL・gRPC の案の文は前の段落の繰り返しで、gRPC は codec の引数と prost の依存を落とす。`docs/artifacts` で消すのは 2 か所（2 か所は出力先の説明） | F-340 |
| C-12 | 正しい（行数は古い） | 一部誤り | 移すと初めて `security.md` に載るキーが 19 個（4 個とサンドボックスの 15 個） | F-341 の 1 |
| C-13 | 正しい（数は古い） | 一部誤り | seccomp・Landlock は 21・22 本。AWS_LC を全部消すと `library.md:103-107` も消える。`VEIL_H3_BUFRING` は消さずに移す | F-341 の 2 |
| C-14 | 正しい | 一部誤り | 分けるとライブラリの zip・`bump-version.sh`・外から指すアンカー（crates.io は相対リンクを HEAD で解決するので公開済みの版も）・約 30 本のリンクが壊れる | F-341 の 4・5 |
| C-15 | 正しい（数は古い） | 一部誤り | 136・31。理由の説明（`cc_algorithm` 等）は残す | F-340 |
| C-16 | 正しい（数は少なく数えている） | 一部誤り | 本文の敬体 1,597・常体 591（敬体が約 73%）。常体の多いファイルの漏れ（testing・kubernetes）、例の行のずれ、引用の文が無い。「短い箇条書きは常体」の決まりは同じ一覧の中で割れる | F-342 |
| C-17 | 正しい | 一部誤り | README の `version = "0.11"` は `bump-version.sh` が書き換える（食い違いではない）。`contrib:463`・`wasm.md:281` の漏れ。routing.md の Landlock の v4 も「veil がネットワークを制限する」と読める（veil は使わない） | B-505 の 4 |
| C-18 | 正しい | 一部誤り | 「0 件」は成り立たない（誤検出・残す廃止の注記）。リンクの検査の台本は無い。`check-guide-configs.py` は断片の例に当てられず、知らないキーは黙って無視され `veil -t` も通る。リンクの先は git の追跡下かを見る（`docs/artifacts` は手元にある）。外からの絶対 URL 65 個も見る | F-343 |

指摘に無く、検証で見つけたもの（B-505 の「見つけた分」）: `[wasm.defaults]` の表に `[wasm]` のキーが混ざる、migration-nginx の
`[open_file_cache]`（無い節で黙って無視される）・`ssl_ciphers`、cmake・nasm、0-RTT、3 タプル、日本語版の既定値の表の 2 行の欠け、
`examples/config.toml` の Pulley の注記、`/__admin/stats` が返すもの、`building.md` の `full` の列挙と依存の表（libclang）、メトリクスの切り替えを内部の Rust API で示す、日本語版の欠け（l4-proxy の gRPC の例・load-balancing の例の親の表）、中国語の「長輪詢」、`packaging/README.md` の古い版・名前・経路・FreeBSD の値ほか。

### チケットのクロスレビュー（2026-11-27）

起票したチケット 6 本と backlog の行を、さらに 2 通りで読み直した（記録は `docs/artifacts/v0120-docs/verify/ticket-review/` と
`docs/artifacts/v0120-docs/gemini/ans-02-ticket-review.md`）。

- Claude Code のワークフローの 3 本の独立のレビュー（事実・決まりの安全性・網羅性）: 71 件。全部を手元でコードと突き合わせてから当てた。
  主なもの: 手動インストールで `contrib/config/config.toml` を消すと root のままサンドボックス無しで動く（F-341 の 7 に `[security]` の注意）、
  アロケータの一本化でライブラリだけの事実（`library.md:1108-1130`・`library-production.md:224-250`）が消える（F-341 の 2）、
  `render-defaults.sh` は `examples/config.toml` を読まない（F-340 の進め方 4）、D-07 のパニックの範囲、経緯の言い回しの正規表現が狭い（F-343 の検査 8）、
  日本語の文末の種類ごとの扱い（F-342 の改修案 2）、英日の構成の検査（F-343 の検査 10）。
- Gemini（ans-02）: must-fix 4・should-fix 9・nit 6。当てたもの: `examples/config.toml` の `gso_gro_enabled` が `[http3.compression]` の後ろに
  あって黙って無視される（B-505）、パニックの範囲（B-505）、wasmtime の README の `:79`・`:154`（B-505）、Linux 以外は C++ が要る（B-505）、
  `bump-version.sh` が何も言わずに飛ばす（決まり 7）、メモリの表の扱い（F-340）、`packaging/README.md` へ移すときに落ちる事実（F-341 の 3）、
  断片の `[security]`（F-341 の 1）、見出しの slug の細則・検査 6 の誤検出・公開の文書の検査（F-343）、リリースノートの参考の一覧、C の README の
  英語化を別のチケットにする（決めること 5）。Gemini が読んだのは途中の版（06:14 UTC）で、`check-guide-configs.py` の受け入れ条件・
  `threading.local`・C-05 の `faccessat2`・`deploy/kubernetes/base/config.toml` は、その後の版で直っていた。当てなかった誤り: aws-lc-sys の版
  （`Cargo.lock` は 0.45.0。Gemini は 0.46.0 と書いた）、`packaging/bsd/ports/README.md` が tarball に入るという読み（入らない）。
- Gemini（ans-03。ans-02 を入れた後の 07:41 UTC の版の最終確認）: **must-fix 0**。当てなかった 2 点も Claude Code の判定どおりと確かめた。
  足したもの（コードで確かめた）: `examples/config.toml` で子の表の見出しの後ろに親のキーがある所があと 2 つ（上流の `health_check` の後ろの
  TLS のキー・`[wasm.modules.configuration]` の後ろのモジュールのキー。B-505）、`tls.md` の `tls_insecure` の優先の食い違い（B-505）、
  `library.md` の「## Testing」を `testing.md` へ移す行（F-341 の 3）、検査 6・10 の細則（F-343）。

## 結果（2026-11-29）

- feat/v0120-docs-cleanup の bef0fe85（起票）から完了の印のコミットまで。B-505 → F-343（報告だけ）→ F-341 → F-340・F-342（ファイルの対ごとに
  内容と文体を別のコミット）→ F-343（厳しいモード）→ レビューの指摘、の順に進めた。
- 確かめたこと（2026-11-29 の作業ツリー）: `check-user-docs.py` の厳しい検査（1〜5・7）が 0、報告だけの検査 8・10 が 0、検査 9 の文末の列
  （`prose_plain`・`table_pl`・`prose_other`・`untermP_pl`・`untermB_pl`・`para_pl`・`bullet_pl`）が全ファイルで 0。`test_check_user_docs.py`・
  `check-messages.py`・`check-docs.sh --python`・`render-defaults.sh --check`（全 12 経路と `packaging/container/config.toml`）が通る。
  `examples/config.toml` と移行ガイドの全体の設定の例は main と値が同じ（tomllib。`check-guide-configs.py` は Docker が要るので CI で回す）。
  文体のコミット（F-342 の 15 本）は見出しを 1 つも変えていない。
- レビュー: Gemini は 2026-11-28 にクォータが尽きた（全モデル共通で、戻るのは約 106 時間後）ので、それ以後の差分のクロスレビューは
  Claude Code のワークフローの独立のレビュー（読むだけ・コードで確かめる）で代えた。受け入れ条件の「Gemini が差分を読み」はこれで代えた。
  当てなかった指摘: features.md から HTTP/3 の pacing を消したのを戻す案（F-340 の C-02 の決めどおり。キーはあるが veil は送出時刻を
  守らないので機能の一覧には書かない。キーは `configuration.md`・`protocols.md` の表に残る）。
- 見直しの中で見つけた不具合: [B-506](../bugs/B-506-container-security-summary-misses-phases.md)（container_security の集計の漏れ）、
  [B-507](../bugs/B-507-privileged-port-bind-after-privilege-drop.md)（降格の後に bind する。文書は今の挙動に合わせた）、
  [B-508](../bugs/B-508-landlock-cert-dir-note-unverified.md)（`tls.md` の Landlock の注記を E2E で確かめる）。
- 人の作業: GitHub の private vulnerability reporting を有効にする（`SECURITY.md` は有効を前提に書いている）。

## 関連

- [AGENTS.md](../../../AGENTS.md)（行動指針 3・コーディング規約・禁止事項）、[F-241](F-241-docsrs-english-only.md)（rustdoc・Python の文書は英語でチケット番号を入れない）
- 外部の指摘の写しと検証の記録: `docs/artifacts/v0120-docs/`（git の管理外）

# B-528: wasmtime 36.0.21 に 9 件の勧告（うち 2 件 critical）。36.0.24 へ上げる

**状態: 修正済み（2026-12-06、fix/v0120-startup-config。B-527 の確かめの cargo audit で見つけた）**

## 事象

- Bytecode Alliance が 2026-12-04 に wasmtime の勧告をまとめて公開し、同じ日に RustSec にも載った（この端末の advisory-db は
  `7720381b`、2026-12-05）。36 LTS の修正版は 36.0.24（ほかの系列は 48.0.11・50.0.4・51.0.1）。
- veil の wasmtime は、crates.io の `wasmtime`（Linux・macOS・Windows・FreeBSD/OpenBSD x86_64）と vendoring の
  `veil-proxy-wasmtime`（`third_party/wasmtime`、NetBSD・FreeBSD/OpenBSD aarch64、常に Pulley）のどちらも 36.0.21 だった。
  `cargo audit --deny warnings` は本体と `examples/api/*` の 9 つの `Cargo.lock` で `error: 9 vulnerabilities found!`、
  `vendored_ghsa_audit.py`（F-277）も 9 件を `MATCH` にする（上流のリポジトリの勧告で一致する。GitHub の全体の勧告の DB には
  2026-12-06 の時点でまだ載っていない）。このままでは nightly とリリースの `cargo_audit` が通らない。
- RustSec の記録は 9 件とも `package = "wasmtime"` だが、直したコードは下の表のとおり `cranelift-codegen`・`wasmtime-environ`・
  `wasmtime-internal-cranelift` にもある（どれも `wasmtime` の `=36.0.x` の固定で一緒に上がる）。
- 同じ日に公開された wasmtime の残りの 7 件（RUSTSEC-2026-0635・0636・0641・0643・0644・0645・0647）は 46 以降の系列だけが対象で
  （`unaffected` が `< 46.0.0` 等）36 には該当しない。`wasmtime-wasi-http` の 4 件（0629〜0632）は veil が使わないクレート。

重大度は cargo-audit の表示（GitHub の勧告と同じ）。「届くか」は veil の設定（`src/wasm/registry.rs` の `create_engine`）と、
各勧告の修正の差分から判断した。

| ID | 直したクレート（ファイル） | 重大度 | 内容 | veil で届くか |
|---|---|---|---|---|
| RUSTSEC-2026-0634（GHSA-grwg-pjfq-cww7） | `cranelift-codegen`（`machinst/abi.rs` で spill slot の数を検査して `ImplLimitExceeded`） | critical 9.8 | レジスタ割り当ての spill slot の番号は 32 ビットの中の 24 ビットで、2^24 個を超える関数では番号が折り返して別の値と取り違える（release ビルドでは `debug_assert` だけ）。線形メモリの基底や間接呼び出しの先が差し替わり得る。Pulley を含む全部の ISA | 悪意のあるモジュールを読み込ませたときだけ届く。veil がコンパイルするのは運用者が置いたモジュール（`[wasm]` の設定のファイル、メッシュでは pilot-agent が取得してローカルに置いた Istio の WasmPlugin）だけで、要求を送る側はモジュールを渡せない。wasmparser の検証は関数の本体の大きさを制限せず（`MAX_WASM_FUNCTION_SIZE` は `br_table` の上限にしか使われない）、veil もモジュールの大きさを制限しないので、モジュールを作れる者には全部のターゲット（ネイティブの Cranelift・Pulley）で届いた |
| RUSTSEC-2026-0637（GHSA-wpp4-fx5c-2pjv） | `cranelift-codegen`（`machinst/buffer.rs`、x64・aarch64・riscv64・s390x・Pulley の飛び先の符号化） | critical 9.8 | 関数・モジュールのコードが 2GiB に近いと、飛び先の距離が範囲内と判定されたまま 32 ビットで折り返し、4GiB 離れた所へ飛ぶ（任意のコードの実行） | 同上（悪意のある巨大なモジュールのときだけ。ネイティブの Cranelift・Pulley とも） |
| RUSTSEC-2026-0638（GHSA-pv4f-cfmc-gph7） | `wasmtime-internal-cranelift`（`builder.rs`: fuel のとき LICM を切る）・`cranelift-codegen`（`enable_licm` の設定）・`wasmtime`（`src/engine.rs`） | high 7.5 | fuel を数えるとき、LICM がループの外へ出した（実際には走らない枝の）計算は fuel を消費しないので、fuel に比べて実行時間が際限なく増える | fuel を使う構成で、悪意のあるモジュールのときだけ。`config.consume_fuel` は `[wasm] metering` が `fuel` に解決されるときだけ有効（Pulley＝OpenBSD・NetBSD・FreeBSD/OpenBSD aarch64・`interpreter = true` の既定、または明示の `metering = "fuel"`）。ネイティブの Cranelift の既定（`clock`）は fuel を使わないので届かない。エポックの実時間の上限は両方の方式で効く（`epoch_interruption(true)`）ので、崩れるのは fuel の CPU の上限と協調的な yield の間隔（その上限までワーカーを占有できる） |
| RUSTSEC-2026-0639（GHSA-2w65-gj86-pqc2） | `wasmtime`（`src/runtime/vm/instance.rs`、新しい `src/runtime/vm/spectre_guard.rs`・`spectre_guard/imp/*.rs`） | high 7.5 | `memory.copy`・`memory.fill`（修正は `memory.init` も）の境界の検査に Spectre（v1）の対策が無い。36 系はこれらを実行時の組み込み関数で行い、その検査が分岐だけ（設定によらない） | 悪意のあるモジュールのときだけ（全部のターゲット）。条件の「精度の高い時計」はある（`proxy_get_current_time_nanoseconds` が `SystemTime` のナノ秒を返す）、「同じプロセスの別の信頼の領域」もある（TLS の秘密鍵・ほかの要求のデータ・ほかのモジュール）。推測実行でホストのメモリを読む攻撃なので、実際に読めるかは CPU による |
| RUSTSEC-2026-0633（GHSA-m52w-cccm-qw7c） | `wasmtime`（`src/runtime/instance.rs`・`src/runtime/component/matching.rs`）・`wasmtime-environ`（`module.rs` の `component_internal`） | medium 6.1 | component の中の書き出していない core module を、埋め込み側がバックトレース・コアダンプ・デバッグの API から取り出してインスタンス化すると、ゲストがホストのメモリを読み書きできる | 届かない。veil は component を読み込まない（`Module::new`・`Module::deserialize_file` だけ。component のバイナリは `Module::new` が拒否する）。`FrameInfo::module`・`WasmCoreDump`・`coredump_on_trap` も使わない |
| RUSTSEC-2026-0646（GHSA-6gh3-x826-qmwh） | `wasmtime-environ`（`component/translate/inline.rs`・`component/types_builder/resources.rs`） | medium 6.0 | 自分の入れ子のインスタンスが書き出した component をインスタンス化して資源を渡すと、ホストが panic する | 届かない（component を使わない） |
| RUSTSEC-2026-0642（GHSA-6f38-8qp3-g7gf） | `wasmtime`（`src/runtime/func.rs`） | low 3.7 | ホスト関数が別のネイティブのスタック（別のスレッド・`stacker` 等）から Wasm に入り直すと古いスタックの上限を使い、スタックが溢れる（Cranelift はプロセスの異常終了、Winch はほかのスタックの読み書き） | 届かない。上限を据え置く誤りは同期のストア（`!async_support()`）だけにあり、veil のエンジンは全部 `async_support(true)`（36.0.21 でも入るたびに今のスタックから上限を計算し直していた）。Winch も使わない |
| RUSTSEC-2026-0640（GHSA-5465-gf7f-ghgp） | `wasmtime`（`src/runtime/gc/enabled/{anyref,eqref,rooting}.rs`） | low 3.3 | ホストの API で `ManuallyRooted` の GC 参照を struct・array へ下向きに変換すると、無効な root を返す（ゲストからは起こせない） | 届かない（veil は GC 参照のホストの API を使わない） |
| RUSTSEC-2026-0648（GHSA-fc7q-w4mv-833p） | `wasmtime`（`src/runtime/component/func/options.rs`） | low 2.3 | component model の型付きの API で、大きさ 0 の型のリストに hostcall fuel が掛からず、ゲストがホストのスレッドを止められる | 届かない（component のホスト関数が無い） |

確かさ: 「届かない」の 5 件は、veil のコードの検索（`wasmtime::component`・GC 参照・`FrameInfo`・`WasmCoreDump`・
`coredump_on_trap`・`hostcall_fuel`・`Strategy::Winch` がどれも無い。`wasmtime::Config::new` は全部 `async_support(true)`）と
修正の差分の条件から言える。critical の 2 件と 0638・0639 は「悪意のあるモジュールのときだけ」までは確かで、0639 が実際に
読めるかは試していない。

## 修正

- vendoring（`third_party/wasmtime`）: crates.io の `wasmtime-36.0.21.crate`・`wasmtime-36.0.24.crate` の sha256 が crates.io の
  API の `checksum`・索引（`index.crates.io/wa/sm/wasmtime`）の `cksum` と一致することを確かめ（36.0.21 は
  `c58d2cbb…f17f` で `Cargo.lock` の値とも一致、36.0.24 は `ec8638a9…7e34`）、取り込む範囲（`Cargo.toml`・`Cargo.toml.orig`・
  `LICENSE`・`README.md`・`build.rs`・`src/`）の上流の差（15 ファイル、+341 −59。新しいファイルは `spectre_guard` の 4 つ）を
  `patch -p1` で当てた。`src/` の 14 ファイルはずれ無く当たり、`Cargo.toml` の 2 つのハンク（文脈に veil が変えたパッケージ名の行と、
  消した `wasmtime-cache` の固定を含むもの）だけ拒否されたので、版 `36.0.24`・内部のクレートの `=36.0.24` の固定 14 個・
  `description` を手で直した。詳細は `third_party/wasmtime/README.veil.md`。
- 本体の `Cargo.toml`: `wasmtime`・`veil-proxy-wasmtime` の版の指定と、先頭のコメントの版を 36.0.24 にした。
- `Cargo.lock`（本体と `examples/api/*` の 8 つ。wasmtime を持つのはこの 9 つだけ）: それぞれのディレクトリで
  `cargo update -p wasmtime --precise 36.0.24`。変わったのは wasmtime・`veil-proxy-wasmtime`・`wasmtime-environ`・
  `wasmtime-internal-*`・`cranelift-*`（0.123.21 → 0.123.24）・`pulley-interpreter`・`pulley-macros`・`winch-codegen` の版と
  チェックサムだけ（本体 33 個、例は `wasmtime-internal-wmemcheck` を持たないので 32 個）。`regalloc2` は変わらない
  （0634 の修正は `cranelift-codegen` の側で数を検査する）。例の `Cargo.lock` では、cargo が wasmtime の下の依存を「できれば
  固定」に緩めたため、`errno`・`rustix`・`winapi-util`（`rust-grpc`・`rust-kit` は `tempfile` も）の Windows だけの依存の行を
  `windows-sys 0.52.0` から（同じファイルにすでにある）`0.59.0` へ付け替えた。版の変わらない付け替えなので、その
  `[[package]]` を元の文に戻し、9 つとも `cargo metadata --locked` が通って書き換えないことを確かめた。
- ignore は足していない（直す版があるものは上げる。B-158 の規則）。
- 自動の AOT キャッシュ（`<module>.wasm.<hash>.cwasm`）の名前は `.wasm` の中身だけで決まるが、wasmtime は成果物に自分の版を書き、
  `deserialize` は版が違えば拒否する（`src/engine/serialization.rs`）。veil はそのときコンパイルし直すので、36.0.21 が作った
  キャッシュは最初の読み込みで直った Cranelift でコンパイルし直される（ガイドの `wasm.md` の「版が違うキャッシュはコンパイルし直す」）。
  設定に明示した `.cwasm` は読み込めなくなるので、36.0.24 で作り直す（版を上げるたびに同じ）。

## 確認

- 修正前（HEAD `40b5a589` の `Cargo.lock`）: `cargo audit --deny warnings` は 9 件（0634・0637 が 9.8 critical、0638・0639 が
  7.5 high、0633 が 6.1・0646 が 6.0 の medium、0642 が 3.7・0640 が 3.3・0648 が 2.3 の low）で `error: 9 vulnerabilities found!`。
  HEAD の `README.veil.md`（36.0.21）での `vendored_ghsa_audit.py` は 9 件とも `MATCH`、終了コード 1。
- 修正後の勧告の照合（`run_cargo_audit.sh` の docker の中身をこの端末の cargo-audit 0.23.0 で回した。advisory-db は 1,617 件）:
  - 本体: `cargo audit --color never --deny warnings` は終了コード 0（566 クレート）。
  - 同じループ（`target`・`third_party` を除く全 `Cargo.lock` に `-f`）: git が管理する 30 ファイルは全部 0。この端末の作業ツリーでは
    git が無視する `docs/artifacts/` の 61 ファイル（古い veil の写し・HttpArena のほかのフレームワーク）も拾い、そのうち 45 ファイルが
    失敗した（zstd-safe・古い wasmtime 等。CI の checkout には無い）。
  - vendoring の仮の `Cargo.lock`（quiche 0.24.9・quinn-udp 0.5.16・wasmtime 36.0.24、ignore 無し）: 0。
  - `vendored_ghsa_audit.py`（GitHub の API、トークン無し）: `ok: wasmtime@36.0.24 has no GitHub advisories`、終了コード 0
    （quiche の 3 件は従来どおり ignored）。
- 9 つの `Cargo.lock` は、それぞれのディレクトリで `cargo metadata --locked` が通り、ファイルを書き換えない。差分は版とチェックサムの
  行だけ（本体は 65 行ずつ、例は 63 行ずつ）。
- `cargo clippy --all-targets --features full -- -D warnings` と `--features full,epoll`: どちらも終了コード 0、警告 0。
- `cargo check --no-default-features` と `cargo check`: 終了コード 0、警告 0（どちらも `wasm` を含まない）。
- vendoring 版: `cargo check --manifest-path third_party/wasmtime/Cargo.toml -p veil-proxy-wasmtime --no-default-features` に
  本体と同じ feature（Linux x86_64）は通る。警告 25 件（重複 11）は rustc 1.99 の非推奨（`u32::MAX` 等の古い定数・`fetch_update`）と
  `signals.rs` の `function_casts_as_integer` で、どれも今回の差が触れず HEAD から変わっていないファイルにある。
  同じ feature で `--target x86_64-unknown-netbsd` の `cargo check`（`helpers.c` は `CC_x86_64_unknown_netbsd=gcc` でこの端末の gcc に
  コンパイルさせた。リンクはしない）も通る。警告 22 件（重複 11）は上と同じ非推奨だけで、`signals.rs` の分が無い（veil の `build.rs` の
  変更で NetBSD はネイティブのシグナルを使わず、`signals.rs` をコンパイルしない）。
  クレートの中の単体試験（`cargo test -p veil-proxy-wasmtime --lib`）はコンパイルできない（`src/engine/serialization.rs` の試験が、
  B-216 で消した `cache` の `crate::Cache` を使う。このファイルは今回の差でも veil の差分でも変わっていないので、前からの状態）。
  そのため新しい `spectre_guard` の試験は vendoring 版では回していない（上流の 36.0.24 とバイトで同じファイル）。
- 単体: `cargo test --lib --features full -- wasm` は 284 passed・0 failed、`cargo test --lib --features full` は 1,552 passed・0 failed。
- 自己完結型 E2E: `cargo test --test standalone_e2e --features full` は 97 passed・0 failed（Proxy-Wasm の 11 件を含む。343.8 秒）。
- この端末は別のプロジェクトの試験で負荷が高かった（load average 約 9）が、どれも 1 回目で通った。

## 残り

- vendoring 版の実機: NetBSD（x86_64・aarch64）・FreeBSD/OpenBSD aarch64 での `veil` のビルド・単体試験・E2E（`tools/qemu` の VM）は
  回していない。この端末で確かめたのは NetBSD x86_64 向けの `cargo check`（コード生成もリンクもしない）まで。新しい
  `spectre_guard/imp/aarch64.rs`（インラインのアセンブリ。アセンブルはコード生成のときだけ）は、この端末ではどのターゲットでも
  コンパイルしていない（上流の CI だけ）。
- 共有の環境の E2E（`./tests/e2e_setup.sh test`、Proxy-Wasm の試験を含む）・reactor の E2E・ライブラリの E2E は回していない。
- コンテナのイメージ（`docker/Dockerfile.*`）と container-security の nightly（`run_cargo_audit.sh` は docker の中で回る）は
  この端末では回していない（docker を使わない作業）。cargo-deny も入っていないので回していない。

## 関連

- [B-479](B-479-nightly-wasmtime-advisory-ghsa-hj27.md)・[B-263](B-263-nightly-advisories-and-musl-test-build-v0100.md)・
  [B-157](B-157-dependency-advisories-v083.md)（前回までの 36 LTS の更新）、[B-79](B-79-wasmtime-40-advisories.md)（40 系から 36 LTS へ
  移した件）、[B-527](B-527-pin-project-lite-yanked-nightly.md)（この勧告を見つけた cargo audit）、
  [F-277](../features/F-277-vendored-quiche-advisory-matching.md)（vendoring の勧告の照合）。

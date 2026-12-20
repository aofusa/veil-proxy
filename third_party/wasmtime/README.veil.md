# third_party/wasmtime — veil 向け vendoring（B-55）

## 由来

crates.io の [`wasmtime` 36.0.25](https://crates.io/crates/wasmtime/36.0.25)（LTS）をそのままコピー
（36.0.19 までは `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/wasmtime-<版>/` から）。

> **2026-12-20: 36.0.24 → 36.0.25（B-692）。** 2026-12-17 公開の 2 件の勧告（GHSA-gcf4-4grr-pjg8〈medium。非同期のファイバー上で
> ホストが同じファイバーから Wasm へ入り直すと、入れ子の呼び出しにスタックの上限が新しく与えられる〉・GHSA-2fwf-9c8x-wc25
> 〈low。ホスト関数が `Caller`/`Store` を別のスレッドへ移して GC すると、元のスレッドの Wasm のスタックの根を見落とす〉）の
> 修正版。Cranelift 側の差は無く、`wasmtime` クレート自体の差は 9 ファイル（+230 −98）: `Cargo.toml`（版）・
> `src/runtime/fiber.rs`・`src/runtime/func.rs`・`src/runtime/store.rs`・`src/runtime/store/async_.rs`・
> `src/runtime/vm/traphandlers.rs`・`src/runtime/vm/traphandlers/{backtrace,coredump_enabled}.rs`・`src/runtime/vm/vmcontext.rs`。
> crates.io の `wasmtime-36.0.24.crate`・`wasmtime-36.0.25.crate`（sha256 が索引の `cksum` と一致することを確かめた。36.0.24 は
> `Cargo.lock` の値とも一致）を展開し、取り込む範囲（`Cargo.toml`・`Cargo.toml.orig`・`LICENSE`・`README.md`・`build.rs`・`src/`）の
> `diff -ruN` を `patch -p1` で当てた。`src/` の 8 ファイルはずれ無く当たり、`Cargo.toml` の 2 つのハンク（版の行と、内部の
> クレートの `=36.0.24` の固定 14 個。文脈にパッケージ名の行と消した `wasmtime-cache` の固定を含むもの）だけを手で当てた（版
> `36.0.25`・固定 14 個・`description`）。`patch` は失敗したハンクがあると元のファイルを `Cargo.toml.orig` の名前で退避するため、
> 取り込んだ `Cargo.toml.orig` が上書きされるので、上流のままの内容へ戻した。上流の 36.0.25 との差は、上流の 36.0.24 との差
> （変更前のこのディレクトリ）と、版の数字を含む 4 行のほかは同じ（ハンクの位置も同じ）であることを確かめた。下の差分はそのまま
> 残っている。

> **2026-12-06: 36.0.21 → 36.0.24（B-528）。** 2026-12-04 公開の 9 件の勧告（RUSTSEC-2026-0633・0634・0637・0638・0639・0640・
> 0642・0646・0648。0634〈Cranelift の spill slot の番号が 2^24 で折り返す〉と 0637〈Cranelift の飛び先の距離が 2GiB の端で
> 桁あふれする〉が critical）の修正版。Cranelift の修正は `cranelift-codegen` 0.123.24・`wasmtime-internal-cranelift`・
> `wasmtime-environ` にあり、`wasmtime` クレート自体の差は 15 ファイル（+341 −59）: `Cargo.toml`（依存の版）・`src/engine.rs`・
> `src/runtime/func.rs`・`src/runtime/instance.rs`・`src/runtime/vm.rs`・`src/runtime/vm/instance.rs`・
> `src/runtime/component/func/options.rs`・`src/runtime/component/matching.rs`・`src/runtime/gc/enabled/{anyref,eqref,rooting}.rs` と、
> 新しい `src/runtime/vm/spectre_guard.rs`・`src/runtime/vm/spectre_guard/imp/{x86_64,aarch64,fallback}.rs`
> （`memory.copy`・`memory.fill`・`memory.init` の Spectre 対策）。crates.io の `wasmtime-36.0.21.crate`・`wasmtime-36.0.24.crate`
> （sha256 が crates.io の API の `checksum`・索引の `cksum` と一致することを確かめた。36.0.21 は `Cargo.lock` の値とも一致）を
> 展開し、取り込む範囲（`Cargo.toml`・`Cargo.toml.orig`・`LICENSE`・`README.md`・`build.rs`・`src/`）の `diff -ruN` を
> `patch -p1` で当てた。`src/` は全部ずれ無く当たり、`Cargo.toml` の 2 か所（文脈にパッケージ名の行と、消した
> `wasmtime-cache` の固定を含むもの）だけを手で当てた（版 `36.0.24`・内部のクレートの `=36.0.24` の固定 14 個・`description`）。
> 上流の 36.0.24 との差は、上流の 36.0.21 との差（変更前のこのディレクトリ）と、版の数字を含む 4 行のほかは同じ
> （ハンクの位置も同じ）であることを確かめた。下の差分はそのまま残っている。

> **2026-11-18: 36.0.20 → 36.0.21（B-479）。** GHSA-hj27-mpw9-ff4c（low、2026-11-16 公開。WebAssembly から呼ばれて
> いないホスト関数で `Caller::get_module_export` が panic する）の修正版。veil は `get_module_export` を呼ばないが、同じ LTS の
> 修正版に揃えた（container-security の nightly の `cargo_audit` が、この vendoring の版を上流の勧告と照合して落ちていた）。
> 36.0.20 との差は `src/runtime/instance.rs` の 1 行と `Cargo.toml`（依存の版）だけなので、crates.io の
> `wasmtime-36.0.21.crate`（sha256 が crates.io の索引の `cksum` と一致することを確かめた）から `instance.rs` を取り込み、
> `Cargo.toml` の版（`36.0.20` → `36.0.21`、Cranelift の `0.123.20` → `0.123.21`）を書き換えた。下の差分はそのまま残っている
> （上流の 36.0.21 との差が、上流の 36.0.20 との差と同じであることを確かめた）。

> **2026-11-01: 36.0.19 → 36.0.20（v0.10.0、B-263）。** GHSA-6fr9-xmw9-5352（component model で自分が定義した資源の
> `borrow` を受け取るたびにホストのメモリが数えられずに増える）の修正版。veil は core module しか使わないが、同じ LTS の
> 修正版に揃えた。36.0.19 との差は `src/runtime/vm/component/resources.rs` と `Cargo.toml`（依存の版）だけなので、
> crates.io の `wasmtime-36.0.20.crate`（sha256 が crates.io の索引の `cksum` と一致することを確かめた）から
> `resources.rs` を取り込み、`Cargo.toml` の版（`36.0.19` → `36.0.20`、Cranelift の `0.123.19` → `0.123.20`）を書き換えた。
> 下の差分はそのまま残っている。

> **2026-10-22: 36.0.18 → 36.0.19（v0.8.3 の後、B-157）。** RUSTSEC-2026-0379（aarch64 の Cranelift が大きな `br_table` で
> 誤った飛び先へ飛ぶ）・RUSTSEC-2026-0380（Cranelift のビットの詰め込みの桁あふれによる誤コンパイル）の修正版。
> 36.0.18 と 36.0.19 の `wasmtime` クレート自体の差は `Cargo.toml`（依存の版）だけで、修正は Cranelift の
> クレートにある。差分（下記）は 36.0.18 のものを `patch` で当て直した（`Cargo.toml` のパッケージ名の行だけ手で当てた）。

> **2026-10-18: 36.0.17 → 36.0.18（v0.8.0）。** RUSTSEC-2026-0363（component model のハンドル表の上限が
> インスタンスごとにしか掛からない）の修正版。veil は core module しか使わないが、同じ LTS の修正版に揃えた。
> 差分（下記）は 36.0.17 のときのものをそのまま当て直した（`Cargo.toml` のパッケージ名の行だけ手で当てた）。

> **2026-10: 40.0.4 → 36.0.17（LTS）へ移した（B-79）。** cargo-audit が wasmtime 40 系に
> 16 件の勧告（RUSTSEC-2026-0096 = aarch64 Cranelift の誤コンパイルによるサンドボックス脱出
> など critical を含む）を出した。40 系はすでに保守終了で、修正版は 36.0.x（LTS）と 43 以降に
> ある。43 以降（最新 49.0.2）は MSRV が Rust 1.96 で、packaging の docker イメージ
> （1.89 固定のものがある）や pkgsrc の rust-bin を含むツールチェーン全体の更新が要るため、
> MSRV 1.86 の LTS 36 系を選んだ。veil が使う API（core module・async + fuel yield・
> epoch 割り込み・プーリングアロケータ・Cranelift / Pulley）は 36 でもそのまま使える。
> 本体の crates.io 依存（Linux / macOS / Windows / FreeBSD x86_64 / OpenBSD x86_64）も
> 同じ版に揃えてある（現在 36.0.24）。
`Cargo.toml` / `Cargo.toml.orig` / `LICENSE` / `README.md` / `build.rs` / `src/` を取り込み、
`Cargo.lock` / `.cargo-ok` / `tests/` / `proptest-regressions/` は取り込んでいない
（veil のワークスペースビルドには不要で、`tests/` は crates.io 公開物とは無関係の
統合テスト専用コードのため）。

## 差分は 4 点

### 1. `Cargo.toml`

- `[package] name = "wasmtime"` → `name = "veil-proxy-wasmtime"`。
  **`[lib] name = "wasmtime"` は変更していない。**
- `[lints.rust]` に `dead_code = "allow"` と `unused_variables = "allow"` を追加
  （no-signals ビルドで cfg により使われなくなる項目・引数の警告。36.0.17 で後者が増えた）。
- `[[test]]`（crates.io 版の統合テスト宣言。`tests/` を取り込んでいないため）を削除（詳細は下の「`[[test]]` の削除」）。
- 公開用のメタデータを書き換えた: `description`・`repository`（veil-proxy のリポジトリ）・`homepage`（上流のリポジトリ）と、
  `exclude = ["/Cargo.toml.orig"]`（`Cargo.toml.orig` は cargo の予約名なので公開物に入れない）。
- `profiling`・`profile-pulley` の feature（perf の jitdump・VTune・Pulley のプロファイラ）と、それだけが使う任意の依存 `fxprof-processed-profile`・`ittapi` を
  消した（36.0.19、B-158）。veil は使わず、`fxprof-processed-profile` が保守終了の `fxhash`（RUSTSEC-2025-0057）を
  `Cargo.lock` に持ち込むため（このクレートはワークスペースの暗黙のメンバーなので、使わない任意の依存も `Cargo.lock` に
  載る）。`src/` のその 2 つの `cfg(feature = ...)` は常に偽になるので、`[lints.rust.unexpected_cfgs]` の `check-cfg` に
  `cfg(feature, values("profiling", "profile-pulley"))` を足した。本体（`Cargo.toml`）の依存は `default-features = false` で
  `profiling` 以外の既定を並べている（crates.io の `wasmtime` も同じ）。
- `cache` の feature（コンパイル結果のディスクキャッシュ）と、それだけが使う任意の依存 `wasmtime-internal-cache` を消した（B-216）。
  veil は使わず、`wasmtime-internal-cache` が `zstd` 0.13（RUSTSEC-2026-0391・0395〜0406・0410 の `zstd-safe` 7・`zstd-sys` 2.0）を
  `Cargo.lock` に持ち込むため。`src/` の `cfg(feature = "cache")` は常に偽になるので、上の `check-cfg` に `"cache"` を足した。
  本体の crates.io の `wasmtime` の依存も `cache` を外している。
- `[lints.rust]` の `unused-lifetimes` / `unused-macro-rules` をアンダースコア表記
  （`unused_lifetimes` / `unused_macro_rules`）へ変更。cargo 1.99 以降はハイフン表記を
  非推奨としてビルドのたびに manifest 警告を出すため（2026-10、Linux aarch64 VM の
  cargo 1.99.0 で検出。アンダースコア表記は旧 cargo でも同じ意味で解釈される）。

### 2. `build.rs`

`main()` 内の `has_native_signals` 算出に `veil_force_no_native_signals` を AND し、
以下の 3 ターゲットで強制的に `false` にする:

- `netbsd`（全アーキ）
- `openbsd` × `aarch64`
- `freebsd` × `aarch64`

### 3. `src/runtime/vm/stack_switching/stack/unix.rs`（警告修正のみ・挙動不変）

`wasmtime_continuation_start as usize` を `wasmtime_continuation_start as *const () as usize` に
した（新しい rustc の `function_casts_as_integer` lint が警告する関数アイテムの直接キャスト。
lint 名で allow すると、この lint を知らない古い rustc（BSD の pkg 版など）で `unknown lint`
警告になるため、lint の提案どおりにソースを直した。得られるアドレスは同じ）。

### 4. `rustfmt.toml`

`disable_all_formatting = true` だけを書いたファイルを追加した（理由は下の「`[workspace] exclude` が実際には効かないことについて」）。

この 4 点以外のファイルは変更していない。

### `[[test]]` の削除（差分 1 の補足）

`tests/` を取り込んでいないため（上記「由来」参照）、crates.io 版の `Cargo.toml` に
残っていた `[[test]]`（`custom_signal_handler` /
`host_segfault` / `pooling_alloc_near_oom` / `unload-engine` の 4 つ）はそのままだと
存在しないファイルを指す target 宣言になる。`cargo build`（lib のみ参照）は
これでも問題ないが、`cargo fmt` や `cargo clippy --all-targets` はターゲット列挙時に
ファイル存在チェックでハードエラーになるため、この 4 つの `[[test]]` ブロックを
削除している。実装（コンパイル対象になるソース）には一切影響しない、
純粋にマニフェスト上の後始末。

## なぜこの vendoring が必要か（B-55）

wasmtime 36 / 40 の `signals.rs` には、NetBSD（全アーキ）と OpenBSD aarch64 向けの `ucontext` ベースのシグナルハンドラ実装が
存在しない。FreeBSD aarch64 向けは 36 にはあるが、40 では `store_handler_in_ucontext` に無い。`has_native_signals = true` のまま
ビルドすると、これらのターゲット（40 では FreeBSD aarch64 も）は `compile_error!("unsupported platform")` になる。veil は上記
3 ターゲットとも Pulley で動かす。

`has_native_signals` は **wasmtime 自身の `build.rs`** が
`CARGO_CFG_TARGET_OS` / `CARGO_CFG_TARGET_ARCH` から導出する cfg であり、
依存側（veil）の cargo feature からは一切制御できない。したがって
`[patch.crates-io]` や feature 経由の回避策は使えず、`build.rs` 自体にパッチを当てる
以外に方法が無い。

対象ターゲットでは wasmtime を Pulley インタープリタ専用で実行する
（`src/wasm/registry.rs` で `Config::target("pulley64")` を強制。ネイティブコード生成を
行わないため、シグナルベースの trap（境界外アクセスを SIGSEGV で捕捉する方式）は
そもそも不要で、`has_native_signals = false` にすると自動的に有効になる
明示バウンドチェック方式で完全に代替できる。ランタイム設定側の追加変更は不要。

## なぜパッケージ名だけ変えて `[lib] name` は変えないのか

Linux / Windows / macOS / FreeBSD(x86_64) / OpenBSD(x86_64) は crates.io の
`wasmtime`（同じ版）をそのまま使い、ソースも依存も一切変えない設計（B-55 の影響範囲限定）。
`[target.'cfg(...)'.dependencies]` でターゲット別に依存を出し分けているが、
もし依存キーを両方とも `wasmtime` のままにすると、cargo は

```
error: Dependency 'wasmtime' has different source paths depending on the build target
```

で解決を拒否する（同一キーに対し crates.io と path の 2 つの source が衝突するため）。
これを避けるため vendoring 側だけパッケージ名を `veil-proxy-wasmtime` に変え、
依存キーを `wasmtime`（crates.io 版）と `veil-proxy-wasmtime`（path 版）に分離した。

## `[workspace] exclude` が実際には効かないことについて

ルート `Cargo.toml` の `[workspace]` に
`exclude = ["third_party/wasmtime"]` を付けているが、cargo には
「`members` に含まれるディレクトリ配下の path はこの `exclude` が効かない」既知の
制約がある（[rust-lang/cargo#6745](https://github.com/rust-lang/cargo/issues/6745)）。
veil の `members` は `["."]`（ルート自身）なので、配下の `third_party/wasmtime` は
この exclude の対象にならず、`cargo metadata` の `workspace_members` には
実際には含まれてしまう（実測確認済み）。

それでも実害は無い。`cargo build` / `cargo clippy`（`--workspace` 無指定）は
デフォルトでカレントパッケージ（`veil`）のみを対象にし、依存クレートである
`veil-proxy-wasmtime` は通常の rustc コンパイルのみ（clippy lint は掛からない）。

ただし `cargo fmt` は**ワークスペース全体**が既定対象なので、暗黙メンバである
本 vendoring も整形対象に入ってしまう（第三者コードを rustfmt のバージョン差で
書き換えてしまうと「差分は上の 4 点だけ」という不変条件が壊れる）。
これを防ぐため本ディレクトリに **`rustfmt.toml`（`disable_all_formatting = true`）**
を置いている（差分の 4 点目。ルート側の `cargo fmt --check` がゼロ差分で通ることを確認済み）。

このため vendoring 先を独立ワークスペース化する（`third_party/wasmtime/Cargo.toml` に
空の `[workspace]` を追加する）対処は**あえて行っていない**: 試したところ
cargo が `error: multiple workspace roots found in the same workspace` を返して
逆にビルド不能になった（root 側が member `"."` 配下として認識し続けるため、
子側の独立宣言と衝突する）。`exclude` はコードの意図を示す記述として残しつつ、
実際の安全性は上記のデフォルトスコープ挙動に依っている。

一方 cargo が `rustc --extern` に渡すのは **パッケージ名ではなく lib ターゲット名**
なので、`[lib] name = "wasmtime"` さえ据え置けば、どちらの経路でも Rust コード側からは
`use wasmtime::...;` のまま参照できる。そのため veil 本体の `src/` は 1 行も変更していない（vendoring 側の `src/` の変更は上の 3 だけ）。

## 新しい wasmtime バージョンへ追従する手順

1. `cargo update` 等で確認した新バージョンを、crates.io のレジストリキャッシュ
   （`~/.cargo/registry/src/index.crates.io-*/wasmtime-<new-version>/`）から取得する。
   無ければ `cargo fetch` 等で一度解決してキャッシュさせる。
2. `third_party/wasmtime/` の中身を新バージョンのコピーで丸ごと置き換える
   （`Cargo.toml` / `Cargo.toml.orig` / `LICENSE` / `README.md` / `build.rs` / `src/` のみ。
   `Cargo.lock` / `.cargo-ok` / `tests/` / `proptest-regressions/` は取り込まない）。
3. 上記「差分は 4 点」を再適用する。
   - `Cargo.toml`: `name = "veil-proxy-wasmtime"` への変更 + `[lints.rust]` の `dead_code = "allow"`・
     `unused_variables = "allow"`（既存の `[lints.rust]` セクションがあればそこに追記、無ければ新設）+
     ハイフン表記の lint 名（`unused-lifetimes` 等）のアンダースコア化。`[[test]]` の削除。
     `profiling`・`profile-pulley`・`cache` の feature と、それだけが使う任意の依存（`fxprof-processed-profile`・
     `ittapi`・`wasmtime-cache`）の削除と、`check-cfg` への追加。`description`・`repository`・`homepage`・
     `exclude = ["/Cargo.toml.orig"]` の書き換え。
   - `build.rs`: `has_native_signals` 算出への `veil_force_no_native_signals` の AND。
   - `src/runtime/vm/stack_switching/stack/unix.rs`: 上の 3 の書き換え（新しい版で必要なければ不要）。
   - `rustfmt.toml`: 上の 4 のファイルを置く。
4. ルート `Cargo.toml` の `wasmtime` / `veil-proxy-wasmtime` 依存のバージョン指定も
   新バージョンに合わせて更新する。
5. `git diff` で「差分は 4 点」から逸脱していないか確認し
   （新バージョンで `build.rs` の周辺コードが変わっている場合は手動でマージ）、
   Linux ホストでの `cargo build --features full` / `cargo clippy` / `cargo fmt --check` が
   ゼロ警告で通ることを確認する。

## 照合する勧告（F-277）

- advisory-repo: bytecodealliance/wasmtime（上流のリポジトリの勧告も照合する）

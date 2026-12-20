# B-692: wasmtime 36.0.24 に 2 件の勧告（GHSA-gcf4-4grr-pjg8・GHSA-2fwf-9c8x-wc25）。36.0.25 へ上げる

**状態: 修正済み（2026-12-20。nightly の脆弱性の照合 `vendored_ghsa_audit.py` が 2026-12-17 から落ちていた。veil のコードはコメントだけ直した）**

## 事象

- main の定時の container-security の nightly が、2026-12-17 から `tools/container_security/security/vendored_ghsa_audit.py`（F-277）の
  次の 2 件の `MATCH` で落ちる。どちらも 2026-12-17 に公開され、36 LTS の修正版は 36.0.25。

  | ID | 重大度 | 内容 | 直したファイル（`wasmtime` クレート） |
  |---|---|---|---|
  | GHSA-gcf4-4grr-pjg8 | medium | 非同期のファイバー上で Wasm を走らせ、ホストが同じファイバーから Wasm へ入り直すと、入れ子の呼び出しに今のスタックポインタから測り直した `max_wasm_stack` が新しく与えられる。ゲストはファイバーのスタックを最大で `max_wasm_stack` の約 2 倍使え、それが `async_stack_size` を超えると、Wasm のスタックの上限の代わりにファイバーのガードページに届いてホストのプロセスが異常終了する。コンポーネントモデルの `realloc` の呼び出しで起こり、既定（512 KiB・2 MiB）は当たらない | `src/runtime/func.rs`（`EntryStoreContext::enter_wasm`。同じネイティブのスタックへの入り直しでは、非同期でも既存の上限を保つ） |
  | GHSA-2fwf-9c8x-wc25 | low | ホスト関数が `Caller`/`Store` を別のスレッドへ移して使い、元の呼び出しがまだスタックにあるあいだにそのスレッドで GC が走ると、元のスレッドのスタックにある Wasm のフレームの GC 参照が根として数えられず、解放されたり別の物を指したりして GC のヒープが壊れ、ホストが panic する | `src/runtime/store.rs`・`src/runtime/vm/traphandlers.rs`・`src/runtime/vm/traphandlers/backtrace.rs`・`src/runtime/vm/vmcontext.rs`（ほか `fiber.rs`・`store/async_.rs`・`traphandlers/coredump_enabled.rs`。別スレッドの活動があるときは GC を見送る） |

- veil の wasmtime は、crates.io の `wasmtime`（Linux・macOS・Windows・FreeBSD/OpenBSD x86_64）と vendoring の
  `veil-proxy-wasmtime`（`third_party/wasmtime`、NetBSD・FreeBSD/OpenBSD aarch64、常に Pulley）のどちらも 36.0.24 だった。
  `vendored_ghsa_audit.py` は 2 件を `MATCH` にする（版で照合する）。ほかに直したクレートは無い（Cranelift の差は無い）。

veil に届くかは、veil の設定とホスト関数のコードから判断した。

- GHSA-gcf4-4grr-pjg8: **届かない**。この勧告の前提は 2 つある。
  1. 同じファイバーからの Wasm への入り直しがあること。veil はコンポーネントモデルを使わない（`wasmtime::component`・`Component` が
     `src/wasm/` に無く、`Module` だけを読み込む）が、core module のホスト関数がゲストのメモリの確保関数
     （`proxy_on_memory_allocate`、無ければ `malloc`）を同じファイバーの上で呼ぶ（`src/wasm/exports.rs` の `allocate_guest_memory`、
     `func.call_unchecked(&mut *caller, ...)`。`allocating` の旗で入れ子は 1 段だけ）。つまり入り直しは veil にもある。
  2. `max_wasm_stack` が `async_stack_size` の約半分を超えていること。veil は `MAX_WASM_STACK = 512 * 1024`
     （`src/wasm/registry.rs:43`）・`ASYNC_STACK_SIZE = 2 * 1024 * 1024`（同 51）で、`config.max_wasm_stack`・
     `config.async_stack_size` に渡す（同 219・220）。同 52 の `const _: () = assert!(ASYNC_STACK_SIZE >= 2 * MAX_WASM_STACK + 512 * 1024)`
     が、外側と入れ子の 2 回分とホストのフレームがファイバーに収まることをコンパイル時に保証している（B-528 の時点の veil の
     入れ子はこの形で想定済み）。ゲストが 2 回分を使い切ってもガードページには届かない。
  veil は前提の 2 つめを満たさないので、36.0.24 でもゲストがホストを異常終了させることはなかった。
  修正後の挙動の変化: 入れ子の確保の呼び出しは外側と同じ `max_wasm_stack`（512 KiB）の予算を共有する（以前は測り直した）。外側のゲストが
  スタックの上限の近くで確保を呼ぶと、入れ子は `StackOverflow` のトラップになり、ホスト関数はそれをトラップとして返す
  （`allocate_guest_memory` の `r?`）。スタックの大きさの余裕は増えるだけなので安全側の変化。`registry.rs`・`exports.rs` の
  F-318・F-319 のコメント（「ゲストに入るたびに測り直す」）を、この版の動きに合わせて直した（コードは同じ。ファイバーの大きさと
  コンパイル時の検査はそのまま残した）。
- GHSA-2fwf-9c8x-wc25: **届かない**。前提は、ホスト関数が `Caller`/`Store` を別のスレッドへ移して使うこと。`src/wasm/` で
  `Caller` を受けるホスト関数（`src/wasm/host/*.rs`）は `std::thread::spawn`・`offload` を呼ばない。別のスレッドへ移すのは
  `src/wasm/engine.rs:1296` の `runtime::offload::offload(move || execute_http_call_safe(&pending, &host, port, use_tls))` だけで、
  移るのは `GlobalPendingCall`（所有のデータ）・宛先の文字列・ポート・TLS の旗で、`Store`・`Caller` は含まない（呼び出しはホスト関数の
  外側の `.await` の後ろ）。エポックを進める専用スレッド（`src/wasm/metering.rs:579`）が触るのは `Engine` だけ。さらに、veil の
  `wasmtime::Config` は GC の提案（`wasm_gc`・`wasm_function_references`）を有効にしておらず、`src/wasm/` に `externref`・`Rooted` も無い。
  `std::thread::spawn` が `src/wasm/` にあるのは試験の模擬サーバ（`grpc_executor.rs` の `spawn_mock_grpc_server` 等）だけ。

更新は届くかどうかによらず行う（`vendored_ghsa_audit.py` は版で照合する。B-158 の規則: 直す版があるものは上げ、ignore は足さない）。

## 修正

- vendoring（`third_party/wasmtime`）: crates.io の `wasmtime-36.0.24.crate`・`wasmtime-36.0.25.crate` の sha256 が crates.io の索引
  （`index.crates.io/wa/sm/wasmtime`）の `cksum` と一致することを確かめ（36.0.24 は `ec8638a9…7e34` で `Cargo.lock` の値とも一致、
  36.0.25 は `c0c483ec…c6aa`）、取り込む範囲（`Cargo.toml`・`Cargo.toml.orig`・`LICENSE`・`README.md`・`build.rs`・`src/`）の上流の差
  （`wasmtime` クレートは 9 ファイル、+230 −98。`Cargo.toml`・`fiber.rs`・`func.rs`・`store.rs`・`store/async_.rs`・
  `vm/traphandlers.rs`・`vm/traphandlers/{backtrace,coredump_enabled}.rs`・`vm/vmcontext.rs`）を `patch -p1` で当てた。`src/` の 8 ファイルは
  ずれ無く当たり、`Cargo.toml` の 2 つのハンク（版の行と内部のクレートの固定）だけ拒否されたので、版 `36.0.25`・`=36.0.25` の固定 14 個・
  `description` を手で直した。`patch` が失敗したハンクのとき上書きした `Cargo.toml.orig` は、上流のままの内容へ戻した。詳細は
  `third_party/wasmtime/README.veil.md`。
- 本体の `Cargo.toml`: `wasmtime`・`veil-proxy-wasmtime` の版の指定と、先頭のコメントの版を 36.0.25 にした。
- `Cargo.lock`（本体と `examples/api/*` の 8 つ）: それぞれのディレクトリで `cargo update -p wasmtime --precise 36.0.25`。
- 自動の AOT キャッシュ（`<module>.wasm.<hash>.cwasm`）は、wasmtime が成果物に自分の版を書き `deserialize` が版の違いを拒否するので、
  最初の読み込みでコンパイルし直される。設定に明示した `.cwasm` は別の版の wasmtime で作ったものは読み込めないので、36.0.25 で作り直す。

## 確認

- 修正前（HEAD `dfea2144`）: `vendored_ghsa_audit.py` は 2 件（GHSA-gcf4-4grr-pjg8・GHSA-2fwf-9c8x-wc25）を `MATCH` にして終了コード 1。
- 修正後: `vendored_ghsa_audit.py`（GitHub の API）は `ok: wasmtime@36.0.25 has no GitHub advisories`、終了コード 0（quiche の 3 件は従来どおり
  ignored）。`test_vendored_ghsa_audit.py` は 13 件 OK。`tools/lint` の `check-messages.py`・`check-agents-md.py`・`check-user-docs.py` はどれも終了コード 0。
- 上流の 36.0.25 との差は、上流の 36.0.24 との差（変更前の `third_party/wasmtime`）と、版の数字を含む 4 行のほかは同じ
  （`diff -ruN` の出力の 215 行ずつ、ハンクの位置も同じ）。
- `Cargo.lock`（本体と `examples/api/*` の 8 つ）: 本体は wasmtime・`veil-proxy-wasmtime`・`wasmtime-environ`・`wasmtime-internal-*`・
  `cranelift-*`（0.123.24 → 0.123.25）・`pulley-interpreter`・`pulley-macros`・`winch-codegen` の 33 個の版とチェックサムだけが変わった
  （65 行ずつ）。例は 32 個（63 行ずつ）。例では cargo が wasmtime の下の依存を緩めたため `bindgen`（syn 2 → 3）・`errno`・`rustix`・
  `winapi-util`・`tempfile` の依存の行を付け替えたので、版の変わらないその `[[package]]` を元の文に戻した（B-528 と同じ）。9 つとも
  `cargo metadata --locked` が通り、ファイルを書き換えない。
- `cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings` の `--features full`・`--features full,epoll`・`--no-default-features`:
  すべて終了コード 0、警告 0。
- vendoring 版: `cargo check --manifest-path third_party/wasmtime/Cargo.toml -p veil-proxy-wasmtime --no-default-features` は終了コード 0
  （警告 1 件。`src/sync_nostd.rs` の `fetch_update` の非推奨で、今回の差が触れないファイル）。`--target x86_64-unknown-netbsd` の
  `cargo check` は、その端末にターゲットが入っておらず（`can't find crate for core`）回せなかった。
- 単体: `cargo test --lib --features full` は 1,679 passed・0 failed、`--features full,epoll` は 1,637 passed・0 failed。
- Proxy-Wasm の自己完結型 E2E: `cargo test --test standalone_e2e --features full -- wasm` と `--features full,epoll -- wasm` はどちらも
  17 passed・0 failed。`cargo test --test proxy_wasm_conformance --test f148_wasm_plugin_config` は `full`・`full,epoll` のどちらも
  3 passed と 24 passed・0 failed。ゲストの確保関数の入れ子の試験（`exports.rs`）は単体の中で通った。

## 残り

- vendoring 版の実機のうち、NetBSD x86_64（QEMU のゲスト。常に vendoring 版・Pulley）では確かめた（2026-12-20、daf62ad7）:
  `cargo build --no-default-features --features full-netbsd` が通り（`veil-proxy-wasmtime v36.0.25`・`pulley-interpreter v36.0.25` を
  コンパイル）、Wasm の単体（`cargo test --lib … -- wasm::`）は 262 passed・0 failed、Proxy-Wasm の自己完結型 E2E
  （`cargo test --test standalone_e2e … -- wasm`）は 15 passed・0 failed。
- FreeBSD/OpenBSD aarch64 の実機と、NetBSD 向けの `cargo check`（担当の端末にターゲットが無い）は回していない（B-528 と同じ）。
- GitHub の枝の実行（daf62ad7）: ci・bindings は成功、container-security の nightly は `cargo_audit` の段が通るようになった
  （「run.sh (glibc)」「run.sh (musl)」とも成功。残った失敗は glibc の土台の 1 件 = [B-693](B-693-nightly-glibc-base-image-cves-2026-12.md) の除外の前）。

## 関連

- [B-528](B-528-wasmtime-36-0-24-advisories.md)（前回の 36.0.21 → 36.0.24）・[B-479](B-479-nightly-wasmtime-advisory-ghsa-hj27.md)・
  [B-157](B-157-dependency-advisories-v083.md)・[B-79](B-79-wasmtime-40-advisories.md)、[F-277](../features/F-277-vendored-quiche-advisory-matching.md)
  （vendoring の勧告の照合）、[F-318](../features/F-318-wasm-per-request-shared-writes.md)（ゲストの確保関数の入り直し）。

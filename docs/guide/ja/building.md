# ビルドとパッケージ

[← ドキュメント目次](README.md) · [English](../building.md)

## ビルド

### 依存ライブラリ

有効にするフィーチャーに応じて、以下のシステムライブラリが必要です：

| 依存ライブラリ | 必要なフィーチャー | 備考 |
|--------------|----------------|------|
| C コンパイラ | 常に必要 | TLS ライブラリの C コードのビルド |
| C++ コンパイラ | Linux 以外 | `boring-sys` が BoringSSL（C++）をビルドする |
| `cmake` | 常に必要 | `aws-lc-sys`（Linux）または BoringSSL（Linux 以外）のビルド。ビルド前にインストールが必要 |
| `libclang` | 常に必要 | `aws-lc-sys` と `boring-sys` の `bindgen` が使う |
| `nasm` | Windows x86_64 向けのビルドのみ | 暗号処理のアセンブリ。`AWS_LC_SYS_PREBUILT_NASM=1` を設定すれば不要にできる。Windows aarch64（MSVC）では代わりに `clang-cl` が要る |

Debian/Ubuntu の場合：

```bash
apt-get install -y build-essential cmake libclang-dev
```

### ローカルビルド

```bash
# デフォルトビルド — kTLS + HTTP/2 + mimalloc（推奨）
cargo build --release

# 全機能ビルド — 全オプションフィーチャー有効
cargo build --release --features full

# 最小ビルド — オプションフィーチャーなし
cargo build --release --no-default-features
```

ビルド後のバイナリは `target/release/veil` に生成されます。

### 配布用ビルド（glibc 2.28、Docker 使用）

古い Linux ディストリビューション（glibc ≥ 2.28）向けのバイナリを生成するには、
Zig ツールチェーンで最小 glibc バージョンにリンクする [`messense/cargo-zigbuild`](https://github.com/messense/cargo-zigbuild) を使用します。

```bash
# 全機能ビルド
docker run --rm -it -v $(pwd):/io -w /io messense/cargo-zigbuild bash -c \
  "apt-get update -y && apt-get install -y cmake && \
   cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.28 --features full"

# デフォルトビルド（こちらも cmake が必要）
docker run --rm -it -v $(pwd):/io -w /io messense/cargo-zigbuild bash -c \
  "apt-get update -y && apt-get install -y cmake && \
   cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.28"
```

ビルド後のバイナリは `target/x86_64-unknown-linux-gnu/release/veil` に生成されます。

### Linux パッケージ（.deb / .rpm）とバイナリ tar.gz

Debian/Ubuntu（`.deb`）と Amazon Linux 2023（`.rpm`）向けのインストールパッケージ、および glibc / musl スタンドアロンバイナリの tar.gz を、全機能（`--features full`）で一括ビルドします。

```bash
./packaging/scripts/build.sh
```

成果物:

```
packaging/output/veil_<version>_<arch>.deb
packaging/output/veil-<version>-1.<arch>.rpm
packaging/output/veil-<version>-x86_64-unknown-linux-gnu.tar.gz
packaging/output/veil-<version>-x86_64-unknown-linux-musl.tar.gz
```

Docker でのビルド（[docker/Dockerfile.glibc](../../../docker/Dockerfile.glibc) の `messense/cargo-zigbuild` による glibc 2.28 互換バイナリ、および [docker/Dockerfile.musl](../../../docker/Dockerfile.musl) による musl バイナリ）:

```bash
# バイナリとパッケージ生成をすべて Docker 内で実行
./packaging/scripts/build.sh --docker
```

インストール手順:

```bash
# Debian/Ubuntu
sudo dpkg -i packaging/output/veil_0.11.0_amd64.deb
sudo apt-get install -f
sudo systemctl enable --now veil

# Amazon Linux 2023
sudo dnf install -y packaging/output/veil-0.11.0-1.x86_64.rpm
sudo systemctl enable --now veil
```

Docker コンテナでのインストール・起動・curl 動作確認（両パッケージ）:

```bash
./packaging/scripts/test-install.sh
```

詳細は [packaging/README.md](../../../packaging/README.md) を参照してください。

> **注意**: TLS が CMake で `aws-lc-sys`（Linux 以外は `boring-sys` 経由の BoringSSL も）をビルドするため、デフォルトビルドを含むすべてのビルドで `cmake`（と `libclang`）がコンテナ内にインストールされている必要があります。`nasm` が要るのは Windows x86_64 向けのビルドだけです。
>
> **`AWS_LC_SYS_NO_PREFIX`（ターゲット別、B-47）**: `http3` / `full` ビルドでのこの値は [`.cargo/config.toml`](../../../.cargo/config.toml) の `[env]` テーブル**のみ**で設定します。aws-lc-sys がターゲット別に優先して読む変数名（`AWS_LC_SYS_NO_PREFIX_<トリプルの - を _ にしたもの>`）を列挙する方式です。値が変えるのはシンボルの名前だけです。Linux の quiche は `aws-lc-sys` の Rust のバインディング経由で呼ぶ（`third_party/quiche/src/veil_ffi.rs`）ので、接頭辞の有無にかかわらず正しい名前にリンクされます。そのため、veil を依存にするプロジェクトは `[env]` を書く必要がありません。リポジトリの値は、veil 自身のビルドを今のまま保つために残しています。
> - **Linux → `1`**: quiche が rustls と同じ**非プレフィックス**の AWS-LC シンボルへリンクする（`aws-lc-sys` を 1 つ共有）。
> - **FreeBSD / NetBSD / Windows / macOS / OpenBSD → `0`**: quiche は外部 `boringssl-boring-crate`（`boring`）を使うため、`aws-lc-sys` 側はプレフィックスを維持して共存させる。FreeBSD は F-136 で capsicum capability mode 下の証明書ホットリロード（quiche の in-memory `SSL_CTX` API が `boringssl-boring-crate` 限定）のためここへ移った。
>
> cargo には**ターゲット別の環境変数設定が存在せず**（`[target.<triple>.env]` は警告もなく無視される）、`build.rs` から依存クレートのビルドスクリプトへ環境変数を渡すこともできません（依存側が先に別プロセスで実行されるため）。この変数を Dockerfile や packaging スクリプトで設定してはいけません（設定箇所は `.cargo/config.toml` 1 箇所）。

> **Cargo フィーチャー**: 利用可能なフィーチャーフラグの一覧は [`Cargo.toml` の `[features]` セクション](../../../Cargo.toml) を参照してください。
> 主な注意点：
> - **デフォルトフィーチャー**: `ktls`、`http2`、`mimalloc`
> - **`full`**: 全フィーチャーを有効化（`ktls`、`http2`、`http3`、`grpc-full`、`wasm`、`opentelemetry`、`compression`、`cache`、`metrics`、`websocket`（互換のためだけに残す。何も切り替えず、WebSocket のプロキシは常にビルドされる）、`rate-limit`、`buffering`、`veil-alloc`、`admin`、`access-log`、`l4-proxy`、`vds`、`acme`、`jwt`）。unix ではグローバルアロケータが **veil-alloc**、veil-alloc をビルドしない Windows では default の mimalloc（`--no-default-features` ならシステムアロケータ）になる。Windows・macOS の配布ビルドは下記の `full-windows` / `full-macos` を使う
> - **`full-freebsd` / `full-openbsd` / `full-netbsd`**: `full` と機能セットは同一でアロケータのみ異なる BSD 向けセット。3 者とも mimalloc を使わず**システムアロケータ**を使う（`aio` は B-63 により既定から除外）。FreeBSD の `malloc(3)` は元から jemalloc で、tikv-jemalloc を同梱すると libthr の malloc フックを上書きして libc のアロケータを壊すため、FreeBSD では `jemalloc` feature 自体をコンパイルエラーにしている（B-89）。3 者とも `wasm` を含み、`full-openbsd`/`full-netbsd` は wasmtime の **Pulley インタープリタ**経由で動作する（B-52/B-55）。TLS はいずれも同梱構成（FreeBSD は rustls+aws_lc_rs、OpenBSD/NetBSD は rustls+ring。quiche は 3 者とも同梱 BoringSSL）。これらの feature セットは**アーキテクチャ非依存**である（旧 `full-freebsd-aarch64`/`full-openbsd-aarch64`/`full-netbsd-aarch64` は基底セットと完全同一だったため廃止した。x86_64・aarch64 とも `--features full-freebsd` 等をそのまま使う）。NetBSD（全アーキ）・FreeBSD aarch64・OpenBSD aarch64 では `wasm` が crates.io wasmtime の代わりに vendoring 版 `third_party/wasmtime`（Pulley 専用、詳細は `third_party/wasmtime/README.veil.md`）を使う（crates.io wasmtime（36 / 40 とも）がこの 3 ターゲットのシグナルハンドリングに対応していないため）。それ以外のプラットフォームは無影響で crates.io wasmtime のまま。cargo にターゲット別 default features が無いため、packaging のスクリプトが `--no-default-features` と併せて明示指定する（`tools/qemu/bsd-vm.sh <os> <arch> build|e2e`）。素の `--features full` の挙動は従来どおり変わらない。
> - **`full-windows` / `full-macos`**（F-184）: `full` と機能セットは同一で、veil-alloc の代わりに Windows は **mimalloc**、macOS は**システムアロケータ**（libmalloc）を使う。BSD 向けセットと同じく cargo にターゲット別の default features が無いため、`packaging/scripts/build-cross.sh --target windows|macos`（`docker/Dockerfile.windows` / `docker/Dockerfile.macos`）が `--no-default-features` と併せて指定する
> - **`full-container`**（F-144）: `full` と機能セットは同一で、加えて `epoll` を有効化する。デフォルトの io_uring 完了ベースランタイム（`veil_rt_uring`）の代わりに、明示的に epoll ベースの readiness ランタイム（`veil_rt_reactor`、Linux 専用）を選ぶ。コンテナ・オーケストレーション環境（Docker/Kubernetes/gVisor 等）では seccomp プロファイルやコンテナランタイムのシステムコールエミュレーションにより io_uring がしばしばブロック・制限されるための対応。`default` は不変。`cargo build --features full-container`（アロケータも差し替えたい場合は `--no-default-features --features full-container` を併用）でビルドする。
> - **`alloc-stats`**（F-165、診断専用・既定オフ）: 選択中のアロケータ（mimalloc/jemalloc/システム）を
>   カウンティングアロケータで包み、`veil_alloc_allocs_total` / `veil_alloc_deallocs_total` /
>   `veil_alloc_reallocs_total` / `veil_alloc_bytes_total` と、生存中のバイト数・アロケーション数
>   `veil_alloc_live_bytes` / `veil_alloc_live_allocs`（F-185）を Prometheus ゲージとして公開する
>   （`metrics` feature と `[prometheus] enabled = true` が必要）。**1 リクエストあたりの
>   ヒープ確保回数**の実測（`tools/perf/alloc_measure.sh`）と、接続・リロードの反復でリークしないかの
>   試験（`tools/perf/leak_check.sh`）に使う。
>   確保ごとにアトミック加算が乗るため、本番ビルドでは有効にしないこと。
> - **`veil-alloc`**（F-183）: veil 専用アロケータ（`src/veil_alloc/`、依存は `libc` のみ、unix 専用）。排他的なアロケータフィーチャーの 1 つで、default の `mimalloc` と同時に有効な場合（`cargo build --features full`）は veil-alloc を優先する。チューニングと計測は [メモリアロケータ](performance.md#メモリアロケータf-183)
> - **アロケータフィーチャー**（`veil-alloc`、`mimalloc`、`jemalloc`、`system-allocator`）は排他的 — 1 つだけ有効にする（default の `mimalloc` 以外を選ぶときは `--no-default-features` を併用。複数有効な場合の優先順は veil-alloc > mimalloc > jemalloc）
> - HTTP/3 は UDP ベースのため kTLS と併用不可



### アプリケーションのアイコンと版の情報

ロゴ（[docs/images/veil_logo.webp](../../images/veil_logo.webp)）は、各プラットフォームがアイコンを探す場所に入れています。

| 配布物 | 入っているもの |
|---|---|
| Windows の `veil.exe`（`*-pc-windows-msvc`） | PE のリソースとしてアイコンと版の情報（製品名・版・説明）。エクスプローラ・ファイルのプロパティ・タスクマネージャに出ます |
| Windows の MSI（winget） | 「インストールされているアプリ」の一覧のアイコン |
| deb・rpm、BSD の ports | ソフトウェアセンター向けの `share/icons/hicolor/<大きさ>/apps/veil.png` と AppStream のメタデータ（`share/metainfo/io.github.aofusa.veil.metainfo.xml`） |
| コンテナイメージ・Helm チャート | ラベル `io.artifacthub.package.logo-url` とチャートの `icon`（Artifact Hub） |
| docs.rs・既定のページ | rustdoc のロゴと favicon、既定のページの隣の `favicon.ico` |

ELF・Mach-O のコマンドラインのプログラムにはアイコンを置く標準の場所が無いので、Linux・BSD・macOS のバイナリと
リリースのアーカイブ（tar.gz・zip）にはアイコンを入れていません。

Windows の target では、`build.rs` が [packaging/windows/veil.rc](../../../packaging/windows/veil.rc) をリソースコンパイラで
コンパイルし、`veil` のバイナリだけにリンクします（veil をライブラリとして使うプログラムには付きません）。リソースコンパイラは
`RC_<target>`・`RC` の環境変数、`llvm-rc`（`llvm-rc-<版>` も。cargo-xwin のクロスビルドが使う）、Windows のホストでは
`PATH` か Windows SDK の `rc.exe` の順に探します。見つからなければ警告を出してアイコン無しでビルドを続けます。
`VEIL_REQUIRE_WIN_RESOURCES=1` でエラーにできます（[docker/Dockerfile.windows](../../../docker/Dockerfile.windows) はそうしています）。

[packaging/icons/](../../../packaging/icons/) のアイコンはロゴから作ってコミットしたものです（veil のビルドに画像の道具は要りません）。
ロゴを差し替えたら ImageMagick で作り直してコミットします。CI が確認を回します。

```bash
tools/release/render-icons.sh            # ImageMagick（magick か convert。WebP を読めること）が要る
tools/release/render-icons.sh --check    # アイコンが今のロゴから作られているか・AppStream のファイルが正しいか
```

### ライブラリ成果物（Rust ソース・C ライブラリ・Python wheel）

API サーバライブラリ（[library.md](library.md)）は `veil` バイナリとは別に、`packaging/output/lib/` に 1 個の zip で出す:

```bash
packaging/scripts/build-lib.sh                       # 全種類を docker で（manylinux_2_28、glibc 2.28 以上で動く）
packaging/scripts/build-lib.sh --kind c,python       # 種類を選ぶ: rust, c, python
packaging/scripts/build-lib.sh --local --profile release   # ホストのツールチェーンでビルド（maturin が必要）
```

出力: `veil-lib-<version>-<arch>-linux-gnu.zip`（`c/`: `libveil.so`・`libveil.a`・`veil.h`・pkg-config、`python/`: abi3 の wheel、
`rust/`: ソースパッケージと例、`docs/`）。

### ビルドプロファイル

- **`cargo build --release`** は cargo 既定（`lto = false` / `codegen-units = 16`）。
  Linux x86_64 と FreeBSD aarch64 の両方で実測した結果、veil のワークロードでは
  **LTO によるスループット差は誤差範囲**だった（ホットパスは syscall・TLS 暗号処理・
  コンテキストスイッチが支配的で、クレート跨ぎ呼び出しのコストは相対的に小さい）。
  そのため開発・E2E・perf 計測のビルドを遅くしてまで有効にしない
  （fat LTO は FreeBSD の増分ビルドで実測 26 秒 → 4 分 25 秒）。release はシンボルを
  残すので、DTrace のスタックや panic のバックトレースを関数名で読める。
- **`cargo build --profile dist`** が配布用（`inherits = "release"` +
  `lto = "fat"` + `codegen-units = 1` + `strip = "symbols"`）。実測 36.8MB → 25.3MB
  （**-31%**）。packaging のみが使う（`docker/Dockerfile.*`、
  `packaging/scripts/build.sh`、`tools/qemu/bsd-vm.sh` は `CARGO_PROFILE=dist`）。
- **`panic = "abort"` は意図的に使わない。** `src/system.rs` がコネクションのタスクを
  `catch_unwind` で包み、1 リクエストの panic をログに記録してワーカーを生かす設計。
  abort にすると 1 本の不正リクエストでプロキシ全体が落ち、`ConnectionGuard` の
  `Drop`（接続数の計上）も走らない。

### 版とリリース

版はルートの `Cargo.toml` の `[workspace.package] version` の 1 箇所で決める。ルートのクレートと `crates/*` はそれを継ぎ
（`version.workspace = true`）、Python の wheel は `crates/veil-python` の版を使う（`pyproject.toml` の `dynamic = ["version"]`）。
変えるときは次を実行する。

```bash
tools/release/bump-version.sh 0.8.0
```

台本は `veil-macros` への依存の版、ワークスペースとワークスペース外のクレート（`examples/api/*`・`tools/*`）の `Cargo.lock`、
文書の中で今の版を例として書いた箇所も揃える。計測の基準として書いた版（`docs/perf/`・`docs/guide/performance.md`・`tools/perf/`）は
変えない。同じ版で 2 回実行しても差分は出ない。

リリースは、`main` に入ったコミットに打つタグ `vX.Y.Z` である。公開の workflow は、タグとワークスペースの版が違えば何も公開しない。

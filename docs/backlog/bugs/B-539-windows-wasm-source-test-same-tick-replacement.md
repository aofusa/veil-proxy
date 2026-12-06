# B-539: Windows の単体試験 `wasm::source::tests::detects_section_module_and_data_file_changes` が落ちる（同じ大きさのモジュールを同じ時刻の刻みの中で置き換えると、Windows の印は見分けられない。試験が unix の inode を前提にしていた）

**状態: 修正済み（2026-12-06、fix/v0120-windows-tests。[F-346](../features/F-346-nightly-unit-tests-windows-macos.md) の nightly の
最初の実行〈run 47620054619〉で見つけた）**

## 事象

- nightly の `unit (windows)`（GitHub の `windows-2022` のランナー、`cargo test --lib --no-default-features --features full-windows`）で、
  1,334 件のうち 1 件が落ちた。`wasm::source::tests::detects_section_module_and_data_file_changes` が `module change`
  （`src\wasm\source.rs:135`）で panic した。同じ試験は aofish（Windows 10.0.26300）では通っていた（[B-530](B-530-windows-lib-tests-do-not-compile.md)）。
- 試験は 7 バイトの `m.wasm` を書いた直後に、同じ 7 バイトの `m.wasm.new` を書いて `m.wasm` へ rename し、`WasmSource::change` が
  モジュールが変わったと返すことを確かめる。

## 原因

- ファイルの印（`src/wasm/source.rs` の `FileStamp`）は大きさと mtime で、inode と ctime は unix だけにある。Windows は大きさと
  mtime しか比べないので、同じ時刻の刻みの中で書いた同じ大きさのファイルに置き換えると、印が同じになる。試験は unix の inode で
  見分けることを前提にしていた（コメントも「別の inode」）。
- NTFS の mtime はシステムの時刻の刻みでしか進まない。ランナーで測った（tmp/f346-probe の run 47623850692、job 146000749359）:
  - この試験だけを動かすと、300 個のファイルを続けて書いて mtime は 12 通り（刻みの中央値 15.63 ms）。試験と同じ置き換え
    （書いてから rename まで 0.43〜0.65 ms）を 50 回して、50 回とも印が同じ。
  - 全部の単体試験と並べて動かすと、同じ測り方で mtime は 90 通り（刻みの中央値 1.08 ms。並んで動く何かがタイマーの分解能を
    上げている）で、50 回のうち 27 回が同じ。nightly で落ちたのは、並び方によって落ちたり通ったりする。
  - aofish は 300 個で 209 通り（刻みの中央値 1.00 ms。PowerShell で測った）で、置き換えの前後が別の刻みに入るので通っていた。
- 作成時刻も足しにならない。rename で置き換えたファイルの作成時刻は置き換えた側（`m.wasm.new`）のもので、同じ刻みの中で
  作れば元のファイルと同じ値になる（上の 50 回で mtime と一緒に一致した）。

## 製品への影響（Windows のリロードで分かること・分からないこと）

- 印を比べるのは `config::loaded::compiled_wasm_engine`（`reload_wasm_engine` から）だけで、`security::exec_memory()` が `Allowed`
  でないときだけ通る。それを書くのは Linux で seccomp を掛けたとき（`security::apply_security_restrictions` の
  `cfg!(target_os = "linux")`）だけ。FreeBSD の capability mode は `[wasm]` の値だけを比べる（`STARTUP_WASM_SECTION`）。
- Windows（と macOS・BSD）の `[wasm]` のリロードは、印に関係なく毎回モジュールと `data_files` を読み直してエンジンを作り直す。
  置き換えたモジュールは、同じ大きさ・同じ刻みでも次の要求から使われる（`docs/guide/wasm.md` の「A reload loads the modules again」
  のとおり）。Windows で見分けられないのは印そのものだけで、今は印を使う経路が Windows に無い。
- ガイド（`docs/guide/wasm.md`・`docs/guide/ja/wasm.md`）は、ファイルが変わったかで決める動きを「Linux で `seccomp_mode` が
  `filter`・`strict` のとき」とだけ書いていて、Windows に何も約束していない（変えていない）。

## 修正

- 試験: 置き換えるファイルの mtime を `File::set_modified` で決める。unix は元のファイルと同じ mtime にする（大きさと mtime が
  同じでも inode・ctime で見分けることを確かめる。前より厳しい）。inode・ctime の無い OS（Windows）は元より 60 秒前にする
  （古いモジュールを戻した場合と同じ）。
- 製品は変えない。Windows の印にファイル番号（`GetFileInformationByHandle` の `nFileIndex`。std では不安定な API）を足せば同じ刻みの
  置き換えも見分けられるが、Windows には印を比べる経路が無いので、足しても使われない。
- `FileStamp` のコメントに、Windows では同じ刻みの中の同じ大きさの置き換えを見分けられないことと、印を比べるのは Linux の seccomp の
  リロードだけであることを書いた。

## 確認

- tmp/f346-probe の run 47623850692（job 146000749359。この修正と計測用の試験）: 直した試験を単独で 10 回動かして 10 回とも通る。
  全部の単体試験（計測用の 3 件を含めて 1,337 件）が通る。`cargo clippy --all-targets --no-default-features --features full-windows -- -D warnings`
  が通る。
- 最後の版（fdd47f61 に B-539・B-540 の修正。tmp/f346-probe の b2e92f8d）の run 47632305756（job 146027414905）: 単体試験 1,334 件が通り、
  clippy が通る。続けて単体試験を 3 回動かして 3 回とも通る。macOS（job 146027414621）でもこの試験は通る（unix の経路。1,397 件が通る）。
- Linux（aofish の WSL2 の clone、fdd47f61 に B-539・B-540 の修正）: `cargo fmt --all -- --check`、`cargo clippy --all-targets --features full -- -D warnings`、
  `--features full,epoll` の clippy が通る。`cargo test --lib --features full` は 1,556 件が通る。この試験だけを 20 回動かして 20 回とも通る。

## 残り

- 将来 Windows で印を比べる経路を足すなら、ファイル番号も印に入れる（上の理由で、大きさと mtime だけでは同じ刻みの置き換えを見分けられない）。

## 関連

- [B-404](B-404-seccomp-reload-recompiles-wasm.md)（`WasmSource`）・[B-530](B-530-windows-lib-tests-do-not-compile.md)（unix の時刻の刻みを前提にした試験）・
  [B-540](B-540-macos-wasm-epoch-ticker-timer-coalescing.md)・[F-346](../features/F-346-nightly-unit-tests-windows-macos.md)

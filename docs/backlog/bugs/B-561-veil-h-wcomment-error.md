# B-561: `veil.h` のコメントの `application/*+json` が `-Wall -Werror` の C のプログラムのビルドを止める

**状態: 修正済み（2026-12-06、fix/v0120-startup-config。2026-12-06 起票。[B-517](B-517-library-run-returns-ok-on-startup-failure.md) の作業で `tests/api/library_e2e.sh c` の警告から見つけた）**

## 事象

- `crates/veil-capi/include/veil.h` の `veil_register_route_ex2` の説明（`veil_route_options_t` の直後の `/* ... */`）に
  `application/*+json` と書いてあり、コメントの中の `/*` を gcc・clang が `-Wcomment`（`-Wall` に含まれる）で警告する。
- `-Werror` を付ける C のプログラムは `#include "veil.h"` だけでビルドに失敗する。2026-12-06 にこの機械（gcc、Linux）で
  `cc -std=c99 -Wall -Werror -fsyntax-only -Icrates/veil-capi/include`（`#include "veil.h"` だけの 1 ファイル）を試し、
  `veil.h:485:56: error: "/*" within comment [-Werror=comment]` で止まった。`tests/api/library_e2e.sh c` の `examples/api/c-features` の
  ビルドでも同じ警告が出る（失敗にはしていない）。
- 入ったのは 4f71847e（2026-11-17、B-412〜B-422）。v0.11.0 には無い。

## 改修案

- コメントの書き方を替える（`application/json` か `+json` で終わる `application/` の型、のように `/*` を書かない）。
- `tests/api/library_e2e.sh c-kit` の「ヘッダだけを C99 と C++ でコンパイルする」検査（`veil_kit.h` を `-Wall -Wextra -pedantic`）に
  `-Werror` を付けるか、`veil.h` だけの同じ検査を足して、警告の出るヘッダを失敗にする。

## 修正（2026-12-06）

- `veil.h` のコメントから `/*` を消した（`application/*+json` → `an application type with a "+json" suffix`）。
- `tests/api/library_e2e.sh c-kit` の「ヘッダだけを C99 と C++ でコンパイルする」検査に `-Werror` を付けた（`veil_kit.h` は
  `veil.h` を取り込むので、両方のヘッダの警告が失敗になる）。

## 確認

- この機械（gcc・g++・clang、Linux）で、ヘッダだけの 1 ファイルを `-std=c99 -Wall -Wextra -pedantic -Werror -fsyntax-only`
  （C）と `-x c++ -std=c++11 -Wall -Wextra -Werror -fsyntax-only`（C++）でコンパイルした。直す前は
  `veil.h:485:56: error: "/*" within comment [-Werror=comment]` で止まり、直した後は通る（C11・C++17 の `-pedantic` と clang も通る）。
- macOS（Apple clang）・Windows のコンパイラでは、bindings のワークフロー（`library_e2e.sh c-kit` を回す）で確かめる。

## 関連

- B-412〜B-422（`veil_route_options_t` の本文の検証）

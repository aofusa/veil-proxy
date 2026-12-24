#!/usr/bin/env bash
# B-997: filter.cc を、公式の C++ SDK の Makefile と同じ旗（例外の命令なし）で組み、tests/fixtures/wasm/cpp_sdk_filter.wasm を
# 作る。できた物は git に入れてあり、試験は組み直さない（ハッシュは SHA256）。
#
# 入力:
#   PROXY_WASM_CPP_SDK  https://github.com/proxy-wasm/proxy-wasm-cpp-sdk の 19c45f4df062e383a16bc3ac59c62f1948467866
#   PATH                emsdk 4.0.13（SDK の MODULE.bazel の版）の em++
#
# できたモジュールは、SDK（Apache-2.0）と Emscripten の標準ライブラリ（MIT・NCSA 等）のコードを含む（一覧は LICENSES.txt）。
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
sdk="${PROXY_WASM_CPP_SDK:?set PROXY_WASM_CPP_SDK to a checkout of proxy-wasm-cpp-sdk}"
out="${1:-$here/../wasm/cpp_sdk_filter.wasm}"

em++ --std=c++17 -O3 -flto \
  --no-entry \
  --js-library "$sdk/proxy_wasm_intrinsics.js" \
  -sSTANDALONE_WASM -sEXPORTED_FUNCTIONS=_malloc \
  -sALLOW_MEMORY_GROWTH=1 -sINITIAL_HEAP=64KB \
  -I"$sdk" \
  "$sdk/proxy_wasm_intrinsics.cc" \
  "$here/filter.cc" \
  -o "$out"

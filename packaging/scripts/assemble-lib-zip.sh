#!/usr/bin/env bash
# ライブラリ成果物を 1 個の zip にまとめる（F-195）。build-lib.sh / docker/Dockerfile.lib から呼ばれる。
#
#   assemble-lib-zip.sh <repo-root> <out-dir> <kinds(csv: rust,c,python)> <cargo-target-dir> <cargo-profile-dir> [wheel-dir]
#
# zip の中身（既存の veil バイナリの成果物と混ざらないよう、名前は veil-lib-* で始める）:
#   veil-lib-<ver>-<arch>-linux-gnu/
#     README.md  LICENSE-APACHE  LICENSE-MIT  MANIFEST.txt
#     c/README.md  c/README.ja.md  c/README-kit.md  c/README-kit.ja.md
#     c/include/veil.h  c/include/veil_kit.h  c/lib/libveil.{so,a}  c/lib/libveil_kit.{so,a}
#     c/lib/pkgconfig/veil.pc  c/lib/pkgconfig/veil-kit.pc  c/lib/cmake/veil/veil-config.cmake  c/examples/...
#     python/veil_api-<ver>-cp38-abi3-<platform>.whl  python/examples/...
#     rust/veil-src-<ver>.tar.gz  rust/examples/...
#     docs/library.md  docs/ja/library.md
set -euo pipefail
ROOT="$1"; OUT="$2"; KINDS="$3"; TGT="$4"; PROF="$5"; WHEELS="${6:-}"
VER=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)
ARCH=$(uname -m)
NAME="veil-lib-${VER}-${ARCH}-linux-gnu"
STAGE="$(mktemp -d)/$NAME"
mkdir -p "$STAGE/docs/ja" "$OUT"
has() { [[ ",$KINDS," == *",$1,"* ]]; }

cp "$ROOT/LICENSE-APACHE" "$ROOT/LICENSE-MIT" "$STAGE/"
cp "$ROOT/docs/guide/library.md" "$STAGE/docs/library.md"
cp "$ROOT/docs/guide/ja/library.md" "$STAGE/docs/ja/library.md"

if has c; then
  mkdir -p "$STAGE/c/include" "$STAGE/c/lib/pkgconfig" "$STAGE/c/lib/cmake/veil" "$STAGE/c/examples"
  cp "$ROOT/crates/veil-capi/include/veil.h" "$ROOT/crates/veil-capi-helpers/include/veil_kit.h" "$STAGE/c/include/"
  # F-291: libveil_kit は libveil の上位集合（プログラムはどちらか一方だけをリンクする）
  cp "$TGT/$PROF/libveil.so" "$TGT/$PROF/libveil.a" \
     "$TGT/$PROF/libveil_kit.so" "$TGT/$PROF/libveil_kit.a" "$STAGE/c/lib/"
  # README は英語 (README*.md) と日本語 (README*.ja.md)。リポジトリ内の相対リンクを zip の中の名前へ書き換える
  # （sed は GNU・BSD の両方で動く BRE と -e だけ。-i は使わない）。
  #   veil-capi: README.md / README.ja.md      veil-capi-helpers: README-kit.md / README-kit.ja.md
  # zip に入らないもの（veil-capi-core・veil-kit・c-features）はリンクを外して名前だけにする。
  for lang in "" ".ja"; do
    if [ -n "$lang" ]; then
      # 日本語の文は「は [リンク]」の空白も消す（「はソースのリポジトリの…」）
      guide='../docs/ja/library.md'; lead=' '; feat='ソースのリポジトリの `examples/api/c-features/`'
    else
      guide='../docs/library.md'; lead=''; feat='`examples/api/c-features/` in the source repository'
    fi
    sed -e 's|\[`veil-capi-core`\](\.\./veil-capi-core/)|`veil-capi-core`|' \
        -e 's|'"$lead"'\[examples/api/c-features/\](\.\./\.\./examples/api/c-features/)|'"$feat"'|' \
        -e 's|(\.\./veil-capi-helpers/README\(\.ja\)\{0,1\}\.md)|(README-kit\1.md)|' \
        -e 's|(\.\./\.\./examples/api/\(c-hello\)/)|(examples/\1/)|' \
        -e "s|(\\.\\./\\.\\./docs/guide/\\(ja/\\)\\{0,1\\}library\\.md)|($guide)|" \
        "$ROOT/crates/veil-capi/README$lang.md" > "$STAGE/c/README$lang.md"
    sed -e 's|\[`veil-proxy-kit`\](\.\./veil-kit/)|`veil-proxy-kit`|' \
        -e 's|(\.\./\.\./examples/api/\(c-kit\)/)|(examples/\1/)|' \
        -e 's|(README\.ja\.md)|(README-kit.ja.md)|' \
        -e 's|(README\.md)|(README-kit.md)|' \
        -e 's|(\.\./veil-capi/README\.ja\.md)|(README.ja.md)|' \
        -e 's|(\.\./veil-capi/README\.md)|(README.md)|' \
        "$ROOT/crates/veil-capi-helpers/README$lang.md" > "$STAGE/c/README-kit$lang.md"
  done
  cp -r "$ROOT/examples/api/c-hello" "$ROOT/examples/api/c-kit" "$STAGE/c/examples/"
  rm -f "$STAGE/c/examples/c-hello/hello" "$STAGE/c/examples/c-hello/hello-static" \
        "$STAGE/c/examples/c-kit/kit" "$STAGE/c/examples/c-kit/kit-static"
  cat > "$STAGE/c/lib/pkgconfig/veil.pc" <<PC
prefix=\${pcfiledir}/../..
libdir=\${prefix}/lib
includedir=\${prefix}/include

Name: veil
Description: veil API server library (C API)
Version: $VER
Libs: -L\${libdir} -lveil
Libs.private: -lpthread -ldl -lm
Cflags: -I\${includedir}
PC
  # veil-kit は veil を Requires にしない（libveil_kit が libveil の全関数を含む。両方リンクすると壊れる）
  cat > "$STAGE/c/lib/pkgconfig/veil-kit.pc" <<PC
prefix=\${pcfiledir}/../..
libdir=\${prefix}/lib
includedir=\${prefix}/include

Name: veil-kit
Description: veil API server library with the helpers kit (C API; includes everything of veil, do not link both)
Version: $VER
Libs: -L\${libdir} -lveil_kit
Libs.private: -lpthread -ldl -lm
Cflags: -I\${includedir}
PC
  # CMake: find_package(veil CONFIG) で veil::veil（libveil）と veil::kit（libveil_kit）。static は veil::veil_static・veil::kit_static
  cat > "$STAGE/c/lib/cmake/veil/veil-config.cmake" <<'CMAKE'
# veil C API: imported targets veil::veil, veil::kit (shared) and veil::veil_static, veil::kit_static.
# Link exactly one of libveil and libveil_kit (libveil_kit contains everything of libveil).
get_filename_component(_veil_prefix "${CMAKE_CURRENT_LIST_DIR}/../../.." ABSOLUTE)
set(_veil_inc "${_veil_prefix}/include")
set(_veil_lib "${_veil_prefix}/lib")
find_package(Threads REQUIRED)
foreach(_t IN ITEMS veil kit)
  if(_t STREQUAL "veil")
    set(_n veil)
  else()
    set(_n veil_kit)
  endif()
  if(NOT TARGET veil::${_t})
    add_library(veil::${_t} SHARED IMPORTED)
    set_target_properties(veil::${_t} PROPERTIES
      IMPORTED_LOCATION "${_veil_lib}/lib${_n}.so"
      INTERFACE_INCLUDE_DIRECTORIES "${_veil_inc}")
  endif()
  if(NOT TARGET veil::${_t}_static)
    add_library(veil::${_t}_static STATIC IMPORTED)
    set_target_properties(veil::${_t}_static PROPERTIES
      IMPORTED_LOCATION "${_veil_lib}/lib${_n}.a"
      INTERFACE_INCLUDE_DIRECTORIES "${_veil_inc}"
      INTERFACE_LINK_LIBRARIES "Threads::Threads;${CMAKE_DL_LIBS};m")
  endif()
endforeach()
set(veil_FOUND TRUE)
CMAKE
  cat > "$STAGE/c/lib/cmake/veil/veil-config-version.cmake" <<CMAKE
set(PACKAGE_VERSION "$VER")
if(PACKAGE_FIND_VERSION VERSION_GREATER PACKAGE_VERSION)
  set(PACKAGE_VERSION_COMPATIBLE FALSE)
else()
  set(PACKAGE_VERSION_COMPATIBLE TRUE)
  if(PACKAGE_FIND_VERSION VERSION_EQUAL PACKAGE_VERSION)
    set(PACKAGE_VERSION_EXACT TRUE)
  endif()
endif()
CMAKE
fi

if has python; then
  mkdir -p "$STAGE/python/examples"
  ls "$WHEELS"/*.whl >/dev/null 2>&1 || { echo "no wheel in $WHEELS" >&2; exit 1; }
  cp "$WHEELS"/*.whl "$STAGE/python/"
  cp "$ROOT/crates/veil-python/README.md" "$STAGE/python/README.md"
  cp -r "$ROOT/examples/api/python-hello" "$ROOT/examples/api/python-fastapi-like" "$STAGE/python/examples/"
fi

if has rust; then
  mkdir -p "$STAGE/rust/examples"
  # 本体 + crates/ + third_party（vendoring 版 quiche・wasmtime）+ fuzz のマニフェスト（ワークスペース解決用）
  ( cd "$ROOT" && tar czf "$STAGE/rust/veil-src-$VER.tar.gz" \
      --exclude='target' --exclude='__pycache__' --exclude='*.so' \
      --transform "s,^,veil-$VER/," \
      Cargo.toml Cargo.lock build.rs clippy.toml .cargo src crates third_party benches \
      fuzz/Cargo.toml fuzz/fuzz_targets LICENSE-APACHE LICENSE-MIT README.md )
  cp -r "$ROOT/examples/api/rust-hello" "$ROOT/examples/api/rust-showcase" "$STAGE/rust/examples/"
  rm -rf "$STAGE"/rust/examples/*/target
  cat > "$STAGE/rust/README.md" <<MD
# veil (Rust library) $VER

Extract \`veil-src-$VER.tar.gz\` and depend on it by path (or use the git repository):

\`\`\`toml
[dependencies]
veil = { path = "veil-$VER", default-features = false, features = ["full", "api"] }

# Recommended for HTTP/3 performance (veil's vendored quiche)
[patch.crates-io]
quiche = { path = "veil-$VER/third_party/quiche" }
\`\`\`

See \`examples/rust-showcase\` and \`../docs/library.md\`.
MD
fi

cat > "$STAGE/README.md" <<MD
# veil API server library $VER ($ARCH, Linux glibc)

| Directory | Contents |
|-----------|----------|
$(has c && echo "| \`c/\` | C API: \`include/veil.h\` + \`lib/libveil.{so,a}\` (pkg-config \`veil\`), or the helpers kit \`include/veil_kit.h\` + \`lib/libveil_kit.{so,a}\` (pkg-config \`veil-kit\`; link one of the two), CMake \`find_package(veil)\` (\`veil::veil\`, \`veil::kit\`), examples |")
$(has python && echo "| \`python/\` | Python wheel (\`pip install python/*.whl\`, import \`veil\`), examples |")
$(has rust && echo "| \`rust/\` | Rust source package and example (depend on it by path) |")
| \`docs/\` | Library guide (English / Japanese) |

This archive contains only the library artifacts; the \`veil\` proxy binaries are released separately.
MD
( cd "$STAGE" && find . -type f | sort > MANIFEST.txt )
rm -f "$OUT/$NAME.zip"
( cd "$(dirname "$STAGE")" && zip -qr "$OUT/$NAME.zip" "$NAME" )
echo "$OUT/$NAME.zip"

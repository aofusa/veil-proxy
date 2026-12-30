# B-1362: OpenBSD の単体の試験のビルドに、使わない import の警告が 1 件ある

**状態: 次の版（2026-12-29 起票）**。起票 2026-12-29。優先度 P4（試験・道具）。

- 場所・領域: `src/wasm/resident_tests/sets/checks.rs:5`

## 事実

`use super::super::super::registry::ModuleRegistry;` が、OpenBSD の cfg の組み合わせでは使われず、単体の試験のビルドが警告を 1 件出す（p40 の BSD の門の記録）。
OpenBSD は門で clippy を回していないので赤にならない。

## 直し方の案

その import に、使う試験と同じ `cfg` を付ける。同じ所を触る F-425 の単位で一緒に直してよい。

## 仕分け

次の版。理由 = P4 の試験で、製品の不具合でない。v0.12.0 の票の確かめに要らない。

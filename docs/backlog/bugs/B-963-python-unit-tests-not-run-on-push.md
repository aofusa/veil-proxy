# B-963: python の単体が Linux の push の検査で走らない

**状態: 未着手（2026-12-24 起票）**。優先度 P4（試験・CI）。

- 場所・領域: ツール・CI

## 事実

python の単体 `test_aio.py`・`test_fastapi_compat.py`・`test_kit.py`（`crates/` の束縛とキット）は、拡張なしで数秒で通るのに、Linux の push の検査では走らない（`bindings.yml` の macOS・Windows だけ）。

## 確かめ方・案

`ci.yml` の同じ段に足す。CI の束の担当の案

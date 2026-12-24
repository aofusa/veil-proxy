# B-830: `tools/perf` の python の単体（`test_proxy_ab.py`）が、CI のどのジョブでも回らない

**状態: 完了（2026-12-24。重複）**。優先度 P3。

## 内容

- 見つけた経緯: 2026-12-22、[F-395](../features/F-395-reduce-h2-ab-variance-and-add-tls-h2-upstream-cases.md) の第 1 段の担当の点検。
- `tools/perf/test_proxy_ab.py` が CI のどのジョブでも回らない（`.github/workflows/ci.yml` の python の試験の列。P3）。

## 閉じた理由

F-423 で `ci.yml` が `tools/perf/test_proxy_ab.py` を回すようになった。

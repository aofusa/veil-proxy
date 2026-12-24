# F-423: 計測の道具の単体（`test_proxy_ab.py`）を CI で回す

**状態: 直した（2026-12-24、ci/v0120-ci-bundle-f422-f423-b953）**。優先度 P3（試験・CI）。

## 事実

計測の道具の単体 `tools/perf/test_proxy_ab.py`（58 件）が、CI のどの job でも回らない（`ci.yml` の docs の job が回すのは `tools/perf/test_istat.py` だけ）。道具の直し（B-925 の暖機など）が、壊れても CI で分からない。

## 案

`ci.yml` の `test_istat.py` を回している段に 1 行足す（`python3 tools/perf/test_proxy_ab.py`。数秒）。F-422（`alloc-stats` の単体を nightly へ）と同じ担当でまとめてよい。

## 併せて

B-925 の担当が発見。

## 直し（2026-12-24）

`ci.yml` の `messages` のジョブ（`test_istat.py` を回している所。票の「docs の job」はここ）に
`python3 tools/perf/test_proxy_ab.py` を足した。手元（python 3.12）で 58 件 OK・約 0.34 秒。PATH を空にして 2 CPU に絞り、
`-S`（site-packages 無し）でも通る（nginx・h2load・docker は要らない）。

## ほかの python の単体（数えた結果）

`git ls-files` の `test_*.py` は 15 本。どの workflow からも（台本を通しても）呼ばれていなかったのは `test_proxy_ab.py` だけ。

| 単体 | 呼んでいる所（この変更の前） |
|---|---|
| `tools/lint/test_check_messages.py`・`test_check_user_docs.py`・`test_check_agents_md.py` | `ci.yml` の `messages` |
| `tools/container_security/lib/test_report.py`・`test_h3spec_verdict.py`・`test_phase_verdicts.py`、`security/test_vendored_ghsa_audit.py` | `ci.yml` の `messages` |
| `tools/perf/test_istat.py` | `ci.yml` の `messages` |
| `crates/veil-python/tests/test_binding.py` | `release.yml`、`bindings.yml`（`library_e2e.sh python`。macOS・Windows） |
| `crates/veil-python/tests/test_native.py`・`test_lane.py` | `bindings.yml`（同上。ビルドした拡張が要る） |
| `crates/veil-python/tests/test_aio.py`・`test_fastapi_compat.py` | `bindings.yml`（同上） |
| `crates/veil-python-kit/tests/test_kit.py` | `release.yml`、`bindings.yml`（同上） |

`packaging/` に `test_*.py` は無い。下の 6 本は呼ばれているので、この段には足していない（Linux の push の検査では走らない。
`test_aio.py`・`test_fastapi_compat.py`・`test_kit.py` は拡張なしでも通るが、`test_binding.py` は 1 件が拡張を要り、
`test_native.py`・`test_lane.py` は拡張が無いと全部飛ばす）。

## 確かめていないこと

GitHub のランナー上の `ci.yml` での実行（この枝では `ci.yml` を投げていない）。

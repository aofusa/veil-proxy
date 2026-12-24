# F-423: 計測の道具の単体（`test_proxy_ab.py`）を CI で回す

**状態: 未着手（2026-12-24 起票）**。優先度 P3（試験・CI）。

## 事実

計測の道具の単体 `tools/perf/test_proxy_ab.py`（58 件）が、CI のどの job でも回らない（`ci.yml` の docs の job が回すのは `tools/perf/test_istat.py` だけ）。道具の直し（B-925 の暖機など）が、壊れても CI で分からない。

## 案

`ci.yml` の `test_istat.py` を回している段に 1 行足す（`python3 tools/perf/test_proxy_ab.py`。数秒）。F-422（`alloc-stats` の単体を nightly へ）と同じ担当でまとめてよい。

## 併せて

B-925 の担当が発見。

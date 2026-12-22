# F-396: Windows の自己完結型 E2E を nightly に足す

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。B-835 の後。

## 内容

- 今: Windows は、CI（`ci.yml`）にも nightly にも、単体（`unit (windows)`）しか無い。自己完結型 E2E
  （`tests/standalone_e2e.rs`。176 本・約 3.5 分）は、dev-check の手動実行（`os=windows` `command=test-target`
  `target=standalone_e2e` `features=full-windows` `no_default_features=true`）でしか回らない。2026-12-22 に初めて全部を回して、
  B-835 が見つかった。
- 案: nightly（`container-security-nightly.yml`）に `standalone e2e (windows)` のジョブを足す（`unit (windows)` と同じ作り）。
  B-835 が直るまでは落ちるので、B-835 の後に足す。macOS は、ランナーが取れない日が多い（2026-12-22 は 8 回中 7 回取り消し）ので
  別に考える。

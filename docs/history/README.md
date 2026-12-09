# 経緯と教訓のアーカイブ

現行の規則は、憲章の [AGENTS.md](../../AGENTS.md)（設計哲学・ホットパス規則）と、制約・作業規約の [docs/dev/](../dev/README.md) にまとめてあり、ここには **その規則がなぜ必要になったか** を
たどるための過去の文書を置く。内容は書かれた時点のまま更新しない（現在のコードと食い違う記述を含みうる）。

| 文書 | 内容 |
|------|------|
| [AGENTS-archive-2026-10.md](AGENTS-archive-2026-10.md) | 2026-10-05 に整理する前の AGENTS.md 全文。各不変条件の実測値・事故の経緯・計測の落とし穴（QEMU のシリアル、snap docker のマウント、A/B のノイズ等）を含む |
| [AGENTS-archive-2026-12.md](AGENTS-archive-2026-12.md) | 2026-12-09 時点の AGENTS.md 全文（憲章に縮める前）。載っていた制約・不変条件は [docs/dev/](../dev/README.md) に引き継がれている |

個々の不具合・機能の一次資料は [docs/backlog/](../backlog/backlog.md) の各チケット、
性能計測の最新結果は [docs/perf/README.md](../perf/README.md)。

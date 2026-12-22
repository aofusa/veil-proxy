# B-835: Windows で `f272_static_cache_follows_disk_changes` が時々落ちる（mv で入れ替えたファイルの古い内容を返す）

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 事象: Windows の自己完結型 E2E（`cargo test --test standalone_e2e --no-default-features --features full-windows`）で、
  `f272_static_cache_follows_disk_changes` が `h2c /w/sub/b.txt: still "x1" after mv in a new directory (want "x2")`
  （`tests/standalone_e2e.rs` の 3968 行あたり）で落ちることがある。2026-12-22 の 3 回の実行のうち 2 回（B-823 の枝
  fa2165a3 = 51096349154・基点 p8 2186a047 = 51100376364。7d856918 = 51098843416 は通った）。Linux・BSD では落ちていない。
- 読み（未確認）: 静的配信のキャッシュが、ディスクの変化を「大きさ・更新時刻・ファイルの同一性」で見ている。試験は、新しい
  ディレクトリで作った同じ大きさのファイル（`x1` → `x2`）を mv で入れ替える。Windows では、mv が更新時刻を保ち、時刻の刻みも
  粗く、ファイルの同一性（Unix の dev + inode に当たるもの）を見ていなければ、入れ替えを見落とす = **製品の側で、Windows では
  「同じ大きさ・同じ更新時刻の入れ替え」を配り続ける**可能性がある（配置を rename で入れ替える運用で古い内容が残る）。試験の側の
  時刻の作り方の問題の可能性もある。
- 直す前に確かめること: Windows の経路が同一性に何を使っているか（`src/cache/`・静的配信の検証の所。ファイルの ID〈volume serial +
  file index〉を見ているか）・h2c だけか（失敗の文は h2c。ほかのプロトコルは同じ断言を通っている）。
- 見つけた経緯: 2026-12-22、B-823 の担当が Windows の自己完結型 E2E を初めて全部回した（この組は CI のどこでも回っていない = F-396）。

# B-814: `crates/` の Rust の単体テスト（`veil-capi-core` ほか）が、CI のどのジョブでも回っていない

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P2（試験の空白。ツール・試験のレーン）。

## 内容

- 見つけた経緯: 2026-12-22、B-801 の直し（`crates/veil-capi-core/src/hooks.rs` の、ルートの追加の TOML の誤りの文）に単体を足した
  担当が、「`veil-capi-core` の単体は CI のどのジョブも回していない」と報告した（入れない枝で dev-check の台本を書き換えて回して
  確かめた: 51037376700 = 成功、直しを外すと 51037878747 = 赤）。`.github/workflows/*.yml` に `-p veil-capi-core`・`--workspace` は
  無い（bindings.yml は C のライブラリと Python の wheel を作って、束縛の側の試験を回す）。
- 影響: `crates/` の下の Rust の `#[cfg(test)]` の試験が退行しても、どの関門にも掛からない（B-801 で足した
  `b801_route_options_error_does_not_echo_the_source_line` も、今は手で回さないと動かない）。
- やること:
  1. `crates/` の下の各クレートで、`#[test]` の数と、今 CI で回っているか（ci.yml・bindings.yml・nightly）を表にする。
  2. 回っていないものを、既存のジョブ（bindings.yml の Linux のジョブ、または ci.yml の test のジョブ）に足す（ジョブを増やさず、
     キャッシュの鍵を増やさない形を先に探す。増える時間を測って票に書く）。
  3. `dev-check.yml` に、パッケージを指定する入力を足すかを決める（入力はシェルへ直接展開しない・許す名前の表で確かめる。担当の
     手直しで `crates/` の単体を回せるようにする）。
  4. 足した後に落ちる試験があれば、直すか、別の票にする。
- 受け入れ: `crates/` の下の Rust の単体が、main への push で必ず 1 回は回る。変異（B-801 の `message()` を `Display` に戻す）で
  赤になることを 1 回確かめる。

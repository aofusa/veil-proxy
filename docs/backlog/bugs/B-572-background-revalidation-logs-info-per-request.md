# B-572: stale-while-revalidate の裏の更新が、更新したエントリごとに `info!` を出す

**状態: 修正済み（2026-12-07、fix/v0120-b494-cache-stores。B-494 の作業でキャッシュの経路を読んで見つけた）**

## 事象

- `server::spawn_background_revalidation` は、裏の更新でキャッシュを更新できるたびに
  `info!("Background revalidation: cache updated for {:?}", …)` を出す。期限の切れたエントリを見つけた要求ごとに
  （同じキーの更新が動いている間を除いて）出るので、既定のログのレベルで要求に比例してログが出る。AGENTS.md のホットパス絶対規則
  （リクエストごとのログを `info!` 以上で出さない）に反する。

## 修正

- `debug!` にした（文面は同じ）。ほかの裏の更新のログ（開始・失敗・完了）は元から `debug!`。

## テスト

- ログのレベルだけの変更で、新しい試験は無い（`cargo clippy` と既存のキャッシュの試験）。

## 関連

- B-492（stale-while-revalidate・stale-if-error）

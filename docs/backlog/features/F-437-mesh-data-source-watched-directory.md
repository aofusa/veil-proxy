# F-437: メッシュ: `DataSource.watched_directory` に対応する

**状態: 次の版（2026-12-28 起票）**。起票 2026-12-28。優先度 P4（機能）。

- 場所・領域: メッシュ

## 事実

（U4-3 の票の案）`DataSource.watched_directory`: ファイルで渡された証明書を、ディレクトリの入れ替えで読み直す（istio-agent の SDS は中身を送るので当たらず、EnvoyFilter・独自の SDS だけ）= 新しい対応

## 仕分け

次の版。理由 = 新しい機能。

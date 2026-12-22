# B-764: FreeBSD の capability mode では、VDS は制御プレーンとの接続が切れたら再接続できない

**状態: 未着手（2026-12-22 起票。F-211 の 7・8 の設計の下書きで、コードの読みで見つけた。チケットだけ）**。優先度 P3。

## 見つけた所

F-211 の 7・8 の設計の下書き（2026-12-22。コードの読みだけ）。接続ブローカーの許可リスト
（`startup_connect_allowlist`。`src/config/loaded.rs`）は上流と OpenTelemetry だけで、制御プレーンの宛先が無い。gRPC の
`TcpStream::connect` は許可リストに無い先を断り、REST は `std::net` で直に接続する（capability mode では失敗する）。
`cap_enter` の前に張ったストリームは残る見込み（未確認）だが、切れたら戻れない。

## 内容

- 影響: capability mode（`[security] capsicum`）と VDS を併用すると、制御プレーンの再起動・ネットワークの瞬断の後、veil を
  再起動するまで配信が止まる（最後に適用した設定で動き続ける）。

## 案

- 案: 起動時に `[vds] servers` の宛先を許可リストに入れ、VDS の接続（gRPC・REST）を接続ブローカー経由にする
  （F-182 の形）。名前解決は capability mode の前に済ませた結果を使う（今の上流と同じ規則）。

## 確認

FreeBSD の security-e2e で、制御プレーンを落として戻すと配信が続くこと。

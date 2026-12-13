# B-660: `http2` の feature の無いビルドは、平文のリスナーを全部拒む（HTTP/1.1 だけでも）。利用者向けの文書に無い

**状態: 未着手（2026-12-13。B-607 の確かめ〈fix/v0120-startup-sandbox、`cargo test --lib --no-default-features`〉で見つけた）**

## 事象

- `http2` の無いビルド（`cargo build --no-default-features` など）は、平文のリスナー（`[server] listen_cleartext`・
  `[[listener]] tls = false`・UDS の平文）を設定の検証で拒む:
  `listener "<name>": plaintext listeners need a build with the http2 feature`（`src/config/listeners.rs` の
  `normalize_listeners`。起動の手前の `src/listener_workers.rs` の `prepare_tcp_listener` にも同じ検査）。F-260 で入った。
- 平文の接続は HTTP/1.1 と h2c をプロトコルの検出で分ける経路（`src/listener_workers.rs` の平文の接続、F-200）で受けていて、
  その経路が `http2` の feature の中にあるため。HTTP/1.1 だけの平文の待ち受けも作れない。
- `docs/guide/building.md` は `cargo build --release --no-default-features` を「Minimal build — no optional features」と書くだけで、
  平文の待ち受けができないことを書いていない（`[server]` を省いた設定〈既定は平文〉も拒まれる）。
- `cargo test --lib --no-default-features` では、平文のリスナーで設定を組む単体テスト 28 件がこの検査で落ちていた（B-607 で
  `#[cfg(feature = "http2")]` を付けた。`config::listeners::tests::plaintext_listeners_need_the_http2_feature` が今の動きを確かめる）。

## 影響

- feature を絞ってビルドする利用者（組み込み・パッケージャ）が、TLS だけの構成しか作れないことを起動して初めて知る
  （`veil -t` では分かる）。

## 案（決めること）

- `http2` の無いビルドでも、平文の HTTP/1.1 を受ける（プロトコルの検出を `http2` の外に出し、h2c の前置きは 505 または接続を閉じる）。
- または、制限を文書に書く（`building.md` の最小のビルドと `features.md`、英日）。
- どちらでも、`[server]` を省いた設定（既定の平文の待ち受け）の扱いを決める。

## 関連

- B-607（feature の前提を持つ単体テスト）・F-260（`[[listener]]`）・F-200（平文のリスナーのプロトコルの検出）

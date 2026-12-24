# B-1040: Rust 1.101.0 の clippy の `unnecessary_box_pin` で CI が赤になる

**状態: 完了（2026-12-24）**。優先度 P1（CI。全部の枝と main の clippy が赤 = 確かめに要る道具）。

- 場所・領域: ツール・試験

## 事実

GitHub のランナーの stable が 1.101.0 に上がり、新しい lint `clippy::unnecessary_box_pin` で、前から在る試験のコードが `-D warnings` で赤になった。直し = 試験の 4 か所を `std::pin::pin!` にした（製品のコードは変えていない）

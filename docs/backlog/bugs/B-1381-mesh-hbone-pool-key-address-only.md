# B-1381: メッシュ: HBONE のプールの鍵が宛先の番地だけで、TLS の設定の違う接続を共有する

**状態: 未着手（2026-12-29 起票）**。起票 2026-12-29。優先度 P3（安全性）。

- 場所・領域: メッシュ（`src/mesh/hbone.rs` の `HBONE_POOL`）

## 事実

`HBONE_POOL` の鍵は宛先（`SocketAddr`）だけなので、TLS の設定の違う 2 つのクラスタ、または同じクラスタの更新の前と後で、接続を共有する。
使われ続ける接続は切れないので、更新した TLS の指定（版の下限・信頼の根・SAN）がいつまでも効かない。istiod 1.31.1 の実物の写しの HBONE は
全部 1.3・1.3 なので、`tls_params` だけの害は今の実物では現れない。前から在る。B-1027 の独立の見直し（直す 4。コードの読み）。

## 直し方の案

[B-1380](B-1380-mesh-upstream-pool-key-tls-pointer.md)・[B-1316](B-1316-mesh-hbone-ignores-transport-socket-matches.md) と同じ関数なので、
1 単位で直す。

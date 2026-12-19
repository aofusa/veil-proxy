# B-659: セキュリティのガイドのスレッドの表と名前解決の説明が、実装と合わない

**状態: 修正済み（2026-12-13 起票。F-345 の調査〈fix/v0120-startup-sandbox〉でコードを読んで見つけ、同じ日に F-345 の文書の更新で直した）**

## 事象

- `docs/guide/security.md`（と `ja/`）の「どのスレッドがサンドボックスの中か」の表は、Landlock の外のスレッドに Proxy-Wasm のコンパイルの
  並列のプール（wasmtime の `parallel-compilation` が作る rayon のプール。最初にコンパイルしたスレッド＝起動の main か、リロード・VDS の
  スレッドが作る）を挙げていない。ファイルもネットワークも使わない（コードの読み。実行しての確かめはしていない）。
- 同じ文書は「名前解決（上流のホスト名と、ホスト名で書いた VDS のサーバ）は offload のプールで行う」と書くが、当たるのはデータプレーンと
  gRPC の VDS だけ。REST の VDS（`src/ctrl_http.rs:169-173`）・ACME の発行（`src/ctrl_http.rs` 経由）・OpenTelemetry の送り手
  （`src/otel.rs:319`）は自分のスレッド（Landlock の外）で引き、ヘルスチェックは全体の ruleset の中で自分で引く（`src/upstream.rs:154`）。

## 影響

- 文書だけ。Landlock の許可を絞る利用者が、名前解決のファイルの要否を誤って判断し得る（外のスレッドは許可に関係なく引ける）。

## 案

- 表に「Proxy-Wasm のコンパイルのプール」を足し、名前解決の文を「データプレーン・gRPC の VDS・ヘルスチェックは Landlock の中で引くので
  名前解決のファイルが要る。REST の VDS・ACME・OpenTelemetry は外で引く」に直す（英日）。

## 関連

- F-345・B-514・B-219

## 修正（2026-12-13）

- `docs/guide/security.md`（と `ja/`）のスレッドの表に、Proxy-Wasm のコンパイルのプール（外。ファイルを使わない）を足した。F-345 で VDS と
  ACME の発行の通信のスレッドが「ファイルを何も開けない」の行へ移り、ファイルの手伝い（`veil-vds-files`・`veil-acme-files`）が外の行に入った。
- 名前解決の段落を、実装に合わせて書き直した: 上流・VDS のサーバ・ACME のディレクトリ（ホスト名で書いたとき）は offload のプール、
  ヘルスチェックは自分のスレッドで、どちらも Landlock の中なので名前解決のファイルが要る。OpenTelemetry の送り手は外で引く。F-345 で
  REST の VDS と ACME の名前解決を offload のプールへ移したので、案にあった「REST の VDS・ACME は外で引く」は書かず、プールで引くことにした
  （`src/ctrl_http.rs` の `resolve`）。
- `docs/guide/acme.md`・`vds.md`（英日）の「発行のスレッド・VDS のスレッドは Landlock の外」の文も合わせて直した。


# B-704: Istio の既定の構成で、サイドカーの mTLS が全部失敗する（istio-agent の `ROOTCA` の空の失効リストを拒否していた）

**状態: 修正済み（2026-12-20、fix/v0120-mesh-crl。[F-377](../features/F-377-mesh-certificate-revocation-lists.md)・
[B-705](B-705-mesh-tls-resumption-skips-new-trust.md) と一緒。v0.11.0 から）**

## 事象

- istio-agent（pilot-agent の SDS。1.31.1 で確かめた。`security/pkg/nodeagent/sds/sdsservice.go` の `toEnvoySecret`）は、
  `/var/run/secrets/istio/crl/ca-crl.pem` が在れば（`isCrlFileProvided` は `os.Stat` だけ）、`ROOTCA` の秘密の検証コンテキストに
  `crl: {filename: "/var/run/secrets/istio/crl/ca-crl.pem"}` を付ける。istiod の `PILOT_ENABLE_CA_CRL`（既定で有効）の下では、
  サイドカーの注入が ConfigMap `istio-ca-crl` をこのパスへマウントする（`src/mesh/envoy/testdata/istio_bootstrap.json` の
  `sidecar.istio.io/status` の `volumes` に `istio-ca-crl` がある）。プラグインした CA に失効リストが無ければ、ファイルは空。
- [B-323](B-323-mesh-tls-policy-gaps.md)（v0.11.0、8d92a342）は、失効リストを黙って捨てないように、`crl` を持つ検証コンテキスト
  （xDS の TLS コンテキストと SDS の秘密）を中身を見ずに全部拒否（NACK）した。そのため `ROOTCA` の秘密が拒否され、信頼アンカーが
  入らない。受け側（クライアント証明書の検証）も送り側（上流のサーバ証明書の検証）も、信頼アンカーの名前を引けずに
  `UnknownIssuer` で失敗する。
- ポッドは ready のまま（`/ready` は SDS の秘密を見ない。[B-706](B-706-mesh-ready-without-sds-secrets.md)）なので、Kubernetes は
  流量を送り続け、STRICT の受け口は全部の接続を断り、ISTIO_MUTUAL の上流への接続は全部失敗する。
- 見つかった経緯: クラスタ（Istio 1.31.1）で動かして初めて見つかった。単体の試験も istiod のフィクスチャの試験
  （`tests/mesh_istio_fixtures.rs`）も、xDS の変換だけを確かめ、istio-agent が送る形の SDS の秘密を通していなかった。

## 影響

- **v0.11.0 の Istio のサイドカー（veil を Envoy の代わりに使う構成）は、Istio の既定のインストールで mTLS を完了できない。**
  Linkerd（信頼アンカーは起動の設定から読む）と、`crl` を送らない構成（CRL の ConfigMap を使わない Istio）は当たらない。

## 修正

- `crl` を拒否しない（`translate::reject_unsupported_validation` から外した）。空・空白だけの内容は失効リストなし（`crl` が
  無いのと同じ）で、信頼アンカーの検証器も送り側の検証の関数も、失効リストを扱う前と同じものを使う（データプレーンの命令は
  変わらない）。中身のある失効リストは検査する（F-377）。
- SDS の応答の適用を `envoy::sds::apply_response` に切り出した（SDS のスレッドと試験が同じ経路を通る）。拒否した秘密は
  警告のログ（`[sds] secret … rejected`）にも出す（以前は NACK だけ）。

## 試験

- `mesh::envoy::sds::tests::sds_rootca_with_istio_agent_crl_file`: istio-agent の形の `ROOTCA`（インラインの信頼アンカーと
  `crl.filename`）を、空のファイル・空白だけのファイル・無いファイル・壊れたファイル・環境変数で送る。受ける・受ける・断る・
  断る・断るで、受けた後は信頼アンカーが入り、断った後は前の信頼アンカーと失効リストが残る。
- `tests/mesh_istio_fixtures.rs` の `agent_secrets::istio_agent_rootca_with_crl_file_drives_mtls`: istiod のフィクスチャを
  変換した受け口（whoami の `virtualInbound` の 80）とクラスタ（client の `outbound|80||whoami.demo…`）に、istio-agent の形の
  `default` と `ROOTCA`（ConfigMap と同じ形のシンボリックリンクの下の空の `ca-crl.pem`）を当て、両方向で mTLS のハンドシェイクが
  通ることを確かめる（クラスタ無しの退行の見張り）。続けて失効リストで失効させ（F-377）、空に戻す。
- `mesh::xds::translate::tests::crl_placement_in_tls_contexts`・`crl_sources_follow_envoy`（空の `crl` を受ける）。
- 戻した証拠: `reject_unsupported_validation` の拒否を戻した木（変異 M1。土台と同じ拒否）で、`sds_rootca_with_istio_agent_crl_file`・
  フィクスチャの試験・`crl_placement_in_tls_contexts` が落ちる（F-377 の「試験」）。

## クラスタでの確かめ

- GitHub の実行 50630560834 のジョブ `mesh E2E on kind (istio)`（integ/v0120-crl 2bdbbce1。kind・Istio 1.31.1 の既定の
  インストール）: 回避なしで成功（`veil all` 87 件・`mixed smoke` 26 件。イメージのビルドの中のサイドカーの feature の組の
  単体試験 1,366 件）。最初の実行（F-376、main 267c8358 のコード）で全部の mTLS が落ちたのと同じ台本で、istio-agent の既定の
  `ROOTCA`（空の `ca-crl.pem`）のまま通った。同じ実行の ci・bindings も成功。

## 再発の防止

- [docs/dev/workflow-and-testing.md](../../dev/workflow-and-testing.md)・[docs/dev/protocols-and-proxy.md](../../dev/protocols-and-proxy.md):
  検査しない設定を「黙って捨てずに拒否する」ときは、制御プレーンが既定で送る形を拒否しないかを確かめる。メッシュの TLS・SDS の
  変更は、istio-agent の形の秘密を当ててハンドシェイクする試験（`agent_secrets`）を通す。

## 関連

- [B-323](B-323-mesh-tls-policy-gaps.md)・[F-377](../features/F-377-mesh-certificate-revocation-lists.md)・
  [B-705](B-705-mesh-tls-resumption-skips-new-trust.md)・[B-706](B-706-mesh-ready-without-sds-secrets.md)

# B-706: 参照する SDS の秘密が拒否された・まだ届いていないのに、Istio のサイドカーが ready を返す

**状態: 修正済み（2026-12-21、fix/v0120-mesh3。参照ごとの `initial_fetch_timeout` まで秘密を待ってから LIVE にする。拒否した
秘密は届いていないものとして待つ〈Envoy とわざと違える〉。起票は 2026-12-20、[B-704](B-704-istio-rootca-empty-crl-rejected.md) の
調べのコードの読み）**

## 事象

- Envoy として動く veil の準備の判定（管理の `/ready` と `/stats` の `server.state`。pilot-agent の準備確認〈15021 の
  `/healthz/ready`〉が読む）は、LDS と CDS が届いた（`state::ready`）こととワーカーが動いていること
  （`stats::WORKERS_STARTED`）だけを見ていた（`mesh::admin` の `/ready`、`stats::envoy_stats_text` の `server.state`）。
  受け口・クラスタが参照する SDS の秘密（サイドカーの `default`・`ROOTCA`、ゲートウェイの `credentialName`）が届いたかは見なかった。
- そのため、SDS の秘密が拒否された（B-704 の `ROOTCA`）・まだ届いていない（起動の直後に pilot-agent の SDS が遅れた）間も ready に
  なり、Kubernetes はポッドへ流量を送った。受け側は証明書（`default`）か信頼アンカー（`ROOTCA`）を引けずに全部のハンドシェイクを
  断り、送り側の mTLS も失敗する。B-704 では、これが「ポッドは ready なのに mTLS が全部失敗する」に見えた。
- Linkerd（`linkerd::admin` の `/ready`）は身元の証明書を受け取るまで ready にしない（`identity::READY`）ので当たらない（変えていない）。

## Envoy の振る舞い（参照だけ）

- SDS の秘密に依存するリスナーとクラスタは、その秘密が届くまで warming のまま（初期化の対象〈init target〉を待つ）で、サーバの
  初期化が終わるまで `server.state` は LIVE にならない。待つのは参照の `sds_config`（ConfigSource）の `initial_fetch_timeout`
  まで（無ければ 15 秒、0 は上限なし。Envoy の文書の ConfigSource）。一度 LIVE になったら戻らない。
- 拒否した秘密: `source/common/secret/sds_api.cc` の `SdsApi::onConfigUpdateFailed` は「悪い設定でも起動を続ける」として初期化の
  対象を ready にする（秘密は無いまま warming が終わる）。

## istiod が送る上限（確かめ）

- サイドカーの `default`・`ROOTCA`: `tests/fixtures/istio/1.31.1` の client・whoami の全部の参照（受け口・クラスタ）が
  `sds_config.initial_fetch_timeout` を 0 秒（値のある 0）で持つ（protobuf を読み手で解いて数え、試験
  `istio_sidecar_secret_references_wait_without_a_bound` で固定した）。上限なしで待つ。
- ゲートウェイの `credentialName`: フィクスチャにゲートウェイは無い。Istio の `pilot/pkg/security/model/authentication.go` の
  `SDSAdsConfig`（`ConstructSdsSecretConfigForCredential` の ADS の経路で使う）は `InitialFetchTimeout` をわざと付けない（コメント:
  無い Kubernetes の秘密でリスナー・クラスタを止めないため）。付いていなければ 15 秒で待つのをやめる。実物（E2E のゲートウェイが
  受け取る応答）では確かめていない（下の「E2E」）。

## 直し方

- `xds::proto::SdsSecretConfig` の `sds_config`（`ConfigSource` の `initial_fetch_timeout` だけ）を読む。
- 変換（`translate::common_tls`）は参照した秘密を `sds::reference` に渡す（購読に足すのは今と同じ）。ADS の適用
  （`ads::apply_clusters`・`apply_listeners`）は 1 つの資源の変換を `sds::collect_refs` で包み、**受け入れた**資源の参照（秘密の名前と
  待つ上限）だけを `sds::set_refs` に渡す。拒否した版の参照は渡さない（前の版の参照のまま。Envoy でも作られない資源は待たない）。
  消えた資源の参照は外す。
- 準備の判定（`sds::Warmup`。制御のスレッドと管理の API だけ）: 全部の参照が、秘密が届いた（どの版でも 1 度受け入れた）か、
  (名前, 上限) の参照が最初に現れてから上限を過ぎたかで、LDS・CDS とワーカーの条件も揃えば LIVE。同じ秘密を上限の違う参照が
  すれば、上限の無い方が決める（資源ごとに待つ Envoy と同じ結果）。上限を過ぎて待つのをやめた秘密があれば、LIVE になるときに
  1 回だけ名前を挙げて警告する。LIVE は戻らない（以後は錠を取らずに `AtomicBool` を読むだけ。覚えた参照も捨てる）。
- 拒否した秘密は届いていないもの（**Envoy とわざと違える**）: 同じ上限で待ち続け、参照された・拒否した・まだ受け入れていない
  秘密を、名前ごとに 1 回、名前と理由の誤りの行（`error`）に書く。理由: Envoy が受け入れるものを置き換えのデータプレーンが拒否
  したとき、その秘密を使うハンドシェイクが全部失敗するポッドを ready にすると、流量を受けて全部失敗する（B-704 の形）。準備できて
  いないままにして、展開の最初のポッドで止める。失効リストのファイルが直って見張り（`poll_crl_files`）が拒否した秘密を入れた
  ときも、届いたものにする。
- `/ready`・`server.state`・`server.live`・`/server_info` の `state`・Prometheus の `envoy_server_live` は同じ判定
  （`MeshState::live`）を読む。`/server_info` は前は LDS・CDS だけを見ていた（ワーカーを見ていなかった）ので、`server.state` と
  揃った。
- 秘密を参照しない構成（平文だけ）は、前と同じ時点で LIVE になる（参照が無ければ LDS・CDS とワーカーだけで決まる）。
- 費用: 制御のスレッド（xDS・SDS）と管理の API だけ。データプレーンは見ない。

## 試験

- `mesh::envoy::sds::tests` の `warmup_*`（時計は呼び手が渡す）: 参照ごとの上限の読み（無い・0・負・値）、届くまで待つ（上限
  なしは 1 年でも待つ）、参照の前に届いた秘密は待たない、上限を過ぎたら準備ができて待つのをやめた名前を返す（その時だけ）、上限は
  最初の参照から数える、同じ秘密の上限の無い参照が決める・消えた資源は待たない・空の参照に替わった資源は待たない、拒否は届いて
  いないもの（上限なしは受け入れるまで、上限ありは同じ上限で。誤りは名前ごとに 1 回。受け入れた後の拒否は届いたまま）、0 秒の
  参照と拒否した秘密は 10 年でも準備ができない、参照の無い構成は他の条件だけで準備ができる、一度準備ができたら戻らない、変換 1 つ
  の参照を集める（外では集めない・入れ子は外側へ戻す）。
- `mesh::xds::ads::tests::ads_passes_secret_references_of_accepted_resources_to_the_readiness`: 受け入れた版の参照だけを渡し、
  拒否した版は前の参照のまま、拒否した新しい資源は待たない、消えた資源の参照を外す。
- フィクスチャ（`tests/mesh_istio_fixtures.rs` の `istio_sidecar_secret_references_wait_without_a_bound`）: istiod の
  client・whoami の参照は `default`・`ROOTCA` の上限なしだけで、受け口とクラスタの両方にある。

## E2E

- 「秘密の前に ready にならない」は足していない。秘密はポッドの中の pilot-agent が UDS で返し、LDS・CDS は istiod から届くので、
  kind の E2E では秘密だけを遅らせる・拒否させる手が無い（本家の pilot-agent・istio-agent には手を入れない。メッシュ全体の失効
  リストの ConfigMap を壊せば拒否は起こせるが、同じクラスタの他の確かめの mTLS も全部壊す）。前のコードでも新しいコードでも、
  秘密がふつうに届く E2E では同じように ready になるので、ready の確かめでは見分けられない。
- ゲートウェイの `credentialName` の上限（付かない＝15 秒）を実物で確かめるなら、`tools/k8s/mesh-fixtures.sh` にゲートウェイを
  足して応答を保存し、フィクスチャの試験で読むのが安い（このチケットではしていない）。

## 受け入れ条件

- `ROOTCA`（か `default`）が届くまで `/ready` は 503、`server.state` は LIVE 以外。届いたら 200。上限を過ぎたら 200 と警告。
- SDS の秘密を参照しない構成（平文だけ）は、今と同じ時点で ready になる。

## 関連

- [B-704](B-704-istio-rootca-empty-crl-rejected.md)・[F-377](../features/F-377-mesh-certificate-revocation-lists.md)

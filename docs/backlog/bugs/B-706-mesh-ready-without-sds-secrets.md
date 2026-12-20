# B-706: 参照する SDS の秘密が拒否された・まだ届いていないのに、Istio のサイドカーが ready を返す

**状態: 未着手（2026-12-20 起票。[B-704](B-704-istio-rootca-empty-crl-rejected.md) の調べで、コードの読みで見つけた。チケットだけ）**

## 事象

- Envoy として動く veil の準備の判定（管理の `/ready` と `/stats` の `server.state`。pilot-agent の準備確認〈15021 の
  `/healthz/ready`〉が読む）は、LDS と CDS が届いた（`state::ready`）こととワーカーが動いていること
  （`stats::WORKERS_STARTED`）だけを見る（`mesh::admin` の `/ready`、`stats::envoy_stats_text` の `server.state`）。
  受け口・クラスタが参照する SDS の秘密（サイドカーの `default`・`ROOTCA`、ゲートウェイの `credentialName`）が届いたかは見ない。
- そのため、SDS の秘密が拒否された（B-704 の `ROOTCA`）・まだ届いていない（起動の直後に pilot-agent の SDS が遅れた）間も ready に
  なり、Kubernetes はポッドへ流量を送る。受け側は証明書（`default`）か信頼アンカー（`ROOTCA`）を引けずに全部のハンドシェイクを断り、
  送り側の mTLS も失敗する。B-704 では、これが「ポッドは ready なのに mTLS が全部失敗する」に見えた。
- Linkerd（`linkerd::admin` の `/ready`）は身元の証明書を受け取るまで ready にしない（`identity::READY`）ので当たらない。

## Envoy の振る舞い

- Envoy では、SDS の秘密に依存するリスナーとクラスタは、その秘密が届くまで warming のままで（初期化の対象〈init target〉を
  待つ）、リスナーのポートは開かず、クラスタは使われない（Envoy の文書の「Secret discovery service」: リモートの SDS で取る
  リスナーのサーバ証明書は、取るまで active にならずポートを開かない。クラスタのクライアント証明書も同じ）。サーバの初期化は
  リスナーが待ち受けを始める前に終わる必要があり、その間 `server.state` は LIVE にならない。
- 待つのは `initial_fetch_timeout`（ConfigSource の既定は 15 秒）まで（Envoy の文書の ConfigSource の `initial_fetch_timeout`）。
- 拒否した秘密: Envoy の `source/common/secret/sds_api.cc` の `SdsApi::onConfigUpdateFailed` は「悪い設定でも起動を続ける」として
  初期化の対象を ready にする（秘密は無いまま warming が終わる）。拒否で warming を続けるわけではない。ここを Envoy に合わせるか、
  veil は拒否のときも ready にしない（B-704 のような全部の失敗を流量の前に止める）かは、作業のときに決める。

## 案

- `state` に「受け口・クラスタが参照する SDS の秘密の名前」の集合を持ち（変換が `sds::want` するときに足す）、`identity` に名前が
  入るまで `ready` を偽にする。`initial_fetch_timeout` と同じく、待つ上限（15 秒）を持つ（上限の後は ready にして警告を出す）。
- 拒否の扱いは上の「拒否した秘密」で決める。
- 費用: 制御のスレッドと管理の API だけ（データプレーンに載せない）。

## 受け入れ条件

- `ROOTCA`（か `default`）が届くまで `/ready` は 503、`server.state` は LIVE 以外。届いたら 200。上限を過ぎたら 200 と警告。
- SDS の秘密を参照しない構成（平文だけ）は、今と同じ時点で ready になる。

## 関連

- [B-704](B-704-istio-rootca-empty-crl-rejected.md)・[F-377](../features/F-377-mesh-certificate-revocation-lists.md)

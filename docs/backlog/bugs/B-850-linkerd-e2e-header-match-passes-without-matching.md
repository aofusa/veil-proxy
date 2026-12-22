# B-850: Linkerd の E2E の「HTTPRoute header match」は、2 つの規則がどちらも whoami-b 行きで、ヘッダ一致が効かなくても通る

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 事象（[B-848](B-848-mesh-e2e-httproute-default-race.md) の担当の読み。2026-12-22）: `tools/k8s/linkerd-e2e.sh` の tasks の
  「HTTPRoute header match」は、ヘッダ一致の規則も既定の規則（重み 0/100）も whoami-b へ送るので、ヘッダ一致が効かなくても通る。
- 直す時は、ヘッダ一致の規則と既定の規則の行き先を分け、B-848 と同じ形（性質そのもので収束を待つ）で確かめる。

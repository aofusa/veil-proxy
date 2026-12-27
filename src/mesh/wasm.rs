//! Istio の WasmPlugin を veil の Proxy-Wasm で動かす（F-222 #7）。
//!
//! - istiod は WasmPlugin を HCM の HTTP フィルタ（`config_discovery`）として配り、本体は ECDS
//!   （`TypedExtensionConfig`）で届く。pilot-agent の xDS プロキシが `vm_config.code.remote`（OCI・HTTP）を
//!   取得してローカルのファイルに書き換え、取得に失敗したら（`failStrategy` に従い）拒否の RBAC か何もしない
//!   フィルタに差し替える。veil はローカルのファイルだけを読む。
//! - プラグインごとに Proxy-Wasm のエンジン（`crate::wasm::FilterEngine`）を 1 つ作り、ECDS の更新で作り直す。
//!   要求ヘッダ（`proxy_on_request_headers`）と応答ヘッダ（`proxy_on_response_headers`）の段で呼ぶ。応答ヘッダの段は、
//!   上流の応答のほか、要求の段を通った後にメッシュが作ったローカル応答・フィルタのローカル応答でも呼ぶ（Envoy と同じく
//!   ローカル応答もフィルタの並びを通る。[`on_local_reply`]）。
//! - 要求ごとの費用は Wasm フィルタがある HCM だけに掛かる（無い HCM は `Ran` が空のまま）。
//! - `response.code_details`（B-564・B-646）: 応答の段の context に応答の出どころを見せる。上流の応答は `via_upstream`、
//!   プラグインのローカル応答はその details、メッシュが作った応答は `reply_details` の値。要求の段では無い。値は要求の状態
//!   （`RequestSessions`）に持ち、それを読めるフィルタが要求の段を通ったときだけ作る。メッシュのモジュールはインスタンスを
//!   使い回さない（`instance_reuse` が偽）ので、要求の状態を渡しても段ごとに新しい context のまま（段をまたぐ context は F-348）。

use super::httpcore::ResponseFlag;
use super::l7::{LocalReply, ReqParts};
use crate::wasm::{
    attr_group, code_details, CodeDetails, FilterEngine, FilterResult, ModuleCapabilities,
    ModuleConfig, RequestSessions, WasmConfig,
};
use crate::wasm_plugin_config::{ModuleRef, PluginConfiguration, WasmModules};
use bytes::Bytes;
use std::rc::Rc;
use std::sync::Arc;

/// 1 つの WasmPlugin（ECDS の 1 リソース）。
pub struct MeshWasm {
    pub name: String,
    engine: Arc<FilterEngine>,
    modules: Arc<crate::wasm_plugin_config::ModuleList>,
    /// `response.code_details` を読める（`allowed_properties`。Istio のプラグインは全部を読める）
    reads_details: bool,
}

impl std::fmt::Debug for MeshWasm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeshWasm")
            .field("name", &self.name)
            .finish()
    }
}

/// 要求の段で通った Wasm フィルタ（応答の段で逆順に呼ぶ）と、応答の出どころを運ぶ要求の状態。
#[derive(Default)]
pub struct Ran {
    filters: Vec<Arc<MeshWasm>>,
    /// 応答の出どころ（`response.code_details`）とプラグインのローカル応答の details を運ぶ要求の状態。それを読めるフィルタが
    /// 要求の段を通ったときだけ作る（読めるフィルタの無い要求は確保も保存もしない）。属性の群は DETAILS だけ（ほかの群の
    /// 値は今までどおり作らない。B-646）。`proxy_on_log` はまだ呼ばない（F-348）ので「ログの段を呼んだ」にしておき、
    /// ローカル応答でエンジンがログの段を走らせないようにする
    sessions: Option<Rc<RequestSessions>>,
}

impl Ran {
    /// 要求の段で通ったフィルタが無い
    pub fn is_empty(&self) -> bool {
        self.filters.is_empty()
    }

    /// `w` の要求の段に渡すモジュールの並び（`w` が応答の出どころを読めるなら、要求の状態をここで作る）
    fn request_modules(&mut self, w: &MeshWasm) -> WasmModules {
        if self.sessions.is_none() && w.reads_details {
            let s = RequestSessions::take();
            s.set_attrs(attr_group::DETAILS);
            s.set_logged();
            self.sessions = Some(s);
        }
        self.modules(w)
    }

    /// `w` に渡すモジュールの並び（要求の状態があればそれを付ける）
    fn modules(&self, w: &MeshWasm) -> WasmModules {
        match &self.sessions {
            Some(s) => WasmModules::with_sessions(w.modules.clone(), s.clone()),
            None => WasmModules::shared(w.modules.clone()),
        }
    }

    /// 要求の段のローカル応答がフィルタ自身のもの（`failure_policy` で断ったものでない）。要求の状態が無ければ分からない
    /// ので偽（そのフィルタは応答の段に呼ばない）
    fn replied_by_filter(&self) -> bool {
        self.sessions.as_ref().is_some_and(|s| {
            !matches!(s.code_details(), Some(CodeDetails::Static(d)) if d == code_details::WASM_FAIL_STREAM)
        })
    }

    /// 応答の段に入る応答の出どころを置く（ほかの値〈プラグインのローカル応答の details・失敗の `wasm_fail_stream`〉が
    /// 先に置かれていれば変えない）
    fn set_origin(&self, details: &'static str) {
        if let Some(s) = &self.sessions {
            s.set_code_details_if_unset(details);
        }
    }
}

impl Drop for Ran {
    fn drop(&mut self) {
        if let Some(s) = self.sessions.take() {
            RequestSessions::give_back(s);
        }
    }
}

/// Istio のプラグインに渡す権限（Envoy の Wasm には権限の制限が無い。外部呼び出しはメッシュのクラスタに
/// 解決できないので許さない）。
fn capabilities() -> ModuleCapabilities {
    let mut c = crate::wasm::CapabilityPreset::Extended.to_capabilities();
    c.allow_http_calls = false;
    c
}

/// プラグインを読み込む（ECDS の適用時。xDS のスレッドで呼ぶ）。
pub fn load(
    name: &str,
    path: &str,
    root_id: &str,
    configuration: Vec<u8>,
    failure_policy: crate::wasm::FailurePolicy,
) -> Result<MeshWasm, String> {
    let module = ModuleConfig {
        name: name.to_string(),
        path: path.to_string(),
        configuration: PluginConfiguration::Raw(
            String::from_utf8_lossy(&configuration).into_owned(),
        ),
        capabilities: capabilities(),
        // 空の root_id は未設定と同じ（`plugin_root_id` は空の文字列。C++ SDK は空の名前で登録したファクトリを引く）
        root_id: Some(root_id.to_string()),
        failure_policy: Some(failure_policy),
        ..Default::default()
    };
    // Envoy の Wasm にはメモリの上限が無い（C++ SDK の emscripten 製は最小で 16MB を要求する）。
    // プーリングアロケータは 1 スロットごとに仮想アドレスを予約するだけなので、上限を大きめにする
    let mut defaults = crate::wasm::WasmDefaults::default();
    defaults.pooling.max_memory_size = 256 * 1024 * 1024;
    let cfg = WasmConfig {
        enabled: true,
        defaults,
        modules: vec![module],
        interpreter: false,
        grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
        http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
        http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
        shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
        metering: Default::default(),
    };
    let engine = FilterEngine::new(&cfg).map_err(|e| format!("wasm plugin {}: {:#}", name, e))?;
    engine
        .validate()
        .map_err(|e| format!("wasm plugin {}: {:#}", name, e))?;
    Ok(MeshWasm {
        name: name.to_string(),
        engine: Arc::new(engine),
        modules: Arc::new(crate::wasm_plugin_config::ModuleList::new(vec![
            ModuleRef::from_name(name),
        ])),
        reads_details: capabilities().attr_groups() & attr_group::DETAILS != 0,
    })
}

/// 要求ヘッダの段。ヘッダ（疑似ヘッダを含む）の変更を `rq` に戻し、`w` を `ran` に足す。プラグインのローカル応答は
/// `Err`（その details は要求の状態に置かれている）。
pub async fn on_request(
    w: &Arc<MeshWasm>,
    peer: std::net::IpAddr,
    rq: &mut ReqParts<'_>,
    ran: &mut Ran,
) -> Result<(), LocalReply> {
    let mut hv: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(rq.headers.len() + 4);
    hv.push((b":method".to_vec(), rq.method.to_vec()));
    hv.push((b":path".to_vec(), rq.path.to_vec()));
    hv.push((b":authority".to_vec(), rq.authority.to_vec()));
    hv.push((b":scheme".to_vec(), rq.scheme.to_vec()));
    for (k, v) in rq.headers.iter() {
        hv.push((k.to_vec(), v.to_vec()));
    }
    let path: Arc<str> = Arc::from(String::from_utf8_lossy(rq.path).as_ref());
    let method: Arc<str> = Arc::from(String::from_utf8_lossy(rq.method).as_ref());
    let ip: Arc<str> = Arc::from(peer.to_string());
    let modules = ran.request_modules(w);
    let r = w
        .engine
        .on_request_headers_with_modules_async(&modules, path, method, hv, ip, rq.eos)
        .await;
    match r {
        FilterResult::Continue { headers, .. } => {
            rq.headers.clear();
            for (k, v) in headers {
                match k.as_slice() {
                    b":method" => *rq.method = Bytes::from(v),
                    b":path" => *rq.path = Bytes::from(v),
                    b":authority" => *rq.authority = Bytes::from(v),
                    b":scheme" => {}
                    _ => rq.headers.push((Bytes::from(k), Bytes::from(v))),
                }
            }
            ran.filters.push(w.clone());
            Ok(())
        }
        FilterResult::LocalResponse(resp) => {
            // Envoy と同じく、要求の段でローカル応答を返したフィルタ自身もその応答の応答ヘッダの段を見る。失敗で断った
            // ときは呼ばない（Envoy v1.36.0 の `Context::encodeHeaders` の `failure_local_reply_sent_`）
            if ran.replied_by_filter() {
                ran.filters.push(w.clone());
            }
            Err(local_reply(resp))
        }
    }
}

/// 上流の応答の応答ヘッダの段（逆順）。プラグインのローカル応答は `Err`（上流の応答の代わりに返す。B-300）。`Ok` の値は、
/// プラグインが `connection: close` を書いて応答の後に閉じるよう求めたか（B-746）
pub async fn on_response(
    ran: &Ran,
    status: u16,
    headers: &mut Vec<(Bytes, Bytes)>,
) -> Result<bool, LocalReply> {
    ran.set_origin(code_details::VIA_UPSTREAM);
    response_phase(ran, status, headers).await
}

/// メッシュが作った応答（認可の拒否・ルートが無い・使える上流が無い・時間切れ等）と、後のフィルタのローカル応答を、要求の
/// 段を終えたフィルタの応答ヘッダの段に通す（逆順。Envoy v1.36.0 はローカル応答もエンコーダの並びに通し〈`source/common/http/
/// filter_manager.cc` の `sendLocalReplyViaFilterChain`〉、Wasm のフィルタは要求の段を通っていれば呼ぶ〈`source/extensions/
/// common/wasm/context.cc` の `Context::encodeHeaders`〉）。フィルタが見る `response.code_details` は、プラグインのローカル
/// 応答ならその details、メッシュが作った応答なら `reply_details` の値。プラグインが応答ヘッダの段でローカル応答を返したら、
/// それに替える（応答のフラグ〈アクセスログ・メトリクス〉は元のまま）。フィルタは書き手が付けるヘッダ（`complete`）も
/// 見て替え・消せる（通した応答は `complete_headers` を立てて返す。`content-length` だけは書き手が本文から決め直す）。
/// `is_grpc` はクライアントへ gRPC の形（200 と `grpc-status`）で返すか。`forwarding` は上流へ転送する段で作った応答か
/// （`reply_details`）
pub async fn on_local_reply(
    ran: &Ran,
    mut lr: LocalReply,
    is_grpc: bool,
    forwarding: bool,
) -> LocalReply {
    if ran.is_empty() {
        return lr;
    }
    ran.set_origin(reply_details(&lr, forwarding));
    let status = if is_grpc && lr.grpc_status.is_some() {
        200
    } else {
        lr.status
    };
    complete(&mut lr, is_grpc);
    match response_phase(ran, status, &mut lr.headers).await {
        Ok(close) => {
            lr.close |= close;
            lr
        }
        Err(mut replaced) => {
            replaced.flag = lr.flag;
            replaced
        }
    }
}

/// ローカル応答のヘッダに、書き手がふだん付ける枠のヘッダを Envoy のローカル応答（`Utility::sendLocalReply`）と同じく
/// 置き換えて置き、`complete_headers` を立てる（書き手はもう足さない。B-646）。`server`・`date` は並びの後で書き手が足す
/// ので置かない。
///
/// - `content-length`: 本文の大きさに置き換える（1xx・204・304 は消す。[`super::httpcore::local_content_length`]）。書き手は
///   送る本文からもう一度決めるので、フィルタが消しても替えても枠付けは変わらない（B-646 の第 6 段）。
/// - `content-type`: 本文があって無いときだけ `text/plain`（プラグインの応答の `content-type` は残す）。
/// - gRPC の形（`is_grpc` で `grpc_status` がある）: `content-type: application/grpc`・`grpc-status`・（本文があれば）
///   `grpc-message` を置き換える。`content-length` は消す（書き手が決める）。
// B-646 の第 6 段: 以前は名前を見ずに足したので、`content-type` を付けたプラグインのローカル応答は `content-type` が 2 つ
// （`content-length` を付けていればそれも 2 つ）で届いた
fn complete(lr: &mut LocalReply, is_grpc: bool) {
    let h = &mut lr.headers;
    if let Some(g) = lr.grpc_status.filter(|_| is_grpc) {
        set_header(h, b"content-type", Bytes::from_static(b"application/grpc"));
        let mut it = itoa::Buffer::new();
        set_header(
            h,
            b"grpc-status",
            Bytes::copy_from_slice(it.format(g).as_bytes()),
        );
        if !lr.body.is_empty() {
            set_header(h, b"grpc-message", lr.body.clone());
        }
        h.retain(|(k, _)| !k.eq_ignore_ascii_case(b"content-length"));
    } else {
        match super::httpcore::local_content_length(lr.status, lr.body.len()) {
            Some(n) => {
                let mut it = itoa::Buffer::new();
                set_header(
                    h,
                    b"content-length",
                    Bytes::copy_from_slice(it.format(n).as_bytes()),
                );
                if n > 0
                    && !h
                        .iter()
                        .any(|(k, _)| k.eq_ignore_ascii_case(b"content-type"))
                {
                    h.push((
                        Bytes::from_static(b"content-type"),
                        Bytes::from_static(b"text/plain"),
                    ));
                }
            }
            None => h.retain(|(k, _)| !k.eq_ignore_ascii_case(b"content-length")),
        }
    }
    lr.complete_headers = true;
}

/// 名前 `name` のヘッダを全部消して 1 つ置く（大文字と小文字を区別しない）
fn set_header(h: &mut Vec<(Bytes, Bytes)>, name: &'static [u8], value: Bytes) {
    h.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    h.push((Bytes::from_static(name), value));
}

/// 0.11 までの `response.code_details` の値（通常の経路に同じ種類の応答が無いメッシュの応答だけに使う。B-646）
const VEIL_PROXY_DETAILS: &str = "via veil-proxy";

/// メッシュが作ったローカル応答の `response.code_details`（B-646）。
///
/// - フラグのある応答（認可の拒否・ルートが無い・使える上流が無い・繋がらない・時間切れ・フォルト等）は、アクセスログの
///   `%RESPONSE_CODE_DETAILS%` と同じ値（[`super::l7::code_details`]。Envoy の値）。
/// - フラグの無い応答: 転送の段（`forwarding`）のものは上流の応答が壊れていた 502・下流の要求の本文の誤りの 400 で、通常の
///   経路の veil 自身の応答と同じくステータスから選ぶ（`for_own_response`）。ルートを選ぶ段のもの（ルートの直接の応答・
///   リダイレクト・CORS のプリフライト）は `direct_response`（アクセスログと同じ。ステータスが 503 等でも）。
/// - 下流のプロトコルの誤り（パスの正規化・本文のフレーミングの 400）は、通常の経路の veil 自身の 400 と同じ `direct_response`。
/// - ECDS の設定が届いていない 500 は、通常の経路に同じ種類の応答が無いので 0.11 の値（Envoy v1.36.0 の
///   `MissingConfigFilter` は空の details）。
///
/// プラグインのローカル応答（フラグ無し）は、その details が先に置かれているので、この値は使われない
fn reply_details(lr: &LocalReply, forwarding: bool) -> &'static str {
    match lr.flag {
        ResponseFlag::None if forwarding => {
            code_details::for_own_response(lr.status).unwrap_or(code_details::DIRECT_RESPONSE)
        }
        ResponseFlag::None | ResponseFlag::DownstreamProtocolError => code_details::DIRECT_RESPONSE,
        ResponseFlag::NoFilterConfigFound => VEIL_PROXY_DETAILS,
        flag => super::l7::code_details(flag, false),
    }
}

/// 応答ヘッダの段（逆順）。プラグインのローカル応答は `Err`、`Ok` の値はプラグインが閉じるよう求めたか
async fn response_phase(
    ran: &Ran,
    status: u16,
    headers: &mut Vec<(Bytes, Bytes)>,
) -> Result<bool, LocalReply> {
    for w in ran.filters.iter().rev() {
        let hv: Vec<(Vec<u8>, Vec<u8>)> = headers
            .iter()
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect();
        let r = w
            .engine
            .on_response_headers_with_modules_async(&ran.modules(w), status, hv, false)
            .await;
        match r {
            FilterResult::Continue { headers: h, .. } => {
                headers.clear();
                headers.extend(
                    h.into_iter()
                        .filter(|(k, _)| !k.starts_with(b":"))
                        .map(|(k, v)| (Bytes::from(k), Bytes::from(v))),
                );
            }
            // 応答ヘッダの段のプラグインのローカル応答はフィルタの並びをもう通さない（Envoy の `sendDirectLocalReply`）
            FilterResult::LocalResponse(resp) => return Err(local_reply(resp)),
        }
    }
    Ok(ran.sessions.as_ref().is_some_and(|s| s.close_requested()))
}

/// プラグインのローカル応答（要求の段・応答ヘッダの段・`failure_policy` の拒否）。ヘッダは [`complete`] で枠のヘッダを
/// 置き換えて整え、書き手は `complete_headers` の形で書く（B-646 の第 6 段。以前は書き手が名前を見ずに `content-length`・
/// `content-type` を足し、プラグインが置いた同じ名前と 2 つずつ届いた。要求の段の応答は、応答の段に通すフィルタが無い
/// 〈`Ran` が空〉ときもここで整える）。プラグインの応答は gRPC の形にしない（`grpc_status` を持たない）ので `is_grpc` は偽
fn local_reply(resp: crate::wasm::LocalResponse) -> LocalReply {
    let mut lr = LocalReply::new(resp.status_code, ResponseFlag::None);
    // 閉じる求め（B-736。HTTP/1.1 の書き手が応答の後に閉じる）
    lr.close = resp.close;
    lr.body = Bytes::from(resp.body);
    lr.headers = resp
        .headers
        .into_iter()
        .map(|(k, v)| (Bytes::from(k), Bytes::from(v)))
        .collect();
    complete(&mut lr, false);
    lr
}

#[cfg(test)]
mod tests {
    //! B-646: メッシュの応答の段の `response.code_details`。要求の段では無く、上流の応答は `via_upstream`、メッシュが作った
    //! 応答は `reply_details` の値、プラグインのローカル応答はその details（空白は `_`）、`failure_policy` の拒否は
    //! `wasm_fail_stream`
    use super::*;

    /// 要求ヘッダの段で `response.code_details` を要求ヘッダ `x-req-details` に、応答ヘッダの段で応答ヘッダ
    /// `x-resp-details` に書くモジュール（値が無ければ `-none-`）。`{request_tail}` は要求ヘッダの段の残り（戻り値を含む）
    fn reader(request_tail: &str) -> String {
        format!(
            r#"(module
  (import "env" "proxy_get_property" (func $prop (param i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_add_header_map_value"
    (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "response\00code_details")
  (data (i32.const 32) "x-req-details")
  (data (i32.const 48) "x-resp-details")
  (data (i32.const 64) "-none-")
  (data (i32.const 80) "denied by filter")
  (global $bump (mut i32) (i32.const 4096))
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  ;; ヘッダの並び `$map` の名前 `$k`（長さ `$kl`）に `response.code_details` を足す
  (func $put (param $map i32) (param $k i32) (param $kl i32)
    (if (i32.eqz (call $prop (i32.const 0) (i32.const 21) (i32.const 200) (i32.const 204)))
      (then (drop (call $add (local.get $map) (local.get $k) (local.get $kl)
        (i32.load (i32.const 200)) (i32.load (i32.const 204)))))
      (else (drop (call $add (local.get $map) (local.get $k) (local.get $kl)
        (i32.const 64) (i32.const 6))))))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (call $put (i32.const 0) (i32.const 32) (i32.const 13))
    {request_tail})
  (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32)
    (call $put (i32.const 2) (i32.const 48) (i32.const 14))
    (i32.const 0))
)"#
        )
    }

    /// 要求の段で details `denied by filter` の 403 を返す
    const DENY: &str =
        "(drop (call $slr (i32.const 403) (i32.const 80) (i32.const 16) (i32.const 0) \
                        (i32.const 0) (i32.const 0) (i32.const 0) (i32.const -1))) (i32.const 1)";

    struct Plugins {
        /// 読むだけ
        read: Arc<MeshWasm>,
        /// 読んでから 403 を返す
        deny: Arc<MeshWasm>,
        /// 要求の段でトラップする（`fail_closed` で 503）
        trap: Arc<MeshWasm>,
        dir: std::path::PathBuf,
    }

    impl Drop for Plugins {
        fn drop(&mut self) {
            // 理由付き allow: テストのフィクスチャの後片付け（ホットパス外）。
            #[allow(clippy::disallowed_methods)]
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn plugins() -> Plugins {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "veil-b646-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
        #[allow(clippy::disallowed_methods)]
        std::fs::create_dir_all(&dir).unwrap();
        let one = |name: &str, wat: String| {
            let path = dir.join(format!("{name}.wat"));
            // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
            #[allow(clippy::disallowed_methods)]
            std::fs::write(&path, wat).unwrap();
            let w = load(
                name,
                path.to_str().unwrap(),
                "",
                Vec::new(),
                crate::wasm::FailurePolicy::FailClosed,
            )
            .unwrap();
            assert!(w.reads_details);
            Arc::new(w)
        };
        Plugins {
            read: one("read", reader("(i32.const 0)")),
            deny: one("deny", reader(DENY)),
            trap: one("trap", reader("unreachable")),
            dir,
        }
    }

    /// 要求ヘッダの段を呼ぶ。返り値は結果と、フィルタを通った後の要求ヘッダ
    fn request(w: &Arc<MeshWasm>, ran: &mut Ran) -> (Result<(), LocalReply>, Vec<(Bytes, Bytes)>) {
        let mut method = Bytes::from_static(b"GET");
        let mut path = Bytes::from_static(b"/");
        let mut authority = Bytes::from_static(b"svc");
        let mut headers = Vec::new();
        let r = futures::executor::block_on(on_request(
            w,
            std::net::IpAddr::from([127, 0, 0, 1]),
            &mut ReqParts {
                method: &mut method,
                path: &mut path,
                authority: &mut authority,
                headers: &mut headers,
                scheme: b"http",
                eos: true,
            },
            ran,
        ));
        (r, headers)
    }

    fn values<'a>(headers: &'a [(Bytes, Bytes)], name: &str) -> Vec<&'a [u8]> {
        headers
            .iter()
            .filter(|(k, _)| k.as_ref() == name.as_bytes())
            .map(|(_, v)| v.as_ref())
            .collect()
    }

    /// B-1008: ECDS の `root_id` が空なら設定しないのと同じ（`plugin_root_id` は空の文字列）。名前はそのまま渡る
    #[test]
    fn b1008_an_empty_ecds_root_id_is_unset() {
        let p = plugins();
        for (root_id, want) in [("", None), ("x", Some("x"))] {
            let w = load(
                "read",
                p.dir.join("read.wat").to_str().unwrap(),
                root_id,
                Vec::new(),
                crate::wasm::FailurePolicy::FailClosed,
            )
            .unwrap();
            assert_eq!(
                w.engine.get_module("read").unwrap().root_id.as_deref(),
                want
            );
        }
    }

    #[test]
    fn upstream_response_shows_via_upstream_and_request_phase_shows_nothing() {
        let p = plugins();
        let mut ran = Ran::default();
        let (r, req) = request(&p.read, &mut ran);
        assert!(r.is_ok());
        // 要求の段では応答がまだ無い（Envoy と同じく値が無い）
        assert_eq!(values(&req, "x-req-details"), [b"-none-"]);
        let mut resp = vec![(Bytes::from_static(b"x-up"), Bytes::from_static(b"1"))];
        assert!(futures::executor::block_on(on_response(&ran, 200, &mut resp)).is_ok());
        assert_eq!(values(&resp, "x-resp-details"), [b"via_upstream"]);
        assert_eq!(values(&resp, "x-up"), [b"1"]);
    }

    #[test]
    fn mesh_made_replies_show_their_origin() {
        let p = plugins();
        for (status, flag, want) in [
            (503, ResponseFlag::NoHealthyUpstream, "no_healthy_upstream"),
            (504, ResponseFlag::UpstreamTimeout, "response_timeout"),
            (
                403,
                ResponseFlag::RbacDenied,
                "rbac_access_denied_matched_policy[none]",
            ),
            (404, ResponseFlag::NoRoute, "route_not_found"),
            (
                403,
                ResponseFlag::UnevaluableValue,
                "unevaluable_header_value",
            ),
            (
                503,
                ResponseFlag::UpstreamConnectFailure,
                "upstream_reset_before_response_started{connection_failure}",
            ),
            (
                400,
                ResponseFlag::DownstreamProtocolError,
                "direct_response",
            ),
            (500, ResponseFlag::NoFilterConfigFound, "via veil-proxy"),
            // ルートの直接の応答は、ステータスによらず `direct_response`
            (503, ResponseFlag::None, "direct_response"),
        ] {
            let mut ran = Ran::default();
            assert!(request(&p.read, &mut ran).0.is_ok());
            let lr = futures::executor::block_on(on_local_reply(
                &ran,
                LocalReply::new(status, flag),
                false,
                false,
            ));
            assert_eq!(lr.status, status);
            assert_eq!(lr.flag, flag);
            assert_eq!(
                values(&lr.headers, "x-resp-details"),
                [want.as_bytes()],
                "{status} {flag:?}"
            );
        }
        // 転送の段のフラグの無い応答（上流の応答が壊れていた 502）はステータスから選ぶ
        let mut ran = Ran::default();
        assert!(request(&p.read, &mut ran).0.is_ok());
        let lr = futures::executor::block_on(on_local_reply(
            &ran,
            LocalReply::new(502, ResponseFlag::None),
            false,
            true,
        ));
        assert_eq!(
            values(&lr.headers, "x-resp-details"),
            [b"upstream_reset_before_response_started"]
        );
    }

    #[test]
    fn plugin_local_reply_shows_its_details_to_itself_and_earlier_filters() {
        let p = plugins();
        let mut ran = Ran::default();
        assert!(request(&p.read, &mut ran).0.is_ok());
        let (r, _) = request(&p.deny, &mut ran);
        let lr = r.expect_err("the second filter answers 403");
        assert_eq!(lr.status, 403);
        // Envoy と同じく、断ったフィルタ自身（逆順で先）と前のフィルタが応答ヘッダの段を見る
        assert_eq!(ran.filters.len(), 2);
        let lr = futures::executor::block_on(on_local_reply(&ran, lr, false, false));
        assert_eq!(
            values(&lr.headers, "x-resp-details"),
            [b"denied_by_filter", b"denied_by_filter"]
        );
    }

    #[test]
    fn failed_filter_is_not_called_and_earlier_filters_see_wasm_fail_stream() {
        let p = plugins();
        let mut ran = Ran::default();
        assert!(request(&p.read, &mut ran).0.is_ok());
        let (r, _) = request(&p.trap, &mut ran);
        let lr = r.expect_err("fail_closed answers 503");
        assert_eq!(lr.status, 503);
        assert_eq!(ran.filters.len(), 1);
        let lr = futures::executor::block_on(on_local_reply(&ran, lr, false, false));
        assert_eq!(values(&lr.headers, "x-resp-details"), [b"wasm_fail_stream"]);
    }

    #[test]
    fn no_state_without_a_filter_that_reads_the_origin() {
        let p = plugins();
        // 読めないフィルタ（`allowed_properties` に無い）だけの要求は要求の状態を作らない
        let blind = Arc::new(MeshWasm {
            name: "read".to_string(),
            engine: p.read.engine.clone(),
            modules: p.read.modules.clone(),
            reads_details: false,
        });
        let mut ran = Ran::default();
        assert!(request(&blind, &mut ran).0.is_ok());
        assert!(ran.sessions.is_none());
        let mut resp = Vec::new();
        assert!(futures::executor::block_on(on_response(&ran, 200, &mut resp)).is_ok());
        assert_eq!(values(&resp, "x-resp-details"), [b"-none-"]);
        // フィルタの通っていない要求のローカル応答はそのまま
        let lr = futures::executor::block_on(on_local_reply(
            &Ran::default(),
            LocalReply::new(503, ResponseFlag::NoHealthyUpstream),
            false,
            true,
        ));
        assert!(lr.headers.is_empty());
    }
}

/// B-646・B-701: メッシュの HTTP/1.1・HTTP/2 の下流の試験（`super::http1`・`super::h2` の試験）が使う Wasm のフィルタと、
/// それを 1 つ通して 1 つのクラスタへ転送するメッシュ（メッシュ・上流の代わりのソケットは `super::testing`）
#[cfg(test)]
// 理由付き allow: 試験の前提（モジュールのファイル）を同期の I/O で作る（データプレーンの外）
#[allow(clippy::disallowed_methods)]
pub(crate) mod fixture {
    use super::*;
    use crate::mesh::model::*;
    pub(crate) use crate::mesh::testing::{upstream, Mesh, Opts, UPSTREAM_503};
    use std::net::SocketAddr;

    /// 応答ヘッダの段で、応答ヘッダの `content-length`・`content-type`・`grpc-status` の値をそれぞれ `x-seen-cl`・
    /// `x-seen-ct`・`x-seen-grpc` に写し（無ければ `-none-`）、`content-type` を `text/x-filter`、`server` を `filter`、
    /// `date` を `Thu, 01 Jan 1970 00:00:00 GMT` に置き換える
    pub(crate) const SEE_AND_SET: &str = "
    (call $seen (i32.const 0) (i32.const 14) (i32.const 16) (i32.const 9))
    (call $seen (i32.const 32) (i32.const 12) (i32.const 48) (i32.const 9))
    (call $seen (i32.const 64) (i32.const 11) (i32.const 80) (i32.const 11))
    (drop (call $rep (i32.const 2) (i32.const 32) (i32.const 12) (i32.const 96) (i32.const 13)))
    (drop (call $rep (i32.const 2) (i32.const 144) (i32.const 6) (i32.const 160) (i32.const 6)))
    (drop (call $rep (i32.const 2) (i32.const 176) (i32.const 4) (i32.const 192) (i32.const 29)))
    (i32.const 0)";

    /// 応答ヘッダの段で、`content-length`・`content-type`・`grpc-status` を `x-seen-*` に写すだけ（何も替えない）
    pub(crate) const SEE: &str = "
    (call $seen (i32.const 0) (i32.const 14) (i32.const 16) (i32.const 9))
    (call $seen (i32.const 32) (i32.const 12) (i32.const 48) (i32.const 9))
    (call $seen (i32.const 64) (i32.const 11) (i32.const 80) (i32.const 11))
    (i32.const 0)";

    /// 応答ヘッダの段で `content-length` を消す（本文を書き換えるフィルタの SDK のいつもの形）
    pub(crate) const REMOVE_LENGTH: &str = "
    (drop (call $del (i32.const 2) (i32.const 0) (i32.const 14)))
    (i32.const 0)";

    /// 応答ヘッダの段で `content-length` を短い値 `5` に替える
    pub(crate) const SHORT_LENGTH: &str = "
    (drop (call $rep (i32.const 2) (i32.const 0) (i32.const 14) (i32.const 224) (i32.const 1)))
    (i32.const 0)";

    /// 応答ヘッダの段で `content-length` を長い値 `999` に替え、2 つ目の `content-length: 7` を足す
    pub(crate) const LONG_AND_SECOND_LENGTH: &str = "
    (drop (call $rep (i32.const 2) (i32.const 0) (i32.const 14) (i32.const 232) (i32.const 3)))
    (drop (call $add (i32.const 2) (i32.const 0) (i32.const 14) (i32.const 240) (i32.const 1)))
    (i32.const 0)";

    /// 応答ヘッダの段で、どの応答も本文 `replaced` の 200 のローカル応答に替える
    pub(crate) const REPLACE_WITH_200: &str = "
    (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 128) (i32.const 8)
                     (i32.const 0) (i32.const 0) (i32.const -1)))
    (i32.const 1)";

    /// 要求ヘッダの段で、本文 [`PLUGIN_BODY`]・ヘッダ `content-type: application/json` と（違う値の）`content-length: 3` の
    /// 403 のローカル応答を返す（ヘッダの表は [`module`] が 2048 に置く。大きさは [`PLUGIN_HEADERS_LEN`]）
    pub(crate) const PLUGIN_REPLY: &str = "
    (drop (call $slr (i32.const 403) (i32.const 0) (i32.const 0) (i32.const 256) (i32.const 18)
                     (i32.const 2048) (i32.const 67) (i32.const -1)))
    (i32.const 1)";

    /// [`PLUGIN_REPLY`] の本文
    pub(crate) const PLUGIN_BODY: &[u8] = br#"{"error":"denied"}"#;

    /// [`PLUGIN_REPLY`] のヘッダの表の大きさ（Proxy-Wasm の直列化）
    const PLUGIN_HEADERS_LEN: usize = 67;

    /// 要求ヘッダの段で何もしない
    pub(crate) const PASS: &str = "(i32.const 0)";

    /// 要求ヘッダの段で `:method` を `GET` に替える（B-722）
    pub(crate) const TO_GET: &str = "
    (drop (call $rep (i32.const 0) (i32.const 300) (i32.const 7) (i32.const 312) (i32.const 3)))
    (i32.const 0)";

    /// 要求ヘッダの段で `:method` を `HEAD` に替える（B-722）
    pub(crate) const TO_HEAD: &str = "
    (drop (call $rep (i32.const 0) (i32.const 300) (i32.const 7) (i32.const 320) (i32.const 4)))
    (i32.const 0)";

    /// 要求ヘッダの段で `:method` を `CONNECT` に替える（B-941）
    pub(crate) const TO_CONNECT: &str = "
    (drop (call $rep (i32.const 0) (i32.const 300) (i32.const 7) (i32.const 328) (i32.const 7)))
    (i32.const 0)";

    /// 要求ヘッダの段で、本文 [`PLUGIN_BODY`] の 403 のローカル応答を、フィールドとして書けない名前の組（後ろに空白のある
    /// `content-length `・疑似ヘッダの `:status`・`:` を含む `x:y`）と `content-type: application/json` を付けて返す（B-724。
    /// ヘッダの表は [`module`] が 2560 に置く。大きさは [`BAD_HEADERS_LEN`]）
    pub(crate) const BAD_HEADER_REPLY: &str = "
    (drop (call $slr (i32.const 403) (i32.const 0) (i32.const 0) (i32.const 256) (i32.const 18)
                     (i32.const 2560) (i32.const 102) (i32.const -1)))
    (i32.const 1)";

    /// [`BAD_HEADER_REPLY`] のヘッダの表の大きさ
    const BAD_HEADERS_LEN: usize = 102;

    /// 要求ヘッダの段で、本文 [`PLUGIN_BODY`] の 103 のローカル応答を返す（B-725。最後の応答は 1xx にならず 500 で届く）
    pub(crate) const REPLY_103: &str = "
    (drop (call $slr (i32.const 103) (i32.const 0) (i32.const 0) (i32.const 256) (i32.const 18)
                     (i32.const 0) (i32.const 0) (i32.const -1)))
    (i32.const 1)";

    /// 要求ヘッダの段で、本文 [`PLUGIN_BODY`] の 200 のローカル応答を、枠付けと接続のヘッダ（`content-length: 99`・
    /// `transfer-encoding: chunked`・`keep-alive`・`proxy-connection`・`upgrade`・`te`・`trailer`）・`connection: x-foo, close`・
    /// `x-ok: 1`・前後に空白のある `x-pad: " \t v \t"`・制御文字のある `x-ctl: "a\x01b"` を付けて返す（B-736・B-745。ヘッダの
    /// 表は [`module`] が 3072 に置く。大きさは [`FRAMING_HEADERS_LEN`]）
    pub(crate) const FRAMING_CLOSE_REPLY: &str = "
    (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 256) (i32.const 18)
                     (i32.const 3072) (i32.const 275) (i32.const -1)))
    (i32.const 1)";

    /// [`FRAMING_CLOSE_REPLY`] と同じだが、`connection` は `keep-alive, x-foo`（閉じる求めでない。ヘッダの表は 3584。大きさは
    /// [`FRAMING_KEEP_HEADERS_LEN`]）
    pub(crate) const FRAMING_KEEP_REPLY: &str = "
    (drop (call $slr (i32.const 200) (i32.const 0) (i32.const 0) (i32.const 256) (i32.const 18)
                     (i32.const 3584) (i32.const 280) (i32.const -1)))
    (i32.const 1)";

    /// [`FRAMING_CLOSE_REPLY`]・[`FRAMING_KEEP_REPLY`] のヘッダの表の大きさ
    const FRAMING_HEADERS_LEN: usize = 275;
    const FRAMING_KEEP_HEADERS_LEN: usize = 280;

    /// [`FRAMING_CLOSE_REPLY`] のヘッダ（`connection` は `connection` の値）
    fn framing_headers(connection: &[u8]) -> Vec<u8> {
        crate::wasm::host::abi::serialize_headers(&[
            (b"content-length".to_vec(), b"99".to_vec()),
            (b"transfer-encoding".to_vec(), b"chunked".to_vec()),
            (b"keep-alive".to_vec(), b"timeout=5".to_vec()),
            (b"proxy-connection".to_vec(), b"keep-alive".to_vec()),
            (b"upgrade".to_vec(), b"h2c".to_vec()),
            (b"te".to_vec(), b"trailers".to_vec()),
            (b"trailer".to_vec(), b"x-t".to_vec()),
            (b"connection".to_vec(), connection.to_vec()),
            (b"x-ok".to_vec(), b"1".to_vec()),
            (b"x-pad".to_vec(), b" \t v \t".to_vec()),
            (b"x-ctl".to_vec(), b"a\x01b".to_vec()),
        ])
    }

    /// 要求ヘッダの段で、枠付けを替える（B-746）: `content-length` を `5` に替えて 2 つ目の `7` を足し、
    /// `transfer-encoding: chunked` を足す
    pub(crate) const REQUEST_FRAMING: &str = "
    (drop (call $rep (i32.const 0) (i32.const 0) (i32.const 14) (i32.const 224) (i32.const 1)))
    (drop (call $add (i32.const 0) (i32.const 0) (i32.const 14) (i32.const 240) (i32.const 1)))
    (drop (call $add (i32.const 0) (i32.const 336) (i32.const 17) (i32.const 360) (i32.const 7)))
    (i32.const 0)";

    /// 要求ヘッダの段で `content-length`・`transfer-encoding` を消す（B-746）
    pub(crate) const REMOVE_REQUEST_FRAMING: &str = "
    (drop (call $del (i32.const 0) (i32.const 0) (i32.const 14)))
    (drop (call $del (i32.const 0) (i32.const 336) (i32.const 17)))
    (i32.const 0)";

    /// 要求ヘッダの段で `upgrade` を消す（B-746）
    pub(crate) const REMOVE_UPGRADE: &str = "
    (drop (call $del (i32.const 0) (i32.const 368) (i32.const 7)))
    (i32.const 0)";

    /// 要求ヘッダの段で `upgrade` の値を `h2c` に替える（B-746）
    pub(crate) const UPGRADE_TO_H2C: &str = "
    (drop (call $rep (i32.const 0) (i32.const 368) (i32.const 7) (i32.const 424) (i32.const 3)))
    (i32.const 0)";

    /// 要求ヘッダの段で `te: trailers` を足す（gRPC の要求に直すフィルタの形。B-746）
    pub(crate) const ADD_TE_TRAILERS: &str = "
    (drop (call $rep (i32.const 0) (i32.const 400) (i32.const 2) (i32.const 404) (i32.const 8)))
    (i32.const 0)";

    /// 要求ヘッダの段で `te: trailers, deflate` を足す（B-746。届かない）
    pub(crate) const ADD_TE_LIST: &str = "
    (drop (call $rep (i32.const 0) (i32.const 400) (i32.const 2) (i32.const 404) (i32.const 17)))
    (i32.const 0)";

    /// 応答ヘッダの段で、`transfer-encoding: chunked` を足して `content-length` を消す（B-746）
    pub(crate) const RESPONSE_CHUNKED: &str = "
    (drop (call $add (i32.const 2) (i32.const 336) (i32.const 17) (i32.const 360) (i32.const 7)))
    (drop (call $del (i32.const 2) (i32.const 0) (i32.const 14)))
    (i32.const 0)";

    /// 応答ヘッダの段で `connection: close` を書く（B-746。閉じる求め）
    pub(crate) const RESPONSE_CLOSE: &str = "
    (drop (call $rep (i32.const 2) (i32.const 376) (i32.const 10) (i32.const 392) (i32.const 5)))
    (i32.const 0)";

    /// [`SEE_AND_SET`] が置く `date` の値
    pub(crate) const FILTER_DATE: &str = "Thu, 01 Jan 1970 00:00:00 GMT";

    /// WAT の文字列にするバイト列（どのバイトも `\xx`）
    fn wat_bytes(b: &[u8]) -> String {
        use std::fmt::Write;
        let mut s = String::with_capacity(b.len() * 3);
        for x in b {
            let _ = write!(s, "\\{x:02x}");
        }
        s
    }

    fn module(request: &str, response: &str) -> String {
        let map = crate::wasm::host::abi::serialize_headers(&[
            (b"content-type".to_vec(), b"application/json".to_vec()),
            (b"content-length".to_vec(), b"3".to_vec()),
        ]);
        assert_eq!(map.len(), PLUGIN_HEADERS_LEN);
        let bad = crate::wasm::host::abi::serialize_headers(&[
            (b"content-length ".to_vec(), b"3".to_vec()),
            (b":status".to_vec(), b"200".to_vec()),
            (b"x:y".to_vec(), b"1".to_vec()),
            (b"content-type".to_vec(), b"application/json".to_vec()),
        ]);
        assert_eq!(bad.len(), BAD_HEADERS_LEN);
        let close = framing_headers(b"x-foo, close");
        assert_eq!(close.len(), FRAMING_HEADERS_LEN);
        let keep = framing_headers(b"keep-alive, x-foo");
        assert_eq!(keep.len(), FRAMING_KEEP_HEADERS_LEN);
        let (map, bad, body) = (wat_bytes(&map), wat_bytes(&bad), wat_bytes(PLUGIN_BODY));
        let (close, keep) = (wat_bytes(&close), wat_bytes(&keep));
        format!(
            r#"(module
  (import "env" "proxy_get_header_map_value"
    (func $get (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_add_header_map_value"
    (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_replace_header_map_value"
    (func $rep (param i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_remove_header_map_value"
    (func $del (param i32 i32 i32) (result i32)))
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "content-length")
  (data (i32.const 16) "x-seen-cl")
  (data (i32.const 32) "content-type")
  (data (i32.const 48) "x-seen-ct")
  (data (i32.const 64) "grpc-status")
  (data (i32.const 80) "x-seen-grpc")
  (data (i32.const 96) "text/x-filter")
  (data (i32.const 112) "-none-")
  (data (i32.const 128) "replaced")
  (data (i32.const 144) "server")
  (data (i32.const 160) "filter")
  (data (i32.const 176) "date")
  (data (i32.const 192) "{FILTER_DATE}")
  (data (i32.const 224) "5")
  (data (i32.const 232) "999")
  (data (i32.const 240) "7")
  (data (i32.const 256) "{body}")
  (data (i32.const 300) ":method")
  (data (i32.const 312) "GET")
  (data (i32.const 320) "HEAD")
  (data (i32.const 328) "CONNECT")
  (data (i32.const 336) "transfer-encoding")
  (data (i32.const 360) "chunked")
  (data (i32.const 368) "upgrade")
  (data (i32.const 376) "connection")
  (data (i32.const 392) "close")
  (data (i32.const 400) "te")
  (data (i32.const 404) "trailers, deflate")
  (data (i32.const 424) "h2c")
  (data (i32.const 2048) "{map}")
  (data (i32.const 2560) "{bad}")
  (data (i32.const 3072) "{close}")
  (data (i32.const 3584) "{keep}")
  (global $bump (mut i32) (i32.const 4096))
  (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  ;; 応答ヘッダ `$k`（長さ `$kl`）の値を、応答ヘッダ `$to`（長さ `$tl`）として足す（無ければ `-none-`）
  (func $seen (param $k i32) (param $kl i32) (param $to i32) (param $tl i32)
    (if (i32.eqz (call $get (i32.const 2) (local.get $k) (local.get $kl) (i32.const 1000) (i32.const 1004)))
      (then (drop (call $add (i32.const 2) (local.get $to) (local.get $tl)
        (i32.load (i32.const 1000)) (i32.load (i32.const 1004)))))
      (else (drop (call $add (i32.const 2) (local.get $to) (local.get $tl)
        (i32.const 112) (i32.const 6))))))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    {request})
  (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32)
    {response})
)"#
        )
    }

    /// 要求ヘッダの段が `request`、応答ヘッダの段が `response`（WAT の関数の本体）の Wasm のフィルタと、そのモジュールを
    /// 置いたディレクトリ（[`Mesh`] が消す）
    pub(crate) fn filter(request: &str, response: &str) -> (HttpFilterCfg, std::path::PathBuf) {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "veil-b646-mesh-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.wat");
        std::fs::write(&path, module(request, response)).unwrap();
        let w = load(
            "f",
            path.to_str().unwrap(),
            "",
            Vec::new(),
            crate::wasm::FailurePolicy::FailClosed,
        )
        .unwrap();
        (HttpFilterCfg::Wasm(Arc::new(w)), dir)
    }

    /// Wasm のフィルタ（`filters` の組ごとに、要求ヘッダの段と応答ヘッダの段の本体。[`filter`]）をこの順に先に通すメッシュ
    /// （ほかは `o` のとおり。`o.filters` はその後）
    pub(crate) fn mesh_with(filters: &[(&str, &str)], mut o: Opts) -> Mesh {
        let mut dirs = Vec::new();
        for (i, (request, response)) in filters.iter().enumerate() {
            let (w, dir) = filter(request, response);
            o.filters.insert(i, w);
            dirs.push(dir);
        }
        let mut m = crate::mesh::testing::mesh(o);
        m.dirs = dirs;
        m
    }

    /// 要求ヘッダの段で何もせず、応答ヘッダの段で [`SEE`] の値を写すフィルタの後に、要求ヘッダの段で [`PLUGIN_REPLY`] を
    /// 返すフィルタを通すメッシュ（前のフィルタがプラグインのローカル応答の応答ヘッダの段を見る）
    pub(crate) fn plugin_reply_mesh() -> Mesh {
        mesh_with(&[(PASS, SEE), (PLUGIN_REPLY, PASS)], Opts::default())
    }

    /// 応答ヘッダの段が `response` の Wasm のフィルタを 1 つ通し、すべての要求を 1 つのクラスタへ転送するメッシュ（`server`
    /// の名前は `veil-mesh`）。クラスタは `upstream`（`None` なら空。使える上流が無い 503 になる）へ `proto` で送り、続けて
    /// `consecutive_5xx` 回 5xx なら上流を外す。`abort` があれば Wasm のフィルタの後のフォルトの注入がルートを選ぶ段ですべての
    /// 要求をそのステータスで断る（gRPC の要求には対応する `grpc-status`）
    pub(crate) fn mesh(
        response: &str,
        upstream: Option<SocketAddr>,
        proto: UpstreamProto,
        consecutive_5xx: u32,
        abort: Option<u16>,
    ) -> Mesh {
        mesh_with(
            &[(PASS, response)],
            Opts {
                upstream,
                proto,
                consecutive_5xx,
                abort,
                ..Opts::default()
            },
        )
    }
}

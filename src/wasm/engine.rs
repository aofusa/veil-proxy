//! Filter Engine for executing WASM modules
//!
//! スレッドローカルインスタンスプールによる高性能 WASM 実行エンジン。
//! 各ワーカースレッドが専用のモジュールキャッシュを持つことで、
//! Arc デリファレンス・HashMap ルックアップのオーバーヘッドを削減する。

use std::sync::Arc;

use wasmtime::Store;

use super::capabilities::attr_group;
use super::constants::{ACTION_CONTINUE, ACTION_PAUSE};
use super::context::{HostState, HttpContext};
use super::exports;
use super::instance_pool::{InstanceSlot, PooledInstance, RequestSessions};
use super::metering::{Limits, Window};
use super::registry::{LoadedModule, ModuleRegistry};
use super::types::{FilterAction, LocalResponse, WasmConfig};
use crate::wasm_plugin_config::ModuleRef;

/// `modules`（ルート単位で解決済みの `ModuleRef` リスト）から、レジストリに実際に
/// ロードされているモジュールと、その実効 plugin configuration（ルート上書きが
/// あればそれ、無ければモジュール定義の値）の組を集める。
///
/// 実効設定の解決はここで `Arc` clone のみ（参照カウント増加）で行い、
/// バイト列のディープコピーは発生しない（F-148）。設定ロード時に既に
/// `to_bytes()` 済みのバイト列を持ち回るだけ。
fn resolve_effective_modules<'a>(
    registry: &'a ModuleRegistry,
    modules: &'a [ModuleRef],
) -> impl DoubleEndedIterator<Item = (&'a LoadedModule, &'a Arc<[u8]>)> + 'a {
    // F-318: 借りるだけにする（以前は段ごとにモジュールと設定の `Arc` を複製して `Vec` に集めていた。どちらも
    // 全ワーカーで共有する参照カウントへの書き込み）
    modules.iter().filter_map(move |r| {
        let m = registry.loaded_module(&r.name)?;
        Some((m, r.configuration.as_ref().unwrap_or(&m.configuration)))
    })
}

/// 起動の検査の失敗のエラー
fn startup_error(module: &LoadedModule, e: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("wasm module '{}' failed to start: {:#}", module.name, e)
}

/// 起動の失敗のうち、プラグインが設定を見た後の段（`proxy_on_vm_start`・`proxy_on_configure` のトラップと false）の印。
/// 設定ファイルの起動・リロードの検査は、この印が付く失敗だけを失敗の方針で分ける（付かない失敗は、モジュールが壊れている）
#[derive(Debug)]
struct ConfigStage(&'static str);

impl std::fmt::Display for ConfigStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// 失敗の種類（F-293）。トラップ以外の失敗に付けてメトリクス・ログの `reason` にする
#[derive(Debug, Clone, Copy)]
pub(crate) struct FailKind(pub &'static str);

impl std::fmt::Display for FailKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// 失敗の理由（F-293）: `FailKind` が付いていればそれ、wasmtime のトラップなら fuel 切れ・時間切れ・その他を分ける
fn failure_reason(e: &anyhow::Error) -> &'static str {
    if let Some(k) = e.downcast_ref::<FailKind>() {
        return k.0;
    }
    match e.downcast_ref::<wasmtime::Trap>() {
        Some(wasmtime::Trap::OutOfFuel) => "fuel",
        Some(wasmtime::Trap::Interrupt) => "timeout",
        _ => "trap",
    }
}

/// 失敗した要求に返す応答（F-293。gRPC のクライアントは HTTP の 503 を UNAVAILABLE として扱う）
fn failure_response() -> LocalResponse {
    LocalResponse {
        status_code: 503,
        headers: Vec::new(),
        body: Vec::new(),
        close: false,
    }
}

/// ローカル応答を取り出したときに、それを決めたフィルタが `proxy_send_local_response` で context に置いた details
/// （`response.code_details`）を要求の並びへ渡す（B-564。ローカル応答の値には持たせない。どのモジュールも読めないルートでは
/// context に置いていないので何もしない）。ローカル応答の経路だけが呼ぶ
fn hand_over_code_details(sess: &Session, sessions: Option<&RequestSessions>) {
    if let Some(s) = sessions {
        if s.attrs() & attr_group::DETAILS != 0 {
            s.set_code_details(sess.store.data().http_ctx.code_details.clone());
        }
    }
}

/// コールバックの結果（F-293・B-299・B-300。[`FilterEngine::settle`]）
enum Settled {
    Continue,
    /// インラインで解決できる呼び出しが無いまま Pause した。`grpc` は gRPC の呼び出しを待っている
    /// （veil はその場で待てない＝守れない Pause）
    Pause {
        grpc: bool,
    },
    Local(LocalResponse),
    Failed(anyhow::Error),
}

/// root（プラグイン）のコンテキストの ID
const ROOT_CONTEXT_ID: i32 = 1;

/// 新しいインスタンスで最初に作る HTTP のコンテキストの ID
const HTTP_CONTEXT_ID: i32 = 2;

/// インスタンス枠が尽きたときに待つ上限（1+2+…+64 ≒ 127ms。B-299）
const INSTANTIATE_RETRY_MAX_MS: u64 = 64;

// 起動時のコールバック（`_start` → root コンテキスト → `on_vm_start` → `on_configure`）の実時間の締切は約 60 秒
// （`metering::Window::Lifecycle`）。起動時の検査（[`FilterEngine::validate`]）と、新しいインスタンスを作るとき
// （[`FilterEngine::new_configured_instance`]）の両方で使う。1 回のコールバックの締切（約 1 秒）と違い、インスタンスごとに
// 1 度だけ走る（暴走は CPU の上限が止める）。
//
// B-110: 以前は新しいインスタンスの起動時のコールバックにも 1 回のコールバックの締切を掛けていた。正規表現を起動時に組み立てる
// WAF のような重いモジュールは、燃料ごとに他の要求へ譲る間に負荷の下で 1 秒を超えて `interrupt` でトラップし、作りかけの
// インスタンスを捨てて次の要求がまた最初から作り直す（負荷が続く間は `fail_closed` の 503 が続き得る）。

/// Filter engine for executing WASM modules
pub struct FilterEngine {
    /// Module registry
    registry: ModuleRegistry,
    /// CPU の上限（`max_execution_time_ms`）・協調的な yield（`yield_interval_us`）・実時間の上限の計り方
    /// （`[wasm] metering`。F-319。`super::metering`）。
    ///
    /// B-175: yield の間隔は以前 10µs 相当に固定していた。数十 µs の普通のコールバックでも何度も止まり、同じ
    /// ワーカーの他の要求のコールバックが割り込むので、1 ワーカーに同時に開いているインスタンスが接続数近くまで増え、
    /// `instance_reuse` のプールに戻せなかったインスタンスを要求ごとに作り直していた（JSON の 1 要求で
    /// 700µs 超）。既定の 1ms ごとでも CPU を長く使うフィルタは 1ms ごとに他の要求へ譲る（協調的な yield は保つ）。
    ///
    /// B-173: エポックは時計（専用スレッドが進める。以前は各呼び出しの直前に 1 進める「全スレッドの WASM 呼び出し
    /// 回数」で、ワーカーが複数あると他のスレッドの 10 回の呼び出しの間に終わらない呼び出しが負荷の下で `interrupt` で
    /// トラップし、フィルタが飛ばされていた）。1 回のコールバックの実時間の上限は約 1 秒。F-62 の Pause/resume
    /// （`resolve_pending_http_calls_inline`）のように store を止めたまま外部 I/O を待つ経路では、再開の直前に
    /// 実時間の上限を引き直す（B-56）。
    limits: Limits,
    /// エポックを進める専用スレッド（`clock` はコールバックの前に起こす）
    ticker: Arc<super::metering::Ticker>,
    /// 作った元の `[wasm]` とモジュール・`data_files` のファイルの印（B-404。実行可能なメモリを作れないリロードで、
    /// このエンジンを使い続けてよいかを判断する）
    source: super::source::WasmSource,
    /// 起動の検査で失敗したが、方針が `fail_open` なので拒否しなかったモジュールの文（`super::init` が入れる）
    pub(super) skipped_at_startup: Vec<String>,
}

impl FilterEngine {
    /// Create a new filter engine
    pub fn new(config: &WasmConfig) -> anyhow::Result<Self> {
        // B-404: ファイルの印はモジュールを読む前に取る（読んでいる間に置き換えられたら、次のリロードは「変わった」と見る）
        let source = super::source::WasmSource::of(config);
        let registry = ModuleRegistry::new(config)?;
        let limits = Limits::new(config);
        let ticker = super::metering::spawn_ticker(registry.engine(), &limits)?;

        Ok(Self {
            registry,
            limits,
            ticker,
            source,
            skipped_at_startup: Vec::new(),
        })
    }

    /// このエンジンが `config` と同じ `[wasm]`・同じモジュールと `data_files` のファイルから作られたか。違えば
    /// その理由（B-404）。設定のリロードのときだけ呼ぶ（ファイルの `stat` を伴う）
    pub fn source_change(&self, config: &WasmConfig) -> Option<String> {
        self.source.change(&super::source::WasmSource::of(config))
    }

    /// Execute on_request_headers callback for all modules (deprecated — no-op)
    pub fn on_request_headers(
        &self,
        _path: &str,
        _method: &str,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        _client_ip: &str,
        _end_of_stream: bool,
    ) -> FilterResult {
        FilterResult::Continue {
            headers,
            body: None,
        }
    }

    /// Execute on_request_headers for specified modules
    ///
    /// F-43: `path`/`method`/`client_ip` は `Arc<str>` 共有（per-module の `to_string` 排除）、
    /// ヘッダは所有権ムーブスルー（per-module の deep copy 排除）。
    pub async fn on_request_headers_with_modules(
        &self,
        modules: &[ModuleRef],
        path: &Arc<str>,
        method: &Arc<str>,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        client_ip: &Arc<str>,
        end_of_stream: bool,
        sessions: Option<&RequestSessions>,
    ) -> FilterResult {
        let req = RequestLine {
            path,
            method,
            client_ip,
        };
        let mut r = self
            .on_request_phases(modules, &req, headers, end_of_stream, None, sessions)
            .await;
        if let FilterResult::LocalResponse(local) = &mut r {
            self.log_local_response(modules, sessions, local).await;
        }
        r
    }

    /// 本文の全量が手元にある要求の、要求ヘッダの段と要求本文の段（F-329）。`end_of_stream = false` でヘッダの段を、
    /// 続けて本文の全量で本文の段（`end_of_stream = true`）を呼ぶ。プロトコルの経路は、本文の段を受けるモジュールが
    /// ある（[`Self::wants_request_body`]）ときだけ呼ぶ。結果は `FilterResult::Continue { headers, body: Some(本文の段の後の本文) }`
    /// かローカル応答。
    ///
    /// 効く並びが `instance_reuse` のモジュール 1 つで要求の並びがあれば、作成・ヘッダ・本文（・ローカル応答のログ・削除）の
    /// 段を 1 回のファイバーの出入りで呼ぶ。それ以外は今までと同じく全モジュールのヘッダの段の後に全モジュールの本文の段
    /// （モジュールをまたぐ順を変えない）。
    pub async fn on_request_with_body(
        &self,
        modules: &[ModuleRef],
        path: &Arc<str>,
        method: &Arc<str>,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        client_ip: &Arc<str>,
        body: bytes::Bytes,
        sessions: Option<&RequestSessions>,
    ) -> FilterResult {
        let req = RequestLine {
            path,
            method,
            client_ip,
        };
        // B-563: 本文の長さは知らせるだけ（要求ヘッダの段には見せない。本文の段が受けた分として数える）
        if let Some(s) = sessions {
            s.know_request_body(body.len());
        }
        let mut r = self
            .on_request_phases(modules, &req, headers, false, Some(body), sessions)
            .await;
        if let FilterResult::LocalResponse(local) = &mut r {
            self.log_local_response(modules, sessions, local).await;
        }
        r
    }

    /// [`Self::on_request_with_body`] を要求の並びで呼ぶ（呼び出し元の future に本体を埋め込まない。B-240）
    pub async fn on_request_with_body_async(
        &self,
        modules: &crate::wasm_plugin_config::WasmModules,
        path: Arc<str>,
        method: Arc<str>,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        client_ip: Arc<str>,
        body: bytes::Bytes,
    ) -> FilterResult {
        Box::pin(self.on_request_with_body(
            modules,
            &path,
            &method,
            headers,
            &client_ip,
            body,
            modules.sessions(),
        ))
        .await
    }

    /// 要求ヘッダの段（`body` があれば続けて本文の段）。[`Self::on_request_headers_with_modules`]・
    /// [`Self::on_request_with_body`] の本体
    async fn on_request_phases(
        &self,
        modules: &[ModuleRef],
        req: &RequestLine<'_>,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        end_of_stream: bool,
        body: Option<bytes::Bytes>,
        sessions: Option<&RequestSessions>,
    ) -> FilterResult {
        let mut resolved = resolve_effective_modules(&self.registry, modules);
        let Some((first, first_config)) = resolved.next() else {
            return FilterResult::Continue { headers, body };
        };
        // B-408: 後の段（応答・`on_log`）の context にも要求のメソッドとパスを見せる
        if let Some(s) = sessions {
            s.set_request_line(req.method, req.path);
        }
        // F-329: `instance_reuse` のモジュール 1 つで要求の並びがあれば（要求の間同じ context を使う）、段を続けて呼ぶ。
        // 2 つ以上のモジュールはモジュールをまたぐ段の順（全モジュールのヘッダの段の後に本文の段、`on_log` はフィルタの順）を
        // 保つために今までどおり。要求の並びの無い呼び出し（メッシュ・試験）は `on_log` を呼ばないことがあるので続けない
        if let (true, None, Some(s)) = (first.instance_reuse, resolved.next(), sessions) {
            return self
                .single_module_request(first, first_config, req, headers, end_of_stream, body, s)
                .await;
        }

        let headers = match self
            .request_headers_each(modules, req, headers, end_of_stream, sessions)
            .await
        {
            FilterResult::Continue { headers, .. } => headers,
            local => return local,
        };
        let Some(body) = body else {
            return FilterResult::Continue {
                headers,
                body: None,
            };
        };
        let meta = RequestMeta {
            method: req.method,
            path: req.path,
            headers: &headers,
            client_ip: req.client_ip,
        };
        match self
            .on_request_body_with_modules(modules, body, true, Some(&meta), sessions)
            .await
        {
            BodyFilterResult::Continue { body } => FilterResult::Continue {
                headers,
                body: Some(body),
            },
            BodyFilterResult::LocalResponse(r) => FilterResult::LocalResponse(r),
        }
    }

    /// 全モジュールの要求ヘッダの段を順に呼ぶ（モジュールごとに 1 回のファイバーの出入り）
    async fn request_headers_each(
        &self,
        modules: &[ModuleRef],
        req: &RequestLine<'_>,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        end_of_stream: bool,
        sessions: Option<&RequestSessions>,
    ) -> FilterResult {
        let mut current_headers = headers;

        for (module, config) in resolve_effective_modules(&self.registry, modules) {
            let (returned, result) = self
                .execute_on_request_headers(
                    module,
                    config,
                    req,
                    current_headers,
                    end_of_stream,
                    sessions,
                )
                .await;
            // ヘッダは変更有無に関わらず回収済み（ムーブスルー）。
            current_headers = returned;
            if let Some(resp) =
                self.request_headers_outcome(module, result, end_of_stream, sessions)
            {
                return FilterResult::LocalResponse(resp);
            }
        }

        FilterResult::Continue {
            headers: current_headers,
            body: None,
        }
    }

    /// 1 つのモジュールの要求ヘッダの段の結果の扱い。要求を断るならその応答
    fn request_headers_outcome(
        &self,
        module: &LoadedModule,
        result: anyhow::Result<ModuleAction>,
        end_of_stream: bool,
        sessions: Option<&RequestSessions>,
    ) -> Option<LocalResponse> {
        match result {
            Ok(ModuleAction::Continue) => None,
            Ok(ModuleAction::Pause { grpc }) => {
                // 本文を待つ Pause（Envoy の StopIteration）は本文の段で続きを決めるので守れる。
                // gRPC の呼び出しの結果・本文の無い要求の Pause は待てない（B-300）
                if grpc || end_of_stream || !module.capabilities.allow_request_body_read {
                    self.record_failure(
                        module,
                        "request_headers",
                        "unsupported_pause",
                        None,
                        sessions,
                    )
                } else {
                    None
                }
            }
            Ok(ModuleAction::LocalResponse(resp)) => Some(resp),
            Err(e) => self.on_failure(module, "request_headers", &e, sessions),
        }
    }

    /// 1 つのモジュールの要求本文の段の結果の扱い（本文を全量で 1 回呼ぶ。B-300）。続けるなら `Ok(本文)`、断るなら
    /// `Err(応答)`。`body` は段に渡した本文（変えられていなければそのまま続ける）
    fn request_body_outcome(
        &self,
        module: &LoadedModule,
        result: anyhow::Result<BodyModuleResult>,
        body: bytes::Bytes,
        sessions: Option<&RequestSessions>,
    ) -> Result<bytes::Bytes, LocalResponse> {
        let rejected = match result {
            Ok(BodyModuleResult::Continue { modified_body }) => {
                return Ok(modified_body.unwrap_or(body))
            }
            // 本文の段は本文全体で 1 回呼ぶので、Pause は待つものが無い（B-300）
            Ok(BodyModuleResult::Pause) => {
                self.record_failure(module, "request_body", "unsupported_pause", None, sessions)
            }
            Ok(BodyModuleResult::LocalResponse(resp)) => Some(resp),
            Err(e) => self.on_failure(module, "request_body", &e, sessions),
        };
        rejected.map_or(Ok(body), Err)
    }

    /// `instance_reuse` のモジュール 1 つのルートの要求の段（F-329）。作成・ヘッダ・（全量の本文があれば）本文の段と、
    /// ローカル応答ならそのログ・削除の段を 1 回のファイバーの出入りで呼ぶ。続けられないところ（保留の外部呼び出し・
    /// 段の失敗）からは今までの経路（`settle` での解決・本文の段の別の呼び出し・応答の後の `on_log`）で続ける
    #[allow(clippy::too_many_arguments)]
    async fn single_module_request(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        req: &RequestLine<'_>,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        end_of_stream: bool,
        body: Option<bytes::Bytes>,
        sessions: &RequestSessions,
    ) -> FilterResult {
        // 本文の段を受けないモジュールには本文の段を呼ばない（今までと同じ）
        let chain_body = body
            .as_ref()
            .filter(|_| module.capabilities.allow_request_body_read)
            .cloned();
        let (headers, step) = self
            .execute_on_request_chained(
                module,
                configuration,
                req,
                headers,
                end_of_stream,
                chain_body,
                sessions,
            )
            .await;
        // B-563: 本文は受けた（続けて呼んだ本文の段の context は段の入口で足した。以後の段・別に呼ぶ本文の段は要求の並びの
        // 値を見る）
        if let Some(b) = &body {
            sessions.count_request_body(b.len());
        }
        let result = match step {
            RequestStep::Logged(local) => return FilterResult::LocalResponse(local),
            RequestStep::Body(result) => {
                // 本文の段まで呼んだ（ヘッダの段は本文を待って続いた）
                let body = body.unwrap_or_default();
                return match self.request_body_outcome(module, result, body, Some(sessions)) {
                    Ok(body) => FilterResult::Continue {
                        headers,
                        body: Some(body),
                    },
                    Err(resp) => FilterResult::LocalResponse(resp),
                };
            }
            RequestStep::Headers(result) => result,
        };
        if let Some(resp) =
            self.request_headers_outcome(module, result, end_of_stream, Some(sessions))
        {
            return FilterResult::LocalResponse(resp);
        }
        let Some(body) = body else {
            return FilterResult::Continue {
                headers,
                body: None,
            };
        };
        if !module.capabilities.allow_request_body_read {
            return FilterResult::Continue {
                headers,
                body: Some(body),
            };
        }
        // ヘッダの段で止めた（保留の外部呼び出しを解決した・失敗を `fail_open` で続けた）: 本文の段は別に呼ぶ（今までと同じ）
        let meta = RequestMeta {
            method: req.method,
            path: req.path,
            headers: &headers,
            client_ip: req.client_ip,
        };
        let result = self
            .execute_on_request_body(
                module,
                configuration,
                body.clone(),
                true,
                Some(&meta),
                Some(sessions),
            )
            .await;
        match self.request_body_outcome(module, result, body, Some(sessions)) {
            Ok(body) => FilterResult::Continue {
                headers,
                body: Some(body),
            },
            Err(resp) => FilterResult::LocalResponse(resp),
        }
    }

    /// Execute on_request_headers for specified modules ASYNCHRONOUSLY
    /// Note: runs inline in the current async task to avoid cross-thread waker issues with the thread-per-core runtime.
    ///
    /// F-43/F-148: `modules` は `Arc` 共有（呼び出しごとの `Vec<ModuleRef>` deep copy 排除）。
    pub async fn on_request_headers_with_modules_async(
        &self,
        modules: &crate::wasm_plugin_config::WasmModules,
        path: Arc<str>,
        method: Arc<str>,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        client_ip: Arc<str>,
        end_of_stream: bool,
    ) -> FilterResult {
        // 呼び出し元の future に本体（数 KB）を埋め込まない（Wasm を使わない要求の move が重くなる。B-240）
        Box::pin(self.on_request_headers_with_modules(
            modules,
            &path,
            &method,
            headers,
            &client_ip,
            end_of_stream,
            modules.sessions(),
        ))
        .await
    }

    /// 読み込んだ各モジュールの起動時のコールバック（`_start` → `on_vm_start` → `on_configure`）を 1 回走らせ、
    /// トラップ・false なら、失敗の方針に関係なくエラーにする（Envoy と同じ。B-301）。ECDS の適用で呼ぶ（方針が
    /// fail open のフィルタは、呼び出し元が外す）。設定ファイルの起動・リロードは [`Self::validate_by_failure_policy`]。
    pub fn validate(&self) -> anyhow::Result<()> {
        for module in self.registry.modules() {
            self.check_startup(module)
                .and_then(|lifecycle| lifecycle)
                .map_err(|e| startup_error(module, &e))?;
        }
        Ok(())
    }

    /// 設定ファイルの起動・リロードの検査（データプレーンの外。リロードで失敗したら前の設定のまま）。[`Self::validate`]
    /// と同じものを走らせるが、プラグインが設定を見た後の失敗（`proxy_on_vm_start`・`proxy_on_configure` のトラップと
    /// false）は、方針が `fail_open` のモジュールでは設定を拒否せず、1 回だけ `error!` を出して続ける（要求の段は、起動に
    /// 失敗したモジュールを方針どおりに飛ばす。検査で拒否すると、前は起動していた構成が起動しなくなる）。それより前の
    /// 失敗（インスタンスを作れない・`_start`・`_initialize`・`proxy_on_context_create` のトラップ）は、モジュールが
    /// 壊れているので、方針に関係なく拒否する。戻り値は、拒否しなかった失敗の 1 行ずつの文（`veil -t` が出す）
    pub fn validate_by_failure_policy(&self) -> anyhow::Result<Vec<String>> {
        let mut skipped = Vec::new();
        for module in self.registry.modules() {
            match self.check_startup(module) {
                Ok(Ok(())) => {}
                Ok(Err(e)) if e.is::<ConfigStage>() && !module.failure_policy.rejects() => {
                    let message = format!(
                        "[wasm:{}] startup check failed (failure_policy={}); the configuration is used \
                         anyway, and requests skip this module while it fails to start: {:#}",
                        module.name,
                        module.failure_policy.as_str(),
                        e
                    );
                    ftlog::error!("{}", message);
                    // トラップの文は複数行になるので 1 行にする
                    skipped.push(message.split_whitespace().collect::<Vec<_>>().join(" "));
                }
                Ok(Err(e)) | Err(e) => return Err(startup_error(module, &e)),
            }
        }
        Ok(skipped)
    }

    /// 起動の検査で失敗したが拒否しなかったモジュール（[`Self::validate_by_failure_policy`] の戻り値）
    pub(crate) fn skipped_at_startup(&self) -> &[String] {
        &self.skipped_at_startup
    }

    /// 1 つのモジュールの起動の検査。外側の失敗はインスタンスを作れないこと、内側の失敗は起動時のコールバックの失敗
    fn check_startup(&self, module: &LoadedModule) -> anyhow::Result<anyhow::Result<()>> {
        let mut store = self.validation_store(module)?;
        // 起動・リロードのスレッドで 1 回だけ（ワーカーのランタイムの外）
        futures::executor::block_on(async {
            let instance = module.instance_pre.instantiate_async(&mut store).await?;
            Ok(self
                .run_lifecycle(&mut store, instance, &module.configuration)
                .await)
        })
    }

    /// 起動時の検査に使う Store。CPU の上限は要求のときと同じ燃料で、実時間の締切だけを長くする（B-336）。
    ///
    /// キャッシュから読んだモジュールの機械語は mmap なので、最初の実行はページフォールトでディスクを待つ。
    /// ページキャッシュが冷えていて遅いディスクが混んでいると、ゲストが何も悪くなくても 1 秒の締切に届いて
    /// `interrupt` でトラップし、正しい設定なのにサーバが起動しない（リロードなら拒否される）。
    fn validation_store(&self, module: &LoadedModule) -> anyhow::Result<Store<HostState>> {
        // B-974: 設定の中身とモジュール名も見せる（以前は `on_configure` に長さだけを渡し、読むと空だった。設定を断る
        // フィルタを通し、空の設定を断るフィルタを正しい設定でも拒否した）
        let mut http_ctx = Self::plugin_ctx(module, &module.configuration);
        // 検査の間の外への呼び出しは送らない（このインスタンスはすぐ捨てる。Envoy の検査と同じ。B-966）
        http_ctx.discard_calls = true;
        let mut store = self.new_store(HostState::new(http_ctx));
        self.arm_lifecycle_store(&mut store)?;
        Ok(store)
    }

    /// Store を作り、エポックの割り込みの扱いを入れる（`metering::install`。ストアごとに 1 回）
    fn new_store(&self, state: HostState) -> Store<HostState> {
        let mut store = Store::new(self.registry.engine(), state);
        super::metering::install(&mut store, &self.limits, &self.ticker);
        store
    }

    /// Store に 1 回のコールバックの上限を入れる
    fn arm_store(&self, store: &mut Store<HostState>) -> anyhow::Result<()> {
        self.arm_store_until(store, Window::Callback)
    }

    /// 起動時のコールバックを走らせる Store に上限を入れる。CPU の上限は 1 回のコールバックと同じで、実時間の締切
    /// だけを長くする（`Window::Lifecycle`。B-336・B-110）
    fn arm_lifecycle_store(&self, store: &mut Store<HostState>) -> anyhow::Result<()> {
        self.arm_store_until(store, Window::Lifecycle)
    }

    /// （`clock` は専用スレッドが眠っていれば `metering::arm` が起こす）
    fn arm_store_until(&self, store: &mut Store<HostState>, window: Window) -> anyhow::Result<()> {
        super::metering::arm(store, &self.limits, window)
    }

    /// 新しいインスタンスを作り、Proxy-Wasm SDK のライフサイクル（_start → root コンテキスト生成 → vm_start →
    /// configure）を済ませる。失敗したら `http_ctx` を返す。
    ///
    /// - インスタンス枠（`total_memories`）が尽きていたら、上限付きで空きを待つ（B-299。fail closed で
    ///   一時的な枠切れをすぐ 503 にしない）。
    /// - ライフサイクルのトラップ・`on_vm_start`/`on_configure` の false は失敗（`lifecycle`。B-301）。
    /// - ライフサイクルの実時間の締切は `Window::Lifecycle`（B-110）。要求のコールバックには戻す。
    async fn new_configured_instance(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        http_ctx: HttpContext,
    ) -> Result<(Store<HostState>, wasmtime::Instance), (anyhow::Error, Box<HttpContext>)> {
        let mut store = self.new_store(HostState::new(http_ctx));
        if let Err(e) = self.arm_lifecycle_store(&mut store) {
            return Err((e, Box::new(store.into_data().http_ctx)));
        }
        let mut backoff_ms = 1u64;
        let instance = loop {
            match module.instance_pre.instantiate_async(&mut store).await {
                Ok(i) => break i,
                Err(e)
                    if backoff_ms <= INSTANTIATE_RETRY_MAX_MS
                        && e.downcast_ref::<wasmtime::PoolConcurrencyLimitError>()
                            .is_some() =>
                {
                    crate::runtime::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                    backoff_ms *= 2;
                }
                Err(e) => {
                    return Err((
                        e.context(FailKind("instantiate")),
                        Box::new(store.into_data().http_ctx),
                    ))
                }
            }
        };
        if let Err(e) = self
            .run_lifecycle(&mut store, instance, configuration)
            .await
        {
            return Err((
                e.context(FailKind("lifecycle")),
                Box::new(store.into_data().http_ctx),
            ));
        }
        // 起動時のコールバックの燃料を要求のコールバックの予算に含めない（B-301）。実時間の締切も 1 回のコールバックの
        // ものに戻す（B-110）
        if let Err(e) = self.arm_store(&mut store) {
            return Err((e, Box::new(store.into_data().http_ctx)));
        }
        Ok((store, instance))
    }

    /// Proxy-Wasm SDK のライフサイクル（_start/_initialize → root コンテキスト → vm_start → configure）。
    /// トラップと、`on_vm_start`・`on_configure` が false（0）を返したことを失敗にする（B-301）。
    async fn run_lifecycle(
        &self,
        store: &mut Store<HostState>,
        instance: wasmtime::Instance,
        configuration: &Arc<[u8]>,
    ) -> anyhow::Result<()> {
        let root_context_id = ROOT_CONTEXT_ID;
        // 失敗には段の名前を付ける（起動の検査のログが示す）
        if let Ok(func) = instance.get_typed_func::<(), ()>(&mut *store, "_start") {
            func.call_async(&mut *store, ())
                .await
                .map_err(|e| e.context("_start failed"))?;
        } else if let Ok(func) = instance.get_typed_func::<(), ()>(&mut *store, "_initialize") {
            func.call_async(&mut *store, ())
                .await
                .map_err(|e| e.context("_initialize failed"))?;
        }
        let config_size = configuration.len() as i32;
        if let Some(r) = exports::call(
            store,
            instance,
            |e| &mut e.on_context_create,
            "proxy_on_context_create",
            (root_context_id, 0),
        )
        .await
        {
            r.map_err(|e| e.context("proxy_on_context_create failed"))?;
        }
        if let Ok(func) =
            instance.get_typed_func::<(i32, i32), i32>(&mut *store, "proxy_on_vm_start")
        {
            if func
                .call_async(&mut *store, (root_context_id, config_size))
                .await
                .map_err(|e| e.context(ConfigStage("proxy_on_vm_start failed")))?
                == 0
            {
                return Err(anyhow::Error::msg(ConfigStage(
                    "proxy_on_vm_start returned false",
                )));
            }
        }
        if let Ok(func) =
            instance.get_typed_func::<(i32, i32), i32>(&mut *store, "proxy_on_configure")
        {
            if func
                .call_async(&mut *store, (root_context_id, config_size))
                .await
                .map_err(|e| e.context(ConfigStage("proxy_on_configure failed")))?
                == 0
            {
                return Err(anyhow::Error::msg(ConfigStage(
                    "proxy_on_configure returned false (the plugin rejected its configuration)",
                )));
            }
        }
        Ok(())
    }

    /// 新しいインスタンスでライフサイクルを済ませる（要求の外のコールバック用。失敗はエラー）
    async fn fresh_instance(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        http_ctx: HttpContext,
    ) -> anyhow::Result<(Store<HostState>, wasmtime::Instance)> {
        self.new_configured_instance(module, configuration, http_ctx)
            .await
            .map_err(|(e, _)| e)
    }

    /// コールバックを 1 つ届けるためだけに起こすインスタンス（`http_call`・gRPC の応答、tick、キューの通知、`on_done`）。
    /// `http_ctx` は [`Self::plugin_ctx`] に、そのコールバックが読む値を足したもの。`with_http_context` なら HTTP の context
    /// （[`HTTP_CONTEXT_ID`]）も作る。
    ///
    /// B-966: コールバックを呼ぶ前（ライフサイクルと context の作成）にゲストが出した外への呼び出しは送らない。送ると、
    /// その応答を届けるためのインスタンスがまた同じ呼び出しを出し、終わらずに（2 件以上なら倍々に）増える。呼び出し元が
    /// 呼ぶコールバック自身の呼び出しは送る
    ///
    /// B-973: `http_call`・gRPC の応答のコールバックに渡す ID は、HTTP の context を作っていても root の ID（ABI の
    /// plugin_context_id。Go・C++ の SDK は、その ID で root を引く）
    async fn callback_instance(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        mut http_ctx: HttpContext,
        with_http_context: bool,
    ) -> anyhow::Result<(Store<HostState>, wasmtime::Instance)> {
        http_ctx.discard_calls = true;
        let (mut store, instance) = self.fresh_instance(module, configuration, http_ctx).await?;
        if with_http_context {
            if let Ok(func) =
                instance.get_typed_func::<(i32, i32), ()>(&mut store, "proxy_on_context_create")
            {
                let _ = func
                    .call_async(&mut store, (HTTP_CONTEXT_ID, ROOT_CONTEXT_ID))
                    .await;
            }
        }
        let http_ctx = &mut store.data_mut().http_ctx;
        http_ctx.discard_calls = false;
        // 起動の間に捨てた分は、コールバック自身の呼び出しの上限に数えない
        http_ctx.discarded_http_calls = 0;
        Ok((store, instance))
    }

    /// モジュールのものを入れた空の http context（`Session` にする新しいインスタンス用）
    fn module_ctx(module: &LoadedModule, configuration: &Arc<[u8]>) -> HttpContext {
        let mut http_ctx = Self::plugin_ctx(module, configuration);
        // B-959: `Session` のインスタンスになる（起動時のコールバックの呼び出しも、最初の段の終わりまで溜める）
        http_ctx.http_calls_held = true;
        http_ctx
    }

    /// モジュールのもの（名前・ルート ID・設定・ファイル）だけを入れた http context
    fn plugin_ctx(module: &LoadedModule, configuration: &Arc<[u8]>) -> HttpContext {
        let mut http_ctx = HttpContext::for_module(ROOT_CONTEXT_ID, module);
        http_ctx.plugin_name = module.name.clone();
        http_ctx.plugin_root_id = module.root_id.clone();
        http_ctx.plugin_configuration = configuration.clone();
        http_ctx.plugin_data = module.data_files.clone();
        http_ctx
    }

    /// B-408: 要求の属性（`:authority`・`:scheme`・プロトコル・クライアントのアドレス）は要求のどの段でもゲストに見せる。
    /// 応答の段・`on_log` の context には要求が無いので、要求ヘッダの段と同じメソッドとパスも見せる（`:path`・`request.path` 等）。
    /// 応答のステータスも見せる（F-336。`response.code`）
    ///
    /// `with_line = false` は呼び出し元がゲストを呼ぶ前にメソッドとパスを置く（要求ヘッダの段。F-331: 2 回置かない）
    fn set_request_attrs(
        http_ctx: &mut HttpContext,
        sessions: Option<&RequestSessions>,
        with_line: bool,
    ) {
        if let Some(s) = sessions {
            if http_ctx.request_info.is_none() {
                http_ctx.request_info = s.request_info().cloned();
            }
            if with_line && http_ctx.request_method.is_empty() {
                if let Some((method, path)) = s.request_line() {
                    http_ctx.set_request_line(method.clone(), path.clone());
                }
            }
            // F-336: 応答のステータス（応答ヘッダの段の後の段の `response.code`。0 はまだ無い）
            http_ctx.response_code = s.response_status();
            // どのモジュールも大きさ・応答の出どころを読めないルート（既定の `allowed_properties`）はここで終わる
            // （context の値は置かず、戻しもしない。読むときに要求の属性の群を見る）
            let attrs = s.attrs();
            if attrs & (attr_group::DETAILS | attr_group::SIZES) != 0 {
                Self::set_read_only_attrs(http_ctx, s, attrs);
            }
        } else {
            // B-564: 要求の並びの無い context（試験等）は、前の要求のログの段の値を残さない（ログの段のローカル応答で置く）
            http_ctx.code_details = None;
        }
    }

    /// [`Self::set_request_attrs`] のうち、ルートのモジュールが読める群の値（B-563・B-564）。context の値は前の要求の
    /// ものかもしれないので、群があれば必ず置き直す
    #[inline(never)]
    fn set_read_only_attrs(http_ctx: &mut HttpContext, s: &RequestSessions, attrs: u8) {
        // B-564: 応答の出どころ（`response.code_details`。要求の段ではまだ無い）
        if attrs & attr_group::DETAILS != 0 {
            http_ctx.code_details = s.code_details();
        }
        // B-563: 要求の大きさ（本文の長さは本文の段が数え直す）
        if attrs & attr_group::SIZES != 0 {
            http_ctx.request_sizes = s.request_sizes();
        }
    }

    /// 1 回の HTTP のコールバックに使うインスタンスと http context を用意する（F-271・B-177）。
    ///
    /// - `instance_reuse` のモジュール: このスレッドのプールの空いているインスタンス（無ければ新しく作る）に
    ///   http context を作る。`sessions`（要求ごとの状態）があれば、同じ要求の前のフェーズで作った context を
    ///   同じインスタンスで使い続ける（Envoy と同じ寿命。`proxy_on_delete` は `on_log` の後）。
    /// - 使い回さないモジュール: 新しいインスタンスでライフサイクルを走らせ、HTTP context（ID 2）を作る。
    ///
    /// ストアの http context はモジュールのものだけを入れた空の状態で、要求の属性（B-408）だけを入れて
    /// `proxy_on_context_create` を呼ぶ。段の値（ヘッダ・本文等）は呼び出し元が返った後に入れる（F-318。
    /// プールの context を作り直さない。Envoy でも context の作成の時点では要求のヘッダは見えない）。
    async fn open_session(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        sessions: Option<&RequestSessions>,
    ) -> anyhow::Result<Session> {
        self.open_session_with(module, configuration, sessions, false, false)
            .await
    }

    /// [`Self::open_session`] と同じだが、プールのインスタンスで新しい http context を作るとき
    /// `proxy_on_context_create` を呼ばずに `Session::create_pending` に残す（F-319。その段の最初の
    /// コールバックと 1 回のファイバーの出入りで呼ぶ。[`exports::call_chain`]）
    async fn open_session_deferred(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        sessions: Option<&RequestSessions>,
    ) -> anyhow::Result<Session> {
        self.open_session_with(module, configuration, sessions, true, false)
            .await
    }

    /// 要求ヘッダの段の [`Self::open_session_deferred`]。呼び出し元が返った直後（ゲストを呼ぶ前）に要求のメソッドとパスを
    /// 置くので、プールの新しい context には置かない（F-331。作る段を後で呼ぶので、`proxy_on_context_create` にも見える）
    async fn open_session_for_request(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        sessions: Option<&RequestSessions>,
    ) -> anyhow::Result<Session> {
        self.open_session_with(module, configuration, sessions, true, true)
            .await
    }

    /// `line_by_caller`: 作る段を後で呼ぶプールの新しい context に要求のメソッドとパスを置かない
    /// （[`Self::open_session_for_request`]）
    async fn open_session_with(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        sessions: Option<&RequestSessions>,
        defer_create: bool,
        line_by_caller: bool,
    ) -> anyhow::Result<Session> {
        let root_context_id = ROOT_CONTEXT_ID;
        if module.instance_reuse {
            let module_key = module as *const LoadedModule as usize;
            // 同じ要求の前のフェーズの context
            if let Some((slot, context_id)) =
                sessions.and_then(|r| r.find(module_key, configuration))
            {
                match slot.acquire().await {
                    Some(p) => {
                        let mut sess = Session::pooled(p, slot, context_id, true);
                        Self::set_request_attrs(
                            &mut sess.store.data_mut().http_ctx,
                            sessions,
                            true,
                        );
                        if let Err(e) = self.prepare_pooled(&mut sess).await {
                            return Err(self.fail_pooled(sess, sessions, module_key, e));
                        }
                        return Ok(sess);
                    }
                    // 別の要求のトラップ等でインスタンスが捨てられた: 以後のフェーズは新しい context で続ける
                    // （フィルタを飛ばさない。前のフェーズで context に持った状態は失われる）
                    None => {
                        if let Some(r) = sessions {
                            r.remove(module_key, &slot);
                        }
                    }
                }
            }

            // 新しい context（空いているインスタンス、無ければ新しく作る）。プールのインスタンスの http context は
            // 前の要求の終わりに空へ戻したもの（`close_session`）
            let (slot, p) = match module.pool.take_free(configuration) {
                Some(free) => free,
                None => {
                    let (store, instance) = self
                        .new_configured_instance(
                            module,
                            configuration,
                            Self::module_ctx(module, configuration),
                        )
                        .await
                        .map_err(|(e, _)| e)?;
                    let slot = InstanceSlot::new_in_use(configuration.clone());
                    module.pool.register(&slot);
                    let p = PooledInstance {
                        store,
                        instance,
                        next_context_id: 2,
                    };
                    (slot, p)
                }
            };
            let context_id = p.next_context_id;
            let mut sess = Session::pooled(p, slot, context_id, sessions.is_some());
            sess.next_context_id = context_id.saturating_add(1);
            Self::set_request_attrs(
                &mut sess.store.data_mut().http_ctx,
                sessions,
                !(defer_create && line_by_caller),
            );
            if let Err(e) = self.prepare_pooled(&mut sess).await {
                return Err(self.fail_pooled(sess, None, module_key, e));
            }
            if defer_create {
                // 作る段のエラーは呼んだ段の失敗として扱う（インスタンスを捨て、`sessions` からも外す）
                sess.create_pending = Some((context_id, root_context_id));
            } else if let Some(Err(e)) = exports::call(
                &mut sess.store,
                sess.instance,
                |e| &mut e.on_context_create,
                "proxy_on_context_create",
                (context_id, root_context_id),
            )
            .await
            {
                return Err(self.fail_pooled(sess, None, module_key, e));
            }
            if let (Some(r), Some(slot)) = (sessions, sess.slot.as_ref()) {
                r.insert(module_key, slot.clone(), context_id);
            }
            return Ok(sess);
        }

        let (mut store, instance) = self
            .new_configured_instance(
                module,
                configuration,
                Self::module_ctx(module, configuration),
            )
            .await
            .map_err(|(e, _)| e)?;
        Self::set_request_attrs(&mut store.data_mut().http_ctx, sessions, true);
        // Step 4: Create HTTP context with root as parent
        let http_context_id = HTTP_CONTEXT_ID;
        if let Some(Err(e)) = exports::call(
            &mut store,
            instance,
            |e| &mut e.on_context_create,
            "proxy_on_context_create",
            (http_context_id, root_context_id),
        )
        .await
        {
            return Err(e.context(FailKind("lifecycle")));
        }

        Ok(Session {
            store,
            instance,
            context_id: http_context_id,
            slot: SlotGuard(None),
            request_scoped: false,
            next_context_id: 0,
            create_pending: None,
        })
    }

    /// プールのインスタンスでコールバックを呼ぶ前の準備（燃料・締切と、捨てられた要求の context の後始末）
    async fn prepare_pooled(&self, sess: &mut Session) -> anyhow::Result<()> {
        self.arm_store(&mut sess.store)?;
        let pending = match sess.slot.as_ref() {
            Some(slot) => slot.take_pending_deletes(),
            None => return Ok(()),
        };
        if pending.is_empty() {
            return Ok(());
        }
        exports::call_each(
            &mut sess.store,
            sess.instance,
            |e| &mut e.on_delete,
            "proxy_on_delete",
            pending,
        )
        .await
    }

    /// プールのインスタンスの準備に失敗した: インスタンスを捨てる
    fn fail_pooled(
        &self,
        sess: Session,
        sessions: Option<&RequestSessions>,
        module_key: usize,
        e: anyhow::Error,
    ) -> anyhow::Error {
        if let Some(slot) = sess.slot.as_ref() {
            slot.discard();
            if let Some(r) = sessions {
                r.remove(module_key, slot);
            }
        }
        e
    }

    /// コールバックが済んだインスタンスを片付ける（F-271・B-177）。`ok` はコールバックが成功したか。
    ///
    /// - `instance_reuse` のモジュール: 成功したらプールに戻す。要求ごとの状態の無い呼び出し、または
    ///   `end_context`（`on_log` の後）のときは http context を消す（`proxy_on_delete`）。トラップ・エラーの
    ///   インスタンスは捨てる（そこに context を持つ要求の以後のフェーズはエラーになる）。
    /// - 使い回さないモジュール: 捨てる。
    async fn close_session(
        &self,
        module: &LoadedModule,
        mut sess: Session,
        ok: bool,
        sessions: Option<&RequestSessions>,
        end_context: bool,
    ) {
        if sess.slot.as_ref().is_none() {
            return;
        }
        let end = end_context || !sess.request_scoped;
        let mut ok = ok && sess.next_context_id < i32::MAX - 1;
        if ok && end {
            if let Some(func) = exports::take(
                &mut sess.store,
                sess.instance,
                |e| &mut e.on_delete,
                "proxy_on_delete",
            ) {
                ok = self.arm_store(&mut sess.store).is_ok()
                    && func
                        .call_async(&mut sess.store, sess.context_id)
                        .await
                        .is_ok();
                exports::put(&mut sess.store, |e| &mut e.on_delete, func);
            }
        }
        Self::release_session(module, sess, ok, sessions, end);
    }

    /// `proxy_on_delete` の後（または呼ばずに）インスタンスを片付ける（[`Self::close_session`]）。`end` は http context を
    /// 消した（`sessions` から外す）
    fn release_session(
        module: &LoadedModule,
        mut sess: Session,
        ok: bool,
        sessions: Option<&RequestSessions>,
        end: bool,
    ) {
        sess.store.data_mut().http_ctx.release_http_calls();
        let Some(slot) = sess.slot.take() else {
            return;
        };
        let module_key = module as *const LoadedModule as usize;
        if !ok {
            slot.discard();
            if let Some(r) = sessions {
                r.remove(module_key, &slot);
            }
            return;
        }
        if end && sess.request_scoped {
            if let Some(r) = sessions {
                r.remove(module_key, &slot);
            }
        }
        // 要求の中身（ヘッダ・本文）をプールの間に持ち続けない。モジュールのものは残す（F-318）
        sess.store.data_mut().http_ctx.recycle();
        slot.release(PooledInstance {
            store: sess.store,
            instance: sess.instance,
            next_context_id: sess.next_context_id,
        });
    }

    /// コールバックの結果をまとめる（F-293・B-299）。
    ///
    /// - Pause なら保留中の `http_call` をその場で解決して再開する（F-62）。再開の失敗は失敗として返す
    ///   （以前は成功扱いで続けていた）。
    /// - `send_local_response` 済みなら、その後でトラップしても返す（以前は失敗の側で捨てていた）。
    ///
    /// 戻り値の bool はインスタンスをプールへ戻してよいか（トラップ・エラーのインスタンスは捨てる）。
    async fn settle(
        &self,
        module: &LoadedModule,
        sess: &mut Session,
        run: anyhow::Result<i32>,
    ) -> (bool, Settled) {
        let result = match run {
            Ok(action) => match FilterAction::from(action) {
                FilterAction::Continue => Ok(false),
                FilterAction::Pause => {
                    let instance = sess.instance;
                    sess.store.data_mut().http_ctx.stream_resumed = false;
                    match self
                        .resolve_pending_http_calls_inline(module, &mut sess.store, instance)
                        .await
                    {
                        // 応答を受けたモジュールが再開した（`proxy_continue_stream`）か、ローカル応答を決めた。
                        // B-320: どちらでもない（再開も拒否もしない・`max_http_calls` 回を超えてコールが
                        // 残った）なら Pause のまま（以前は続けていて、決めていない Pause が許可になった。F20）
                        Ok(true)
                            if sess.store.data().http_ctx.stream_resumed
                                || sess.store.data().http_ctx.local_response.is_some() =>
                        {
                            Ok(false)
                        }
                        Ok(true) => Ok(true),
                        // インラインで待てるものが無い Pause
                        Ok(false) => Ok(true),
                        Err(e) => Err(e.context(FailKind("http_call_resume"))),
                    }
                }
            },
            Err(e) => Err(e),
        };
        let ok = result.is_ok();
        // 本文を複製しない（コンテキストはこの後プールへ戻すか捨てるだけ。B-175）
        if let Some(local) = sess.store.data_mut().http_ctx.local_response.take() {
            return (ok, Settled::Local(local));
        }
        match result {
            Ok(false) => (ok, Settled::Continue),
            Ok(true) => {
                #[cfg(feature = "grpc")]
                let grpc = !sess.store.data().http_ctx.pending_grpc_calls.is_empty();
                #[cfg(not(feature = "grpc"))]
                let grpc = false;
                (ok, Settled::Pause { grpc })
            }
            Err(e) => (ok, Settled::Failed(e)),
        }
    }

    /// モジュールの失敗を数えて記録し、拒否するなら返す応答を返す（F-293）
    fn on_failure(
        &self,
        module: &LoadedModule,
        phase: &'static str,
        e: &anyhow::Error,
        sessions: Option<&RequestSessions>,
    ) -> Option<LocalResponse> {
        self.record_failure(module, phase, failure_reason(e), Some(e), sessions)
    }

    /// 失敗の扱い（`failure_policy`）を適用する（F-293）。
    ///
    /// - `fail_closed`: 503 を返す（既定）。
    /// - `fail_open`: このモジュールを飛ばして次へ進む。
    /// - `fail_reload`: 503 を返し、使い回しているインスタンスを捨てて次の要求から作り直す。
    ///
    /// 断るときは、要求の並び（`sessions`。応答を送らない段〈応答トレーラ〉・要求の無い呼び出しは `None`）の応答の出どころを
    /// `wasm_fail_stream` にする（B-564。Envoy の `Context::failStream`）
    fn record_failure(
        &self,
        module: &LoadedModule,
        phase: &'static str,
        reason: &'static str,
        err: Option<&anyhow::Error>,
        sessions: Option<&RequestSessions>,
    ) -> Option<LocalResponse> {
        let policy = module.failure_policy;
        let rejects = policy.rejects();
        let action = if rejects { "rejected" } else { "continued" };
        crate::metrics::inc_wasm_failure(&module.name, phase, reason, action);
        match err {
            Some(e) => crate::logging::log_throttled!(
                warn,
                "[wasm:{}] {} failed ({}, failure_policy={}): {:#}",
                module.name,
                phase,
                reason,
                policy.as_str(),
                e
            ),
            None => crate::logging::log_throttled!(
                warn,
                "[wasm:{}] {} failed ({}, failure_policy={})",
                module.name,
                phase,
                reason,
                policy.as_str()
            ),
        }
        if policy == super::types::FailurePolicy::FailReload {
            module.pool.reload();
        }
        if !rejects {
            return None;
        }
        if let Some(s) = sessions {
            s.set_code_details(Some(super::types::CodeDetails::Static(
                super::types::code_details::WASM_FAIL_STREAM,
            )));
        }
        Some(failure_response())
    }

    /// 指定ヘッダコールバックを呼んで action を返す（ヘッダ系フィルタ共通）。
    async fn run_headers_module(
        &self,
        module: &LoadedModule,
        sess: &mut Session,
        callback_name: &str,
        num_headers: i32,
        end_of_stream: bool,
    ) -> anyhow::Result<i32> {
        let request = callback_name == "proxy_on_request_headers";
        let pick: exports::Pick<(i32, i32, i32), i32> = if request {
            |e| &mut e.on_request_headers
        } else {
            |e| &mut e.on_response_headers
        };
        let eos = i32::from(end_of_stream);
        let action = match sess.create_pending.take() {
            // F-319: 作ったばかりの context は `proxy_on_context_create` と 1 回のファイバーの出入りで呼ぶ
            Some((context_id, parent)) if request => {
                let chain = exports::call_chain(
                    &mut sess.store,
                    sess.instance,
                    &[
                        exports::Step::ContextCreate(context_id, parent),
                        exports::Step::RequestHeaders(sess.context_id, num_headers, eos),
                    ],
                    (self.limits, Window::Callback),
                    None,
                )
                .await;
                if let Some(e) = chain.error {
                    return Err(e);
                }
                chain.values[1].unwrap_or(0)
            }
            pending => {
                if let Some((context_id, parent)) = pending {
                    if let Some(Err(e)) = exports::call(
                        &mut sess.store,
                        sess.instance,
                        |e| &mut e.on_context_create,
                        "proxy_on_context_create",
                        (context_id, parent),
                    )
                    .await
                    {
                        return Err(e);
                    }
                }
                match exports::call(
                    &mut sess.store,
                    sess.instance,
                    pick,
                    callback_name,
                    (sess.context_id, num_headers, eos),
                )
                .await
                {
                    Some(r) => r?,
                    None => 0, // Callback not exported, continue
                }
            }
        };

        // F-48: fuel 消費量を記録（ライフサイクル + コールバック 1 実行分。`metering = "fuel"` のときだけ）。
        if let Some(consumed) = super::metering::fuel_consumed(&sess.store, &self.limits) {
            let phase = if request {
                "request_headers"
            } else {
                "response_headers"
            };
            crate::metrics::observe_wasm_fuel_consumed(&module.name, phase, consumed);
        }

        Ok(action)
    }

    /// F-62: Pause 中に登録された HTTP コールをインラインで解決し、
    /// `proxy_on_http_call_response` で同一インスタンスを resume する。
    ///
    /// - 上流解決は `CURRENT_CONFIG` の upstream_groups から行う（tick スレッドと同一規約）
    /// - 呼び出しはワーカーのランタイムの上の非同期のクライアント（http_executor）で行い、
    ///   **イベントループはブロックしない**（ホットパス絶対規則。B-950）
    /// - 取り出した呼び出しはこのワーカーだけが行う。tick のスレッドの登録には入っていない（B-959。
    ///   `HttpContext::add_http_call`）。1 件ずつ取り出し、残りは context に置いたままにする: 応答のコールバックが
    ///   ローカル応答を決めた・失敗した・フューチャが落ちたら、始めていない残りは段の終わり（か context を捨てる時）に
    ///   tick のスレッドへ移る = どの呼び出しもちょうど 1 回送る。途中で落ちた 1 件は捨てる
    /// - resume 後にモジュールが新たなコールを登録した場合は続けて解決する
    ///   （無限ループ防止のため `max_http_calls` 回で打ち切り）
    ///
    /// 戻り値: 1 件でもコールを解決して resume した場合 true。
    async fn resolve_pending_http_calls_inline(
        &self,
        module: &LoadedModule,
        store: &mut Store<HostState>,
        instance: wasmtime::Instance,
    ) -> anyhow::Result<bool> {
        let mut resumed = false;
        let max_rounds = module.capabilities.max_http_calls.max(1);

        for _ in 0..max_rounds {
            let round = store.data_mut().http_ctx.next_http_call_round();
            if round == 0 {
                break;
            }

            for _ in 0..round {
                let Some(call) = store.data_mut().http_ctx.take_queued_http_call() else {
                    break;
                };
                let token = call.token;
                let response = Self::execute_http_call_inline(&module.name, call).await;

                // B-56: 外部 I/O を待っていた間にエポックが進んで（B-173 以降は時間で）締切が過ぎていると、
                // resume 直後にトラップする。再開直前に猶予を与え直す。
                // （外部 I/O の待ち時間はゲストの CPU 時間ではないため、これは制限の回避ではない。専用スレッドが
                // 眠っていれば `rearm_wall` が起こす）
                super::metering::rearm_wall(&mut *store, &self.limits, Window::Callback);

                // 応答をコンテキストへ格納して proxy_on_http_call_response を呼ぶ
                let (num_headers, body_size, num_trailers) = (
                    response.headers.len() as i32,
                    response.body.len() as i32,
                    response.trailers.len() as i32,
                );
                {
                    let ctx = &mut store.data_mut().http_ctx;
                    ctx.http_call_responses.insert(token, response);
                    ctx.current_http_call_token = Some(token);
                }

                if let Some(r) = exports::call(
                    store,
                    instance,
                    |e| &mut e.on_http_call_response,
                    "proxy_on_http_call_response",
                    // B-973: 引数は要求でなく root の ID（ABI の plugin_context_id。Envoy と同じ）。ホスト関数が働く先は、
                    // この ID によらず store の context（この要求）
                    (
                        ROOT_CONTEXT_ID,
                        token as i32,
                        num_headers,
                        body_size,
                        num_trailers,
                    ),
                )
                .await
                {
                    r?;
                }
                store.data_mut().http_ctx.current_http_call_token = None;
                resumed = true;

                // ローカルレスポンスが決まったら、残りは待たない（段の終わりに tick のスレッドが送る）
                if store.data().http_ctx.local_response.is_some() {
                    return Ok(resumed);
                }
            }
        }

        Ok(resumed)
    }

    /// F-62: 上流を解決し、HTTP コールをワーカーのランタイムの上で実行する（B-950）。
    /// エラー時は tick スレッド経路と同一規約のエラー応答（502/503/504）を返す。
    async fn execute_http_call_inline(
        module_name: &str,
        call: super::types::PendingHttpCall,
    ) -> super::types::HttpCallResponse {
        use super::types::HttpCallResponse;

        // 上流解決（ArcSwap ロード、ロックなし。Guard は呼び出しの `.await` へ持ち越さない。B-501）
        let resolved = crate::config::CURRENT_CONFIG
            .load()
            .upstream_groups
            .get(&call.upstream)
            .and_then(|group| {
                let server = group.select("0.0.0.0")?;
                Some((server.target.clone(), group.tls_profile()))
            });

        let Some((target, tls)) = resolved else {
            crate::logging::log_throttled!(
                warn,
                "[wasm:http_call] Upstream '{}' not resolvable for module '{}' (inline resume)",
                call.upstream,
                module_name
            );
            return HttpCallResponse {
                status_code: 502,
                headers: vec![(b"x-wasm-error".to_vec(), b"upstream_not_found".to_vec())],
                body: format!("Upstream '{}' not found", call.upstream).into_bytes(),
                trailers: Vec::new(),
            };
        };

        // ランタイムの無いスレッド（tick のスレッドのコールバック・単体試験）は、そのスレッドを止めて行う
        if !crate::runtime::has_driver() {
            let pending = super::persistent_context::GlobalPendingCall {
                module_name: module_name.to_string(),
                token: call.token,
                call,
            };
            return super::http_executor::execute_http_call_safe(&pending, &target, tls);
        }
        // 要求のフューチャに本体（TLS の握手まで含む）を埋め込まない。確保は呼び出しのある要求だけ（B-950）
        Box::pin(super::http_executor::execute_http_call_on_worker(
            module_name,
            call,
            target,
            tls,
        ))
        .await
    }

    /// Execute on_request_headers for a single module
    ///
    /// F-43: ヘッダは所有権で受け取り、（変更有無に関わらず）コンテキストから回収して
    /// 返す（ムーブスルー）。エラー時もヘッダは失われない。
    async fn execute_on_request_headers(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        req: &RequestLine<'_>,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        end_of_stream: bool,
        sessions: Option<&RequestSessions>,
    ) -> (Vec<(Vec<u8>, Vec<u8>)>, anyhow::Result<ModuleAction>) {
        let num_headers = headers.len() as i32;

        let mut sess = match self
            .open_session_for_request(module, configuration, sessions)
            .await
        {
            Ok(s) => s,
            Err(e) => return (headers, Err(e)),
        };
        // 文字列は Arc 共有、ヘッダはムーブ
        sess.store.data_mut().http_ctx.set_request(
            req.method.clone(),
            req.path.clone(),
            headers,
            req.client_ip.clone(),
        );

        let run = self
            .run_headers_module(
                module,
                &mut sess,
                "proxy_on_request_headers",
                num_headers,
                end_of_stream,
            )
            .await;

        let (ok, settled) = self.settle(module, &mut sess, run).await;
        let result = match settled {
            Settled::Continue => Ok(ModuleAction::Continue),
            Settled::Pause { grpc } => Ok(ModuleAction::Pause { grpc }),
            Settled::Local(r) => {
                hand_over_code_details(&sess, sessions);
                Ok(ModuleAction::LocalResponse(r))
            }
            Settled::Failed(e) => Err(e),
        };

        // ヘッダをコンテキストから回収（ゼロコピー・ムーブ。resume 中の変更も反映される。B-746: 枠付け・接続の行は
        // フィルタが触れる前のものに戻る）
        let headers = sess.store.data_mut().http_ctx.take_request_headers();
        self.close_session(module, sess, ok, sessions, false).await;
        (headers, result)
    }

    /// `instance_reuse` のモジュールの要求の段を 1 回のファイバーの出入りで続けて呼ぶ（F-329。
    /// [`Self::single_module_request`]）。段は `[ContextCreate?, RequestHeaders, RequestBody?, LogLocal, Delete?]`
    /// （[`exports::Step`]。本文の段は `body` があるときだけ、削除の段は context の ID が残っているときだけ）。
    ///
    /// - 本文の段は、ヘッダの段がローカル応答を決めず、保留の外部呼び出しが無いときだけ呼ばれる（本文を待つ Pause・
    ///   Continue のどちらでも。別に呼んでいたときもどちらでも本文の段へ進んだ）。
    /// - ログ・削除の段は、ローカル応答が決まっていて保留の外部呼び出しが無いときだけ呼ばれる。終えたら（失敗しても）
    ///   要求の並びを「ログ済み」にする（応答の後の `on_log` は呼ばない）。失敗したインスタンスは捨てる（`log_pooled` と同じ）。
    /// - それ以外で止まったら、最後に呼んだ段の結果を今までと同じく `settle`（保留の外部呼び出しの解決・B-299 のローカル
    ///   応答）で決める。
    #[allow(clippy::too_many_arguments)]
    async fn execute_on_request_chained(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        req: &RequestLine<'_>,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        end_of_stream: bool,
        body: Option<bytes::Bytes>,
        sessions: &RequestSessions,
    ) -> (Vec<(Vec<u8>, Vec<u8>)>, RequestStep) {
        let num_headers = headers.len() as i32;
        let mut sess = match self
            .open_session_for_request(module, configuration, Some(sessions))
            .await
        {
            Ok(s) => s,
            Err(e) => return (headers, RequestStep::Headers(Err(e))),
        };
        // 文字列は Arc 共有、ヘッダはムーブ
        sess.store.data_mut().http_ctx.set_request(
            req.method.clone(),
            req.path.clone(),
            headers,
            req.client_ip.clone(),
        );

        let mut steps = [exports::Step::Log(sess.context_id); exports::MAX_STEPS];
        let mut n = 0;
        if let Some((context_id, parent)) = sess.create_pending.take() {
            steps[n] = exports::Step::ContextCreate(context_id, parent);
            n += 1;
        }
        let headers_at = n;
        steps[n] =
            exports::Step::RequestHeaders(sess.context_id, num_headers, i32::from(end_of_stream));
        n += 1;
        let mut body_at = None;
        if let Some(b) = &body {
            body_at = Some(n);
            steps[n] = exports::Step::RequestBody(sess.context_id, b.len() as i32);
            n += 1;
        }
        let log_at = n;
        steps[n] = exports::Step::LogLocal(sess.context_id);
        n += 1;
        // `close_session` と同じ: context の ID を使い切ったインスタンスは消さずに捨てる
        let delete = sess.next_context_id < i32::MAX - 1;
        if delete {
            steps[n] = exports::Step::Delete(sess.context_id);
            n += 1;
        }
        let mut chain = exports::call_chain(
            &mut sess.store,
            sess.instance,
            &steps[..n],
            (self.limits, Window::Callback),
            body,
        )
        .await;

        // F-48: 燃料のメトリクス（`fuel` のときだけ。今までと同じ段の名前で、別に呼んでいたときと同じく、ヘッダの段は
        // 終えたときだけ、本文の段はトラップしても）
        if let (true, Some(consumed)) = (chain.completed(headers_at), chain.fuel[headers_at]) {
            crate::metrics::observe_wasm_fuel_consumed(&module.name, "request_headers", consumed);
        }
        if let Some(i) = body_at {
            if let (true, Some(consumed)) = (chain.entered(i), chain.fuel[i]) {
                crate::metrics::observe_wasm_fuel_consumed(&module.name, "request_body", consumed);
            }
        }

        // ローカル応答のログの段に入った（失敗の扱いは `log_pooled` と同じ: インスタンスを捨て、`on_failure` は呼ばない）
        if let Some(local) = chain.local.take() {
            let ok = match &chain.error {
                None => {
                    ftlog::debug!(
                        "[wasm:{}] proxy_on_log({}) OK",
                        module.name,
                        sess.context_id
                    );
                    delete
                }
                Some(e) => {
                    if chain.done == log_at {
                        ftlog::debug!("[wasm:{}] proxy_on_log error: {}", module.name, e);
                    }
                    false
                }
            };
            hand_over_code_details(&sess, Some(sessions));
            Self::release_session(module, sess, ok, Some(sessions), true);
            sessions.set_logged();
            sessions.set_response_status(local.status_code);
            return (Vec::new(), RequestStep::Logged(local));
        }

        let body_step = body_at.filter(|&i| chain.entered(i));
        let run = match chain.error.take() {
            Some(e) => Err(e),
            None => Ok(chain.values[body_step.unwrap_or(headers_at)].unwrap_or(0)),
        };
        let (ok, settled) = self.settle(module, &mut sess, run).await;
        let (headers, step) = if body_step.is_some() {
            let result = match settled {
                Settled::Local(r) => {
                    hand_over_code_details(&sess, Some(sessions));
                    Ok(BodyModuleResult::LocalResponse(r))
                }
                Settled::Failed(e) => Err(e),
                Settled::Pause { .. } => Ok(BodyModuleResult::Pause),
                Settled::Continue => {
                    // F-61: 変更時は store からムーブで取り出す
                    let ctx = &mut sess.store.data_mut().http_ctx;
                    let modified_body = ctx
                        .request_body_modified
                        .then(|| std::mem::take(&mut ctx.request_body).into_bytes());
                    Ok(BodyModuleResult::Continue { modified_body })
                }
            };
            // 上流へ送るのは本文の段の前のヘッダ（本文の段の書き換えは届かない。F-330: 段を呼んだときは context から
            // 取り出す）
            let headers = match chain.upstream_headers.take() {
                Some(h) => h,
                None => sess
                    .store
                    .data_mut()
                    .http_ctx
                    .take_upstream_request_headers()
                    .unwrap_or_default(),
            };
            (headers, RequestStep::Body(result))
        } else {
            let result = match settled {
                Settled::Continue => Ok(ModuleAction::Continue),
                Settled::Pause { grpc } => Ok(ModuleAction::Pause { grpc }),
                Settled::Local(r) => {
                    hand_over_code_details(&sess, Some(sessions));
                    Ok(ModuleAction::LocalResponse(r))
                }
                Settled::Failed(e) => Err(e),
            };
            // ヘッダをコンテキストから回収（ゼロコピー・ムーブ。resume 中の変更も反映される）
            let headers = sess.store.data_mut().http_ctx.take_request_headers();
            (headers, RequestStep::Headers(result))
        };
        self.close_session(module, sess, ok, Some(sessions), false)
            .await;
        (headers, step)
    }

    /// Execute on_response_headers callback for all modules (reverse order)
    ///
    /// Note: This method is deprecated. Use `on_response_headers_with_modules` instead.
    /// This method always returns Continue without applying any modules.
    pub fn on_response_headers(
        &self,
        _path: &str,
        _status: u16,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        _end_of_stream: bool,
    ) -> FilterResult {
        FilterResult::Continue {
            headers,
            body: None,
        }
    }

    /// Execute on_response_headers for specified modules
    ///
    /// F-43: ヘッダは所有権ムーブスルー（per-module の deep copy 排除）。
    pub async fn on_response_headers_with_modules(
        &self,
        modules: &[ModuleRef],
        status: u16,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        end_of_stream: bool,
        sessions: Option<&RequestSessions>,
    ) -> FilterResult {
        // F-336: `on_log` に見せるステータス（ローカル応答・プロトコルが送った値で後から上書きする）
        if let Some(s) = sessions {
            s.set_response_status(status);
        }
        let mut r = self
            .response_headers_phase(modules, status, headers, end_of_stream, sessions)
            .await;
        if let FilterResult::LocalResponse(local) = &mut r {
            self.log_local_response(modules, sessions, local).await;
        }
        r
    }

    /// [`Self::on_response_headers_with_modules`] の本体
    async fn response_headers_phase(
        &self,
        modules: &[ModuleRef],
        status: u16,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        end_of_stream: bool,
        sessions: Option<&RequestSessions>,
    ) -> FilterResult {
        let mut resolved = resolve_effective_modules(&self.registry, modules)
            .rev()
            .peekable();

        if resolved.peek().is_none() {
            return FilterResult::Continue {
                headers,
                body: None,
            };
        }

        let mut current_headers = headers;

        // Execute in reverse order for response
        for (module, config) in resolved {
            // F-09: WASM フィルタ実行時間を計測
            let _wasm_start = std::time::Instant::now();
            let (returned, result) = self
                .execute_on_response_headers(
                    module,
                    config,
                    status,
                    current_headers,
                    // B-758: このモジュールの本文の段が後で呼ばれるときだけ偽（本文を読む権限の無いモジュールが、
                    // 隣のモジュールのために偽を受けて Pause すると `unsupported_pause` になる）
                    end_of_stream || !module.capabilities.allow_response_body_read,
                    sessions,
                )
                .await;
            current_headers = returned;
            crate::metrics::observe_wasm_filter_duration(
                &module.name,
                "response_headers",
                _wasm_start.elapsed().as_secs_f64(),
            );

            match result {
                Ok(ModuleAction::Continue) => {}
                Ok(ModuleAction::Pause { grpc }) => {
                    if grpc || end_of_stream || !module.capabilities.allow_response_body_read {
                        if let Some(resp) = self.record_failure(
                            module,
                            "response_headers",
                            "unsupported_pause",
                            None,
                            sessions,
                        ) {
                            return FilterResult::LocalResponse(resp);
                        }
                    }
                }
                Ok(ModuleAction::LocalResponse(resp)) => {
                    return FilterResult::LocalResponse(resp);
                }
                Err(e) => {
                    if let Some(resp) = self.on_failure(module, "response_headers", &e, sessions) {
                        return FilterResult::LocalResponse(resp);
                    }
                }
            }
        }

        FilterResult::Continue {
            headers: current_headers,
            body: None,
        }
    }

    /// Execute on_response_headers for specified modules ASYNCHRONOUSLY
    /// Note: runs inline in the current async task to avoid cross-thread waker issues with the thread-per-core runtime.
    ///
    /// F-43/F-148: `modules` は `Arc` 共有（呼び出しごとの `Vec<ModuleRef>` deep copy 排除）。
    pub async fn on_response_headers_with_modules_async(
        &self,
        modules: &crate::wasm_plugin_config::WasmModules,
        status: u16,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        end_of_stream: bool,
    ) -> FilterResult {
        // 呼び出し元の future に本体（数 KB）を埋め込まない（B-240）
        Box::pin(self.on_response_headers_with_modules(
            modules,
            status,
            headers,
            end_of_stream,
            modules.sessions(),
        ))
        .await
    }

    /// Execute on_response_headers for a single module
    ///
    /// F-43: ヘッダは所有権ムーブスルー（`execute_on_request_headers` と同方針）。
    async fn execute_on_response_headers(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        status: u16,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        end_of_stream: bool,
        sessions: Option<&RequestSessions>,
    ) -> (Vec<(Vec<u8>, Vec<u8>)>, anyhow::Result<ModuleAction>) {
        let num_headers = headers.len() as i32;

        // Create context（ヘッダはムーブ）
        let mut sess = match self.open_session(module, configuration, sessions).await {
            Ok(s) => s,
            Err(e) => return (headers, Err(e)),
        };
        sess.store.data_mut().http_ctx.set_response(status, headers);

        let run = self
            .run_headers_module(
                module,
                &mut sess,
                "proxy_on_response_headers",
                num_headers,
                end_of_stream,
            )
            .await;

        let (ok, settled) = self.settle(module, &mut sess, run).await;
        let result = match settled {
            Settled::Continue => Ok(ModuleAction::Continue),
            Settled::Pause { grpc } => Ok(ModuleAction::Pause { grpc }),
            Settled::Local(r) => {
                hand_over_code_details(&sess, sessions);
                Ok(ModuleAction::LocalResponse(r))
            }
            Settled::Failed(e) => Err(e),
        };

        // ヘッダをコンテキストから回収（ゼロコピー・ムーブ。resume 中の変更も反映される）
        // B-746: 枠付け・接続の行はフィルタが触れる前のものに戻る
        let headers = sess
            .store
            .data_mut()
            .http_ctx
            .take_response_headers(sessions);
        self.close_session(module, sess, ok, sessions, false).await;
        (headers, result)
    }

    /// モジュールの Proxy-Wasm の root_id（プロパティ `plugin_root_id`）を設定する。Envoy 互換の
    /// サイドカー（F-222）が ECDS の `PluginConfig.root_id` を渡すのに使う（C++ SDK はこの名前で
    /// ルートコンテキストのファクトリを選ぶ）。読み込み直後（エンジンを共有する前）だけ効く。
    #[cfg(feature = "mesh")]
    pub fn set_root_id(&mut self, module: &str, root_id: &str) -> bool {
        self.registry.set_root_id(module, root_id)
    }

    /// 試験用: wasmtime のエンジン（枠を外から握る試験。F-293。その試験は OpenBSD では動かない）
    #[cfg(all(test, not(target_os = "openbsd")))]
    pub(crate) fn registry_engine(&self) -> &wasmtime::Engine {
        self.registry.engine()
    }

    pub fn get_module(&self, name: &str) -> Option<Arc<LoadedModule>> {
        self.registry.get_module(name)
    }

    /// 並びに応答本文のフェーズ（`allow_response_body_read`）を受けるモジュールがあるか（F-285）。
    ///
    /// 無いルートは応答本文を溜めない（ストリーミング・splice のまま）。
    pub fn wants_response_body(&self, modules: &crate::wasm_plugin_config::WasmModules) -> bool {
        // 借りるだけ（`get_module` は全ワーカー共有の `Arc` を複製して捨てる。F-329）
        modules.modules().iter().any(|m| {
            self.registry
                .loaded_module(&m.name)
                .is_some_and(|lm| lm.capabilities.allow_response_body_read)
        })
    }

    /// Execute proxy_on_http_call_response callback for a module
    ///
    /// This should be called after an HTTP call completes to deliver the response
    /// back to the WASM module.
    ///
    /// F-148: 単一モジュール名のみを取る API（ルート文脈が無い）のため、ここでは
    /// ルート単位の上書き設定は解決できず、常にモジュール定義側の
    /// `module.configuration` を使う。
    pub async fn on_http_call_response(
        &self,
        module_name: &str,
        token: u32,
        response: super::types::HttpCallResponse,
    ) -> FilterResult {
        let module = match self.registry.get_module(module_name) {
            Some(m) => m,
            None => {
                crate::logging::log_throttled!(
                    warn,
                    "[wasm] Module '{}' not found for HTTP call response",
                    module_name
                );
                return FilterResult::Continue {
                    headers: Vec::new(),
                    body: None,
                };
            }
        };

        match self
            .execute_on_http_call_response(&module, token, response)
            .await
        {
            Ok(result) => match result {
                ModuleResult::Continue { modified_headers } => FilterResult::Continue {
                    headers: modified_headers.unwrap_or_default(),
                    body: None,
                },
                // 要求の外のコールバック（tick スレッド）。続きを待つ要求は無い
                ModuleResult::Pause => FilterResult::Continue {
                    headers: Vec::new(),
                    body: None,
                },
                ModuleResult::LocalResponse(resp) => FilterResult::LocalResponse(resp),
            },
            Err(e) => {
                crate::logging::log_throttled!(
                    error,
                    "[wasm:{}] on_http_call_response error: {}",
                    module_name,
                    e
                );
                FilterResult::Continue {
                    headers: Vec::new(),
                    body: None,
                }
            }
        }
    }

    /// Execute on_http_call_response for a single module
    async fn execute_on_http_call_response(
        &self,
        module: &LoadedModule,
        token: u32,
        response: super::types::HttpCallResponse,
    ) -> anyhow::Result<ModuleResult> {
        // Create context with HTTP call response
        let mut http_ctx = Self::plugin_ctx(module, &module.configuration);

        // Store the response in context
        http_ctx.http_call_responses.insert(token, response.clone());
        http_ctx.current_http_call_token = Some(token);

        let (mut store, instance) = self
            .callback_instance(module, &module.configuration, http_ctx, true)
            .await?;

        // Call proxy_on_http_call_response
        // Signature: (plugin_context_id, token, num_headers, body_size, num_trailers) -> void
        let callback = instance.get_typed_func::<(i32, i32, i32, i32, i32), ()>(
            &mut store,
            "proxy_on_http_call_response",
        );

        match callback {
            Ok(func) => {
                let num_headers = response.headers.len() as i32;
                let body_size = response.body.len() as i32;
                let num_trailers = response.trailers.len() as i32;

                // 本 Store は fuel_async_yield_interval を設定した async store のため、
                // 同期 `call` は wasmtime が "must use `call_async` with async stores" で
                // panic する（tick スレッドから本経路に入った場合に tick スレッドが死に、
                // 取得済み pending コールが失われて対象リクエストがハングする。
                // F-120 Phase 2 の E2E で顕在化した既存バグ）。必ず call_async を使う。
                if let Err(e) = func
                    .call_async(
                        &mut store,
                        (
                            ROOT_CONTEXT_ID,
                            token as i32,
                            num_headers,
                            body_size,
                            num_trailers,
                        ),
                    )
                    .await
                {
                    ftlog::debug!(
                        "[wasm:{}] proxy_on_http_call_response returned: {}",
                        module.name,
                        e
                    );
                }
            }
            Err(_) => {
                ftlog::debug!(
                    "[wasm:{}] proxy_on_http_call_response not exported",
                    module.name
                );
            }
        }

        // Check for local response
        let state = store.data();
        if let Some(local_response) = &state.http_ctx.local_response {
            return Ok(ModuleResult::LocalResponse(local_response.clone()));
        }

        // Check for modifications
        let modified_headers = if state.http_ctx.request_headers_modified {
            Some(state.http_ctx.request_headers.clone())
        } else {
            None
        };

        Ok(ModuleResult::Continue { modified_headers })
    }

    /// Execute on_request_body callback for specified modules
    ///
    /// Processes request body chunks through WASM modules.
    /// Returns potentially modified body data.
    pub async fn on_request_body_with_modules(
        &self,
        modules: &[ModuleRef],
        body: bytes::Bytes,
        end_of_stream: bool,
        request: Option<&RequestMeta<'_>>,
        sessions: Option<&RequestSessions>,
    ) -> BodyFilterResult {
        // B-563: 本文の段が受けた分（Envoy の `bytesReceived`。この段から見える）
        if let Some(s) = sessions {
            s.count_request_body(body.len());
        }
        let mut r = self
            .request_body_phase(modules, body, end_of_stream, request, sessions)
            .await;
        if let BodyFilterResult::LocalResponse(local) = &mut r {
            self.log_local_response(modules, sessions, local).await;
        }
        r
    }

    /// [`Self::on_request_body_with_modules`] の本体
    async fn request_body_phase(
        &self,
        modules: &[ModuleRef],
        body: bytes::Bytes,
        end_of_stream: bool,
        request: Option<&RequestMeta<'_>>,
        sessions: Option<&RequestSessions>,
    ) -> BodyFilterResult {
        let mut resolved = resolve_effective_modules(&self.registry, modules).peekable();

        if resolved.peek().is_none() {
            // F-61: モジュール未登録時はゼロコピーでそのまま返す
            return BodyFilterResult::Continue { body };
        }

        // F-61: `Bytes` の参照カウント共有でフィルタチェーンを回す（deep copy なし）
        let mut current_body = body;

        for (module, config) in resolved {
            let result = self
                .execute_on_request_body(
                    module,
                    config,
                    current_body.clone(),
                    end_of_stream,
                    request,
                    sessions,
                )
                .await;

            match result {
                Ok(BodyModuleResult::Continue { modified_body }) => {
                    if let Some(b) = modified_body {
                        current_body = b;
                    }
                }
                // 本文の段は本文全体で 1 回呼ぶので、Pause は待つものが無い（B-300）
                Ok(BodyModuleResult::Pause) => {
                    if let Some(resp) = self.record_failure(
                        module,
                        "request_body",
                        "unsupported_pause",
                        None,
                        sessions,
                    ) {
                        return BodyFilterResult::LocalResponse(resp);
                    }
                }
                Ok(BodyModuleResult::LocalResponse(resp)) => {
                    return BodyFilterResult::LocalResponse(resp);
                }
                Err(e) => {
                    if let Some(resp) = self.on_failure(module, "request_body", &e, sessions) {
                        return BodyFilterResult::LocalResponse(resp);
                    }
                }
            }
        }

        BodyFilterResult::Continue { body: current_body }
    }

    /// Execute on_request_body for specified modules ASYNCHRONOUSLY
    /// Note: runs inline in the current async task to avoid cross-thread waker issues with the thread-per-core runtime.
    pub async fn on_request_body_with_modules_async(
        &self,
        modules: &crate::wasm_plugin_config::WasmModules,
        body: bytes::Bytes,
        end_of_stream: bool,
    ) -> BodyFilterResult {
        // 呼び出し元の future に本体（数 KB）を埋め込まない（B-240）
        Box::pin(self.on_request_body_with_modules(
            modules,
            body,
            end_of_stream,
            None,
            modules.sessions(),
        ))
        .await
    }

    /// テスト用: モジュールのプールにあるインスタンスの数（F-271）
    #[cfg(test)]
    pub(crate) fn pooled_instances(&self, name: &str) -> usize {
        self.registry
            .get_module(name)
            .map(|m| m.pool.len())
            .unwrap_or(0)
    }

    /// テスト用: モジュールの使い回しのインスタンスを作り直した回数（`fail_reload`）
    #[cfg(test)]
    pub(crate) fn pool_generation(&self, name: &str) -> u64 {
        self.registry
            .get_module(name)
            .map(|m| m.pool.generation())
            .unwrap_or(0)
    }

    /// テスト用: 次にインスタンスを使うときに `proxy_on_delete` する context の数（B-177）
    #[cfg(test)]
    pub(crate) fn pending_deletes(&self, name: &str) -> usize {
        self.registry
            .get_module(name)
            .map(|m| m.pool.pending_deletes())
            .unwrap_or(0)
    }

    /// 要求本文のコールバックを呼ぶモジュール（`allow_request_body_read`）が含まれるか（F-271。HTTP/1.1・HTTP/2 は
    /// これが真の要求だけ本文を読み切ってから上流へ送る）
    pub fn wants_request_body(&self, modules: &[ModuleRef]) -> bool {
        // 借りるだけ（`get_module` は全ワーカー共有の `Arc` を複製して捨てる。F-329）
        modules.iter().any(|r| {
            self.registry
                .loaded_module(&r.name)
                .is_some_and(|m| m.capabilities.allow_request_body_read)
        })
    }

    /// Execute on_request_body for a single module
    async fn execute_on_request_body(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        body: bytes::Bytes,
        end_of_stream: bool,
        request: Option<&RequestMeta<'_>>,
        sessions: Option<&RequestSessions>,
    ) -> anyhow::Result<BodyModuleResult> {
        // Check capability
        if !module.capabilities.allow_request_body_read {
            return Ok(BodyModuleResult::Continue {
                modified_body: None,
            });
        }

        // Create context（F-271: 要求のメソッド・パス・ヘッダも見えるようにする）
        let mut sess = self.open_session(module, configuration, sessions).await?;
        let http_ctx = &mut sess.store.data_mut().http_ctx;
        if let Some(r) = request {
            http_ctx.set_request(
                r.method.clone(),
                r.path.clone(),
                r.headers.to_vec(),
                r.client_ip.clone(),
            );
        }
        let body_len = body.len();
        http_ctx.set_request_body(body, end_of_stream);

        // Call proxy_on_request_body
        // Signature: (context_id, body_size, end_of_stream) -> action
        let eos = i32::from(end_of_stream);
        let run = exports::call(
            &mut sess.store,
            sess.instance,
            |e| &mut e.on_request_body,
            "proxy_on_request_body",
            (sess.context_id, body_len as i32, eos),
        )
        .await
        .unwrap_or(Ok(0)); // Continue if not exported
        if let Some(consumed) = super::metering::fuel_consumed(&sess.store, &self.limits) {
            crate::metrics::observe_wasm_fuel_consumed(&module.name, "request_body", consumed);
        }

        // Check for local response / modifications（B-299: トラップの前のローカルレスポンスも返す）
        let (ok, settled) = self.settle(module, &mut sess, run).await;
        let result = match settled {
            Settled::Local(r) => {
                hand_over_code_details(&sess, sessions);
                Ok(BodyModuleResult::LocalResponse(r))
            }
            Settled::Failed(e) => Err(e),
            Settled::Pause { .. } => Ok(BodyModuleResult::Pause),
            Settled::Continue => {
                // F-61: 変更時は store からムーブで取り出す（clone による deep copy を排除）
                let ctx = &mut sess.store.data_mut().http_ctx;
                let modified_body = if ctx.request_body_modified {
                    Some(std::mem::take(&mut ctx.request_body).into_bytes())
                } else {
                    None
                };
                Ok(BodyModuleResult::Continue { modified_body })
            }
        };
        self.close_session(module, sess, ok, sessions, false).await;
        result
    }

    /// Execute on_response_body callback for specified modules
    ///
    /// Processes response body chunks through WASM modules (in reverse order).
    /// Returns potentially modified body data.
    pub async fn on_response_body_with_modules(
        &self,
        modules: &[ModuleRef],
        body: bytes::Bytes,
        end_of_stream: bool,
        sessions: Option<&RequestSessions>,
    ) -> BodyFilterResult {
        let mut r = self
            .response_body_phase(modules, body, end_of_stream, sessions)
            .await;
        if let BodyFilterResult::LocalResponse(local) = &mut r {
            self.log_local_response(modules, sessions, local).await;
        }
        r
    }

    /// [`Self::on_response_body_with_modules`] の本体
    async fn response_body_phase(
        &self,
        modules: &[ModuleRef],
        body: bytes::Bytes,
        end_of_stream: bool,
        sessions: Option<&RequestSessions>,
    ) -> BodyFilterResult {
        let mut resolved = resolve_effective_modules(&self.registry, modules)
            .rev()
            .peekable();

        if resolved.peek().is_none() {
            // F-61: モジュール未登録時はゼロコピーでそのまま返す
            return BodyFilterResult::Continue { body };
        }

        // F-61: `Bytes` の参照カウント共有でフィルタチェーンを回す（deep copy なし）
        let mut current_body = body;

        // Execute in reverse order for response
        for (module, config) in resolved {
            let result = self
                .execute_on_response_body(
                    module,
                    config,
                    current_body.clone(),
                    end_of_stream,
                    sessions,
                )
                .await;

            match result {
                Ok(BodyModuleResult::Continue { modified_body }) => {
                    if let Some(b) = modified_body {
                        current_body = b;
                    }
                }
                // 本文の段は本文全体で 1 回呼ぶので、Pause は待つものが無い（B-300）
                Ok(BodyModuleResult::Pause) => {
                    if let Some(resp) = self.record_failure(
                        module,
                        "response_body",
                        "unsupported_pause",
                        None,
                        sessions,
                    ) {
                        return BodyFilterResult::LocalResponse(resp);
                    }
                }
                Ok(BodyModuleResult::LocalResponse(resp)) => {
                    return BodyFilterResult::LocalResponse(resp);
                }
                Err(e) => {
                    if let Some(resp) = self.on_failure(module, "response_body", &e, sessions) {
                        return BodyFilterResult::LocalResponse(resp);
                    }
                }
            }
        }

        BodyFilterResult::Continue { body: current_body }
    }

    /// Execute on_response_body for specified modules ASYNCHRONOUSLY
    /// Note: runs inline in the current async task to avoid cross-thread waker issues with the thread-per-core runtime.
    pub async fn on_response_body_with_modules_async(
        &self,
        modules: &crate::wasm_plugin_config::WasmModules,
        body: bytes::Bytes,
        end_of_stream: bool,
    ) -> BodyFilterResult {
        // 呼び出し元の future に本体（数 KB）を埋め込まない（B-240）
        Box::pin(self.on_response_body_with_modules(
            modules,
            body,
            end_of_stream,
            modules.sessions(),
        ))
        .await
    }

    /// Execute on_response_body for a single module
    async fn execute_on_response_body(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        body: bytes::Bytes,
        end_of_stream: bool,
        sessions: Option<&RequestSessions>,
    ) -> anyhow::Result<BodyModuleResult> {
        // Check capability
        if !module.capabilities.allow_response_body_read {
            return Ok(BodyModuleResult::Continue {
                modified_body: None,
            });
        }

        // Create context
        let mut sess = self.open_session(module, configuration, sessions).await?;
        let body_len = body.len();
        sess.store
            .data_mut()
            .http_ctx
            .set_response_body(body, end_of_stream);

        // Call proxy_on_response_body
        // Signature: (context_id, body_size, end_of_stream) -> action
        let eos = i32::from(end_of_stream);
        let run = exports::call(
            &mut sess.store,
            sess.instance,
            |e| &mut e.on_response_body,
            "proxy_on_response_body",
            (sess.context_id, body_len as i32, eos),
        )
        .await
        .unwrap_or(Ok(0)); // Continue if not exported
        if let Some(consumed) = super::metering::fuel_consumed(&sess.store, &self.limits) {
            crate::metrics::observe_wasm_fuel_consumed(&module.name, "response_body", consumed);
        }

        // Check for local response / modifications（B-299: トラップの前のローカルレスポンスも返す）
        let (ok, settled) = self.settle(module, &mut sess, run).await;
        let result = match settled {
            Settled::Local(r) => {
                hand_over_code_details(&sess, sessions);
                Ok(BodyModuleResult::LocalResponse(r))
            }
            Settled::Failed(e) => Err(e),
            Settled::Pause { .. } => Ok(BodyModuleResult::Pause),
            Settled::Continue => {
                // F-61: 変更時は store からムーブで取り出す（clone による deep copy を排除）
                let ctx = &mut sess.store.data_mut().http_ctx;
                let modified_body = if ctx.response_body_modified {
                    Some(std::mem::take(&mut ctx.response_body).into_bytes())
                } else {
                    None
                };
                Ok(BodyModuleResult::Continue { modified_body })
            }
        };
        self.close_session(module, sess, ok, sessions, false).await;
        result
    }

    /// Execute on_log callback for specified modules
    ///
    /// Called at the end of HTTP request processing (log phase).
    /// This is the final callback before the stream is closed.
    ///
    /// B-177: `instance_reuse` のモジュールは要求の前のフェーズと同じ http context で `proxy_on_log` を呼び、
    /// その後 `proxy_on_delete` で context を消す。
    pub async fn on_log_with_modules(
        &self,
        modules: &[ModuleRef],
        sessions: Option<&RequestSessions>,
    ) {
        // プロキシした応答のヘッダは持っていない（F-336: ステータスだけを見せる）
        self.run_log_phase(modules, sessions, &mut Vec::new()).await;
    }

    /// ログの段（[`Self::on_log_with_modules`]）。`lent` は各モジュールの `proxy_on_log` の間だけ応答ヘッダとして読み取り
    /// 専用で貸す（F-336。ローカル応答のヘッダ。写さない。呼んだ後は元へ戻っている）
    async fn run_log_phase(
        &self,
        modules: &[ModuleRef],
        sessions: Option<&RequestSessions>,
        lent: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) {
        // F-329: ローカル応答の要求は要求の段の続きで `proxy_on_log`・`proxy_on_delete` を呼んだ。B-504: ログの段は
        // 1 要求に 1 回（呼ぶ箇所が増えたので、同じ要求でまた呼ばれても `proxy_on_log` を 2 回呼ばない）
        if sessions.is_some_and(RequestSessions::logged) {
            return;
        }
        if let Some(s) = sessions {
            s.set_logged();
        }
        // F-336: ログの段に見せる応答のステータス（0 は無い）
        let status = sessions.map_or(0, RequestSessions::response_status);
        let resolved = resolve_effective_modules(&self.registry, modules);

        for (module, config) in resolved {
            if let Err(e) = self
                .execute_on_log(module, config, sessions, status, lent)
                .await
            {
                crate::logging::log_throttled!(error, "[wasm:{}] on_log error: {}", module.name, e);
            }
        }
    }

    /// ローカル応答を返す前に、要求の並びがあればログの段（`proxy_on_log`・`proxy_on_delete`）を済ませる（F-336）。
    /// 応答のステータスを要求の並びに置き、ローカル応答のヘッダを読み取り専用で貸す（写さない。返すときは元のまま）。
    /// どのモジュールの数・`instance_reuse`・プロトコルでも、ログの段は応答を書く前に 1 回だけ走る（後の
    /// `on_request_complete_async` は何もしない。B-504）。要求の並びの無い呼び出し（メッシュ）は今までどおり何もしない
    async fn log_local_response(
        &self,
        modules: &[ModuleRef],
        sessions: Option<&RequestSessions>,
        local: &mut LocalResponse,
    ) {
        let Some(s) = sessions else {
            return;
        };
        s.set_response_status(local.status_code);
        // B-746: 閉じる求めは差し替えられた応答のもの（ローカル応答の求めは `LocalResponse::close`）
        s.set_close_requested(false);
        // B-564: 応答の出どころは、フィルタの details はローカル応答を取り出したところ（`hand_over_code_details`）、
        // `fail_closed` の 503 は `record_failure` が要求の並びへ置いてある
        if s.logged() {
            return;
        }
        // 呼び出し元の future に本体を埋め込まない（ローカル応答の要求だけ。後の `on_log` は確保しないので、要求あたりの
        // 確保の数は今と同じ。B-240）
        Box::pin(self.run_log_phase(modules, Some(s), &mut local.headers)).await;
    }

    /// Execute on_log for specified modules ASYNCHRONOUSLY
    /// Note: runs inline in the current async task to avoid cross-thread waker issues with the thread-per-core runtime.
    pub async fn on_log_with_modules_async(
        &self,
        modules: &crate::wasm_plugin_config::WasmModules,
    ) {
        // 呼び出し元の future に本体（数 KB）を埋め込まない（B-240）
        Box::pin(self.on_log_with_modules(modules, modules.sessions())).await;
    }

    /// Execute on_log for a single module
    ///
    /// F-271: `instance_reuse` のモジュールはプールのインスタンスで呼ぶ（要求ごとに `_start`・`on_configure` を
    /// 走らせない）。
    async fn execute_on_log(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        sessions: Option<&RequestSessions>,
        status: u16,
        lent: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> anyhow::Result<()> {
        // F-148: `config_size` に `configuration.len()` を渡すため、実体のバッファも必ず同じものを積む
        // （サイズだけ非ゼロで中身が空だと、モジュールが proxy_get_buffer(PluginConfiguration) で空を読む）。
        let mut sess = self
            .open_session_deferred(module, configuration, sessions)
            .await?;
        if sess.slot.as_ref().is_some() {
            return self.log_pooled(module, sess, sessions, status, lent).await;
        }

        // Call proxy_on_log
        // Signature: (context_id) -> void
        // F-336: 呼ぶ間だけ応答のステータスとヘッダを貸す（トラップ・燃料切れ・締切でも戻す）
        sess.store.data_mut().http_ctx.enter_log_phase(status, lent);
        let called = exports::call(
            &mut sess.store,
            sess.instance,
            |e| &mut e.on_log,
            "proxy_on_log",
            sess.context_id,
        )
        .await;
        sess.store.data_mut().http_ctx.leave_log_phase(lent);
        let mut ok = true;
        if let Some(r) = called {
            match r {
                Ok(()) => {
                    ftlog::debug!(
                        "[wasm:{}] proxy_on_log({}) OK",
                        module.name,
                        sess.context_id
                    )
                }
                Err(e) => {
                    ok = false;
                    ftlog::debug!("[wasm:{}] proxy_on_log error: {}", module.name, e)
                }
            }
        }
        self.close_session(module, sess, ok, sessions, true).await;

        Ok(())
    }

    /// プールのインスタンスの `proxy_on_log`。（作っていなければ `proxy_on_context_create`、）`proxy_on_log`、
    /// `proxy_on_delete` を 1 回のファイバーの出入りで呼ぶ（F-319。以前は 2〜3 回）。段のエラーの扱いは別々に
    /// 呼んでいたときと同じ（作る段の失敗はエラーで返し、`proxy_on_log`・`proxy_on_delete` の失敗はインスタンスを捨てる）
    async fn log_pooled(
        &self,
        module: &LoadedModule,
        mut sess: Session,
        sessions: Option<&RequestSessions>,
        status: u16,
        lent: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> anyhow::Result<()> {
        let mut steps = [exports::Step::Log(sess.context_id); exports::MAX_STEPS];
        let mut n = 0;
        if let Some((context_id, parent)) = sess.create_pending.take() {
            steps[n] = exports::Step::ContextCreate(context_id, parent);
            n += 1;
        }
        let log_at = n;
        steps[n] = exports::Step::Log(sess.context_id);
        n += 1;
        // `close_session` と同じ: context の ID を使い切ったインスタンスは消さずに捨てる
        let delete = sess.next_context_id < i32::MAX - 1;
        if delete {
            steps[n] = exports::Step::Delete(sess.context_id);
            n += 1;
        }
        // F-336: ログの段の間だけ応答を貸す（段が失敗しても返る）
        let log = exports::LogView {
            status,
            headers: std::mem::take(lent),
        };
        let mut chain = exports::call_chain_with(
            &mut sess.store,
            sess.instance,
            &steps[..n],
            (self.limits, Window::Callback),
            None,
            log,
        )
        .await;
        *lent = std::mem::take(&mut chain.log_headers);
        match chain.error {
            Some(e) if chain.done < log_at => {
                Self::release_session(module, sess, false, sessions, true);
                return Err(e);
            }
            Some(e) => {
                if chain.done == log_at {
                    ftlog::debug!("[wasm:{}] proxy_on_log error: {}", module.name, e);
                }
                Self::release_session(module, sess, false, sessions, true);
            }
            None => {
                ftlog::debug!(
                    "[wasm:{}] proxy_on_log({}) OK",
                    module.name,
                    sess.context_id
                );
                Self::release_session(module, sess, delete, sessions, true);
            }
        }
        Ok(())
    }

    /// Execute on_done callback for specified modules
    ///
    /// Called when an HTTP context is being deleted.
    /// Returns true if the module wants to keep the context alive (async operation pending).
    pub async fn on_done_with_modules(&self, modules: &[ModuleRef]) -> bool {
        let resolved = resolve_effective_modules(&self.registry, modules);

        let mut any_pending = false;

        for (module, config) in resolved {
            match self.execute_on_done(module, config).await {
                Ok(keep_alive) => {
                    if keep_alive {
                        any_pending = true;
                    }
                }
                Err(e) => {
                    crate::logging::log_throttled!(
                        error,
                        "[wasm:{}] on_done error: {}",
                        module.name,
                        e
                    );
                }
            }
        }

        any_pending
    }

    /// Execute on_done for a single module
    async fn execute_on_done(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
    ) -> anyhow::Result<bool> {
        // Create context
        // F-148: `execute_on_log` と同じ理由で configuration の実体も積む。
        let http_ctx = Self::plugin_ctx(module, configuration);
        let (mut store, instance) = self
            .callback_instance(module, configuration, http_ctx, true)
            .await?;
        let http_context_id = HTTP_CONTEXT_ID;

        // Call proxy_on_done
        // Signature: (context_id) -> bool (1 = keep alive, 0 = delete)
        if let Ok(func) = instance.get_typed_func::<i32, i32>(&mut store, "proxy_on_done") {
            match func.call_async(&mut store, http_context_id).await {
                Ok(result) => {
                    ftlog::debug!(
                        "[wasm:{}] proxy_on_done({}) => {}",
                        module.name,
                        http_context_id,
                        result
                    );
                    return Ok(result != 0);
                }
                Err(e) => ftlog::debug!("[wasm:{}] proxy_on_done error: {}", module.name, e),
            }
        }

        Ok(false)
    }

    /// Execute on_tick callback for a module
    ///
    /// Called periodically based on the tick period set by the module.
    /// This should be called on the root context.
    /// F-148: 単一モジュール名のみを取る API（ルート文脈が無い）のため、ここでは
    /// ルート単位の上書き設定は解決できず、常にモジュール定義側の `module.configuration` を使う。
    pub async fn on_tick(&self, module_name: &str) {
        let module = match self.registry.get_module(module_name) {
            Some(m) => m,
            None => return,
        };

        if let Err(e) = self.execute_on_tick(&module).await {
            crate::logging::log_throttled!(error, "[wasm:{}] on_tick error: {}", module_name, e);
        }
    }

    /// Execute on_tick for a single module
    async fn execute_on_tick(&self, module: &LoadedModule) -> anyhow::Result<()> {
        // Create context
        let http_ctx = Self::plugin_ctx(module, &module.configuration);
        let (mut store, instance) = self
            .callback_instance(module, &module.configuration, http_ctx, false)
            .await?;
        let root_context_id = ROOT_CONTEXT_ID;

        // Call proxy_on_tick on root context
        // Signature: (context_id) -> void
        if let Ok(func) = instance.get_typed_func::<i32, ()>(&mut store, "proxy_on_tick") {
            match func.call_async(&mut store, root_context_id).await {
                Ok(()) => {
                    ftlog::debug!(
                        "[wasm:{}] proxy_on_tick({}) OK",
                        module.name,
                        root_context_id
                    )
                }
                Err(e) => ftlog::debug!("[wasm:{}] proxy_on_tick error: {}", module.name, e),
            }
        }

        Ok(())
    }

    /// Execute on_request_trailers callback for specified modules
    ///
    /// Called when request trailers are received (HTTP/2, gRPC). With `sessions`, a local response
    /// is logged (`proxy_on_log`) before it is returned, like the other phases.
    pub async fn on_request_trailers_with_modules(
        &self,
        modules: &[ModuleRef],
        trailers: Vec<(Vec<u8>, Vec<u8>)>,
        sessions: Option<&RequestSessions>,
    ) -> FilterResult {
        // B-563: 要求トレーラは本文の後（以後の段の大きさは本文の全体）
        if let Some(s) = sessions {
            s.finish_request_body();
        }
        // 段の context も要求の並びで開く（ほかの段と同じ要求の属性・応答の出どころを見せる。以前は要求の並びを使わず、
        // `response.code_details` 等が無かった）
        let mut r = self
            .request_trailers_phase(modules, trailers, sessions)
            .await;
        if let FilterResult::LocalResponse(local) = &mut r {
            self.log_local_response(modules, sessions, local).await;
        }
        r
    }

    /// [`Self::on_request_trailers_with_modules`] の本体
    async fn request_trailers_phase(
        &self,
        modules: &[ModuleRef],
        trailers: Vec<(Vec<u8>, Vec<u8>)>,
        sessions: Option<&RequestSessions>,
    ) -> FilterResult {
        let mut resolved = resolve_effective_modules(&self.registry, modules).peekable();

        if resolved.peek().is_none() {
            return FilterResult::Continue {
                headers: trailers,
                body: None,
            };
        }

        let mut current_trailers = trailers;

        for (module, config) in resolved {
            let result = self
                .execute_on_request_trailers(module, config, &current_trailers, sessions)
                .await;

            match result {
                Ok(ModuleResult::Continue { modified_headers }) => {
                    if let Some(h) = modified_headers {
                        current_trailers = h;
                    }
                }
                // トレーラーの段の後に待つものは無い（B-300）
                Ok(ModuleResult::Pause) => {
                    if let Some(resp) = self.record_failure(
                        module,
                        "request_trailers",
                        "unsupported_pause",
                        None,
                        sessions,
                    ) {
                        return FilterResult::LocalResponse(resp);
                    }
                }
                Ok(ModuleResult::LocalResponse(resp)) => {
                    return FilterResult::LocalResponse(resp);
                }
                Err(e) => {
                    if let Some(resp) = self.on_failure(module, "request_trailers", &e, sessions) {
                        return FilterResult::LocalResponse(resp);
                    }
                }
            }
        }

        FilterResult::Continue {
            headers: current_trailers,
            body: None,
        }
    }

    /// Execute on_request_trailers for a single module
    async fn execute_on_request_trailers(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        trailers: &[(Vec<u8>, Vec<u8>)],
        sessions: Option<&RequestSessions>,
    ) -> anyhow::Result<ModuleResult> {
        // Create context
        let mut sess = self.open_session(module, configuration, sessions).await?;
        sess.store.data_mut().http_ctx.request_trailers = trailers.to_vec();

        // Call proxy_on_request_trailers
        // Signature: (context_id, num_trailers) -> action
        let run = exports::call(
            &mut sess.store,
            sess.instance,
            |e| &mut e.on_request_trailers,
            "proxy_on_request_trailers",
            (sess.context_id, trailers.len() as i32),
        )
        .await
        .unwrap_or(Ok(0));

        // B-299: トラップの前のローカルレスポンスも返す
        let (ok, settled) = self.settle(module, &mut sess, run).await;
        let result = match settled {
            Settled::Local(r) => {
                hand_over_code_details(&sess, sessions);
                Ok(ModuleResult::LocalResponse(r))
            }
            Settled::Failed(e) => Err(e),
            Settled::Pause { .. } => Ok(ModuleResult::Pause),
            Settled::Continue => {
                let ctx = &mut sess.store.data_mut().http_ctx;
                let modified_headers = if ctx.request_headers_modified {
                    Some(std::mem::take(&mut ctx.request_trailers))
                } else {
                    None
                };
                Ok(ModuleResult::Continue { modified_headers })
            }
        };
        self.close_session(module, sess, ok, sessions, false).await;
        result
    }

    /// Execute on_response_trailers callback for specified modules
    ///
    /// Called when response trailers are received (HTTP/2, gRPC).
    ///
    /// 段の context は要求の並び（`sessions`）で開く（ほかの段と同じ要求の属性・応答の出どころを見せる）。ローカル応答は
    /// 送れないので、その details・失敗の 503 の出どころは要求の並びへ置かない
    pub async fn on_response_trailers_with_modules(
        &self,
        modules: &[ModuleRef],
        trailers: Vec<(Vec<u8>, Vec<u8>)>,
        sessions: Option<&RequestSessions>,
    ) -> FilterResult {
        let mut resolved = resolve_effective_modules(&self.registry, modules)
            .rev()
            .peekable();

        if resolved.peek().is_none() {
            return FilterResult::Continue {
                headers: trailers,
                body: None,
            };
        }

        let mut current_trailers = trailers;

        // Execute in reverse order for response
        for (module, config) in resolved {
            let result = self
                .execute_on_response_trailers(module, config, &current_trailers, sessions)
                .await;

            match result {
                Ok(ModuleResult::Continue { modified_headers }) => {
                    if let Some(h) = modified_headers {
                        current_trailers = h;
                    }
                }
                // トレーラーの段の後に待つものは無い（B-300）
                Ok(ModuleResult::Pause) => {
                    if let Some(resp) = self.record_failure(
                        module,
                        "response_trailers",
                        "unsupported_pause",
                        None,
                        None,
                    ) {
                        return FilterResult::LocalResponse(resp);
                    }
                }
                Ok(ModuleResult::LocalResponse(resp)) => {
                    return FilterResult::LocalResponse(resp);
                }
                Err(e) => {
                    if let Some(resp) = self.on_failure(module, "response_trailers", &e, None) {
                        return FilterResult::LocalResponse(resp);
                    }
                }
            }
        }

        FilterResult::Continue {
            headers: current_trailers,
            body: None,
        }
    }

    /// Execute on_response_trailers for a single module
    async fn execute_on_response_trailers(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        trailers: &[(Vec<u8>, Vec<u8>)],
        sessions: Option<&RequestSessions>,
    ) -> anyhow::Result<ModuleResult> {
        // Create context
        let mut sess = self.open_session(module, configuration, sessions).await?;
        sess.store.data_mut().http_ctx.response_trailers = trailers.to_vec();

        // Call proxy_on_response_trailers
        // Signature: (context_id, num_trailers) -> action
        let run = exports::call(
            &mut sess.store,
            sess.instance,
            |e| &mut e.on_response_trailers,
            "proxy_on_response_trailers",
            (sess.context_id, trailers.len() as i32),
        )
        .await
        .unwrap_or(Ok(0));

        // B-299: トラップの前のローカルレスポンスも返す
        let (ok, settled) = self.settle(module, &mut sess, run).await;
        let result = match settled {
            Settled::Local(r) => Ok(ModuleResult::LocalResponse(r)),
            Settled::Failed(e) => Err(e),
            Settled::Pause { .. } => Ok(ModuleResult::Pause),
            Settled::Continue => {
                let ctx = &mut sess.store.data_mut().http_ctx;
                let modified_headers = if ctx.response_headers_modified {
                    Some(std::mem::take(&mut ctx.response_trailers))
                } else {
                    None
                };
                Ok(ModuleResult::Continue { modified_headers })
            }
        };
        self.close_session(module, sess, ok, sessions, false).await;
        result
    }

    /// Execute on_queue_ready callback for a module
    ///
    /// Called when a message is enqueued to a shared queue that the module is subscribed to.
    /// F-148: 単一モジュール名のみを取る API（ルート文脈が無い）のため、ここでは
    /// ルート単位の上書き設定は解決できず、常にモジュール定義側の `module.configuration` を使う。
    pub async fn on_queue_ready(&self, module_name: &str, queue_id: u32) {
        let module = match self.registry.get_module(module_name) {
            Some(m) => m,
            None => return,
        };

        if let Err(e) = self.execute_on_queue_ready(&module, queue_id).await {
            crate::logging::log_throttled!(
                error,
                "[wasm:{}] on_queue_ready error: {}",
                module_name,
                e
            );
        }
    }

    /// Execute on_queue_ready for a single module
    async fn execute_on_queue_ready(
        &self,
        module: &LoadedModule,
        queue_id: u32,
    ) -> anyhow::Result<()> {
        // Create context
        let http_ctx = Self::plugin_ctx(module, &module.configuration);
        let (mut store, instance) = self
            .callback_instance(module, &module.configuration, http_ctx, false)
            .await?;
        let root_context_id = ROOT_CONTEXT_ID;

        // Call proxy_on_queue_ready
        // Signature: (context_id, queue_id) -> void
        if let Ok(func) =
            instance.get_typed_func::<(i32, i32), ()>(&mut store, "proxy_on_queue_ready")
        {
            match func
                .call_async(&mut store, (root_context_id, queue_id as i32))
                .await
            {
                Ok(()) => {
                    ftlog::debug!(
                        "[wasm:{}] proxy_on_queue_ready({}, {}) OK",
                        module.name,
                        root_context_id,
                        queue_id
                    )
                }
                Err(e) => ftlog::debug!("[wasm:{}] proxy_on_queue_ready error: {}", module.name, e),
            }
        }

        Ok(())
    }

    // =========================================================================
    // P3: gRPC Response Callbacks
    // =========================================================================

    /// Execute on_grpc_receive_initial_metadata callback for a module
    ///
    /// Called when initial metadata is received from a gRPC call.
    /// F-148: 単一モジュール名のみを取る API（ルート文脈が無い）のため、ここでは
    /// ルート単位の上書き設定は解決できず、常にモジュール定義側の `module.configuration` を使う。
    #[cfg(feature = "grpc")]
    pub async fn on_grpc_receive_initial_metadata(
        &self,
        module_name: &str,
        call_id: u32,
        headers: &[(bytes::Bytes, bytes::Bytes)],
    ) {
        let module = match self.registry.get_module(module_name) {
            Some(m) => m,
            None => return,
        };

        if let Err(e) = self
            .execute_on_grpc_receive_initial_metadata(&module, call_id, headers)
            .await
        {
            crate::logging::log_throttled!(
                error,
                "[wasm:{}] on_grpc_receive_initial_metadata error: {}",
                module_name,
                e
            );
        }
    }

    #[cfg(feature = "grpc")]
    async fn execute_on_grpc_receive_initial_metadata(
        &self,
        module: &LoadedModule,
        call_id: u32,
        headers: &[(bytes::Bytes, bytes::Bytes)],
    ) -> anyhow::Result<()> {
        // Create context
        let mut http_ctx = Self::plugin_ctx(module, &module.configuration);
        // F-134: MapType::GrpcReceiveInitialMetadata(4) のバックストア。
        // ゲストが proxy_on_grpc_receive_initial_metadata 内で
        // proxy_get_header_map_pairs(GrpcReceiveInitialMetadata) を呼べるようにする。
        // F-160: `grpc_receive_initial_metadata` の型（`Vec<(Vec<u8>, Vec<u8>)>`）は
        // `headers.rs::get_headers` が全マップ共通で使うため変更しない
        // （変更すると 15 ファイル・100 箇所に波及するため対象外）。
        // 境界の `to_vec()` はここでの 1 回のみ（変更前と同等のコピー回数）。
        http_ctx.grpc_receive_initial_metadata = headers
            .iter()
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect();

        let (mut store, instance) = self
            .callback_instance(module, &module.configuration, http_ctx, true)
            .await?;

        // Call proxy_on_grpc_receive_initial_metadata
        // Signature: (plugin_context_id, call_id, num_headers) -> void
        if let Ok(func) = instance.get_typed_func::<(i32, i32, i32), ()>(
            &mut store,
            "proxy_on_grpc_receive_initial_metadata",
        ) {
            let num_headers = headers.len() as i32;
            match func
                .call_async(&mut store, (ROOT_CONTEXT_ID, call_id as i32, num_headers))
                .await
            {
                Ok(()) => {
                    ftlog::debug!(
                        "[wasm:{}] proxy_on_grpc_receive_initial_metadata({}, {}, {}) OK",
                        module.name,
                        ROOT_CONTEXT_ID,
                        call_id,
                        num_headers
                    )
                }
                Err(e) => ftlog::debug!(
                    "[wasm:{}] proxy_on_grpc_receive_initial_metadata error: {}",
                    module.name,
                    e
                ),
            }
        }

        Ok(())
    }

    /// Execute on_grpc_receive callback for a module
    ///
    /// Called when a gRPC message is received.
    /// F-148: 単一モジュール名のみを取る API（ルート文脈が無い）のため、ここでは
    /// ルート単位の上書き設定は解決できず、常にモジュール定義側の `module.configuration` を使う。
    #[cfg(feature = "grpc")]
    pub async fn on_grpc_receive(&self, module_name: &str, call_id: u32, message: &[u8]) {
        let module = match self.registry.get_module(module_name) {
            Some(m) => m,
            None => return,
        };

        if let Err(e) = self
            .execute_on_grpc_receive(&module, call_id, message)
            .await
        {
            crate::logging::log_throttled!(
                error,
                "[wasm:{}] on_grpc_receive error: {}",
                module_name,
                e
            );
        }
    }

    #[cfg(feature = "grpc")]
    async fn execute_on_grpc_receive(
        &self,
        module: &LoadedModule,
        call_id: u32,
        message: &[u8],
    ) -> anyhow::Result<()> {
        // Create context
        let mut http_ctx = Self::plugin_ctx(module, &module.configuration);
        // F-134: BufferType::GrpcReceiveBuffer(5) のバックストア。
        http_ctx.grpc_receive_message = bytes::Bytes::copy_from_slice(message);

        let (mut store, instance) = self
            .callback_instance(module, &module.configuration, http_ctx, true)
            .await?;

        // Call proxy_on_grpc_receive
        // Signature: (plugin_context_id, call_id, message_size) -> void
        if let Ok(func) =
            instance.get_typed_func::<(i32, i32, i32), ()>(&mut store, "proxy_on_grpc_receive")
        {
            let message_size = message.len() as i32;
            match func
                .call_async(&mut store, (ROOT_CONTEXT_ID, call_id as i32, message_size))
                .await
            {
                Ok(()) => {
                    ftlog::debug!(
                        "[wasm:{}] proxy_on_grpc_receive({}, {}, {}) OK",
                        module.name,
                        ROOT_CONTEXT_ID,
                        call_id,
                        message_size
                    )
                }
                Err(e) => {
                    ftlog::debug!("[wasm:{}] proxy_on_grpc_receive error: {}", module.name, e)
                }
            }
        }

        Ok(())
    }

    /// Execute on_grpc_receive_trailing_metadata callback for a module
    ///
    /// Called when trailing metadata is received from a gRPC call.
    /// F-148: 単一モジュール名のみを取る API（ルート文脈が無い）のため、ここでは
    /// ルート単位の上書き設定は解決できず、常にモジュール定義側の `module.configuration` を使う。
    #[cfg(feature = "grpc")]
    pub async fn on_grpc_receive_trailing_metadata(
        &self,
        module_name: &str,
        call_id: u32,
        trailers: &[(bytes::Bytes, bytes::Bytes)],
    ) {
        let module = match self.registry.get_module(module_name) {
            Some(m) => m,
            None => return,
        };

        if let Err(e) = self
            .execute_on_grpc_receive_trailing_metadata(&module, call_id, trailers)
            .await
        {
            crate::logging::log_throttled!(
                error,
                "[wasm:{}] on_grpc_receive_trailing_metadata error: {}",
                module_name,
                e
            );
        }
    }

    #[cfg(feature = "grpc")]
    async fn execute_on_grpc_receive_trailing_metadata(
        &self,
        module: &LoadedModule,
        call_id: u32,
        trailers: &[(bytes::Bytes, bytes::Bytes)],
    ) -> anyhow::Result<()> {
        // Create context
        let mut http_ctx = Self::plugin_ctx(module, &module.configuration);
        // F-134: MapType::GrpcReceiveTrailingMetadata(5) のバックストア。
        // F-160: `grpc_receive_trailing_metadata` の型は headers.rs 共通のため
        // 変更しない。境界の `to_vec()` はここでの 1 回のみ。
        http_ctx.grpc_receive_trailing_metadata = trailers
            .iter()
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect();

        let (mut store, instance) = self
            .callback_instance(module, &module.configuration, http_ctx, true)
            .await?;

        // Call proxy_on_grpc_receive_trailing_metadata
        // Signature: (plugin_context_id, call_id, num_trailers) -> void
        if let Ok(func) = instance.get_typed_func::<(i32, i32, i32), ()>(
            &mut store,
            "proxy_on_grpc_receive_trailing_metadata",
        ) {
            let num_trailers = trailers.len() as i32;
            match func
                .call_async(&mut store, (ROOT_CONTEXT_ID, call_id as i32, num_trailers))
                .await
            {
                Ok(()) => {
                    ftlog::debug!(
                        "[wasm:{}] proxy_on_grpc_receive_trailing_metadata({}, {}, {}) OK",
                        module.name,
                        ROOT_CONTEXT_ID,
                        call_id,
                        num_trailers
                    )
                }
                Err(e) => ftlog::debug!(
                    "[wasm:{}] proxy_on_grpc_receive_trailing_metadata error: {}",
                    module.name,
                    e
                ),
            }
        }

        Ok(())
    }

    /// Execute on_grpc_close callback for a module
    ///
    /// Called when a gRPC call is closed.
    /// F-148: 単一モジュール名のみを取る API（ルート文脈が無い）のため、ここでは
    /// ルート単位の上書き設定は解決できず、常にモジュール定義側の `module.configuration` を使う。
    #[cfg(feature = "grpc")]
    pub async fn on_grpc_close(&self, module_name: &str, call_id: u32, status_code: i32) {
        let module = match self.registry.get_module(module_name) {
            Some(m) => m,
            None => return,
        };

        if let Err(e) = self
            .execute_on_grpc_close(&module, call_id, status_code)
            .await
        {
            crate::logging::log_throttled!(
                error,
                "[wasm:{}] on_grpc_close error: {}",
                module_name,
                e
            );
        }
    }

    #[cfg(feature = "grpc")]
    async fn execute_on_grpc_close(
        &self,
        module: &LoadedModule,
        call_id: u32,
        status_code: i32,
    ) -> anyhow::Result<()> {
        // Create context
        let http_ctx = Self::plugin_ctx(module, &module.configuration);

        let (mut store, instance) = self
            .callback_instance(module, &module.configuration, http_ctx, true)
            .await?;

        // Call proxy_on_grpc_close
        // Signature: (plugin_context_id, call_id, status_code) -> void
        if let Ok(func) =
            instance.get_typed_func::<(i32, i32, i32), ()>(&mut store, "proxy_on_grpc_close")
        {
            match func
                .call_async(&mut store, (ROOT_CONTEXT_ID, call_id as i32, status_code))
                .await
            {
                Ok(()) => {
                    ftlog::debug!(
                        "[wasm:{}] proxy_on_grpc_close({}, {}, {}) OK",
                        module.name,
                        ROOT_CONTEXT_ID,
                        call_id,
                        status_code
                    )
                }
                Err(e) => {
                    ftlog::debug!("[wasm:{}] proxy_on_grpc_close error: {}", module.name, e)
                }
            }
        }

        Ok(())
    }

    // ========================================================================
    // Network Filter (L4 TCP/UDP stream, F-133)
    //
    // Proxy-Wasm の network filter ABI（`proxy_on_new_connection` /
    // `proxy_on_downstream_data` / `proxy_on_upstream_data` /
    // `proxy_on_downstream_connection_close` / `proxy_on_upstream_connection_close`）。
    // F-134: 以前は接尾辞 `_connection` を欠いた誤った名前
    // （`proxy_on_downstream_close`/`proxy_on_upstream_close`）を呼んでおり、実 SDK
    // （proxy-wasm-rust-sdk 等）でビルドしたモジュールではクローズコールバックが
    // 一度も発火しなかった（フィクスチャが誤った名前に手書きで合わせていたため
    // E2E は偶然通っていた）。HTTP コンテキストと異なり
    // ヘッダが無く、生バイト列のみを扱う。`proxy_get_buffer_bytes`/`proxy_set_buffer_bytes`
    // の `BufferType::DownstreamData=2`/`UpstreamData=3` 経由でデータを読み書きする。
    // ========================================================================

    /// L4 の接続の両端（`source.*`・`destination.*`。B-562）。リスナーのモジュールのどれかがそれを読めるときだけ、接続ごとに
    /// 1 回作る（自分の側は `destination.*` を読めるときだけ `getsockname` する）。HTTP の要求と同じく IPv4 射影のアドレスは
    /// IPv4 に、Unix ドメインソケットはソケットの名前にする（[`crate::wasm::ConnAddrs::accepted`]）
    pub fn network_conn(
        &self,
        modules: &[ModuleRef],
        peer: std::net::SocketAddr,
        fd: crate::runtime::handle::RawFd,
    ) -> Option<Arc<crate::wasm::ConnAddrs>> {
        let attrs = modules
            .iter()
            .filter_map(|m| self.registry.loaded_module(&m.name))
            .fold(0u8, |a, lm| a | lm.capabilities.attr_groups());
        if attrs & (attr_group::SOURCE | attr_group::DESTINATION) == 0 {
            return None;
        }
        Some(Arc::new(crate::wasm::ConnAddrs::accepted(
            peer,
            Some(fd),
            attrs & attr_group::DESTINATION != 0,
        )))
    }

    /// Execute `proxy_on_new_connection` for specified modules（接続確立時に 1 回）。`conn` は接続の両端
    /// （[`Self::network_conn`]。どのモジュールも読めなければ `None`）
    pub async fn on_new_connection_with_modules(
        &self,
        modules: &[ModuleRef],
        conn: Option<&Arc<crate::wasm::ConnAddrs>>,
    ) -> NetworkAction {
        let resolved = resolve_effective_modules(&self.registry, modules);

        for (module, config) in resolved {
            match self.execute_on_new_connection(module, config, conn).await {
                Ok(NetworkAction::Close) => return NetworkAction::Close,
                Ok(NetworkAction::Continue) => {}
                // B-319: 失敗は `failure_policy` に従う（以前は記録するだけで接続を通していた。F10）
                Err(e) => {
                    if self
                        .on_failure(module, "new_connection", &e, None)
                        .is_some()
                    {
                        return NetworkAction::Close;
                    }
                }
            }
        }
        NetworkAction::Continue
    }

    async fn execute_on_new_connection(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        conn: Option<&Arc<crate::wasm::ConnAddrs>>,
    ) -> anyhow::Result<NetworkAction> {
        let mut http_ctx = HttpContext::for_module(1, module);
        http_ctx.network_conn = conn.cloned();
        http_ctx.plugin_name = module.name.clone();
        http_ctx.plugin_root_id = module.root_id.clone();
        http_ctx.plugin_configuration = configuration.clone();
        http_ctx.plugin_data = module.data_files.clone();

        let (mut store, instance) = self.fresh_instance(module, configuration, http_ctx).await?;
        let stream_context_id = 2i32;
        let root_context_id = 1i32;
        // network filter (stream) context は root context の子として作る。
        if let Ok(func) =
            instance.get_typed_func::<(i32, i32), ()>(&mut store, "proxy_on_context_create")
        {
            let _ = func
                .call_async(&mut store, (stream_context_id, root_context_id))
                .await;
        }

        if let Ok(func) =
            instance.get_typed_func::<(i32,), i32>(&mut store, "proxy_on_new_connection")
        {
            let _ = func.call_async(&mut store, (stream_context_id,)).await?;
        }

        if store.data().http_ctx.close_requested {
            Ok(NetworkAction::Close)
        } else {
            Ok(NetworkAction::Continue)
        }
    }

    /// Execute `proxy_on_downstream_data`（クライアント → プロキシ方向のデータ）を
    /// 指定モジュール群に対して実行する。
    pub async fn on_downstream_data_with_modules(
        &self,
        modules: &[ModuleRef],
        data: bytes::Bytes,
        end_of_stream: bool,
        conn: Option<&Arc<crate::wasm::ConnAddrs>>,
    ) -> NetworkFilterResult {
        self.run_network_data_filters(
            modules,
            data,
            end_of_stream,
            NetworkDataDirection::Downstream,
            conn,
        )
        .await
    }

    /// Execute `proxy_on_upstream_data`（バックエンド → プロキシ方向のデータ）を
    /// 指定モジュール群に対して実行する。
    pub async fn on_upstream_data_with_modules(
        &self,
        modules: &[ModuleRef],
        data: bytes::Bytes,
        end_of_stream: bool,
        conn: Option<&Arc<crate::wasm::ConnAddrs>>,
    ) -> NetworkFilterResult {
        self.run_network_data_filters(
            modules,
            data,
            end_of_stream,
            NetworkDataDirection::Upstream,
            conn,
        )
        .await
    }

    async fn run_network_data_filters(
        &self,
        modules: &[ModuleRef],
        data: bytes::Bytes,
        end_of_stream: bool,
        direction: NetworkDataDirection,
        conn: Option<&Arc<crate::wasm::ConnAddrs>>,
    ) -> NetworkFilterResult {
        let mut resolved = resolve_effective_modules(&self.registry, modules).peekable();

        if resolved.peek().is_none() {
            return NetworkFilterResult::Continue { data };
        }

        let mut current = data;
        for (module, config) in resolved {
            // Bytes の clone は参照カウント共有のみ（deep copy なし）。
            let result = self
                .execute_on_network_data(
                    module,
                    config,
                    current.clone(),
                    end_of_stream,
                    direction,
                    conn,
                )
                .await;
            match result {
                Ok(NetworkDataModuleResult::Continue { data }) => current = data,
                Ok(NetworkDataModuleResult::Pause) => return NetworkFilterResult::Pause,
                Ok(NetworkDataModuleResult::Close) => return NetworkFilterResult::Close,
                // B-319: 失敗は `failure_policy` に従う（fail_closed なら閉じる。F10）
                Err(e) => {
                    if self
                        .on_failure(module, direction.phase(), &e, None)
                        .is_some()
                    {
                        return NetworkFilterResult::Close;
                    }
                }
            }
        }

        NetworkFilterResult::Continue { data: current }
    }

    async fn execute_on_network_data(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        data: bytes::Bytes,
        end_of_stream: bool,
        direction: NetworkDataDirection,
        conn: Option<&Arc<crate::wasm::ConnAddrs>>,
    ) -> anyhow::Result<NetworkDataModuleResult> {
        let data_len = data.len() as i32;
        let mut http_ctx = HttpContext::for_module(1, module);
        http_ctx.network_conn = conn.cloned();
        match direction {
            NetworkDataDirection::Downstream => {
                http_ctx.downstream_data = crate::wasm::context::BodyBuffer::Shared(data)
            }
            NetworkDataDirection::Upstream => {
                http_ctx.upstream_data = crate::wasm::context::BodyBuffer::Shared(data)
            }
        }
        http_ctx.plugin_name = module.name.clone();
        http_ctx.plugin_root_id = module.root_id.clone();
        http_ctx.plugin_configuration = configuration.clone();
        http_ctx.plugin_data = module.data_files.clone();

        let (mut store, instance) = self.fresh_instance(module, configuration, http_ctx).await?;
        let stream_context_id = 2i32;
        let root_context_id = 1i32;
        if let Ok(func) =
            instance.get_typed_func::<(i32, i32), ()>(&mut store, "proxy_on_context_create")
        {
            let _ = func
                .call_async(&mut store, (stream_context_id, root_context_id))
                .await;
        }

        let callback_name = direction.callback_name();
        let end_of_stream_i32 = if end_of_stream { 1 } else { 0 };
        let mut action = ACTION_CONTINUE;
        if let Ok(func) = instance.get_typed_func::<(i32, i32, i32), i32>(&mut store, callback_name)
        {
            action = func
                .call_async(&mut store, (stream_context_id, data_len, end_of_stream_i32))
                .await?;
        }

        let state = store.data();
        // `proxy_close_stream` 呼び出し（close_requested）を最優先で判定し、次に
        // `proxy_action_t`（Continue=0/Pause=1）の戻り値で Pause を判定する。
        if state.http_ctx.close_requested {
            return Ok(NetworkDataModuleResult::Close);
        }
        if action == ACTION_PAUSE {
            return Ok(NetworkDataModuleResult::Pause);
        }

        let modified = match direction {
            NetworkDataDirection::Downstream => {
                if state.http_ctx.downstream_data_modified {
                    Some(state.http_ctx.downstream_data.share())
                } else {
                    None
                }
            }
            NetworkDataDirection::Upstream => {
                if state.http_ctx.upstream_data_modified {
                    Some(state.http_ctx.upstream_data.share())
                } else {
                    None
                }
            }
        };

        match modified {
            Some(data) => Ok(NetworkDataModuleResult::Continue { data }),
            None => Ok(NetworkDataModuleResult::Continue {
                data: match direction {
                    NetworkDataDirection::Downstream => state.http_ctx.downstream_data.share(),
                    NetworkDataDirection::Upstream => state.http_ctx.upstream_data.share(),
                },
            }),
        }
    }

    /// Execute `proxy_on_downstream_connection_close`（クライアント側接続クローズ通知、1 回のみ）。
    ///
    /// F-134: ABI v0.2.1 の正しいエクスポート名は `proxy_on_downstream_connection_close`
    /// （旧実装は `_connection` を欠いた `proxy_on_downstream_close` を呼んでいたため、
    /// 実 SDK ビルドのモジュールでは一度も発火しなかった）。
    pub async fn on_downstream_close_with_modules(
        &self,
        modules: &[ModuleRef],
        conn: Option<&Arc<crate::wasm::ConnAddrs>>,
    ) {
        self.run_network_close(modules, "proxy_on_downstream_connection_close", conn)
            .await
    }

    /// Execute `proxy_on_upstream_connection_close`（バックエンド側接続クローズ通知、1 回のみ）。
    ///
    /// F-134: ABI v0.2.1 の正しいエクスポート名は `proxy_on_upstream_connection_close`
    /// （旧実装は `_connection` を欠いた `proxy_on_upstream_close` を呼んでいたため、
    /// 実 SDK ビルドのモジュールでは一度も発火しなかった）。
    pub async fn on_upstream_close_with_modules(
        &self,
        modules: &[ModuleRef],
        conn: Option<&Arc<crate::wasm::ConnAddrs>>,
    ) {
        self.run_network_close(modules, "proxy_on_upstream_connection_close", conn)
            .await
    }

    async fn run_network_close(
        &self,
        modules: &[ModuleRef],
        callback_name: &str,
        conn: Option<&Arc<crate::wasm::ConnAddrs>>,
    ) {
        let resolved = resolve_effective_modules(&self.registry, modules);

        for (module, config) in resolved {
            if let Err(e) = self
                .execute_on_network_close(module, config, callback_name, conn)
                .await
            {
                crate::logging::log_throttled!(
                    error,
                    "[wasm:{}] {} error: {}",
                    module.name,
                    callback_name,
                    e
                );
            }
        }
    }

    async fn execute_on_network_close(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        callback_name: &str,
        conn: Option<&Arc<crate::wasm::ConnAddrs>>,
    ) -> anyhow::Result<()> {
        let mut http_ctx = HttpContext::for_module(1, module);
        http_ctx.network_conn = conn.cloned();
        http_ctx.plugin_name = module.name.clone();
        http_ctx.plugin_root_id = module.root_id.clone();
        http_ctx.plugin_configuration = configuration.clone();
        http_ctx.plugin_data = module.data_files.clone();

        let (mut store, instance) = self.fresh_instance(module, configuration, http_ctx).await?;
        let stream_context_id = 2i32;
        let root_context_id = 1i32;
        if let Ok(func) =
            instance.get_typed_func::<(i32, i32), ()>(&mut store, "proxy_on_context_create")
        {
            let _ = func
                .call_async(&mut store, (stream_context_id, root_context_id))
                .await;
        }

        // Signature: (context_id, close_type) -> void（close_type は未使用のため 0 固定）
        if let Ok(func) = instance.get_typed_func::<(i32, i32), ()>(&mut store, callback_name) {
            let _ = func.call_async(&mut store, (stream_context_id, 0)).await;
        }

        Ok(())
    }
}

/// network data (downstream/upstream) の方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetworkDataDirection {
    Downstream,
    Upstream,
}

impl NetworkDataDirection {
    fn callback_name(self) -> &'static str {
        match self {
            NetworkDataDirection::Downstream => "proxy_on_downstream_data",
            NetworkDataDirection::Upstream => "proxy_on_upstream_data",
        }
    }
    /// 失敗の記録（`failure_policy`・メトリクス）の段の名前
    fn phase(self) -> &'static str {
        match self {
            NetworkDataDirection::Downstream => "downstream_data",
            NetworkDataDirection::Upstream => "upstream_data",
        }
    }
}

/// `proxy_on_new_connection` の結果（Close は `proxy_close_stream` 呼び出しで検知）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkAction {
    Continue,
    Close,
}

/// 単一モジュールの network data フィルタ実行結果（内部用）。
enum NetworkDataModuleResult {
    Continue { data: bytes::Bytes },
    Pause,
    Close,
}

/// network data フィルタチェーン全体の実行結果。
pub enum NetworkFilterResult {
    /// 転送を継続する（`data` は書き換え後、または未変更の場合はそのまま）。
    Continue { data: bytes::Bytes },
    /// 判断にもっとデータが要る（呼び出し側はデータを転送せずに持ち、次に読んだ分と合わせて渡し直す）。
    Pause,
    /// 接続をクローズする（`proxy_close_stream` が呼ばれた）。
    Close,
}

/// Result from a single module execution
enum ModuleResult {
    Continue {
        modified_headers: Option<Vec<(Vec<u8>, Vec<u8>)>>,
    },
    Pause,
    LocalResponse(LocalResponse),
}

/// ヘッダ系フィルタの実行結果（F-43: ヘッダ本体はムーブスルーで別途返すため持たない）
/// 要求の本文のコールバックに見せる要求の情報（F-271。モジュールが本文の段でパス・ヘッダを読める）
pub struct RequestMeta<'a> {
    pub method: &'a Arc<str>,
    pub path: &'a Arc<str>,
    pub headers: &'a [(Vec<u8>, Vec<u8>)],
    pub client_ip: &'a Arc<str>,
}

/// 1 回の HTTP のコールバックに使うインスタンス（F-271。[`FilterEngine::open_session`]）
struct Session {
    store: Store<HostState>,
    instance: wasmtime::Instance,
    /// このコールバックの http context の ID
    context_id: i32,
    /// `instance_reuse` のインスタンス（終わったらプールへ戻す）
    slot: SlotGuard,
    /// context が要求の終わり（`on_log`）まで続く（B-177）
    request_scoped: bool,
    /// プールのインスタンスの次の http context の ID
    next_context_id: i32,
    /// まだ呼んでいない `proxy_on_context_create` の (context, 親)（F-319。[`FilterEngine::open_session_deferred`]）
    create_pending: Option<(i32, i32)>,
}

/// 取り出しているプールのインスタンスの枠。`close_session` を通らずに捨てられたら（エラーで途中で返った等）
/// インスタンスは戻らないので枠を捨てる（待っている要求を起こしてエラーにする。永久に待たせない）
struct SlotGuard(Option<std::rc::Rc<InstanceSlot>>);

impl SlotGuard {
    fn as_ref(&self) -> Option<&std::rc::Rc<InstanceSlot>> {
        self.0.as_ref()
    }

    fn take(&mut self) -> Option<std::rc::Rc<InstanceSlot>> {
        self.0.take()
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if let Some(slot) = self.0.take() {
            slot.discard();
        }
    }
}

impl Session {
    fn pooled(
        p: PooledInstance,
        slot: std::rc::Rc<InstanceSlot>,
        context_id: i32,
        request_scoped: bool,
    ) -> Self {
        let mut store = p.store;
        // B-959: 段の終わり（`release_session`）まで、`http_call` を context に溜める
        store.data_mut().http_ctx.http_calls_held = true;
        Session {
            store,
            instance: p.instance,
            context_id,
            slot: SlotGuard(Some(slot)),
            request_scoped,
            next_context_id: p.next_context_id,
            create_pending: None,
        }
    }
}

/// 要求の行とクライアント（要求の段の入口の引数。F-329）
struct RequestLine<'a> {
    path: &'a Arc<str>,
    method: &'a Arc<str>,
    client_ip: &'a Arc<str>,
}

/// [`FilterEngine::execute_on_request_chained`] がどこまで呼んだか（F-329）
enum RequestStep {
    /// 要求ヘッダの段まで（`settle` した結果）
    Headers(anyhow::Result<ModuleAction>),
    /// 要求本文の段まで（本文の段を `settle` した結果。ヘッダの段は本文を待って続いた）
    Body(anyhow::Result<BodyModuleResult>),
    /// ローカル応答のログ・削除の段まで（要求の並びは「ログ済み」）
    Logged(LocalResponse),
}

enum ModuleAction {
    Continue,
    /// 解決できない呼び出しの無い Pause（`grpc` は gRPC の呼び出しを待っている）
    Pause {
        grpc: bool,
    },
    LocalResponse(LocalResponse),
}

/// Result from filter chain execution
pub enum FilterResult {
    /// Continue with potentially modified headers/body
    Continue {
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        /// 要求本文の段まで呼んだときの本文（[`FilterEngine::on_request_with_body`]。それ以外は `None`）
        body: Option<bytes::Bytes>,
    },
    /// Send a local response instead of proxying
    LocalResponse(LocalResponse),
}

/// Result from body module execution (internal)
enum BodyModuleResult {
    Continue { modified_body: Option<bytes::Bytes> },
    Pause,
    LocalResponse(LocalResponse),
}

/// Result from body filter chain execution
pub enum BodyFilterResult {
    /// Continue with potentially modified body（F-61: `Bytes` によるゼロコピー返却）
    Continue { body: bytes::Bytes },
    /// Send a local response instead of proxying
    LocalResponse(LocalResponse),
}

#[cfg(test)]
mod exec_smoke_tests {
    use super::*;
    use crate::wasm::types::{ModuleConfig, WasmConfig, WasmDefaults};
    use crate::wasm::ModuleCapabilities;

    fn header_filter_engine() -> Option<FilterEngine> {
        header_filter_engine_with_interpreter(false)
    }

    fn header_filter_engine_with_interpreter(interpreter: bool) -> Option<FilterEngine> {
        let path = "tests/fixtures/wasm/header_filter.wasm";
        if !std::path::Path::new(path).exists() {
            return None;
        }
        let config = WasmConfig {
            enabled: true,
            defaults: WasmDefaults::default(),
            modules: vec![ModuleConfig {
                name: "header_filter".to_string(),
                path: path.to_string(),
                configuration: crate::wasm_plugin_config::PluginConfiguration::default(),
                capabilities: Default::default(),
                ..Default::default()
            }],
            interpreter,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        };
        FilterEngine::new(&config).ok()
    }

    /// 実モジュール（header_filter.wasm）を実行し、パニックせずに完走することを検証する。
    /// F-27 で async_support と同期 call が混在すると wasmtime が panic するため、
    /// このテストが落ちれば WASM 実行パスが壊れていることを意味する。
    #[test]
    fn smoke_execute_request_headers_runs_without_panic() {
        let engine = match header_filter_engine() {
            Some(e) => e,
            None => {
                eprintln!("wasm fixture missing; skipping");
                return;
            }
        };
        let headers = vec![
            (b":path".to_vec(), b"/".to_vec()),
            (b":method".to_vec(), b"GET".to_vec()),
            (b":authority".to_vec(), b"example.com".to_vec()),
        ];
        // async になった WASM 実行をテスト用に駆動する（背景スレッド扱い）。
        let result = futures::executor::block_on(engine.on_request_headers_with_modules(
            &[ModuleRef::from_name("header_filter")],
            &Arc::from("/"),
            &Arc::from("GET"),
            headers,
            &Arc::from("127.0.0.1"),
            true,
            None,
        ));
        // 中身は問わない。パニックせず FilterResult を返すことだけを確認する。
        match result {
            FilterResult::Continue { .. } | FilterResult::LocalResponse(_) => {}
        }
    }

    /// B-336 回帰テスト: 検査の Store を用意してから最初の実行までに 1 回のコールバックの締切を超える時間が
    /// 過ぎても（ページフォールトでディスクを待つ間）、起動時の検査はトラップしない。エポックは時間の経過の
    /// 代わりに直接進める（修正前の締切ではトラップする）。
    #[test]
    fn b336_validation_survives_a_stall_longer_than_the_callback_deadline() {
        let path = "tests/fixtures/wasm/header_filter.wasm";
        if !std::path::Path::new(path).exists() {
            eprintln!("wasm fixture missing; skipping");
            return;
        }
        let config = WasmConfig {
            enabled: true,
            defaults: WasmDefaults::default(),
            modules: vec![ModuleConfig {
                name: "header_filter".to_string(),
                path: path.to_string(),
                configuration: crate::wasm_plugin_config::PluginConfiguration::default(),
                capabilities: ModuleCapabilities {
                    allow_logging: true,
                    ..Default::default()
                },
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        };
        let engine = FilterEngine::new(&config).expect("engine");
        let module = engine
            .get_module("header_filter")
            .expect("module must be loaded");
        let mut store = engine.validation_store(&module).expect("store");
        for _ in 0..Window::Callback.fuel_ticks() * 2 {
            engine.registry.engine().increment_epoch();
        }
        let r = futures::executor::block_on(async {
            let instance = module.instance_pre.instantiate_async(&mut store).await?;
            engine
                .run_lifecycle(&mut store, instance, &module.configuration)
                .await
        });
        assert!(r.is_ok(), "validation must not trap on a stall: {:?}", r);
    }

    /// B-110 回帰テスト: 新しいインスタンスの起動時のコールバックが燃料ごとに他の要求へ譲っている間に、1 回のコールバックの
    /// 締切を超える時間が過ぎても（負荷の下で正規表現を組み立てる WAF の初回の要求）、インスタンスの作成はトラップしない。
    /// 最初に譲ったところでエポックを時間の経過の代わりに直接進める（修正前の締切ではトラップする）。できたインスタンスの
    /// 要求のコールバックには 1 回のコールバックの締切が戻っている。
    #[test]
    fn b110_new_instance_lifecycle_survives_yielding_past_the_callback_deadline() {
        use std::future::Future;
        use std::task::{Context, Poll};

        let path = "tests/fixtures/wasm/header_filter.wasm";
        if !std::path::Path::new(path).exists() {
            eprintln!("wasm fixture missing; skipping");
            return;
        }
        let config = WasmConfig {
            enabled: true,
            // 燃料 1,000 ごとに譲らせ、起動時のコールバックの途中で必ず止まるようにする
            defaults: WasmDefaults {
                yield_interval_us: 1,
                ..WasmDefaults::default()
            },
            modules: vec![ModuleConfig {
                name: "header_filter".to_string(),
                path: path.to_string(),
                configuration: crate::wasm_plugin_config::PluginConfiguration::default(),
                capabilities: ModuleCapabilities {
                    allow_logging: true,
                    ..Default::default()
                },
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            // エポックの代わりに時間を進める試験（fuel の方式の締切はエポックのティック数）
            metering: Some(crate::wasm::Metering::Fuel),
        };
        let engine = FilterEngine::new(&config).expect("engine");
        let module = engine
            .get_module("header_filter")
            .expect("module must be loaded");
        let configuration = module.configuration.clone();
        let created = {
            let fut = engine.new_configured_instance(
                &module,
                &configuration,
                HttpContext::for_module(1, &module),
            );
            let mut fut = std::pin::pin!(fut);
            let waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&waker);
            let mut yields = 0u32;
            let r = loop {
                match fut.as_mut().poll(&mut cx) {
                    Poll::Ready(r) => break r,
                    Poll::Pending => {
                        if yields == 0 {
                            for _ in 0..Window::Callback.fuel_ticks() * 2 {
                                engine.registry.engine().increment_epoch();
                            }
                        }
                        yields += 1;
                    }
                }
            };
            assert!(yields > 0, "the lifecycle must yield on the fuel interval");
            r
        };
        let (mut store, instance) = match created {
            Ok(v) => v,
            Err((e, _)) => panic!("creating an instance must not trap while yielding: {e:#}"),
        };

        // 要求のコールバックの締切は 1 回のコールバックのもの: それを超えてエポックを進めると、次の呼び出しはトラップする
        for _ in 0..Window::Callback.fuel_ticks() + 1 {
            engine.registry.engine().increment_epoch();
        }
        let create = instance
            .get_typed_func::<(i32, i32), ()>(&mut store, "proxy_on_context_create")
            .expect("proxy_on_context_create");
        let r = futures::executor::block_on(create.call_async(&mut store, (2, 1)));
        let trap = r.expect_err("a request callback past its deadline must trap");
        assert_eq!(
            trap.downcast_ref::<wasmtime::Trap>(),
            Some(&wasmtime::Trap::Interrupt),
            "{trap:#}"
        );
    }

    /// B-173 回帰テスト: 他の要求の WASM 呼び出しは、すでに締切を入れた store の締切を減らさない。
    /// 以前は呼び出しのたびに全エンジン共有のエポックを 1 進めていたので、複数のワーカーが同時に動くと
    /// 「他のスレッドの 10 回の呼び出し」の間に終わらない呼び出しが `interrupt` でトラップし、フィルタが
    /// 飛ばされていた。ここでは store を開いた後に他のスレッドで要求を `epoch_deadline` の 3 倍だけ同時に実行
    /// してからコールバックを呼ぶ（修正前はトラップする）。
    ///
    /// エポックを時間で進める専用スレッドは止める（[`crate::wasm::metering::Ticker::hold`]。B-680）。止めないと、遅い機械
    /// （BSD の Pulley で、並列に走る他の試験の中）では他のスレッドの呼び出しが 1 回のコールバックの実時間の窓
    /// （fuel の方式で 10 ティック × 100 ms）より長くかかり、締切は正しい理由（時間が経った）で過ぎるのに、この試験は
    /// B-173 の退行として失敗していた。止めている間に締切を減らせるのは他の呼び出し（B-173 の退行）だけになる。
    /// 最後に、窓の分だけ手でエポックを進めると同じ store のコールバックがトラップすることを確かめる（締切は入っていて、
    /// 止めたことで試験が空振りしていない）
    #[test]
    fn b173_other_calls_do_not_consume_an_armed_deadline() {
        let path = "tests/fixtures/wasm/header_filter.wasm";
        if !std::path::Path::new(path).exists() {
            eprintln!("wasm fixture missing; skipping");
            return;
        }
        // header_filter は要求ヘッダを書き足すので、読み書きを許す（許さないとモジュールが panic する）
        let config = WasmConfig {
            enabled: true,
            defaults: WasmDefaults::default(),
            modules: vec![ModuleConfig {
                name: "header_filter".to_string(),
                path: path.to_string(),
                configuration: crate::wasm_plugin_config::PluginConfiguration::default(),
                capabilities: ModuleCapabilities {
                    allow_logging: true,
                    allow_request_headers_read: true,
                    allow_request_headers_write: true,
                    allow_response_headers_read: true,
                    allow_response_headers_write: true,
                    ..Default::default()
                },
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            // エポックの代わりに時間を進める試験（fuel の方式の締切はエポックのティック数）
            metering: Some(crate::wasm::Metering::Fuel),
        };
        let engine = FilterEngine::new(&config).expect("engine");
        // 時間でエポックを進めない（締切を減らせるのは他の呼び出しだけにする。B-680）
        engine.ticker.hold();
        let module = engine
            .get_module("header_filter")
            .expect("module must be loaded");
        let headers = || {
            vec![
                (b":path".to_vec(), b"/".to_vec()),
                (b":method".to_vec(), b"GET".to_vec()),
                (b":authority".to_vec(), b"example.com".to_vec()),
            ]
        };
        let configuration = module.configuration.clone();
        let mut sess =
            match futures::executor::block_on(engine.open_session(&module, &configuration, None)) {
                Ok(s) => s,
                Err(e) => panic!("open_session must not error: {e}"),
            };
        sess.store.data_mut().http_ctx.set_request(
            Arc::from("GET"),
            Arc::from("/"),
            headers(),
            Arc::from("127.0.0.1"),
        );
        // 他のワーカー（4 スレッド）が同時に要求を処理する（合わせて epoch_deadline の 3 倍の呼び出し）
        let per_thread = Window::Callback.fuel_ticks() * 3 / 4 + 1;
        let phase = std::time::Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..per_thread {
                        let _ =
                            futures::executor::block_on(engine.on_request_headers_with_modules(
                                &[ModuleRef::from_name("header_filter")],
                                &Arc::from("/"),
                                &Arc::from("GET"),
                                headers(),
                                &Arc::from("127.0.0.1"),
                                true,
                                None,
                            ));
                    }
                });
            }
        });
        // 他の呼び出しにかかった実時間（専用スレッドを止めないと、これが窓を超える機械では締切が時間で過ぎる）
        eprintln!(
            "b173: {} calls on 4 threads took {:?}; a callback's window is {} ticks of {:?} \
             (the ticker is held here)",
            per_thread * 4,
            phase.elapsed(),
            Window::Callback.fuel_ticks(),
            crate::wasm::metering::FUEL_EPOCH_TICK
        );
        let r = futures::executor::block_on(engine.run_headers_module(
            &module,
            &mut sess,
            "proxy_on_request_headers",
            3,
            true,
        ));
        assert!(
            r.is_ok(),
            "a callback must not trap because other requests ran WASM in between (B-173): {:?}",
            r.err()
        );

        // 締切は入っている: 窓の分だけ手でエポックを進めると、同じ store の次のコールバックはトラップする
        for _ in 0..Window::Callback.fuel_ticks() {
            engine.registry.engine().increment_epoch();
        }
        let r = futures::executor::block_on(engine.run_headers_module(
            &module,
            &mut sess,
            "proxy_on_request_headers",
            3,
            true,
        ));
        let trap = r.expect_err("the armed deadline must trap once the epoch passes it");
        assert_eq!(
            trap.downcast_ref::<wasmtime::Trap>(),
            Some(&wasmtime::Trap::Interrupt),
            "{trap:#}"
        );
    }

    fn http_call_filter_engine() -> Option<FilterEngine> {
        let path = "tests/fixtures/wasm/http_call_filter.wasm";
        if !std::path::Path::new(path).exists() {
            return None;
        }
        let config = WasmConfig {
            enabled: true,
            defaults: WasmDefaults::default(),
            modules: vec![ModuleConfig {
                name: "http_call_filter".to_string(),
                path: path.to_string(),
                // 空文字列 → モジュールは既定の "backend-pool" を使う（examples/wasm-filters/http-call-filter）。
                // upstream_groups が未設定（テスト用 CURRENT_CONFIG）でも 502 応答経路で
                // resume 機構自体は同じように駆動されるため、実バックエンドは不要。
                configuration: crate::wasm_plugin_config::PluginConfiguration::default(),
                capabilities: ModuleCapabilities {
                    allow_logging: true,
                    allow_request_headers_read: true,
                    allow_request_headers_write: true,
                    allow_send_local_response: true,
                    allow_http_calls: true,
                    ..Default::default()
                },
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            // エポックの代わりに時間を進める試験（fuel の方式の締切はエポックのティック数）
            metering: Some(crate::wasm::Metering::Fuel),
        };
        FilterEngine::new(&config).ok()
    }

    /// B-56 回帰テスト（決定的）: `resolve_pending_http_calls_inline` が
    /// `proxy_on_http_call_response` で resume する **直前**に epoch 締切を
    /// 引き直すこと（本チケットの修正）を、実際に store をサスペンドさせた状態から
    /// エンジン共有の epoch を `epoch_deadline` 分以上進めて検証する。
    ///
    /// 負荷や並行リクエストは一切使わない — `Engine::increment_epoch()` を
    /// 直接呼んで「他のリクエストが epoch_deadline 回以上 WASM を呼んだ」状態を
    /// 決定的に再現する（B-173 以降のエポックは時計で、`increment_epoch()` は時間の経過の代わり）。
    ///
    /// このテストは `resolve_pending_http_calls_inline` 内の
    /// `store.set_epoch_deadline(...)`
    /// （本チケットの修正そのもの）を一時的に取り除いた状態で実行すると
    /// `wasm trap: interrupt` で FAIL することを確認済み（コミットメッセージ参照）。
    #[test]
    fn b56_http_call_resume_survives_epoch_pressure_while_suspended() {
        let engine = match http_call_filter_engine() {
            Some(e) => e,
            None => {
                eprintln!("wasm fixture missing; skipping");
                return;
            }
        };
        let module = engine
            .get_module("http_call_filter")
            .expect("module must be loaded");

        let headers = vec![
            (b":path".to_vec(), b"/".to_vec()),
            (b":method".to_vec(), b"GET".to_vec()),
            (b":authority".to_vec(), b"example.com".to_vec()),
        ];
        let num_headers = headers.len() as i32;

        // 本命リクエストの `proxy_on_request_headers` を実行する。
        // モジュールは `dispatch_http_call` してから Pause を返す（F-62）。
        let configuration = module.configuration.clone();
        let mut sess =
            match futures::executor::block_on(engine.open_session(&module, &configuration, None)) {
                Ok(s) => s,
                Err(e) => panic!("open_session must not error: {e}"),
            };
        sess.store.data_mut().http_ctx.set_request(
            Arc::from("GET"),
            Arc::from("/"),
            headers,
            Arc::from("127.0.0.1"),
        );
        let action = futures::executor::block_on(engine.run_headers_module(
            &module,
            &mut sess,
            "proxy_on_request_headers",
            num_headers,
            true,
        ))
        .expect("run_headers_module must not error");
        let instance = sess.instance;
        let store = &mut sess.store;

        assert_eq!(
            FilterAction::from(action),
            FilterAction::Pause,
            "module must dispatch_http_call and return Pause"
        );
        assert!(
            !store.data().http_ctx.pending_http_calls.is_empty(),
            "a pending http call must be registered before suspending"
        );

        // B-56 再現条件: store がこの Pause 状態で「サスペンド」されている間に、
        // 無関係な他リクエストの WASM 呼び出しがエンジン全体で epoch_deadline 回以上
        // 積み上がる（実運用では 呼び出しの応答を待つ間に他リクエストが WASM を呼ぶことで
        // 発生する。ここでは決定的に `increment_epoch()` を直接呼んで再現する）。
        for _ in 0..Window::Callback.fuel_ticks() {
            engine.registry.engine().increment_epoch();
        }

        // 実運用の resume 経路をそのまま呼ぶ（`execute_http_call_inline` は
        // upstream 未解決で 502 応答を返すが、`proxy_on_http_call_response` は
        // 必ず呼ばれるため resume 機構自体の検証には十分）。
        let resumed = futures::executor::block_on(
            engine.resolve_pending_http_calls_inline(&module, store, instance),
        );

        match resumed {
            Ok(true) => {
                // モジュールは `on_http_call_response` でローカルレスポンスを返す。
                // fail-open していないこと（＝ローカルレスポンスが設定されていること）を確認する。
                assert!(
                    store.data().http_ctx.local_response.is_some(),
                    "resume must produce the module's local response, not fail open (B-56)"
                );
            }
            Ok(false) => panic!("expected the pending http call to be resolved and resumed"),
            Err(e) => panic!(
                "resume must not trap on stale epoch deadline while suspended (B-56): {}",
                e
            ),
        }
    }

    /// B-959: 段ごとに中身を変えられるモジュール。`(call $send)` が `http_call` を 1 件出し、`(call $reply N)` が状態 N の
    /// ローカル応答を決める。`$n` は受けた応答の数。上流の組は設定に無いので、ワーカーが行った呼び出しは 502 の応答として
    /// すぐ届く（tick のスレッドへ渡った呼び出しは、登録に残る）
    #[derive(Clone, Copy, Default)]
    struct Calls {
        configure: &'static str,
        create: &'static str,
        headers: &'static str,
        /// `proxy_on_request_headers` の戻り値（0 = 続ける、1 = 止める）
        action: i32,
        response: &'static str,
        log: &'static str,
        /// `proxy_on_tick`・`proxy_on_queue_ready`・`proxy_on_done`（B-966）
        other: &'static str,
    }

    fn b959_engine(name: &str, reuse: bool, m: Calls) -> FilterEngine {
        let wat = format!(
            r#"(module
  (import "env" "proxy_send_local_response"
    (func $slr (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "no-such-upstream")
  (global $n (mut i32) (i32.const 0))
  (func $send
    (if (call $http_call (i32.const 32) (i32.const 16) (i32.const 0) (i32.const 0) (i32.const 0)
        (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 1000) (i32.const 128))
      (then unreachable)))
  (func $reply (param i32)
    (drop (call $slr (local.get 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)
      (i32.const 0) (i32.const 0) (i32.const -1))))
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) {configure} (i32.const 1))
  (func (export "proxy_on_context_create") (param $id i32) (param $parent i32)
    (if (local.get $parent) (then (global.set $n (i32.const 0)) {create})))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    {headers} (i32.const {action}))
  (func (export "proxy_on_http_call_response") (param i32 i32 i32 i32 i32)
    (global.set $n (i32.add (global.get $n) (i32.const 1)))
    {response})
  (func (export "proxy_on_log") (param i32) {log})
  (func (export "proxy_on_tick") (param i32) {other})
  (func (export "proxy_on_queue_ready") (param i32 i32) {other})
  (func (export "proxy_on_done") (param i32) (result i32) {other} (i32.const 0))
)"#,
            configure = m.configure,
            other = m.other,
            create = m.create,
            headers = m.headers,
            action = m.action,
            response = m.response,
            log = m.log,
        );
        wat_engine(name, "", reuse, wat)
    }

    /// WAT 1 つのモジュール `name` のエンジン（ローカル応答と外への呼び出しを許す）
    fn wat_engine(name: &str, conf: &str, reuse: bool, wat: String) -> FilterEngine {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.wat");
        // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
        #[allow(clippy::disallowed_methods)]
        std::fs::write(&path, wat).unwrap();
        FilterEngine::new(&WasmConfig {
            enabled: true,
            defaults: WasmDefaults::default(),
            modules: vec![ModuleConfig {
                name: name.to_string(),
                path: path.to_str().unwrap().to_string(),
                configuration: crate::wasm_plugin_config::PluginConfiguration::Raw(
                    conf.to_string(),
                ),
                capabilities: ModuleCapabilities {
                    allow_send_local_response: true,
                    allow_http_calls: true,
                    ..Default::default()
                },
                instance_reuse: reuse,
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        })
        .expect("engine")
    }

    /// B-959: ワーカーが行う呼び出しは、段の途中でも tick のスレッドの登録に無い（登録に入っている間に tick が回ると、
    /// 同じ呼び出しを両方が上流へ送る）
    #[test]
    fn b959_a_held_call_is_never_visible_to_the_tick_thread() {
        use crate::wasm::persistent_context::global_pending_tokens;
        for reuse in [false, true] {
            let name = format!("b959_held_{reuse}");
            let engine = b959_engine(
                &name,
                reuse,
                Calls {
                    headers: "(call $send)",
                    action: 1,
                    ..Default::default()
                },
            );
            let module = engine.get_module(&name).unwrap();
            let configuration = module.configuration.clone();
            let mut sess =
                futures::executor::block_on(engine.open_session(&module, &configuration, None))
                    .unwrap_or_else(|e| panic!("open_session: {e:#}"));
            let action = futures::executor::block_on(engine.run_headers_module(
                &module,
                &mut sess,
                "proxy_on_request_headers",
                0,
                true,
            ))
            .unwrap();
            assert_eq!(action, 1);
            assert_eq!(sess.store.data().http_ctx.pending_http_calls.len(), 1);
            assert_eq!(
                global_pending_tokens(&name),
                Vec::<u32>::new(),
                "reuse: {reuse}"
            );
        }
    }

    /// B-959: 1 つの呼び出しはワーカーか tick のスレッドの一方だけが行う。`left` は、要求の段の後に tick のスレッドの登録に
    /// 在る数（ワーカーが行った数は、ローカル応答の状態で見る）
    #[test]
    fn b959_each_call_is_run_by_one_side() {
        use crate::wasm::persistent_context::global_pending_tokens;
        let two = "(call $send) (call $send)";
        let headers = |headers, action, response| Calls {
            headers,
            action,
            response,
            ..Default::default()
        };
        let reply_count = "(call $reply (i32.add (i32.const 200) (global.get $n)))";
        for (name, m, status, left) in [
            (
                "one",
                headers("(call $send)", 1, reply_count),
                Some(201),
                0usize,
            ),
            (
                "two",
                headers(
                    two,
                    1,
                    "(if (i32.eq (global.get $n) (i32.const 2)) (then (call $reply (i32.const 202))))",
                ),
                Some(202),
                0,
            ),
            // 1 つ目の応答でローカル応答を決めた: 2 つ目は tick のスレッドが送る
            ("early", headers(two, 1, reply_count), Some(201), 1),
            // 応答のコールバックの失敗: 2 つ目は tick のスレッドが送る
            ("trap", headers(two, 1, "unreachable"), Some(503), 1),
            // ローカル応答を決めてから失敗した: 同じ
            (
                "replytrap",
                headers(two, 1, "(call $reply (i32.const 401)) unreachable"),
                Some(401),
                1,
            ),
            // 待たずに続けた（送りっぱなし）: tick のスレッドが送る
            ("forget", headers(two, 0, ""), None, 2),
            // 応答を決めてから送りっぱなしにした: ワーカーが 1 つ、tick のスレッドが残り
            (
                "deny",
                headers("(call $send) (call $send) (call $reply (i32.const 403))", 1, ""),
                Some(403),
                1,
            ),
            // 応答のコールバックでローカル応答と一緒に出した: tick のスレッドが送る
            (
                "audit",
                headers("(call $send)", 1, "(call $send) (call $reply (i32.const 401))"),
                Some(401),
                1,
            ),
            // context の作成で出し、要求の段は続けた
            (
                "create",
                Calls {
                    create: "(call $send)",
                    ..Default::default()
                },
                None,
                1,
            ),
        ] {
            for reuse in [false, true] {
                let name = format!("b959_{name}_{reuse}");
                let engine = b959_engine(&name, reuse, m);
                // 2 回目は（使い回すモジュールでは）同じインスタンスの次の要求
                for round in 1..=2 {
                    let r = futures::executor::block_on(engine.on_request_headers_with_modules(
                        &[ModuleRef::from_name(&name)],
                        &Arc::from("/"),
                        &Arc::from("GET"),
                        Vec::new(),
                        &Arc::from("127.0.0.1"),
                        true,
                        None,
                    ));
                    let got = match r {
                        FilterResult::LocalResponse(l) => Some(l.status_code),
                        _ => None,
                    };
                    assert_eq!(
                        (got, global_pending_tokens(&name).len()),
                        (status, left * round),
                        "{name} round {round}"
                    );
                }
            }
        }
    }

    /// B-959: 待っているフューチャが落ちたら、始めていない呼び出しは tick のスレッドが 1 回送る（取り出して行っていた 1 件は
    /// 捨てる）。応答のコールバックが終わらないので、最初の譲りでフューチャを落とす
    #[test]
    fn b959_a_dropped_future_hands_the_unstarted_calls_to_the_tick_thread() {
        use crate::wasm::persistent_context::global_pending_tokens;
        use futures::FutureExt;
        for reuse in [false, true] {
            let name = format!("b959_dropped_{reuse}");
            let engine = b959_engine(
                &name,
                reuse,
                Calls {
                    headers: "(call $send) (call $send) (call $send)",
                    action: 1,
                    response: "(loop $spin (br $spin))",
                    ..Default::default()
                },
            );
            let module = engine.get_module(&name).unwrap();
            let configuration = module.configuration.clone();
            let mut sess =
                futures::executor::block_on(engine.open_session(&module, &configuration, None))
                    .unwrap_or_else(|e| panic!("open_session: {e:#}"));
            futures::executor::block_on(engine.run_headers_module(
                &module,
                &mut sess,
                "proxy_on_request_headers",
                0,
                true,
            ))
            .unwrap();
            let instance = sess.instance;
            let pending = engine
                .resolve_pending_http_calls_inline(&module, &mut sess.store, instance)
                .now_or_never();
            assert!(pending.is_none(), "the response callback must still run");
            assert_eq!(global_pending_tokens(&name), Vec::<u32>::new());
            drop(sess);
            let left = global_pending_tokens(&name);
            assert_eq!(left.len(), 2, "reuse: {reuse}");
            assert!(left[0] < left[1], "in the order of issue: {left:?}");
        }
    }

    /// B-959: `on_log` の呼び出しは tick のスレッドが行う（同じ段で先に走る `proxy_on_context_create` のものも）
    #[test]
    fn b959_calls_from_on_log_go_to_the_tick_thread() {
        use crate::wasm::persistent_context::global_pending_tokens;
        for reuse in [false, true] {
            let name = format!("b959_log_{reuse}");
            let engine = b959_engine(
                &name,
                reuse,
                Calls {
                    create: "(call $send)",
                    log: "(call $send)",
                    ..Default::default()
                },
            );
            for round in 1..=2 {
                futures::executor::block_on(
                    engine.on_log_with_modules(&[ModuleRef::from_name(&name)], None),
                );
                assert_eq!(
                    global_pending_tokens(&name).len(),
                    2 * round,
                    "{name} round {round}"
                );
            }
        }
    }

    /// B-966: コールバックを届けるためだけに起こしたインスタンスは、起動の間（`on_configure`・context の作成）に出した
    /// 呼び出しを送らない（送ると、その応答のためのインスタンスがまた出して終わらない）。コールバック自身が出したものは送る。
    /// 起動時の検査は何も送らない
    #[test]
    fn b966_only_the_callback_itself_sends_calls_from_a_callback_instance() {
        use crate::wasm::persistent_context::global_pending_tokens;
        use crate::wasm::types::HttpCallResponse;
        use futures::executor::block_on;
        for own in ["", "(call $send)"] {
            let name = format!("b966_callback_{}", own.len());
            let engine = b959_engine(
                &name,
                false,
                Calls {
                    configure: "(call $send) (call $send)",
                    create: "(call $send)",
                    response: own,
                    other: own,
                    ..Default::default()
                },
            );
            engine.validate().unwrap();
            assert_eq!(global_pending_tokens(&name), Vec::<u32>::new(), "validate");
            let response = HttpCallResponse {
                status_code: 200,
                headers: Vec::new(),
                body: Vec::new(),
                trailers: Vec::new(),
            };
            let sent = usize::from(!own.is_empty());
            let mut want = 0;
            let mut check = |callback: &str| {
                want += sent;
                assert_eq!(global_pending_tokens(&name).len(), want, "{callback}");
            };
            block_on(engine.on_http_call_response(&name, 7, response));
            check("on_http_call_response");
            block_on(engine.on_tick(&name));
            check("on_tick");
            block_on(engine.on_queue_ready(&name, 1));
            check("on_queue_ready");
            block_on(engine.on_done_with_modules(&[ModuleRef::from_name(&name)]));
            check("on_done");
        }
    }

    /// B-966: 送らない呼び出しも `max_http_calls`（既定 10）の数えに入る（検査で 11 件目が失敗し、上限を超えて出すモジュールは
    /// 起動できない）。起動の間に捨てた分は、コールバック自身の上限には数えない
    #[test]
    fn b966_discarded_calls_count_toward_max_http_calls() {
        use crate::wasm::persistent_context::global_pending_tokens;
        for (n, accepted) in [(10, true), (11, false)] {
            let name = format!("b966_limit_{n}");
            let calls: &'static str = Box::leak("(call $send) ".repeat(n).into_boxed_str());
            let engine = b959_engine(
                &name,
                false,
                Calls {
                    configure: calls,
                    other: calls,
                    ..Default::default()
                },
            );
            assert_eq!(engine.validate().is_ok(), accepted, "{n}");
            if accepted {
                futures::executor::block_on(engine.on_tick(&name));
                assert_eq!(global_pending_tokens(&name).len(), n, "on_tick");
            }
        }
    }

    /// B-966: 要求の段のインスタンスの起動の間の呼び出しは、今までどおり 1 回送る（待たない段なら tick のスレッド、Pause した段
    /// なら同じインスタンスのままワーカー）
    #[test]
    fn b966_calls_from_on_configure_are_sent_once_for_a_request_instance() {
        use crate::wasm::persistent_context::global_pending_tokens;
        for (action, status, left) in [(0, None, 2), (1, Some(202), 0)] {
            for reuse in [false, true] {
                let name = format!("b966_request_{action}_{reuse}");
                let engine = b959_engine(
                    &name,
                    reuse,
                    Calls {
                        configure: "(call $send) (call $send)",
                        action,
                        response:
                            "(if (i32.eq (global.get $n) (i32.const 2)) (then (call $reply (i32.const 202))))",
                        ..Default::default()
                    },
                );
                let r = futures::executor::block_on(engine.on_request_headers_with_modules(
                    &[ModuleRef::from_name(&name)],
                    &Arc::from("/"),
                    &Arc::from("GET"),
                    Vec::new(),
                    &Arc::from("127.0.0.1"),
                    true,
                    None,
                ));
                let got = match r {
                    FilterResult::LocalResponse(l) => Some(l.status_code),
                    _ => None,
                };
                assert_eq!(
                    (got, global_pending_tokens(&name).len()),
                    (status, left),
                    "{name}"
                );
            }
        }
    }

    /// 起動の間に gRPC の呼び出し・ストリーム・送出を 1 つずつ出し、gRPC の 4 つのコールバックが `(call $callback <context_id>)`
    /// を呼ぶモジュール。`(call $send)` は `http_call` を 1 件出す
    #[cfg(feature = "grpc")]
    fn grpc_engine(name: &str, callback: &str) -> FilterEngine {
        let export = |name: &str, params: &str| {
            format!(
                "(func (export \"{name}\") (param i32 i32{params}) (call $callback (local.get 0)))"
            )
        };
        let wat = format!(
            r#"(module
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_grpc_call"
    (func $grpc_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_grpc_stream"
    (func $grpc_stream (param i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_grpc_send" (func $grpc_send (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "no-such-upstream")
  (func $ok (param i32) (if (local.get 0) (then unreachable)))
  (func $send
    (call $ok (call $http_call (i32.const 32) (i32.const 16) (i32.const 0) (i32.const 0) (i32.const 0)
      (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 1000) (i32.const 128))))
  (func $callback (param i32) {callback})
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 32768))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_configure") (param i32 i32) (result i32)
    (call $ok (call $grpc_call (i32.const 32) (i32.const 16) (i32.const 32) (i32.const 2)
      (i32.const 32) (i32.const 2) (i32.const 0) (i32.const 0) (i32.const 32) (i32.const 2)
      (i32.const 1000) (i32.const 128)))
    (call $ok (call $grpc_stream (i32.const 32) (i32.const 16) (i32.const 32) (i32.const 2)
      (i32.const 32) (i32.const 2) (i32.const 0) (i32.const 0) (i32.const 132)))
    (call $ok (call $grpc_send (i32.load (i32.const 132)) (i32.const 32) (i32.const 2)
      (i32.const 0)))
    (i32.const 1))
  {initial}
  {receive}
  {trailing}
  {close}
)"#,
            initial = export("proxy_on_grpc_receive_initial_metadata", " i32"),
            receive = export("proxy_on_grpc_receive", " i32"),
            trailing = export("proxy_on_grpc_receive_trailing_metadata", " i32"),
            close = export("proxy_on_grpc_close", " i32"),
        );
        wat_engine(name, "", false, wat)
    }

    /// gRPC の 4 つのコールバックを順に呼び、それぞれの後に `check` を呼ぶ
    #[cfg(feature = "grpc")]
    fn each_grpc_callback(engine: &FilterEngine, name: &str, mut check: impl FnMut(&str)) {
        use futures::executor::block_on;
        block_on(engine.on_grpc_receive_initial_metadata(name, 7, &[]));
        check("initial metadata");
        block_on(engine.on_grpc_receive(name, 7, b"m"));
        check("message");
        block_on(engine.on_grpc_receive_trailing_metadata(name, 7, &[]));
        check("trailing metadata");
        block_on(engine.on_grpc_close(name, 7, 0));
        check("close");
    }

    /// B-966: gRPC の応答を届けるためのインスタンスと起動時の検査は、起動の間に出した gRPC の呼び出しを送らない。
    /// コールバック自身が出したもの（ここでは `http_call`）は送る
    #[cfg(feature = "grpc")]
    #[test]
    fn b966_grpc_calls_from_on_configure_are_not_sent_by_a_callback_instance() {
        use crate::wasm::host::grpc_executor::global_pending_grpc_count;
        use crate::wasm::persistent_context::global_pending_tokens;
        let name = "b966_grpc";
        let engine = grpc_engine(name, "(call $send)");
        engine.validate().unwrap();
        let mut sent = 0;
        each_grpc_callback(&engine, name, |callback| {
            sent += 1;
            assert_eq!(global_pending_tokens(name).len(), sent, "{callback}");
        });
        assert_eq!(global_pending_grpc_count(name), 0);
    }

    /// B-973: gRPC の 4 つのコールバックが受け取る context_id は root の ID
    #[cfg(feature = "grpc")]
    #[test]
    fn b973_grpc_callbacks_receive_the_root_context_id() {
        use crate::wasm::persistent_context::global_pending_tokens;
        let name = "b973_grpc";
        let engine = grpc_engine(
            name,
            "(if (i32.ne (local.get 0) (i32.const 1)) (then unreachable)) (call $send)",
        );
        let mut sent = 0;
        each_grpc_callback(&engine, name, |callback| {
            sent += 1;
            assert_eq!(global_pending_tokens(name).len(), sent, "{callback}");
        });
    }

    /// B-973: `http_call` の応答のコールバックが受け取る context_id は、ワーカーが行った呼び出しでも tick のスレッドが行った
    /// 呼び出しでも root の ID（使い回すインスタンスの 2 つ目からの要求でも）
    #[test]
    fn b973_http_call_responses_receive_the_root_context_id() {
        use crate::wasm::persistent_context::global_pending_tokens;
        use crate::wasm::types::HttpCallResponse;
        for reuse in [false, true] {
            let name = format!("b973_http_{reuse}");
            let engine = b959_engine(
                &name,
                reuse,
                Calls {
                    headers: "(call $send)",
                    action: 1,
                    response: "(if (i32.ne (local.get 0) (i32.const 1)) (then unreachable)) \
                               (call $send) (call $reply (i32.const 201))",
                    ..Default::default()
                },
            );
            for round in 1..=2 {
                let r = futures::executor::block_on(engine.on_request_headers_with_modules(
                    &[ModuleRef::from_name(&name)],
                    &Arc::from("/"),
                    &Arc::from("GET"),
                    Vec::new(),
                    &Arc::from("127.0.0.1"),
                    true,
                    None,
                ));
                match r {
                    FilterResult::LocalResponse(l) => {
                        assert_eq!(l.status_code, 201, "{name} round {round}")
                    }
                    _ => panic!("{name} round {round}: the callback must answer"),
                }
            }
            let before = global_pending_tokens(&name).len();
            let response = HttpCallResponse {
                status_code: 200,
                headers: Vec::new(),
                body: Vec::new(),
                trailers: Vec::new(),
            };
            futures::executor::block_on(engine.on_http_call_response(&name, 7, response));
            assert_eq!(global_pending_tokens(&name).len(), before + 1, "{name}");
        }
    }

    /// B-974: 起動時の検査は、モジュールの設定の中身とモジュール名を見せる。中身を見て決めるモジュール（`y` で始まる設定だけを
    /// 受ける）は、正しい設定なら通り、違う設定・空の設定なら拒否される
    #[test]
    fn b974_the_startup_check_shows_the_configuration() {
        let wat = r#"(module
  (import "env" "proxy_get_buffer_bytes"
    (func $buffer (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 1024))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_configure") (param i32) (param $size i32) (result i32)
    (if (call $buffer (i32.const 7) (i32.const 0) (local.get $size) (i32.const 128) (i32.const 132))
      (then (return (i32.const 0))))
    (if (i32.ne (i32.load (i32.const 132)) (local.get $size)) (then (return (i32.const 0))))
    (if (i32.eqz (local.get $size)) (then (return (i32.const 0))))
    (i32.eq (i32.load8_u (i32.load (i32.const 128))) (i32.const 121)))
)"#;
        for (conf, accepted) in [("yes", true), ("no", false), ("", false)] {
            let engine = wat_engine("b974", conf, false, wat.to_string());
            let module = engine.get_module("b974").unwrap();
            let store = engine.validation_store(&module).unwrap();
            assert_eq!(&*store.data().http_ctx.plugin_name, "b974");
            match engine.validate() {
                Ok(()) => assert!(accepted, "{conf:?} must be rejected"),
                Err(e) => {
                    assert!(!accepted, "{conf:?} must be accepted: {e:#}");
                    assert!(
                        format!("{e:#}").contains("proxy_on_configure returned false"),
                        "{e:#}"
                    );
                }
            }
        }
    }

    /// `proxy_on_context_create` で（C++ SDK と同じく）`plugin_root_id` を読み、値が `expected` でない・読めないとトラップする
    /// モジュールを、`root_id` を指定して作る。権限は既定（`allowed_properties` は空）。あわせて `plugin_name` が読めないことも
    /// 同じ所で確かめる
    // 理由付き allow: テストのフィクスチャ作成（ホットパス外）。
    #[allow(clippy::disallowed_methods)]
    fn root_id_engine(root_id: Option<&str>, expected: &str) -> FilterEngine {
        let bytes: String = expected
            .bytes()
            .enumerate()
            .map(|(i, b)| {
                format!(
                    "(if (i32.ne (i32.load8_u (i32.add (i32.load (i32.const 128)) (i32.const {i}))) \
                     (i32.const {b})) (then unreachable))"
                )
            })
            .collect();
        let wat = format!(
            r#"(module
  (import "env" "proxy_get_property" (func $get (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "plugin_root_id")
  (data (i32.const 32) "plugin_name")
  (func (export "proxy_on_memory_allocate") (param i32) (result i32) (i32.const 1024))
  (func (export "proxy_on_context_create") (param i32 i32)
    (if (call $get (i32.const 0) (i32.const 14) (i32.const 128) (i32.const 132)) (then unreachable))
    (if (i32.ne (i32.load (i32.const 132)) (i32.const {len})) (then unreachable))
    {bytes}
    (if (i32.ne (call $get (i32.const 32) (i32.const 11) (i32.const 136) (i32.const 140)) (i32.const 1))
      (then unreachable)))
)"#,
            len = expected.len()
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.wat");
        std::fs::write(&path, wat).unwrap();
        FilterEngine::new(&WasmConfig {
            enabled: true,
            defaults: WasmDefaults::default(),
            modules: vec![ModuleConfig {
                name: "m".to_string(),
                path: path.to_str().unwrap().to_string(),
                root_id: root_id.map(str::to_string),
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: Default::default(),
        })
        .expect("engine")
    }

    /// B-1008・B-1009: `root_id` を書かない（か空の）モジュールは、権限が無くても `plugin_root_id` を空の文字列で読める
    #[test]
    fn b1009_a_guest_reads_an_unset_root_id_without_permission() {
        for root_id in [None, Some("")] {
            let engine = root_id_engine(root_id, "");
            assert!(engine.get_module("m").unwrap().root_id.is_none());
            engine
                .validate()
                .unwrap_or_else(|e| panic!("{root_id:?}: {e:#}"));
        }
    }

    /// B-1008: `[[wasm.modules]] root_id` の値がゲストに届く。違う値を期待するモジュールは失敗する（試験が値を見ている）
    #[test]
    fn b1008_the_configured_root_id_reaches_the_guest() {
        root_id_engine(Some("named"), "named")
            .validate()
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert!(root_id_engine(Some("named"), "other").validate().is_err());
    }
}

/// F-425 の調査用（入れない）
#[cfg(all(test, target_os = "linux"))]
mod probe_f425 {
    use super::*;
    use crate::wasm::types::{ModuleConfig, WasmConfig, WasmDefaults};
    use crate::wasm::{CapabilityPreset, ModuleCapabilities};
    use std::fmt::Write as _;
    use std::future::Future;
    use std::task::{Context, Poll};

    fn config(path: &str, max_mem: usize, yield_us: u64, fuel: bool, reuse: bool) -> WasmConfig {
        let mut defaults = WasmDefaults::default();
        defaults.pooling.total_memories = 200;
        defaults.pooling.total_tables = 200;
        defaults.pooling.max_memory_size = max_mem;
        defaults.yield_interval_us = yield_us;
        let caps: ModuleCapabilities = CapabilityPreset::Extended.to_capabilities();
        WasmConfig {
            enabled: true,
            defaults,
            modules: vec![ModuleConfig {
                name: "m".to_string(),
                path: path.to_string(),
                capabilities: caps,
                configuration: crate::wasm_plugin_config::PluginConfiguration::Raw(
                    "the config".to_string(),
                ),
                instance_reuse: reuse,
                ..Default::default()
            }],
            interpreter: false,
            grpc_connect_timeout_ms: crate::wasm::DEFAULT_GRPC_CONNECT_TIMEOUT_MS,
            http_call_max_timeout_ms: crate::wasm::DEFAULT_HTTP_CALL_MAX_TIMEOUT_MS,
            http_call_max_response_bytes: crate::wasm::DEFAULT_HTTP_CALL_MAX_RESPONSE_BYTES,
            shared_data_max_keys: crate::wasm::DEFAULT_SHARED_DATA_MAX_KEYS,
            metering: fuel.then_some(crate::wasm::Metering::Fuel),
        }
    }

    #[allow(clippy::disallowed_methods)]
    fn rss_anon_kib() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("RssAnon:"))
            .unwrap()
            .trim()
            .trim_end_matches(" kB")
            .trim()
            .parse()
            .unwrap()
    }

    fn headers() -> Vec<(Vec<u8>, Vec<u8>)> {
        vec![
            (b"user-agent".to_vec(), b"probe".to_vec()),
            (b"accept".to_vec(), b"*/*".to_vec()),
            (b"content-type".to_vec(), b"application/json".to_vec()),
        ]
    }

    fn one_request(engine: &FilterEngine) -> bool {
        let r = futures::executor::block_on(engine.on_request_headers_with_modules(
            &[ModuleRef::from_name("m")],
            &Arc::from("/a?b=c"),
            &Arc::from("GET"),
            headers(),
            &Arc::from("127.0.0.1"),
            true,
            None,
        ));
        matches!(r, FilterResult::Continue { .. })
    }

    #[allow(clippy::disallowed_methods)]
    fn go_filter() -> Option<String> {
        let out = std::env::temp_dir().join("probe-f425-go.wasm");
        let r = std::process::Command::new("go")
            .args(["build", "-buildmode=c-shared", "-o"])
            .arg(&out)
            .arg(".")
            .current_dir("tests/fixtures/b975-go-sdk-filter")
            .env("GOOS", "wasip1")
            .env("GOARCH", "wasm")
            .env("GOWORK", "off")
            .env("GOTOOLCHAIN", "auto")
            .output()
            .ok()?;
        r.status
            .success()
            .then(|| out.to_str().unwrap().to_string())
    }

    fn measure(out: &mut String, label: &str, path: &str, max_mem: usize) {
        let engine = match FilterEngine::new(&config(path, max_mem, 1000, false, true)) {
            Ok(e) => e,
            Err(e) => {
                let _ = writeln!(out, "{label}: engine: {e:#}");
                return;
            }
        };
        let module = engine.get_module("m").unwrap();
        let conf = module.configuration.clone();
        let make = || {
            futures::executor::block_on(engine.new_configured_instance(
                &module,
                &conf,
                FilterEngine::module_ctx(&module, &conf),
            ))
            .map_err(|(e, _)| e)
        };
        // 1 つ作って捨てる（コードのページと遅延の初期化を先に済ませる）
        if let Err(e) = make() {
            let _ = writeln!(out, "{label}: lifecycle: {e:#}");
            return;
        }
        const N: u64 = 64;
        let before = rss_anon_kib();
        let t = std::time::Instant::now();
        let mut live: Vec<_> = (0..N).map(|_| make().unwrap()).collect();
        let took = t.elapsed();
        let after = rss_anon_kib();
        let (store, instance) = &mut live[0];
        let size0 = instance
            .get_memory(&mut *store, "memory")
            .unwrap()
            .data_size(&*store);
        drop(live);
        let mut ok = 0u32;
        let size = |engine: &FilterEngine| {
            let m = engine.get_module("m").unwrap();
            let (slot, mut p) = m.pool.take_free(&m.configuration).expect("pooled");
            let s = p
                .instance
                .get_memory(&mut p.store, "memory")
                .unwrap()
                .data_size(&p.store);
            slot.release(p);
            s
        };
        // 1 要求（要求ヘッダの段 1 つ）の時間: 使い回し・段ごとに新しいインスタンス
        let per = |engine: &FilterEngine, n: u32| {
            let t = std::time::Instant::now();
            for _ in 0..n {
                assert!(one_request(engine));
            }
            t.elapsed() / n
        };
        let reused = per(&engine, 2000);
        let fresh_engine = FilterEngine::new(&config(path, max_mem, 1000, false, false)).unwrap();
        let fresh = per(&fresh_engine, 100);
        drop(fresh_engine);
        let _ = writeln!(
            out,
            "{label}: one phase: reused {reused:?}, fresh {fresh:?}"
        );
        let mut sizes = Vec::new();
        let base = rss_anon_kib();
        for i in 1..=20_000u32 {
            ok += u32::from(one_request(&engine));
            if [1, 1000, 20_000].contains(&i) {
                sizes.push((i, size(&engine) / 1024, rss_anon_kib() as i64 - base as i64));
            }
        }
        let _ = writeln!(
            out,
            "{label}: per instance RssAnon {} KiB (64 instances, {} KiB), create+lifecycle {:?} each, linear memory {} KiB; \
             requests ok {ok}/20000, pooled {}, (n, linear KiB, RssAnon delta KiB) {:?}",
            (after.saturating_sub(before)) / N,
            after.saturating_sub(before),
            took / N as u32,
            size0 / 1024,
            engine.pooled_instances("m"),
            sizes
        );
    }

    /// 1 つのインスタンスの実際のメモリ（RssAnon）と作る時間。結果を見るために必ず失敗する
    #[test]
    fn probe_f425_memory() {
        let mut out = String::new();
        for f in [
            "header_filter",
            "baseline_filter",
            "waf_filter",
            "cpp_sdk_filter",
        ] {
            measure(
                &mut out,
                f,
                &format!("tests/fixtures/wasm/{f}.wasm"),
                64 * 1024 * 1024,
            );
        }
        match go_filter() {
            Some(p) => {
                measure(&mut out, "go(max 10MiB)", &p, 10 * 1024 * 1024);
                measure(&mut out, "go(max 64MiB)", &p, 64 * 1024 * 1024);
            }
            None => out.push_str("go: not built\n"),
        }
        let _ = writeln!(
            out,
            "sizeof HttpContext {}",
            std::mem::size_of::<HttpContext>()
        );
        let _ = writeln!(out, "sizeof HostState {}", std::mem::size_of::<HostState>());
        let _ = writeln!(out, "sizeof Session {}", std::mem::size_of::<Session>());
        panic!("PROBE_F425_MEMORY\n{out}");
    }

    /// 途中で落とされたら、終わりまで回してから落ちる
    struct FinishOnDrop<'a, F: Future> {
        fut: std::pin::Pin<&'a mut F>,
        done: bool,
    }
    impl<F: Future> Drop for FinishOnDrop<'_, F> {
        fn drop(&mut self) {
            if self.done || std::thread::panicking() {
                return;
            }
            let waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&waker);
            while self.fut.as_mut().poll(&mut cx).is_pending() {}
        }
    }

    async fn uncancellable<F: Future>(fut: F) -> F::Output {
        let fut = std::pin::pin!(fut);
        let mut g = FinishOnDrop { fut, done: false };
        let r = std::future::poll_fn(|cx| g.fut.as_mut().poll(cx)).await;
        g.done = true;
        r
    }

    const LOOP: &str = r#"(module
  (memory (export "memory") 1)
  (global $done (export "done") (mut i32) (i32.const 0))
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_log") (param i32)
    (local $i i32)
    (local.set $i (i32.const 200000))
    (loop $l
      (local.set $i (i32.sub (local.get $i) (i32.const 1)))
      (br_if $l (local.get $i)))
    (global.set $done (i32.add (global.get $done) (i32.const 1))))
)"#;

    /// コールバックの途中（譲った所）で future を落とす: (a) そのまま落とす (b) 終わりまで回してから落とす。
    /// その後に同じ store が使えるか・ゲストの値が進んだか
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn probe_f425_finish_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.wat");
        std::fs::write(&path, LOOP).unwrap();
        let engine = FilterEngine::new(&config(
            path.to_str().unwrap(),
            10 * 1024 * 1024,
            10,
            true,
            true,
        ))
        .unwrap();
        let module = engine.get_module("m").unwrap();
        let conf = module.configuration.clone();
        let mut out = String::new();
        for finish in [false, true] {
            let (mut store, instance) =
                futures::executor::block_on(engine.new_configured_instance(
                    &module,
                    &conf,
                    FilterEngine::module_ctx(&module, &conf),
                ))
                .map_err(|(e, _)| e)
                .unwrap();
            let f = instance
                .get_typed_func::<i32, ()>(&mut store, "proxy_on_log")
                .unwrap();
            let waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&waker);
            let first = if finish {
                let mut fut = Box::pin(uncancellable(f.call_async(&mut store, 2)));
                let p = fut.as_mut().poll(&mut cx);
                matches!(p, Poll::Pending)
            } else {
                let mut fut = Box::pin(f.call_async(&mut store, 2));
                let p = fut.as_mut().poll(&mut cx);
                matches!(p, Poll::Pending)
            };
            let done = instance.get_global(&mut store, "done").unwrap();
            let v1 = done.get(&mut store).unwrap_i32();
            engine.arm_store(&mut store).unwrap();
            let again = futures::executor::block_on(f.call_async(&mut store, 2));
            let v2 = done.get(&mut store).unwrap_i32();
            let _ = writeln!(
                out,
                "finish={finish}: pending at first poll {first}, done after the drop {v1}, next call {again:?}, done {v2}"
            );
        }
        panic!("PROBE_F425_FINISH\n{out}");
    }

    const METRIC: &str = r#"(module
  (import "env" "proxy_define_metric" (func $def (param i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_increment_metric" (func $inc (param i32 i64) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "hits")
  (func (export "proxy_on_vm_start") (param i32 i32) (result i32) (i32.const 1))
  (func (export "proxy_on_configure") (param i32 i32) (result i32)
    (i32.eqz (call $def (i32.const 0) (i32.const 32) (i32.const 4) (i32.const 64))))
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32)
    (if (call $inc (i32.load (i32.const 64)) (i64.const 1)) (then unreachable))
    (i32.const 0)))"#;

    /// `on_configure` で作ったメトリクスを要求の段で数えるフィルタ（失敗したらトラップ）: 続けて 4 要求
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn probe_f425_root_metric() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.wat");
        std::fs::write(&path, METRIC).unwrap();
        let mut out = String::new();
        for reuse in [false, true] {
            let mut c = config(path.to_str().unwrap(), 10 * 1024 * 1024, 1000, false, reuse);
            c.modules[0].capabilities.allow_metrics = true;
            let engine = FilterEngine::new(&c).unwrap();
            let r: Vec<bool> = (0..4).map(|_| one_request(&engine)).collect();
            let _ = writeln!(out, "reuse={reuse}: continued {r:?}");
        }
        panic!("PROBE_F425_METRIC\n{out}");
    }
}

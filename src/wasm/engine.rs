//! Filter Engine for executing WASM modules
//!
//! スレッドごとに持つインスタンスで Proxy-Wasm のモジュールを呼ぶ実行エンジン。
//! 各ワーカースレッドが専用のモジュールキャッシュを持つことで、
//! Arc デリファレンス・HashMap ルックアップのオーバーヘッドを削減する。

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use wasmtime::Store;

use super::capabilities::attr_group;
use super::constants::{ACTION_CONTINUE, ACTION_PAUSE};
use super::context::{HostState, HttpCalls, HttpContext};
use super::exports::{self, Callback};
use super::instance_pool::RequestSessions;
use super::metering::{call_guest, drive_guest, Limits, Window};
use super::registry::{LoadedModule, ModuleRegistry};
use super::resident::{Lease, NoInstance, PooledInstance, QueueWait, Resident, Start, Starter};
use super::resident_set::{
    ConfigurationUse, EngineResidents, PoolFootprint, ResidentSet, LIVE_POOLS,
};
use super::slot_turns::SlotTurns;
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

/// 起動とリロードの検査の数と時間（検査するものが無ければ出さない）
fn log_check(checked: usize, started: std::time::Instant) {
    if checked > 0 {
        ftlog::info!(
            "WASM startup check: {} module configuration(s) checked in {} ms",
            checked,
            started.elapsed().as_millis()
        );
    }
}

/// 起動の検査の失敗のエラー。`place` は設定を上書きしている所（[`ConfigurationUse::override_place`]）
fn startup_error(module: &LoadedModule, place: &str, e: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "wasm module '{}' failed to start{place}: {:#}",
        module.name,
        e
    )
}

/// 起動時のコールバックの間に、root の context（プラグイン）が後のコールバックを頼んだか
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RootRequests {
    /// `proxy_set_tick_period_milliseconds`
    tick: bool,
    /// `proxy_http_call`
    http_call: bool,
    /// `proxy_register_shared_queue`
    queue: bool,
}

impl RootRequests {
    fn add(&mut self, other: Self) {
        self.tick |= other.tick;
        self.http_call |= other.http_call;
        self.queue |= other.queue;
    }

    /// 同じ警告をプロセスで繰り返さないための判定（F-425）。`reported` は、モジュール名ごとの、前に見た時の中身と使う機能。
    /// 出す組を返すのは、中身か機能の組が前と違うときだけ。`full`: そのモジュールの設定の全部を見た検査（何も頼んで
    /// いなければ忘れるので、直した後にまた頼めば出る）。足した設定だけの検査は、前の組に足して比べる
    fn unreported(
        self,
        reported: &mut BTreeMap<String, (u128, RootRequests)>,
        module: &str,
        content: u128,
        full: bool,
    ) -> Option<Self> {
        let before = reported
            .get(module)
            .filter(|(c, _)| *c == content)
            .map(|(_, asked)| *asked);
        let mut now = self;
        if let Some(before) = before.filter(|_| !full) {
            now.add(before);
        }
        if now == Self::default() {
            if full {
                reported.remove(module);
            }
            return None;
        }
        reported.insert(module.to_string(), (content, now));
        (before != Some(now)).then_some(now)
    }

    /// 使い回さないモジュールへの警告（何も頼んでいないか、前に同じ警告を出していれば `None`）。使い回すモジュールには出さない
    fn warning(self, module: &LoadedModule, full: bool) -> Option<String> {
        static REPORTED: Mutex<BTreeMap<String, (u128, RootRequests)>> =
            Mutex::new(BTreeMap::new());
        // 読み込みのときだけ通る。毒されていても、表はそのまま使える（間引きの記録だけ）
        let mut reported = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
        if module.instance_reuse {
            reported.remove(&*module.name);
            return None;
        }
        let now = self.unreported(&mut reported, &module.name, module.content, full)?;
        drop(reported);
        let asked: Vec<_> = [
            (now.tick, "sets a tick period (proxy_on_tick)"),
            (
                now.http_call,
                "makes HTTP calls (proxy_on_http_call_response)",
            ),
            (now.queue, "registers a shared queue (proxy_on_queue_ready)"),
        ]
        .into_iter()
        .filter_map(|(asked, what)| asked.then_some(what))
        .collect();
        // 使い回すモジュールでも、キューの通知は届かない（B-976）
        let hint = if now.tick || now.http_call {
            " (timers and HTTP calls of that context work with instance_reuse = true)"
        } else {
            ""
        };
        (!asked.is_empty()).then(|| {
            format!(
                "[wasm:{}] the module {} while it starts, but these callbacks do not reach the plugin \
                 (root) context that asked for them: this module runs each callback in a new \
                 instance{hint}",
                module.name,
                asked.join(", ")
            )
        })
    }
}

#[cfg(test)]
mod root_requests_tests {
    use super::*;

    /// 同じ中身・同じ機能の警告はプロセスで 1 回。中身か機能の組が替わったとき、直した後にまた頼んだときは、もう 1 回出す
    #[test]
    fn f425_an_unreachable_callback_is_reported_again_only_when_it_changes() {
        let none = RootRequests::default();
        let tick = RootRequests { tick: true, ..none };
        let queue = RootRequests {
            queue: true,
            ..none
        };
        let both = RootRequests {
            queue: true,
            ..tick
        };
        let mut seen = BTreeMap::new();
        let mut note =
            |asked: RootRequests, content, full| asked.unreported(&mut seen, "m", content, full);
        assert_eq!(note(none, 1, true), None);
        assert_eq!(note(tick, 1, true), Some(tick));
        assert_eq!(note(tick, 1, true), None);
        assert_eq!(note(tick, 2, true), Some(tick), "the module changed");
        assert_eq!(note(both, 2, true), Some(both), "it asks for more");
        assert_eq!(note(tick, 2, true), Some(tick), "it asks for less");
        assert_eq!(note(none, 2, true), None);
        assert_eq!(note(tick, 2, true), Some(tick), "it asks again");
        // 足した設定だけの検査は、前の組に足す（頼んでいなくても忘れない）
        assert_eq!(note(none, 2, false), None);
        assert_eq!(note(tick, 2, false), None);
        assert_eq!(note(queue, 2, false), Some(both));
    }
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
pub(crate) fn failure_reason(e: &anyhow::Error) -> &'static str {
    if let Some(k) = e.downcast_ref::<FailKind>() {
        return k.0;
    }
    match e.downcast_ref::<wasmtime::Trap>() {
        Some(wasmtime::Trap::OutOfFuel) => "fuel",
        Some(wasmtime::Trap::Interrupt) => "timeout",
        _ => "trap",
    }
}

/// [`FailKind`]: 要求の context が住んでいたインスタンスが、ほかの要求の失敗で捨てられた（F-425）。前の段を見ていない
/// context で後の段を呼ぶと、前の段で決めたことが既定の値に戻る（わざとトラップさせて、自分の別の要求の判定を外せる）ので、
/// 新しい context では続けず、`failure_policy` に従う
const INSTANCE_LOST: &str = "instance_lost";

/// [`FailKind`]: 要求が途中で落ちた後、そのコールバックを引き継いだタスクが、ログと削除の段まで済ませていた（F-425）
const CONTEXT_ENDED: &str = "context_ended";

/// [`FailKind`]: 使い回すインスタンスが塞がったまま、待つ時間の上限が過ぎた（B-1065）。フィルタの失敗でなく veil の過負荷
/// なので、`failure_policy` によらず断る（方針に従うと、`fail_open` のフィルタを、並べるだけで外せる）
const QUEUE_WAIT: &str = "queue_wait";

/// インスタンスを借りられなかった失敗
pub(super) fn no_instance(why: NoInstance) -> anyhow::Error {
    match why {
        NoInstance::Lost => instance_lost(),
        NoInstance::Busy => anyhow::anyhow!(
            "the module's instance on this worker stayed busy with other requests for about one second"
        )
        .context(FailKind(QUEUE_WAIT)),
    }
}

/// [`INSTANCE_LOST`] の失敗
fn instance_lost() -> anyhow::Error {
    anyhow::anyhow!(
        "the instance that held this request's context was discarded after another callback failed"
    )
    .context(FailKind(INSTANCE_LOST))
}

/// 同じ 1 回の作成を待っていた要求で共有する失敗から、要求ごとの失敗を作る（理由は同じ）
pub(super) fn shared_error(e: &anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<FailKind>() {
        // 先頭は理由の文なので、付け直す分を除く
        Some(kind) => {
            let causes: Vec<String> = e.chain().skip(1).map(ToString::to_string).collect();
            anyhow::anyhow!("{}", causes.join(": ")).context(*kind)
        }
        None => anyhow::anyhow!("{e:#}").context(FailKind("instantiate")),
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
fn hand_over_code_details(ctx: &HttpContext, sessions: Option<&RequestSessions>) {
    if let Some(s) = sessions {
        if s.attrs() & attr_group::DETAILS != 0 {
            s.set_code_details(ctx.code_details.clone());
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

/// コールバックの結果をまとめる（F-293・B-299）。
///
/// - Pause なら保留中の `http_call` をその場で解決して再開する（F-62）。再開の失敗は失敗として返す
///   （以前は成功扱いで続けていた）。
/// - `send_local_response` 済みなら、その後でトラップしても返す（以前は失敗の側で捨てていた）。失敗はここで数える
///   （`phase`。以後のログの段で、ほかの要求の失敗〈[`INSTANCE_LOST`]〉として数えない）。
///
/// 値は `(After, bool, Settled)`。bool はインスタンスを返してよいか（トラップ・エラーのインスタンスは捨てる）。
///
/// 関数にしない: 普通の段（Pause しない）は何も待たないので、フューチャの段を増やさずに終える（B-1153。`async fn` にすると、
/// 待たない要求もインスタンスの持ち主をフューチャへ写し、写し戻す）
macro_rules! settle {
    ($engine:expr, $module:expr, $phase:expr, $lease:expr, $run:expr, $sessions:expr $(,)?) => {{
        let (after, result) = match $run.map(FilterAction::from) {
            Ok(FilterAction::Continue) => (After::Lease($lease), Ok(false)),
            Ok(FilterAction::Pause) => $engine.settle_pause($module, $lease, $sessions).await,
            Err(e) => (After::Lease($lease), Err(e)),
        };
        Self::settled($module, $phase, after, result, $sessions)
    }};
}

/// [`settle!`] の後の [`FilterEngine::close_session`]（段の終わり。context は要求の終わりまで残す）。普通の段は待たない
macro_rules! close_after {
    ($engine:expr, $module:expr, $after:expr, $ok:expr, $sessions:expr) => {
        if let Some(lease) = Self::close_now($module, $after, $ok, $sessions) {
            $engine
                .close_session($module, lease, true, $sessions, false)
                .await;
        }
    };
}

/// 段の後の持ち主（[`settle!`]）。どちらからも、段が残した値（ヘッダ・本文）を取り出せる
enum After {
    /// 借りているインスタンス
    Lease(Lease),
    /// `http_call` を待つ間にインスタンスが捨てられた・借り直せなかった: 要求の状態だけが残った
    Lost(Box<HttpContext>),
}

impl After {
    fn ctx(&self) -> &HttpContext {
        match self {
            After::Lease(lease) => lease.ctx(),
            After::Lost(ctx) => ctx,
        }
    }

    fn ctx_mut(&mut self) -> &mut HttpContext {
        match self {
            After::Lease(lease) => lease.ctx_mut(),
            After::Lost(ctx) => ctx,
        }
    }
}

/// 終わった要求の context を、1 回の利用で消す数の上限（切れた要求の片付けを、次の 1 つの要求に全部払わせない）。
/// 1 回の利用で増える context は 1 つなので、溜まり続けない
pub(super) const MAX_DELETES_PER_USE: usize = 8;

/// 新しい要求が、ほかの要求の片付け（`proxy_on_delete`）のトラップで捨てられたインスタンスを作り直す回数の上限
const MAX_PREPARE_RETRIES: usize = 2;

/// root（プラグイン）のコンテキストの ID
pub(super) const ROOT_CONTEXT_ID: i32 = 1;

/// 新しいインスタンスで最初に作る HTTP のコンテキストの ID
const HTTP_CONTEXT_ID: i32 = 2;

/// インスタンス枠が尽きたときに待つ上限（1+2+…+64 ≒ 127ms。B-299）
const INSTANTIATE_RETRY_MAX_MS: u64 = 64;

/// 起動の検査で、インスタンスの枠が空くのを待つ回数と間隔（合わせて約 1 秒。エンジンを引き継ぐリロードだけ）
const CHECK_SLOT_TRIES: u32 = 20;
const CHECK_SLOT_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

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
    /// 読み込みの警告の 1 行ずつ（起動の検査で失敗したが方針が `fail_open` なので拒否しなかったモジュール・届かない
    /// コールバック・枠）。`super::init` が入れ、`veil -t` が出す
    pub(super) startup_warnings: Vec<String>,
}

impl FilterEngine {
    /// Create a new filter engine
    pub fn new(config: &WasmConfig) -> anyhow::Result<Self> {
        Self::with_residents(config, None, 0)
    }

    /// 設定のルートが使う、使い回すモジュールの組（`residents`）を、要求の段を走らせる `threads` 本のスレッドが持てるように、
    /// インスタンスの枠を足して作る（F-425）
    pub(crate) fn with_residents(
        config: &WasmConfig,
        residents: Option<Arc<ResidentSet>>,
        threads: usize,
    ) -> anyhow::Result<Self> {
        // B-404: ファイルの印はモジュールを読む前に取る（読んでいる間に置き換えられたら、次のリロードは「変わった」と見る）
        let source = super::source::WasmSource::of(config);
        let registry = ModuleRegistry::with_residents(config, residents, threads)?;
        let limits = Limits::new(config);
        let ticker = super::metering::spawn_ticker(registry.engine(), &limits)?;

        Ok(Self {
            registry,
            limits,
            ticker,
            source,
            startup_warnings: Vec::new(),
        })
    }

    /// このエンジンが `config` と同じ `[wasm]`・同じモジュールと `data_files` のファイルから作られたか。違えば
    /// その理由（B-404）。設定のリロードのときだけ呼ぶ（ファイルの `stat` を伴う）
    pub fn source_change(&self, config: &WasmConfig) -> Option<String> {
        self.source.change(&super::source::WasmSource::of(config))
    }

    /// このエンジンのプールを、生きているエンジンの数えに入れる（B-1107。エンジンが落ちると外れる）
    pub(super) fn count_pool(&self, pool: PoolFootprint) {
        LIVE_POOLS.add(self.registry.engine(), pool);
    }

    /// 使い回すインスタンスの組と、インスタンスの枠（F-425）
    pub(crate) fn residents(&self) -> &EngineResidents {
        self.registry.residents()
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
            self.check_startup(module, &module.configuration)
                .and_then(|(lifecycle, _)| lifecycle)
                .map_err(|e| startup_error(module, "", &e))?;
        }
        Ok(())
    }

    /// 設定ファイルの起動・リロードの検査（データプレーンの外。リロードで失敗したら前の設定のまま）。[`Self::validate`]
    /// と同じものを走らせるが、プラグインが設定を見た後の失敗（`proxy_on_vm_start`・`proxy_on_configure` のトラップと
    /// false）は、方針が `fail_open` のモジュールでは設定を拒否せず、1 回だけ `error!` を出して続ける（要求の段は、起動に
    /// 失敗したモジュールを方針どおりに飛ばす。検査で拒否すると、前は起動していた構成が起動しなくなる）。それより前の
    /// 失敗（インスタンスを作れない・`_start`・`_initialize`・`proxy_on_context_create` のトラップ）は、モジュールが
    /// 壊れているので、方針に関係なく拒否する。戻り値は、拒否しなかった失敗と警告の 1 行ずつの文（`veil -t` が出す）。
    ///
    /// B-986: 設定（ルート・L4 のリスナー）に現れる、モジュールの設定の中身ごとに 1 回ずつ走らせる（どこも使わないモジュールと、
    /// 一覧の無いエンジンは、モジュールの基本の設定で）
    pub fn validate_by_failure_policy(&self) -> anyhow::Result<Vec<String>> {
        let set = self.residents().set();
        let mut warnings = Vec::new();
        let (started, mut checked) = (std::time::Instant::now(), 0);
        for module in self.registry.modules() {
            let base = [ConfigurationUse {
                configuration: Arc::clone(&module.configuration),
                place: Arc::from(""),
            }];
            let uses: &[ConfigurationUse] = match set.as_ref().map(|s| s.uses(&module.name)) {
                Some(uses) if !uses.is_empty() => uses,
                _ => &base,
            };
            checked += self.check_uses(module, uses.iter(), true, &mut warnings)?;
        }
        log_check(checked, started);
        Ok(warnings)
    }

    /// エンジンを引き継ぐリロードの検査: 次の設定（`next`）に、今の設定に無かったモジュールの設定が在れば、それだけを
    /// [`Self::validate_by_failure_policy`] と同じ決まりで見る（B-986）
    pub(crate) fn validate_new_configurations(&self, next: &ResidentSet) -> anyhow::Result<()> {
        let current = self.residents().set();
        let (started, mut checked) = (std::time::Instant::now(), 0);
        for module in self.registry.modules() {
            let known: HashSet<&[u8]> = current
                .iter()
                .flat_map(|s| s.uses(&module.name))
                .map(|u| &*u.configuration)
                .collect();
            let new = next
                .uses(&module.name)
                .iter()
                .filter(|u| !known.contains(&*u.configuration));
            checked += self.check_uses(module, new, false, &mut Vec::new())?;
        }
        log_check(checked, started);
        Ok(())
    }

    /// `module` の設定の 1 つずつで起動の検査をして、検査した数を返す。拒否しなかった失敗と警告の文を `warnings` に足す。
    /// root の context が、届かないコールバックを頼んでいたら警告する（`full` は [`RootRequests::unreported`]）
    fn check_uses<'a>(
        &self,
        module: &LoadedModule,
        uses: impl Iterator<Item = &'a ConfigurationUse>,
        full: bool,
        warnings: &mut Vec<String>,
    ) -> anyhow::Result<usize> {
        let mut root = RootRequests::default();
        let mut checked = 0;
        for used in uses {
            checked += 1;
            let place = used.override_place(&module.configuration);
            match self.check_startup(module, &used.configuration) {
                Ok((Ok(()), asked)) => root.add(asked),
                Ok((Err(e), _)) if e.is::<ConfigStage>() && !module.failure_policy.rejects() => {
                    let message = format!(
                        "[wasm:{}] startup check failed{place} (failure_policy={}); the configuration is \
                         used anyway, and requests skip this module while it fails to start: {:#}",
                        module.name,
                        module.failure_policy.as_str(),
                        e
                    );
                    ftlog::error!("{}", message);
                    // トラップの文は複数行になるので 1 行にする
                    warnings.push(message.split_whitespace().collect::<Vec<_>>().join(" "));
                }
                Ok((Err(e), _)) | Err(e) => return Err(startup_error(module, &place, &e)),
            }
        }
        // 検査するものが無ければ、前の記録を変えない
        if checked > 0 {
            if let Some(warning) = root.warning(module, full) {
                ftlog::warn!("{}", warning);
                warnings.push(warning);
            }
        }
        Ok(checked)
    }

    /// 読み込みの警告（[`Self::validate_by_failure_policy`] の戻り値と、枠の警告）
    pub(crate) fn startup_warnings(&self) -> &[String] {
        &self.startup_warnings
    }

    /// 1 つのモジュールの、設定 `configuration` での起動の検査。外側の失敗はインスタンスを作れないこと、内側の失敗は起動時の
    /// コールバックの失敗
    fn check_startup(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
    ) -> anyhow::Result<(anyhow::Result<()>, RootRequests)> {
        let mut store = self.validation_store(module, configuration)?;
        super::host::take_registered_queue();
        // エンジンを引き継ぐリロードでは、要求が枠を全部使っていることがある（作ったばかりのエンジンでは起こらない）: 枠と
        // プールを合わせて約 1 秒まで待つ
        let mut tries = 0;
        // 使い回さないインスタンスの枠を使う: 使い回すインスタンスのために足した枠を減らさない（F-425）。設定の値が 0 なら
        // 使い回さないインスタンスの枠はそもそも無いので、足した枠で検査する（使い回すモジュールだけの構成）
        if let Some(quota) = self.residents().quota.as_ref().filter(|q| q.limit() > 0) {
            let permit = loop {
                match quota.take() {
                    Some(permit) => break permit,
                    None if tries < CHECK_SLOT_TRIES => {
                        tries += 1;
                        crate::runtime::cap_safe_sleep(CHECK_SLOT_WAIT);
                    }
                    None => return Err(quota.exhausted()),
                }
            };
            store.data_mut().permit = Some(permit);
        }
        // 起動・リロードのスレッドで 1 回だけ（ワーカーのランタイムの外）
        futures::executor::block_on(async {
            let instance = loop {
                match module.instance_pre.instantiate_async(&mut store).await {
                    Ok(instance) => break instance,
                    Err(e)
                        if tries < CHECK_SLOT_TRIES
                            && e.is::<wasmtime::PoolConcurrencyLimitError>() =>
                    {
                        tries += 1;
                        crate::runtime::cap_safe_sleep(CHECK_SLOT_WAIT);
                    }
                    Err(e) => return Err(e),
                }
            };
            let lifecycle = run_lifecycle(&mut store, instance, configuration).await;
            let ctx = &store.data().http_ctx;
            let asked = RootRequests {
                tick: ctx.tick_period_ms != 0,
                http_call: ctx.discarded_http_calls != 0,
                queue: super::host::take_registered_queue(),
            };
            Ok((lifecycle, asked))
        })
    }

    /// 起動時の検査に使う Store。CPU の上限は要求のときと同じ燃料で、実時間の締切だけを長くする（B-336）。
    ///
    /// キャッシュから読んだモジュールの機械語は mmap なので、最初の実行はページフォールトでディスクを待つ。
    /// ページキャッシュが冷えていて遅いディスクが混んでいると、ゲストが何も悪くなくても 1 秒の締切に届いて
    /// `interrupt` でトラップし、正しい設定なのにサーバが起動しない（リロードなら拒否される）。
    fn validation_store(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
    ) -> anyhow::Result<Store<HostState>> {
        // B-974: 設定の中身とモジュール名も見せる（以前は `on_configure` に長さだけを渡し、読むと空だった。設定を断る
        // フィルタを通し、空の設定を断るフィルタを正しい設定でも拒否した）
        let mut http_ctx = Self::plugin_ctx(module, configuration);
        // 検査の間の外への呼び出しは送らない（このインスタンスはすぐ捨てる。Envoy の検査と同じ。B-966）
        http_ctx.discard_calls = true;
        let mut store = self.new_store(HostState::new(http_ctx));
        self.arm_lifecycle_store(&mut store)?;
        Ok(store)
    }

    /// Store を作り、エポックの割り込みの扱いを入れる（`metering::install`。ストアごとに 1 回）
    fn new_store(&self, state: HostState) -> Store<HostState> {
        self.rig().new_store(state)
    }

    fn rig(&self) -> Rig<'_> {
        Rig {
            engine: self.registry.engine(),
            limits: self.limits,
            ticker: &self.ticker,
        }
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
    /// configure）を済ませる。
    ///
    /// - インスタンス枠（`total_memories`）が尽きていたら、上限付きで空きを待つ（B-299。fail closed で
    ///   一時的な枠切れをすぐ 503 にしない）。
    /// - ライフサイクルのトラップ・`on_vm_start`/`on_configure` の false は失敗（`lifecycle`。B-301）。
    /// - ライフサイクルの実時間の締切は `Window::Lifecycle`（B-110）。要求のコールバックには戻す。
    /// - ストアはフューチャにする前に作る（約 1 KB の `http_ctx` を、フューチャの入れ子ごとに写さない。B-1153）。
    fn new_configured_instance<'a>(
        &'a self,
        module: &'a LoadedModule,
        configuration: &'a Arc<[u8]>,
        http_ctx: HttpContext,
    ) -> impl std::future::Future<Output = anyhow::Result<(Store<HostState>, wasmtime::Instance)>> + 'a
    {
        let rig = self.rig();
        let store = rig.new_store(HostState::new(http_ctx));
        let slots = self.residents();
        rig.configured_instance(store, &module.instance_pre, configuration, Some(slots))
    }

    /// このワーカーの、使い回すモジュール `module` の `configuration` のインスタンスを、要求を待たずに作っておく（在れば何も
    /// しない。[`super::keeper`]）
    pub(super) async fn start_resident(
        &self,
        module: &str,
        configuration: &Arc<[u8]>,
    ) -> anyhow::Result<()> {
        let Some(module) = self.registry.loaded_module(module) else {
            return Ok(());
        };
        let resident = module.pool.resident(configuration);
        resident
            .prepare(|| self.resident_start(module, configuration, &resident))
            .await
    }

    /// 使い回すインスタンスを作るフューチャ（何も借りない。作っている途中で要求が落ちても、ほかの要求かワーカーのタスクが
    /// 終わりまで進める）
    fn resident_start(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        resident: &Resident,
    ) -> Start {
        resident.start_with(|| self.resident_starter(module, configuration))
    }

    /// [`Self::resident_start`] を、エンジンを借りずに何度でも作るもの（要求の外で作り直すタスクも使う。[`super::root`]）
    fn resident_starter(&self, module: &LoadedModule, configuration: &Arc<[u8]>) -> Starter {
        let engine = self.registry.engine().clone();
        let (limits, ticker) = (self.limits, Arc::clone(&self.ticker));
        let instance_pre = module.instance_pre.clone();
        let configuration = Arc::clone(configuration);
        let empty = Self::module_ctx(module, &configuration);
        Box::new(move || {
            let (engine, ticker) = (engine.clone(), Arc::clone(&ticker));
            let instance_pre = instance_pre.clone();
            let configuration = Arc::clone(&configuration);
            let rig = Rig {
                engine: &engine,
                limits,
                ticker: &ticker,
            };
            let store = rig.new_store(HostState::new(empty.empty_like()));
            Box::pin(async move {
                let rig = Rig {
                    engine: &engine,
                    limits,
                    ticker: &ticker,
                };
                // 使い回すインスタンスは枠を足してあるので数えない（使い回さないものに埋められても作れる）
                let (store, instance) = rig
                    .configured_instance(store, &instance_pre, &configuration, None)
                    .await?;
                Ok(PooledInstance::new(store, instance, &limits))
            })
        })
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
        let (mut store, instance) = self
            .new_configured_instance(module, configuration, http_ctx)
            .await?;
        if with_http_context {
            if let Ok(func) =
                instance.get_typed_func::<(i32, i32), ()>(&mut store, "proxy_on_context_create")
            {
                let _ = call_guest(&func, &mut store, (HTTP_CONTEXT_ID, ROOT_CONTEXT_ID)).await;
            }
        }
        let http_ctx = &mut store.data_mut().http_ctx;
        http_ctx.discard_calls = false;
        // 起動の間に捨てた分は、コールバック自身の呼び出しの上限に数えない
        http_ctx.discarded_http_calls = 0;
        Ok((store, instance))
    }

    /// モジュールのものを入れた空の http context（[`Lease`] にする新しいインスタンス用）
    fn module_ctx(module: &LoadedModule, configuration: &Arc<[u8]>) -> HttpContext {
        let mut http_ctx = Self::plugin_ctx(module, configuration);
        // B-959: [`Lease`] のインスタンスになる（起動時のコールバックの呼び出しも、最初の段の終わりまで溜める）
        http_ctx.http_calls = HttpCalls::Held;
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
    /// - `instance_reuse` のモジュール: このスレッドのインスタンス（無ければ作る。[`Self::open_reused`]）に
    ///   http context を作る。`sessions`（要求ごとの状態）があれば、同じ要求の前のフェーズで作った context を
    ///   同じインスタンスで使い続ける（Envoy と同じ寿命。`proxy_on_delete` は `on_log` の後）。
    /// - 使い回さないモジュール: 新しいインスタンスでライフサイクルを走らせ、HTTP context（ID 2）を作る。
    ///
    /// ストアの http context はモジュールのものだけを入れた空の状態で、要求の属性（B-408）だけを入れて
    /// `proxy_on_context_create` を呼ぶ。段の値（ヘッダ・本文等）は呼び出し元が返った後に入れる（F-318。
    /// 使い回すインスタンスの context を作り直さない。Envoy でも context の作成の時点では要求のヘッダは見えない）。
    async fn open_session(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        sessions: Option<&RequestSessions>,
    ) -> anyhow::Result<Lease> {
        self.open_session_with(module, configuration, sessions, false, false)
            .await
    }

    /// [`Self::open_session`] と同じだが、使い回すインスタンスで新しい http context を作るとき
    /// `proxy_on_context_create` を呼ばずに [`Lease::create_pending`] に残す（F-319。その段の最初の
    /// コールバックと 1 回のファイバーの出入りで呼ぶ。[`Lease::call_chain`]）
    async fn open_session_deferred(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        sessions: Option<&RequestSessions>,
    ) -> anyhow::Result<Lease> {
        self.open_session_with(module, configuration, sessions, true, false)
            .await
    }

    /// 要求ヘッダの段の [`Self::open_session_deferred`]。呼び出し元が返った直後（ゲストを呼ぶ前）に要求のメソッドとパスを
    /// 置くので、使い回すインスタンスの新しい context には置かない（F-331。作る段を後で呼ぶので、`proxy_on_context_create` にも見える）
    async fn open_session_for_request(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        sessions: Option<&RequestSessions>,
    ) -> anyhow::Result<Lease> {
        self.open_session_with(module, configuration, sessions, true, true)
            .await
    }

    /// `line_by_caller`: 作る段を後で呼ぶ使い回すインスタンスの新しい context に要求のメソッドとパスを置かない
    /// （[`Self::open_session_for_request`]）
    async fn open_session_with(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        sessions: Option<&RequestSessions>,
        defer_create: bool,
        line_by_caller: bool,
    ) -> anyhow::Result<Lease> {
        if module.instance_reuse {
            let now = self.open_reused_now(
                module,
                configuration,
                sessions,
                defer_create,
                line_by_caller,
            );
            if let Some(lease) = now {
                return lease;
            }
            return self
                .open_reused(
                    module,
                    configuration,
                    sessions,
                    defer_create,
                    line_by_caller,
                )
                .await;
        }

        let (mut store, instance) = self
            .new_configured_instance(
                module,
                configuration,
                Self::module_ctx(module, configuration),
            )
            .await?;
        Self::set_request_attrs(&mut store.data_mut().http_ctx, sessions, true);
        // Step 4: Create HTTP context with root as parent
        let http_context_id = HTTP_CONTEXT_ID;
        if let Some(Err(e)) = exports::call(
            &mut store,
            instance,
            |e| &mut e.on_context_create,
            "proxy_on_context_create",
            (http_context_id, ROOT_CONTEXT_ID),
        )
        .await
        {
            return Err(e.context(FailKind("lifecycle")));
        }

        Ok(Lease::fresh(store, instance, http_context_id))
    }

    /// [`Self::open_reused`] の普通の道: インスタンスが空いていて、先にすることも無いなら、待たずに用意する（B-1153:
    /// 待たない要求は、フューチャの段を増やさない）。`None` なら [`Self::open_reused`] で続ける（何も失っていない）
    fn open_reused_now(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        sessions: Option<&RequestSessions>,
        defer_create: bool,
        line_by_caller: bool,
    ) -> Option<anyhow::Result<Lease>> {
        let module_key = module_key(module);
        if let Some((slot, context_id)) = sessions.and_then(|r| r.find(module_key, configuration)) {
            if slot.has_pending_deletes() || slot.was_deleted(context_id) {
                return None;
            }
            let inst = slot.take_free()?;
            let mut lease = Lease::resume_context(slot, inst, context_id);
            if let Err(e) = self.arm_store(lease.store_mut()) {
                lease.fail();
                return Some(Err(e));
            }
            Self::set_request_attrs(lease.ctx_mut(), sessions, true);
            return Some(Ok(lease));
        }
        if !defer_create {
            return None;
        }
        let (slot, inst) = module.pool.resident(configuration).checkout_free()?;
        let mut lease = Lease::new_context(slot, inst, sessions.is_some());
        if self.arm_store(lease.store_mut()).is_err() {
            // まだ何も失っていないので、作り直したもので続ける
            lease.fail();
            return None;
        }
        Self::begin_context(&mut lease, module_key, sessions, !line_by_caller);
        lease.create_pending = Some((lease.context_id, ROOT_CONTEXT_ID));
        Some(Ok(lease))
    }

    /// 新しい context の、作る段を呼ぶ前にすること: 要求の属性を置き、要求の並びに載せる（呼んでいる途中で要求が落ちても、
    /// 作った context を次の利用で消せる）
    fn begin_context(
        lease: &mut Lease,
        module_key: usize,
        sessions: Option<&RequestSessions>,
        with_line: bool,
    ) {
        Self::set_request_attrs(lease.ctx_mut(), sessions, with_line);
        if let (Some(r), Some(slot)) = (sessions, lease.slot()) {
            r.insert(module_key, std::rc::Rc::clone(slot), lease.context_id);
        }
    }

    /// 使い回すインスタンスを借りて、要求の http context を用意する（F-425）。塞がっていたら先着順で待つ。
    ///
    /// - 前の段の context があれば、それを使う。その間にインスタンスが捨てられていたら [`INSTANCE_LOST`]（新しい context で
    ///   続けない）。
    /// - 待つ時間の上限が過ぎたら [`QUEUE_WAIT`]。その要求の以後の段も呼ばない。
    /// - 無ければ新しい context を作る。作る段を呼ぶ**前に**要求の並びへ載せる（呼んでいる途中で要求が落ちても、作った
    ///   context を次の利用で消せる）。インスタンスを借りられなかった要求も「失った」として載せ、以後の段を呼ばない。
    async fn open_reused(
        &self,
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        sessions: Option<&RequestSessions>,
        defer_create: bool,
        line_by_caller: bool,
    ) -> anyhow::Result<Lease> {
        let module_key = module_key(module);
        if let Some((slot, context_id)) = sessions.and_then(|r| r.find(module_key, configuration)) {
            let inst = match slot.lend(&mut QueueWait::new()).await {
                Ok(inst) => inst,
                Err(why) => {
                    if why == NoInstance::Busy {
                        Self::mark_lost(module, configuration, sessions);
                    }
                    return Err(no_instance(why));
                }
            };
            let ended = slot.was_deleted(context_id);
            let lease = Lease::resume_context(slot, inst, context_id);
            if ended {
                lease.release();
                return Err(
                    anyhow::anyhow!("the context of this request has already ended")
                        .context(FailKind(CONTEXT_ENDED)),
                );
            }
            // 要求の属性は、ほかの要求の後始末の後に置く
            let mut lease = self.prepare_reused(module, lease).await?;
            Self::set_request_attrs(lease.ctx_mut(), sessions, true);
            return Ok(lease);
        }

        let mut retries = 0;
        let mut wait = QueueWait::new();
        let mut lease = loop {
            let resident = module.pool.resident(configuration);
            let borrowed = resident
                .checkout(&mut wait, || {
                    self.resident_start(module, configuration, &resident)
                })
                .await;
            drop(resident);
            let (slot, inst) = match borrowed {
                Ok(b) => b,
                Err(e) => {
                    Self::mark_lost(module, configuration, sessions);
                    return Err(e);
                }
            };
            let lease = Lease::new_context(slot, inst, sessions.is_some());
            match self.prepare_reused(module, lease).await {
                Ok(lease) => break lease,
                // ほかの要求の片付けがトラップした: この要求はまだ何も失っていないので、作り直したもので続ける
                Err(_) if retries < MAX_PREPARE_RETRIES => retries += 1,
                Err(e) => {
                    Self::mark_lost(module, configuration, sessions);
                    return Err(e);
                }
            }
        };
        // ここから作る段を呼ぶまで await を置かない（要求の並びに載せた context が、作られないまま消されないように）
        Self::begin_context(
            &mut lease,
            module_key,
            sessions,
            !(defer_create && line_by_caller),
        );
        let context_id = lease.context_id;
        if defer_create {
            // 作る段のエラーは呼んだ段の失敗として扱う（インスタンスを捨てる）
            lease.create_pending = Some((context_id, ROOT_CONTEXT_ID));
            return Ok(lease);
        }
        let (lease, created) = lease
            .call(Callback::ContextCreate(context_id, ROOT_CONTEXT_ID))
            .await;
        if let Some(Err(e)) = created {
            lease.fail();
            return Err(e);
        }
        Ok(lease)
    }

    /// インスタンスを借りられなかった要求の並びに「失った」印を載せる（以後の段を、要求の段を見ていない新しい context で
    /// 呼ばない。前の段の context は、そのインスタンスを次に使うときに消す）
    fn mark_lost(
        module: &LoadedModule,
        configuration: &Arc<[u8]>,
        sessions: Option<&RequestSessions>,
    ) {
        if let Some(r) = sessions {
            r.mark_lost(module_key(module), configuration);
        }
    }

    /// 使い回すインスタンスでコールバックを呼ぶ前の準備（上限を入れる・終わった要求の context の後始末）。失敗したら
    /// インスタンスを捨てる。後始末のトラップはほかの要求のものなので、ここで数え、この要求には [`INSTANCE_LOST`] を返す
    async fn prepare_reused(
        &self,
        module: &LoadedModule,
        mut lease: Lease,
    ) -> anyhow::Result<Lease> {
        let pending = lease
            .slot()
            .map(|slot| slot.take_pending_deletes(MAX_DELETES_PER_USE))
            .unwrap_or_default();
        if let Err(e) = self.arm_store(lease.store_mut()) {
            lease.fail();
            return Err(e);
        }
        if pending.is_empty() {
            return Ok(lease);
        }
        // 前の要求の `response.code_details` を、後始末（`proxy_on_delete`）に見せない（B-1229。この要求の値は、この後で
        // 置き直す）
        lease.ctx_mut().code_details = None;
        let (mut lease, deleted) = lease.delete_contexts(pending).await;
        if let Some(Err(e)) = deleted {
            lease.fail();
            Self::count_without_policy(module, "delete", &e);
            return Err(instance_lost());
        }
        // ほかの要求の後始末に使った分を、この要求の上限から引かない
        if let Err(e) = self.arm_store(lease.store_mut()) {
            lease.fail();
            return Err(e);
        }
        Ok(lease)
    }

    /// コールバックが済んだインスタンスを片付ける（F-271・B-177）。`ok` はコールバックが成功したか。
    ///
    /// - `instance_reuse` のモジュール: 成功したら返す。要求ごとの状態の無い呼び出し、または `end_context`（`on_log` の後）
    ///   のときは http context を消す（`proxy_on_delete`）。トラップ・エラーのインスタンスは捨てる（そこに context を持つ
    ///   要求の以後の段は [`INSTANCE_LOST`] になる）。
    /// - 使い回さないモジュール: 捨てる。
    async fn close_session(
        &self,
        module: &LoadedModule,
        mut lease: Lease,
        mut ok: bool,
        sessions: Option<&RequestSessions>,
        end_context: bool,
    ) {
        if lease.slot().is_none() {
            return;
        }
        let end = end_context || !lease.request_scoped;
        if ok && end {
            ok = self.arm_store(lease.store_mut()).is_ok();
            if ok {
                let id = lease.context_id;
                let (l, deleted) = lease.call(Callback::Delete(id)).await;
                lease = l;
                if let Some(Err(e)) = deleted {
                    ok = false;
                    Self::count_without_policy(module, "delete", &e);
                }
            }
        }
        Self::release_session(module, lease, ok, sessions, end);
    }

    /// [`close_after!`] の、待たない道。context が要求の終わりまで続くものと、捨てるものは、ここで片付く。この段の終わりに
    /// context を消すもの（要求の並びの無い呼び出し）だけを返す
    fn close_now(
        module: &LoadedModule,
        after: After,
        ok: bool,
        sessions: Option<&RequestSessions>,
    ) -> Option<Lease> {
        let lease = match after {
            After::Lease(lease) => lease,
            // 要求の状態だけが残っている（始めていない `http_call` は tick のスレッドへ移る）
            After::Lost(ctx) => {
                drop(ctx);
                return None;
            }
        };
        // 使い回さないモジュール: 捨てる
        lease.slot()?;
        if ok && !lease.request_scoped {
            return Some(lease);
        }
        Self::release_session(module, lease, ok, sessions, false);
        None
    }

    /// `proxy_on_delete` の後（または呼ばずに）インスタンスを片付ける（[`Self::close_session`]）。`end` は http context を
    /// 消した（`sessions` から外す）。捨てたインスタンスの context は、要求の終わりまで並びに残す（以後の段を呼ばない印）
    fn release_session(
        module: &LoadedModule,
        lease: Lease,
        ok: bool,
        sessions: Option<&RequestSessions>,
        end: bool,
    ) {
        if !ok {
            lease.fail();
            return;
        }
        if let (true, Some(r), Some(slot)) = (end && lease.request_scoped, sessions, lease.slot()) {
            r.remove(module_key(module), slot);
        }
        lease.release();
    }

    /// Pause した段の保留中の `http_call` をその場で解決して再開する（F-62。[`settle!`]）。`Ok(true)` は Pause のまま
    async fn settle_pause(
        &self,
        module: &LoadedModule,
        mut lease: Lease,
        sessions: Option<&RequestSessions>,
    ) -> (After, anyhow::Result<bool>) {
        lease.ctx_mut().stream_resumed = false;
        let (after, resolved) = self.resolve_pending_http_calls_inline(module, lease).await;
        let result = match resolved {
            // 応答を受けたモジュールが再開した（`proxy_continue_stream`）か、ローカル応答を決めた。
            // B-320: どちらでもない（再開も拒否もしない・`max_http_calls` 回を超えてコールが
            // 残った）なら Pause のまま（以前は続けていて、決めていない Pause が許可になった。F20）
            Ok(true) => {
                let ctx = after.ctx();
                Ok(!(ctx.stream_resumed || ctx.local_response.is_some()))
            }
            // インラインで待てるものが無い Pause
            Ok(false) => Ok(true),
            Err(e) => Err(match &after {
                After::Lost(ctx) => {
                    Self::mark_lost(module, &ctx.plugin_configuration, sessions);
                    e
                }
                After::Lease(_) => e.context(FailKind("http_call_resume")),
            }),
        };
        (after, result)
    }

    /// [`settle!`] の、待たない残り。`result` は段の結果（`Ok(true)` は Pause）
    fn settled(
        module: &LoadedModule,
        phase: &'static str,
        mut after: After,
        result: anyhow::Result<bool>,
        sessions: Option<&RequestSessions>,
    ) -> (After, bool, Settled) {
        let ok = result.is_ok();
        // 本文を複製しない（コンテキストはこの後返すか捨てるだけ。B-175）
        if let Some(local) = after.ctx_mut().local_response.take() {
            if let Err(e) = &result {
                let failing = match &after {
                    After::Lease(lease) => lease.slot(),
                    After::Lost(_) => None,
                };
                if !sessions.is_some_and(|r| r.lost_counted(module_key(module), failing)) {
                    Self::count_without_policy(module, phase, e);
                }
            }
            return (after, ok, Settled::Local(local));
        }
        let settled = match result {
            Ok(false) => Settled::Continue,
            Ok(true) => {
                #[cfg(feature = "grpc")]
                let grpc = !after.ctx().pending_grpc_calls.is_empty();
                #[cfg(not(feature = "grpc"))]
                let grpc = false;
                Settled::Pause { grpc }
            }
            Err(e) => Settled::Failed(e),
        };
        (after, ok, settled)
    }

    /// 要求の応答を変えない失敗（`proxy_on_log`・`proxy_on_delete`・ローカル応答を決めた後のトラップ）を数えて記録する
    /// （F-425）。使い回すインスタンスはこの失敗で捨てられ、処理中のほかの要求が [`INSTANCE_LOST`] になるので、原因を残す
    fn count_without_policy(module: &LoadedModule, phase: &'static str, e: &anyhow::Error) {
        let reason = failure_reason(e);
        crate::metrics::inc_wasm_failure(&module.name, phase, reason, "continued");
        crate::logging::log_throttled!(
            warn,
            "[wasm:{}] {} failed ({}) after the response was decided: {:#}",
            module.name,
            phase,
            reason,
            e
        );
    }

    /// モジュールの失敗を数えて記録し、拒否するなら返す応答を返す（F-293）
    fn on_failure(
        &self,
        module: &LoadedModule,
        phase: &'static str,
        e: &anyhow::Error,
        sessions: Option<&RequestSessions>,
    ) -> Option<LocalResponse> {
        self.on_failure_of(module, phase, e, sessions, sessions)
    }

    /// [`Self::on_failure`] の本体。`request` は要求の並び、`respond` は断るときに応答の出どころを置く先
    /// （[`Self::record_failure`]）
    ///
    /// インスタンスが捨てられた要求は、1 つのモジュールについて 1 回だけ数える（以後の段は、同じ失敗の続き）
    fn on_failure_of(
        &self,
        module: &LoadedModule,
        phase: &'static str,
        e: &anyhow::Error,
        request: Option<&RequestSessions>,
        respond: Option<&RequestSessions>,
    ) -> Option<LocalResponse> {
        let reason = failure_reason(e);
        let counted = request.is_some_and(|r| r.lost_counted(module_key(module), None));
        if counted && reason == INSTANCE_LOST {
            return module
                .failure_policy
                .rejects()
                .then(|| Self::reject(respond));
        }
        self.record_failure(module, phase, reason, Some(e), respond)
    }

    /// 失敗した要求を断る応答。応答の出どころも置く（B-564）
    fn reject(sessions: Option<&RequestSessions>) -> LocalResponse {
        if let Some(s) = sessions {
            s.set_code_details(Some(super::types::CodeDetails::Static(
                super::types::code_details::WASM_FAIL_STREAM,
            )));
        }
        failure_response()
    }

    /// 失敗の扱い（`failure_policy`）を適用する（F-293）。
    ///
    /// - `fail_closed`: 503 を返す（既定）。
    /// - `fail_open`: このモジュールを飛ばして次へ進む。
    /// - `fail_reload`: 503 を返し、使い回しているインスタンスを全ワーカーで次の要求から作り直す（ほかの要求の失敗で
    ///   インスタンスを失った要求は、もう作り直しているので何もしない）。
    ///
    /// [`QUEUE_WAIT`] は方針によらず 503 を返し、作り直させない（インスタンスは壊れていない）。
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
        #[cfg(test)]
        super::resident_tests::note_failure(err);
        let policy = module.failure_policy;
        let rejects = policy.rejects() || reason == QUEUE_WAIT;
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
        if policy == super::types::FailurePolicy::FailReload
            && !matches!(reason, INSTANCE_LOST | QUEUE_WAIT)
        {
            module.pool.reload();
        }
        rejects.then(|| Self::reject(sessions))
    }

    /// 要求ヘッダ（`request`）・応答ヘッダのコールバックを呼んで action を返す。
    async fn run_headers_module(
        &self,
        module: &LoadedModule,
        mut lease: Lease,
        request: bool,
        num_headers: i32,
        end_of_stream: bool,
    ) -> (Lease, anyhow::Result<i32>) {
        let eos = i32::from(end_of_stream);
        let context_id = lease.context_id;
        let (lease, action) = match lease.create_pending.take() {
            // F-319: 作ったばかりの context は `proxy_on_context_create` と 1 回のファイバーの出入りで呼ぶ
            Some((created, parent)) if request => {
                let steps = [
                    exports::Step::ContextCreate(created, parent),
                    exports::Step::RequestHeaders(context_id, num_headers, eos),
                ];
                let (mut lease, r) = lease
                    .call_chain(&steps, &self.limits, None, exports::LogView::default())
                    .await;
                if let Some(Err(e)) = r {
                    return (lease, Err(e));
                }
                let action = lease.chain().values[1];
                (lease, action)
            }
            pending => {
                if let Some((created, parent)) = pending {
                    let (l, r) = lease.call(Callback::ContextCreate(created, parent)).await;
                    lease = l;
                    if let Some(Err(e)) = r {
                        return (lease, Err(e));
                    }
                }
                let callback = if request {
                    Callback::RequestHeaders(context_id, num_headers, eos)
                } else {
                    Callback::ResponseHeaders(context_id, num_headers, eos)
                };
                match lease.call(callback).await {
                    (lease, Some(Err(e))) => return (lease, Err(e)),
                    (lease, Some(Ok(action))) => (lease, Some(action)),
                    (lease, None) => (lease, None),
                }
            }
        };

        // F-48: fuel 消費量を記録（ライフサイクル + コールバック 1 実行分。`metering = "fuel"` のときだけ）。
        if let Some(consumed) = super::metering::fuel_consumed(lease.store(), &self.limits) {
            let phase = if request {
                "request_headers"
            } else {
                "response_headers"
            };
            crate::metrics::observe_wasm_fuel_consumed(&module.name, phase, consumed);
        }

        // エクスポートが無ければ続ける
        (lease, Ok(action.unwrap_or(0)))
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
    /// - 使い回すインスタンスは、待つ間は返す（F-425。同じワーカーのほかの要求が、外の応答を待たずに進む）。待つ間に
    ///   インスタンスが捨てられたら [`INSTANCE_LOST`]、借り直す列で時間切れになったら [`QUEUE_WAIT`]（要求の状態は
    ///   [`After::Lost`] で返す）
    ///
    /// 戻り値: 1 件でもコールを解決して resume した場合 true。
    async fn resolve_pending_http_calls_inline(
        &self,
        module: &LoadedModule,
        mut lease: Lease,
    ) -> (After, anyhow::Result<bool>) {
        let mut resumed = false;
        let max_rounds = module.capabilities.max_http_calls.max(1);

        for _ in 0..max_rounds {
            let round = lease.ctx_mut().next_http_call_round();
            if round == 0 {
                break;
            }

            for _ in 0..round {
                let (parked, call) = match lease.park(&self.limits) {
                    Ok(p) => p,
                    Err(l) => {
                        lease = l;
                        break;
                    }
                };
                let token = call.token;
                let response = Self::execute_http_call_inline(&module.name, call, None).await;

                // B-56: 外部 I/O を待っていた間にエポックが進んで（B-173 以降は時間で）締切が過ぎていると、
                // resume 直後にトラップする。再開直前に猶予を与え直す（`Parked::resume`）。
                // （外部 I/O の待ち時間はゲストの CPU 時間ではないため、これは制限の回避ではない。CPU の上限は残りのまま）
                lease = match parked.resume(&self.limits).await {
                    Ok(lease) => lease,
                    Err((ctx, why)) => return (After::Lost(ctx), Err(no_instance(why))),
                };

                // 応答をコンテキストへ格納して proxy_on_http_call_response を呼ぶ
                let (num_headers, body_size, num_trailers) = (
                    response.headers.len() as i32,
                    response.body.len() as i32,
                    response.trailers.len() as i32,
                );
                {
                    let ctx = lease.ctx_mut();
                    ctx.http_call_responses.insert(token, response);
                    ctx.current_http_call_token = Some(token);
                }

                // B-973: 引数は要求でなく root の ID（ABI の plugin_context_id。Envoy と同じ）。ホスト関数が働く先は、
                // この ID によらず store の context（この要求）
                let (l, r) = lease
                    .call(Callback::HttpCallResponse(
                        ROOT_CONTEXT_ID,
                        token as i32,
                        num_headers,
                        body_size,
                        num_trailers,
                    ))
                    .await;
                lease = l;
                if let Some(Err(e)) = r {
                    return (After::Lease(lease), Err(e));
                }
                lease.ctx_mut().current_http_call_token = None;
                resumed = true;

                // ローカルレスポンスが決まったら、残りは待たない（段の終わりに tick のスレッドが送る）
                if lease.ctx().local_response.is_some() {
                    return (After::Lease(lease), Ok(resumed));
                }
            }
        }

        (After::Lease(lease), Ok(resumed))
    }

    /// F-62: 上流を解決し、HTTP コールをワーカーのランタイムの上で実行する（B-950）。
    /// エラー時は tick スレッド経路と同一規約のエラー応答（502/503/504）を返す。`held` は、応答の本文を数える先
    /// （root の呼び出しだけ。[`super::root`]）
    pub(super) async fn execute_http_call_inline(
        module_name: &str,
        call: super::types::PendingHttpCall,
        held: Option<&super::root::HeldBody>,
    ) -> super::types::HttpCallResponse {
        use super::types::HttpCallResponse;

        // 試験で、応答が来るまでの間にほかの要求を進める
        #[cfg(test)]
        super::resident_tests::http_call_gate().await;

        // 上流解決（ArcSwap ロード、ロックなし。Guard は呼び出しの `.await` へ持ち越さない。B-501）
        let resolved = crate::config::CURRENT_CONFIG
            .load()
            .upstream_groups
            .get(&call.upstream)
            .and_then(|group| {
                let server = group.select("0.0.0.0")?;
                Some((server.target.clone(), group.tls_profile()))
            });

        #[cfg(test)]
        let resolved = super::resident_tests::upstream().or(resolved);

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
            held,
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

        let mut lease = match self
            .open_session_for_request(module, configuration, sessions)
            .await
        {
            Ok(s) => s,
            Err(e) => return (headers, Err(e)),
        };
        // 文字列は Arc 共有、ヘッダはムーブ
        lease.ctx_mut().set_request(
            req.method.clone(),
            req.path.clone(),
            headers,
            req.client_ip.clone(),
        );

        let (lease, run) = self
            .run_headers_module(module, lease, true, num_headers, end_of_stream)
            .await;

        let (mut after, ok, settled) =
            settle!(self, module, "request_headers", lease, run, sessions);
        let result = match settled {
            Settled::Continue => Ok(ModuleAction::Continue),
            Settled::Pause { grpc } => Ok(ModuleAction::Pause { grpc }),
            Settled::Local(r) => {
                hand_over_code_details(after.ctx(), sessions);
                Ok(ModuleAction::LocalResponse(r))
            }
            Settled::Failed(e) => Err(e),
        };

        // ヘッダをコンテキストから回収（ゼロコピー・ムーブ。resume 中の変更も反映される。B-746: 枠付け・接続の行は
        // フィルタが触れる前のものに戻る）
        let headers = after.ctx_mut().take_request_headers();
        close_after!(self, module, after, ok, sessions);
        (headers, result)
    }

    /// `instance_reuse` のモジュールの要求の段を 1 回のファイバーの出入りで続けて呼ぶ（F-329。
    /// [`Self::single_module_request`]）。段は `[ContextCreate?, RequestHeaders, RequestBody?, LogLocal, Delete]`
    /// （[`exports::Step`]。本文の段は `body` があるときだけ）。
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
        let mut lease = match self
            .open_session_for_request(module, configuration, Some(sessions))
            .await
        {
            Ok(s) => s,
            Err(e) => return (headers, RequestStep::Headers(Err(e))),
        };
        // 文字列は Arc 共有、ヘッダはムーブ
        lease.ctx_mut().set_request(
            req.method.clone(),
            req.path.clone(),
            headers,
            req.client_ip.clone(),
        );

        let mut steps = [exports::Step::Log(lease.context_id); exports::MAX_STEPS];
        let mut n = 0;
        if let Some((context_id, parent)) = lease.create_pending.take() {
            steps[n] = exports::Step::ContextCreate(context_id, parent);
            n += 1;
        }
        let headers_at = n;
        steps[n] =
            exports::Step::RequestHeaders(lease.context_id, num_headers, i32::from(end_of_stream));
        n += 1;
        let mut body_at = None;
        if let Some(b) = &body {
            body_at = Some(n);
            steps[n] = exports::Step::RequestBody(lease.context_id, b.len() as i32);
            n += 1;
        }
        let log_at = n;
        steps[n] = exports::Step::LogLocal(lease.context_id);
        n += 1;
        steps[n] = exports::Step::Delete(lease.context_id);
        n += 1;
        let (mut lease, r) = lease
            .call_chain(&steps[..n], &self.limits, body, exports::LogView::default())
            .await;
        let error = r.and_then(Result::err);
        let chain = lease.chain();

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
            let done = chain.done;
            let ok = match &error {
                None => {
                    ftlog::debug!(
                        "[wasm:{}] proxy_on_log({}) OK",
                        module.name,
                        lease.context_id
                    );
                    true
                }
                Some(e) => {
                    let phase = if done == log_at { "log" } else { "delete" };
                    Self::count_without_policy(module, phase, e);
                    false
                }
            };
            hand_over_code_details(lease.ctx(), Some(sessions));
            Self::release_session(module, lease, ok, Some(sessions), true);
            sessions.set_logged();
            sessions.set_response_status(local.status_code);
            return (Vec::new(), RequestStep::Logged(local));
        }

        let body_step = body_at.filter(|&i| chain.entered(i));
        // 段の結果はインスタンスに在るので、返す前（`settle` が外部呼び出しを待つ間はほかの要求が使う）に取り出す
        let passed_headers = chain.upstream_headers.take();
        let run = match error {
            Some(e) => Err(e),
            None => Ok(chain.values[body_step.unwrap_or(headers_at)].unwrap_or(0)),
        };
        let phase = if body_step.is_some() {
            "request_body"
        } else {
            "request_headers"
        };
        let (mut after, ok, settled) = settle!(self, module, phase, lease, run, Some(sessions));
        let (headers, step) = if body_step.is_some() {
            let result = match settled {
                Settled::Local(r) => {
                    hand_over_code_details(after.ctx(), Some(sessions));
                    Ok(BodyModuleResult::LocalResponse(r))
                }
                Settled::Failed(e) => Err(e),
                Settled::Pause { .. } => Ok(BodyModuleResult::Pause),
                Settled::Continue => {
                    // F-61: 変更時は store からムーブで取り出す
                    let ctx = after.ctx_mut();
                    let modified_body = ctx
                        .request_body_modified
                        .then(|| std::mem::take(&mut ctx.request_body).into_bytes());
                    Ok(BodyModuleResult::Continue { modified_body })
                }
            };
            // 上流へ送るのは本文の段の前のヘッダ（本文の段の書き換えは届かない。F-330: 段を呼んだときは context から
            // 取り出す）
            let headers = match passed_headers {
                Some(h) => h,
                None => after
                    .ctx_mut()
                    .take_upstream_request_headers()
                    .unwrap_or_default(),
            };
            (headers, RequestStep::Body(result))
        } else {
            let result = match settled {
                Settled::Continue => Ok(ModuleAction::Continue),
                Settled::Pause { grpc } => Ok(ModuleAction::Pause { grpc }),
                Settled::Local(r) => {
                    hand_over_code_details(after.ctx(), Some(sessions));
                    Ok(ModuleAction::LocalResponse(r))
                }
                Settled::Failed(e) => Err(e),
            };
            // ヘッダをコンテキストから回収（ゼロコピー・ムーブ。resume 中の変更も反映される）
            let headers = after.ctx_mut().take_request_headers();
            (headers, RequestStep::Headers(result))
        };
        close_after!(self, module, after, ok, Some(sessions));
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
        let mut lease = match self.open_session(module, configuration, sessions).await {
            Ok(s) => s,
            Err(e) => return (headers, Err(e)),
        };
        lease.ctx_mut().set_response(status, headers);

        let (lease, run) = self
            .run_headers_module(module, lease, false, num_headers, end_of_stream)
            .await;

        let (mut after, ok, settled) =
            settle!(self, module, "response_headers", lease, run, sessions);
        let result = match settled {
            Settled::Continue => Ok(ModuleAction::Continue),
            Settled::Pause { grpc } => Ok(ModuleAction::Pause { grpc }),
            Settled::Local(r) => {
                hand_over_code_details(after.ctx(), sessions);
                Ok(ModuleAction::LocalResponse(r))
            }
            Settled::Failed(e) => Err(e),
        };

        // ヘッダをコンテキストから回収（ゼロコピー・ムーブ。resume 中の変更も反映される）
        // B-746: 枠付け・接続の行はフィルタが触れる前のものに戻る
        let headers = after.ctx_mut().take_response_headers(sessions);
        close_after!(self, module, after, ok, sessions);
        (headers, result)
    }

    /// モジュールの Proxy-Wasm の root_id（プロパティ `plugin_root_id`）を設定する。Envoy 互換の
    /// サイドカー（F-222）が ECDS の `PluginConfig.root_id` を渡すのに使う（C++ SDK はこの名前で
    /// ルートコンテキストのファクトリを選ぶ）。読み込み直後（エンジンを共有する前）だけ効く。
    /// 設定の `root_id`（`ModuleConfig::root_id`）でも同じ事ができる。このメソッドは互換のために残す。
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

    /// 読み込んだモジュール `name` が、このエンジンの権限で上流 `upstream` を呼べるか（root の呼び出しを送る直前の検査）
    pub(super) fn allows_upstream(&self, name: &str, upstream: &str) -> bool {
        self.registry
            .loaded_module(name)
            .is_some_and(|m| m.capabilities.is_upstream_allowed(upstream))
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
                // F-120 Phase 2 の E2E で顕在化した既存バグ）。必ず `call_guest`（`call_async`）を使う。
                if let Err(e) = call_guest(
                    &func,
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

    /// テスト用: このスレッドで空いている、使い回すインスタンスの数（F-271）
    #[cfg(test)]
    pub(crate) fn pooled_instances(&self, name: &str) -> usize {
        self.registry
            .get_module(name)
            .map(|m| m.pool.len())
            .unwrap_or(0)
    }

    /// テスト用: このスレッドで、交代したが処理中の要求がまだ使っているインスタンスの数（F-425）
    #[cfg(test)]
    pub(crate) fn retired_instances(&self, name: &str) -> usize {
        self.registry
            .get_module(name)
            .map(|m| m.pool.retired())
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

    /// テスト用: 次の要求に使う http context の ID を置く（F-425）
    #[cfg(test)]
    pub(crate) fn set_next_context_id(&self, name: &str, id: i32) {
        if let Some(m) = self.registry.loaded_module(name) {
            m.pool.set_next_context_id(id);
        }
    }

    /// テスト用: 使い回しのインスタンスを作り直させる（`fail_reload`）
    #[cfg(test)]
    pub(crate) fn reload_instances(&self, name: &str) {
        if let Some(m) = self.registry.loaded_module(name) {
            m.pool.reload();
        }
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
        let mut lease = self.open_session(module, configuration, sessions).await?;
        let http_ctx = lease.ctx_mut();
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
        let callback = Callback::RequestBody(lease.context_id, body_len as i32, eos);
        let (lease, run) = lease.call(callback).await;
        let run = run.unwrap_or(Ok(0)); // Continue if not exported
        if let Some(consumed) = super::metering::fuel_consumed(lease.store(), &self.limits) {
            crate::metrics::observe_wasm_fuel_consumed(&module.name, "request_body", consumed);
        }

        // Check for local response / modifications（B-299: トラップの前のローカルレスポンスも返す）
        let (mut after, ok, settled) = settle!(self, module, "request_body", lease, run, sessions);
        let result = match settled {
            Settled::Local(r) => {
                hand_over_code_details(after.ctx(), sessions);
                Ok(BodyModuleResult::LocalResponse(r))
            }
            Settled::Failed(e) => Err(e),
            Settled::Pause { .. } => Ok(BodyModuleResult::Pause),
            Settled::Continue => {
                // F-61: 変更時は store からムーブで取り出す（clone による deep copy を排除）
                let ctx = after.ctx_mut();
                let modified_body = if ctx.request_body_modified {
                    Some(std::mem::take(&mut ctx.request_body).into_bytes())
                } else {
                    None
                };
                Ok(BodyModuleResult::Continue { modified_body })
            }
        };
        close_after!(self, module, after, ok, sessions);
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
        let mut lease = self.open_session(module, configuration, sessions).await?;
        let body_len = body.len();
        lease.ctx_mut().set_response_body(body, end_of_stream);

        // Call proxy_on_response_body
        // Signature: (context_id, body_size, end_of_stream) -> action
        let eos = i32::from(end_of_stream);
        let callback = Callback::ResponseBody(lease.context_id, body_len as i32, eos);
        let (lease, run) = lease.call(callback).await;
        let run = run.unwrap_or(Ok(0)); // Continue if not exported
        if let Some(consumed) = super::metering::fuel_consumed(lease.store(), &self.limits) {
            crate::metrics::observe_wasm_fuel_consumed(&module.name, "response_body", consumed);
        }

        // Check for local response / modifications（B-299: トラップの前のローカルレスポンスも返す）
        let (mut after, ok, settled) = settle!(self, module, "response_body", lease, run, sessions);
        let result = match settled {
            Settled::Local(r) => {
                hand_over_code_details(after.ctx(), sessions);
                Ok(BodyModuleResult::LocalResponse(r))
            }
            Settled::Failed(e) => Err(e),
            Settled::Pause { .. } => Ok(BodyModuleResult::Pause),
            Settled::Continue => {
                // F-61: 変更時は store からムーブで取り出す（clone による deep copy を排除）
                let ctx = after.ctx_mut();
                let modified_body = if ctx.response_body_modified {
                    Some(std::mem::take(&mut ctx.response_body).into_bytes())
                } else {
                    None
                };
                Ok(BodyModuleResult::Continue { modified_body })
            }
        };
        close_after!(self, module, after, ok, sessions);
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
    /// F-271: `instance_reuse` のモジュールは使い回すインスタンスで呼ぶ（要求ごとに `_start`・`on_configure` を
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
        let mut lease = match self
            .open_session_deferred(module, configuration, sessions)
            .await
        {
            Ok(lease) => lease,
            Err(e) => {
                return match failure_reason(&e) {
                    // F-425: インスタンスを失った要求の `on_log` は呼ばない（要求を見ていない context で記録しない）。
                    // まだ数えていなければ数える
                    INSTANCE_LOST => {
                        if !sessions.is_some_and(|r| r.lost_counted(module_key(module), None)) {
                            crate::metrics::inc_wasm_failure(
                                &module.name,
                                "log",
                                INSTANCE_LOST,
                                "continued",
                            );
                        }
                        Ok(())
                    }
                    // 応答は決まっているので、断らずに数えるだけ
                    QUEUE_WAIT => {
                        Self::count_without_policy(module, "log", &e);
                        Ok(())
                    }
                    // 落ちた要求の段の続きで、もう呼んである
                    CONTEXT_ENDED => Ok(()),
                    _ => Err(e),
                };
            }
        };
        if lease.slot().is_some() {
            self.log_pooled(module, lease, sessions, status, lent).await;
            return Ok(());
        }

        // Call proxy_on_log
        // Signature: (context_id) -> void
        // F-336: 呼ぶ間だけ応答のステータスとヘッダを貸す（トラップ・燃料切れ・締切でも戻す）
        lease.ctx_mut().enter_log_phase(status, lent);
        let context_id = lease.context_id;
        let (mut lease, called) = lease.call(Callback::Log(context_id)).await;
        lease.ctx_mut().leave_log_phase(lent);
        let mut ok = true;
        if let Some(r) = called {
            match r {
                Ok(_) => {
                    ftlog::debug!("[wasm:{}] proxy_on_log({}) OK", module.name, context_id)
                }
                Err(e) => {
                    ok = false;
                    Self::count_without_policy(module, "log", &e);
                }
            }
        }
        self.close_session(module, lease, ok, sessions, true).await;

        Ok(())
    }

    /// 使い回すインスタンスの `proxy_on_log`。（作っていなければ `proxy_on_context_create`、）`proxy_on_log`、
    /// `proxy_on_delete` を 1 回のファイバーの出入りで呼ぶ（F-319。以前は 2〜3 回）。どの段が失敗しても、数えて
    /// インスタンスを捨てる（F-425）
    async fn log_pooled(
        &self,
        module: &LoadedModule,
        mut lease: Lease,
        sessions: Option<&RequestSessions>,
        status: u16,
        lent: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) {
        let mut steps = [exports::Step::Log(lease.context_id); exports::MAX_STEPS];
        let mut n = 0;
        if let Some((context_id, parent)) = lease.create_pending.take() {
            steps[n] = exports::Step::ContextCreate(context_id, parent);
            n += 1;
        }
        let log_at = n;
        steps[n] = exports::Step::Log(lease.context_id);
        n += 1;
        steps[n] = exports::Step::Delete(lease.context_id);
        n += 1;
        // F-336: ログの段の間だけ応答を貸す（段が失敗しても返る）
        let log = exports::LogView {
            status,
            headers: std::mem::take(lent),
        };
        let (mut lease, r) = lease.call_chain(&steps[..n], &self.limits, None, log).await;
        let chain = lease.chain();
        *lent = std::mem::take(&mut chain.log.headers);
        let done = chain.done;
        match r.and_then(Result::err) {
            // 作る段のトラップも、ここではログの段の失敗として数える
            Some(e) => {
                let phase = if done <= log_at { "log" } else { "delete" };
                Self::count_without_policy(module, phase, &e);
                Self::release_session(module, lease, false, sessions, true);
            }
            None => {
                ftlog::debug!(
                    "[wasm:{}] proxy_on_log({}) OK",
                    module.name,
                    lease.context_id
                );
                Self::release_session(module, lease, true, sessions, true);
            }
        }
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
            match call_guest(&func, &mut store, http_context_id).await {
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
            match call_guest(&func, &mut store, root_context_id).await {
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
        let mut lease = self.open_session(module, configuration, sessions).await?;
        lease.ctx_mut().request_trailers = trailers.to_vec();

        // Call proxy_on_request_trailers
        // Signature: (context_id, num_trailers) -> action
        let callback = Callback::RequestTrailers(lease.context_id, trailers.len() as i32);
        let (lease, run) = lease.call(callback).await;
        let run = run.unwrap_or(Ok(0)); // Continue if not exported

        // B-299: トラップの前のローカルレスポンスも返す
        let (mut after, ok, settled) =
            settle!(self, module, "request_trailers", lease, run, sessions);
        let result = match settled {
            Settled::Local(r) => {
                hand_over_code_details(after.ctx(), sessions);
                Ok(ModuleResult::LocalResponse(r))
            }
            Settled::Failed(e) => Err(e),
            Settled::Pause { .. } => Ok(ModuleResult::Pause),
            Settled::Continue => {
                let ctx = after.ctx_mut();
                let modified_headers = if ctx.request_headers_modified {
                    Some(std::mem::take(&mut ctx.request_trailers))
                } else {
                    None
                };
                Ok(ModuleResult::Continue { modified_headers })
            }
        };
        close_after!(self, module, after, ok, sessions);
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
                    if let Some(resp) =
                        self.on_failure_of(module, "response_trailers", &e, sessions, None)
                    {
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
        let mut lease = self.open_session(module, configuration, sessions).await?;
        lease.ctx_mut().response_trailers = trailers.to_vec();

        // Call proxy_on_response_trailers
        // Signature: (context_id, num_trailers) -> action
        let callback = Callback::ResponseTrailers(lease.context_id, trailers.len() as i32);
        let (lease, run) = lease.call(callback).await;
        let run = run.unwrap_or(Ok(0)); // Continue if not exported

        // B-299: トラップの前のローカルレスポンスも返す
        let (mut after, ok, settled) =
            settle!(self, module, "response_trailers", lease, run, sessions);
        let result = match settled {
            Settled::Local(r) => Ok(ModuleResult::LocalResponse(r)),
            Settled::Failed(e) => Err(e),
            Settled::Pause { .. } => Ok(ModuleResult::Pause),
            Settled::Continue => {
                let ctx = after.ctx_mut();
                let modified_headers = if ctx.response_headers_modified {
                    Some(std::mem::take(&mut ctx.response_trailers))
                } else {
                    None
                };
                Ok(ModuleResult::Continue { modified_headers })
            }
        };
        close_after!(self, module, after, ok, sessions);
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
            match call_guest(&func, &mut store, (root_context_id, queue_id as i32)).await {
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
            match call_guest(
                &func,
                &mut store,
                (ROOT_CONTEXT_ID, call_id as i32, num_headers),
            )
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
            match call_guest(
                &func,
                &mut store,
                (ROOT_CONTEXT_ID, call_id as i32, message_size),
            )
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
            match call_guest(
                &func,
                &mut store,
                (ROOT_CONTEXT_ID, call_id as i32, num_trailers),
            )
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
            match call_guest(
                &func,
                &mut store,
                (ROOT_CONTEXT_ID, call_id as i32, status_code),
            )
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

        let (mut store, instance) = self
            .new_configured_instance(module, configuration, http_ctx)
            .await?;
        let stream_context_id = 2i32;
        let root_context_id = 1i32;
        // network filter (stream) context は root context の子として作る。
        if let Ok(func) =
            instance.get_typed_func::<(i32, i32), ()>(&mut store, "proxy_on_context_create")
        {
            let _ = call_guest(&func, &mut store, (stream_context_id, root_context_id)).await;
        }

        if let Ok(func) =
            instance.get_typed_func::<(i32,), i32>(&mut store, "proxy_on_new_connection")
        {
            let _ = call_guest(&func, &mut store, (stream_context_id,)).await?;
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

        let (mut store, instance) = self
            .new_configured_instance(module, configuration, http_ctx)
            .await?;
        let stream_context_id = 2i32;
        let root_context_id = 1i32;
        if let Ok(func) =
            instance.get_typed_func::<(i32, i32), ()>(&mut store, "proxy_on_context_create")
        {
            let _ = call_guest(&func, &mut store, (stream_context_id, root_context_id)).await;
        }

        let callback_name = direction.callback_name();
        let end_of_stream_i32 = if end_of_stream { 1 } else { 0 };
        let mut action = ACTION_CONTINUE;
        if let Ok(func) = instance.get_typed_func::<(i32, i32, i32), i32>(&mut store, callback_name)
        {
            action = call_guest(
                &func,
                &mut store,
                (stream_context_id, data_len, end_of_stream_i32),
            )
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

        let (mut store, instance) = self
            .new_configured_instance(module, configuration, http_ctx)
            .await?;
        let stream_context_id = 2i32;
        let root_context_id = 1i32;
        if let Ok(func) =
            instance.get_typed_func::<(i32, i32), ()>(&mut store, "proxy_on_context_create")
        {
            let _ = call_guest(&func, &mut store, (stream_context_id, root_context_id)).await;
        }

        // Signature: (context_id, close_type) -> void（close_type は未使用のため 0 固定）
        if let Ok(func) = instance.get_typed_func::<(i32, i32), ()>(&mut store, callback_name) {
            let _ = call_guest(&func, &mut store, (stream_context_id, 0)).await;
        }

        Ok(())
    }
}

/// インスタンスを作るのに要るもの（エンジンから借りる。使い回すインスタンスを作るフューチャは、自分の複製から借りる）
#[derive(Clone, Copy)]
struct Rig<'a> {
    engine: &'a wasmtime::Engine,
    limits: Limits,
    ticker: &'a Arc<super::metering::Ticker>,
}

impl Rig<'_> {
    fn new_store(&self, state: HostState) -> Store<HostState> {
        let mut store = Store::new(self.engine, state);
        super::metering::install(&mut store, &self.limits, self.ticker);
        store
    }

    /// [`FilterEngine::new_configured_instance`] の本体。`slots` は使い回さないインスタンスの枠: 数の上限（尽きていれば、プールの
    /// 枠が尽きたときと同じに、上限付きで待つ）と、待つ順番（B-1067）。`None` は使い回すインスタンス（足してある枠を使うので、
    /// 数えず、並ばない。上限はプールが守る）
    async fn configured_instance(
        self,
        mut store: Store<HostState>,
        instance_pre: &wasmtime::InstancePre<HostState>,
        configuration: &Arc<[u8]>,
        slots: Option<&EngineResidents>,
    ) -> anyhow::Result<(Store<HostState>, wasmtime::Instance)> {
        let mut wait = SlotWait {
            turns: slots.map(|s| &s.turns),
            turn_left: QueueWait::new(),
            backoff_ms: 1,
        };
        if let Some(turns) = wait.turns.filter(|t| t.must_wait()) {
            turns.wait(&mut wait.turn_left).await;
        }
        if let Some(quota) = slots.and_then(|s| s.quota.as_ref()) {
            let permit = loop {
                match quota.take() {
                    Some(permit) => break permit,
                    None if wait.again().await => {}
                    None => return Err(quota.exhausted().context(FailKind("instantiate"))),
                }
            };
            store.data_mut().permit = Some(permit);
        }
        let instance = loop {
            // やり直すたびに入れ直す: 枠を待った時間を、start 関数の実時間に数えない（枠が尽きた時は、まだ何も走っていない）
            super::metering::arm(&mut store, &self.limits, Window::Lifecycle)?;
            // start 関数の譲りも I/O を取り込む（B-1067）
            match drive_guest(instance_pre.instantiate_async(&mut store)).await {
                Ok(i) => break i,
                Err(e) => {
                    let exhausted = e
                        .downcast_ref::<wasmtime::PoolConcurrencyLimitError>()
                        .is_some();
                    if !(exhausted && wait.again().await) {
                        return Err(e.context(FailKind("instantiate")));
                    }
                }
            }
        };
        run_lifecycle(&mut store, instance, configuration)
            .await
            .map_err(|e| e.context(FailKind("lifecycle")))?;
        // 起動時のコールバックの燃料を要求のコールバックの予算に含めない（B-301）。実時間の締切も 1 回のコールバックの
        // ものに戻す（B-110）
        super::metering::arm(&mut store, &self.limits, Window::Callback)?;
        Ok((store, instance))
    }
}

/// 1 つのインスタンスを作る間の、枠の待ち
struct SlotWait<'a> {
    /// 順番（使い回すインスタンスは `None`）
    turns: Option<&'a SlotTurns>,
    /// 順番を待てる残りの時間
    turn_left: QueueWait,
    /// 次に眠る時間
    backoff_ms: u64,
}

impl SlotWait<'_> {
    /// 枠が尽きていた: 待って、もう 1 度取りに行くなら真。
    ///
    /// 譲ったゲストを取り分だけ抱えたワーカーでは、順番を待つ（眠る回数には数えない: 枠は、このワーカーがゲストを終わらせれば
    /// 空く）。そうでなければ、ほかのワーカーか、外の応答を待つインスタンスが枠を持っているので、上限付きで眠ってやり直す
    async fn again(&mut self) -> bool {
        if let Some(turns) = self.turns {
            turns.note_ran_out();
            if turns.must_wait() && !self.turn_left.0.is_zero() {
                turns.wait(&mut self.turn_left).await;
                return true;
            }
        }
        if self.backoff_ms > INSTANTIATE_RETRY_MAX_MS {
            return false;
        }
        crate::runtime::time::sleep(std::time::Duration::from_millis(self.backoff_ms)).await;
        self.backoff_ms *= 2;
        true
    }
}

/// Proxy-Wasm SDK のライフサイクル（_start/_initialize → root コンテキスト → vm_start → configure）。
/// トラップと、`on_vm_start`・`on_configure` が false（0）を返したことを失敗にする（B-301）。
async fn run_lifecycle(
    store: &mut Store<HostState>,
    instance: wasmtime::Instance,
    configuration: &Arc<[u8]>,
) -> anyhow::Result<()> {
    let root_context_id = ROOT_CONTEXT_ID;
    // 失敗には段の名前を付ける（起動の検査のログが示す）
    if let Ok(func) = instance.get_typed_func::<(), ()>(&mut *store, "_start") {
        call_guest(&func, &mut *store, ())
            .await
            .map_err(|e| e.context("_start failed"))?;
    } else if let Ok(func) = instance.get_typed_func::<(), ()>(&mut *store, "_initialize") {
        call_guest(&func, &mut *store, ())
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
    if let Ok(func) = instance.get_typed_func::<(i32, i32), i32>(&mut *store, "proxy_on_vm_start") {
        if call_guest(&func, &mut *store, (root_context_id, config_size))
            .await
            .map_err(|e| e.context(ConfigStage("proxy_on_vm_start failed")))?
            == 0
        {
            return Err(anyhow::Error::msg(ConfigStage(
                "proxy_on_vm_start returned false",
            )));
        }
    }
    if let Ok(func) = instance.get_typed_func::<(i32, i32), i32>(&mut *store, "proxy_on_configure")
    {
        if call_guest(&func, &mut *store, (root_context_id, config_size))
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

/// 要求の並び（[`RequestSessions`]）でモジュールを見分ける値（`LoadedModule` のアドレス）
fn module_key(module: &LoadedModule) -> usize {
    std::ptr::from_ref(module) as usize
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
        let mut store = engine
            .validation_store(&module, &module.configuration)
            .expect("store");
        for _ in 0..Window::Callback.fuel_ticks() * 2 {
            engine.registry.engine().increment_epoch();
        }
        let r = futures::executor::block_on(async {
            let instance = module.instance_pre.instantiate_async(&mut store).await?;
            run_lifecycle(&mut store, instance, &module.configuration).await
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
            Err(e) => panic!("creating an instance must not trap while yielding: {e:#}"),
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
        let mut lease =
            match futures::executor::block_on(engine.open_session(&module, &configuration, None)) {
                Ok(s) => s,
                Err(e) => panic!("open_session must not error: {e}"),
            };
        lease.ctx_mut().set_request(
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
        let (lease, r) =
            futures::executor::block_on(engine.run_headers_module(&module, lease, true, 3, true));
        assert!(
            r.is_ok(),
            "a callback must not trap because other requests ran WASM in between (B-173): {:?}",
            r.err()
        );

        // 締切は入っている: 窓の分だけ手でエポックを進めると、同じ store の次のコールバックはトラップする
        for _ in 0..Window::Callback.fuel_ticks() {
            engine.registry.engine().increment_epoch();
        }
        let (_, r) =
            futures::executor::block_on(engine.run_headers_module(&module, lease, true, 3, true));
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
        let mut lease =
            match futures::executor::block_on(engine.open_session(&module, &configuration, None)) {
                Ok(s) => s,
                Err(e) => panic!("open_session must not error: {e}"),
            };
        lease.ctx_mut().set_request(
            Arc::from("GET"),
            Arc::from("/"),
            headers,
            Arc::from("127.0.0.1"),
        );
        let (lease, action) = futures::executor::block_on(engine.run_headers_module(
            &module,
            lease,
            true,
            num_headers,
            true,
        ));
        let action = action.expect("run_headers_module must not error");

        assert_eq!(
            FilterAction::from(action),
            FilterAction::Pause,
            "module must dispatch_http_call and return Pause"
        );
        assert!(
            !lease.ctx().pending_http_calls.is_empty(),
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
        let (after, resumed) =
            futures::executor::block_on(engine.resolve_pending_http_calls_inline(&module, lease));

        match resumed {
            Ok(true) => {
                // モジュールは `on_http_call_response` でローカルレスポンスを返す。
                // fail-open していないこと（＝ローカルレスポンスが設定されていること）を確認する。
                assert!(
                    after.ctx().local_response.is_some(),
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
                    allow_shared_data: true,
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

    /// B-1153: 使い回すインスタンスを待たずに借りて、譲らないコールバックを呼んで返す道は、使い回さないインスタンスで呼ぶ
    /// （wasmtime の確保だけの）ときより多く確保しない
    #[cfg(feature = "alloc-stats")]
    #[test]
    fn b1153_a_resident_callback_that_does_not_wait_adds_no_allocation() {
        use crate::alloc_stats::allocs_here;

        /// 温まった後の、コールバック 1 つと、続けて呼ぶ段の確保の回数
        async fn callbacks(engine: &FilterEngine, mut lease: Lease) -> (Lease, [u64; 2]) {
            let id = lease.context_id;
            let mut counts = [0; 2];
            for _ in 0..3 {
                let start = allocs_here();
                let (l, r) = lease.call(Callback::ResponseHeaders(id, 2, 1)).await;
                counts[0] = allocs_here() - start;
                assert!(matches!(r, Some(Ok(0))), "{r:?}");
                let steps = [exports::Step::RequestHeaders(id, 2, 1)];
                let start = allocs_here();
                let (mut l, r) = l
                    .call_chain(&steps, &engine.limits, None, exports::LogView::default())
                    .await;
                counts[1] = allocs_here() - start;
                assert!(matches!(r, Some(Ok(_))), "{r:?}");
                assert_eq!(l.chain().values[0], Some(0));
                lease = l;
            }
            (lease, counts)
        }

        let counts = [false, true].map(|reuse| {
            let name = format!("b1153_allocs_{reuse}");
            let wat = r#"(module
              (memory (export "memory") 1)
              (func (export "proxy_on_request_headers") (param i32 i32 i32) (result i32) (i32.const 0))
              (func (export "proxy_on_response_headers") (param i32 i32 i32) (result i32) (i32.const 0)))"#;
            let engine = wat_engine(&name, "", reuse, wat.to_string());
            let module = engine.get_module(&name).unwrap();
            let configuration = module.configuration.clone();
            let sessions = RequestSessions::default();
            futures::executor::block_on(async {
                let lease = engine.open_session(&module, &configuration, Some(&sessions));
                let (lease, counts) = callbacks(&engine, lease.await.unwrap()).await;
                if reuse {
                    lease.release();
                    let start = allocs_here();
                    let lease = engine.open_session(&module, &configuration, Some(&sessions));
                    lease.await.unwrap().release();
                    assert_eq!(allocs_here() - start, 0, "borrowing and returning");
                    // 新しい context を作る借り方（要求の並びに載せて外す。並びの表は 1 度目で温める）
                    let other = RequestSessions::default();
                    for warm in [true, false] {
                        let start = allocs_here();
                        let lease =
                            engine.open_session_deferred(&module, &configuration, Some(&other));
                        let lease = lease.await.unwrap();
                        assert!(lease.create_pending.is_some(), "a new context");
                        other.remove(module_key(&module), lease.slot().unwrap());
                        lease.release();
                        if !warm {
                            assert_eq!(allocs_here() - start, 0, "a new context");
                        }
                    }
                }
                counts
            })
        });
        assert_eq!(counts[1], counts[0]);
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
            let lease =
                futures::executor::block_on(engine.open_session(&module, &configuration, None))
                    .unwrap_or_else(|e| panic!("open_session: {e:#}"));
            let (lease, action) = futures::executor::block_on(
                engine.run_headers_module(&module, lease, true, 0, true),
            );
            assert_eq!(action.unwrap(), 1);
            assert_eq!(lease.ctx().pending_http_calls.len(), 1);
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
            let lease =
                futures::executor::block_on(engine.open_session(&module, &configuration, None))
                    .unwrap_or_else(|e| panic!("open_session: {e:#}"));
            let (lease, action) = futures::executor::block_on(
                engine.run_headers_module(&module, lease, true, 0, true),
            );
            assert_eq!(action.unwrap(), 1);
            let mut resolving = Box::pin(engine.resolve_pending_http_calls_inline(&module, lease));
            assert!(
                (&mut resolving).now_or_never().is_none(),
                "the response callback must still run"
            );
            assert_eq!(global_pending_tokens(&name), Vec::<u32>::new());
            drop(resolving);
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

    /// B-966: 要求の段のインスタンスの起動の間の呼び出しは 1 回送る（待たない段なら tick のスレッド、Pause した段なら同じ
    /// インスタンスのままワーカー）。使い回すインスタンスの起動の間の呼び出しは root のもので、要求の段は待たない（自分の
    /// 呼び出しの無い Pause は失敗）。この試験にはワーカーのランタイムが無いので、tick のスレッドの登録へ入る
    #[test]
    fn b966_calls_from_on_configure_are_sent_once_for_a_request_instance() {
        use crate::wasm::persistent_context::global_pending_tokens;
        for (action, status, left) in [(0, None, 2), (1, Some(202), 0)] {
            for reuse in [false, true] {
                let waits = action == 1 && !reuse;
                let (status, left) = if waits || action == 0 {
                    (status, left)
                } else {
                    (Some(503), 2)
                };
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
            let store = engine
                .validation_store(&module, &module.configuration)
                .unwrap();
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

    /// 起動の間に root のコンテキストが周期・HTTP の呼び出し・キューを頼む、使い回さないモジュールに警告する（頼んだものだけを
    /// 1 つの文に）。使い回すモジュールには出さない
    #[test]
    fn f425_unreachable_root_callbacks_are_reported() {
        let calls = [
            (
                "proxy_on_tick",
                "(if (call $tick (i32.const 1000)) (then unreachable))",
            ),
            (
                "proxy_on_http_call_response",
                "(if (call $http_call (i32.const 32) (i32.const 1) (i32.const 0) (i32.const 0) \
                 (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 1000) \
                 (i32.const 128)) (then unreachable))",
            ),
            (
                "proxy_on_queue_ready",
                "(if (call $queue (i32.const 32) (i32.const 1) (i32.const 128)) (then unreachable))",
            ),
        ];
        for asked in 0..8usize {
            let wanted = |i: usize| asked & (1 << i) != 0;
            let body: String = (0..3).filter(|i| wanted(*i)).map(|i| calls[i].1).collect();
            for reuse in [false, true] {
                let wat = format!(
                    r#"(module
  (import "env" "proxy_set_tick_period_milliseconds" (func $tick (param i32) (result i32)))
  (import "env" "proxy_http_call"
    (func $http_call (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "proxy_register_shared_queue" (func $queue (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "u")
  (func (export "proxy_on_context_create") (param i32 i32))
  (func (export "proxy_on_configure") (param i32 i32) (result i32)
    {body}
    (i32.const 1)))"#
                );
                let engine = wat_engine("f425-root", "", reuse, wat);
                let module = engine.get_module("f425-root").unwrap();
                let (lifecycle, root) = engine
                    .check_startup(&module, &module.configuration)
                    .unwrap();
                lifecycle.unwrap();
                let warning = root.warning(&module, true);
                assert_eq!(warning.is_some(), asked != 0 && !reuse, "{asked} {reuse}");
                for (i, (callback, _)) in calls.iter().enumerate() {
                    let named = warning.as_ref().is_some_and(|w| w.contains(callback));
                    assert_eq!(named, wanted(i) && !reuse, "{asked} {reuse} {warning:?}");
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

    /// B-997: 互換のために残した `set_root_id` は、読み込み直後のモジュールの `root_id` を変え、ゲストに届く。
    /// 無いモジュールの名前は false
    #[cfg(feature = "mesh")]
    #[test]
    fn b997_set_root_id_changes_the_loaded_module() {
        let mut engine = root_id_engine(None, "named");
        assert!(!engine.set_root_id("missing", "named"));
        assert!(engine.set_root_id("m", "named"));
        assert_eq!(
            engine.get_module("m").unwrap().root_id.as_deref(),
            Some("named")
        );
        engine.validate().unwrap_or_else(|e| panic!("{e:#}"));
    }

    /// B-1067: start 関数で譲るモジュールのインスタンスを作る間（ワーカーで走る `instantiate_async`）にも、待つタスクが
    /// 進む。待つ側が「start 関数の何回目の譲りの後に進んだか」で縛る
    ///
    /// 上限の中で何回譲れるかは実時間に依る（B-1265）。上限で切れるまで走らせずに、上限を十分に長くして、
    /// `SEGMENTS` 回譲った所で試験がインスタンスの作成のフューチャを落とす
    #[test]
    fn b1067_timers_fire_while_a_start_function_yields() {
        use crate::wasm::types::Metering;
        use std::cell::Cell;
        use std::future::{poll_fn, Future};
        use std::rc::Rc;
        use std::task::Poll;
        use std::time::Duration;

        /// 終わらない start 関数を、試験が止めるまでの譲りの回数
        const SEGMENTS: u32 = 20;

        #[cfg(veil_rt_uring)]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!(
                "io_uring unavailable; skipping b1067_timers_fire_while_a_start_function_yields"
            );
            return;
        }
        for metering in [Metering::Clock, Metering::Fuel] {
            let config = WasmConfig {
                metering: Some(metering),
                defaults: WasmDefaults {
                    max_execution_time_ms: 10_000,
                    yield_interval_us: 1_000,
                    ..Default::default()
                },
                ..Default::default()
            };
            let engine = crate::wasm::registry::ModuleRegistry::test_engine(&config);
            // 終わらない start 関数。上限（起動の窓で CPU は 100 秒・実時間は 60 秒）には掛からない
            let module =
                wasmtime::Module::new(&engine, "(module (func $s (loop $l (br $l))) (start $s))")
                    .expect("module");
            let instance_pre = wasmtime::Linker::new(&engine)
                .instantiate_pre(&module)
                .expect("instance_pre");
            let limits = Limits::new(&config);
            let ticker = super::super::metering::spawn_ticker(&engine, &limits).expect("ticker");
            crate::runtime::block_on(async move {
                let rig = Rig {
                    engine: &engine,
                    limits,
                    ticker: &ticker,
                };
                let store = rig.new_store(HostState::new(HttpContext::new(
                    1,
                    ModuleCapabilities::default(),
                )));
                let yields = Rc::new(Cell::new(0u32));
                let ran_at = Rc::new(Cell::new(None));
                let (y, r) = (yields.clone(), ran_at.clone());
                crate::runtime::spawn(async move {
                    crate::runtime::sleep(Duration::from_millis(20)).await;
                    r.set(Some(y.get()));
                });
                // タイマーへ載せてから、期限を過ぎさせる
                crate::runtime::yield_now().await;
                assert!(ran_at.get().is_none());
                // 理由付き allow: 試験のスレッドを止めて期限を過ぎさせるだけ（データプレーン外）
                #[allow(clippy::disallowed_methods)]
                std::thread::sleep(Duration::from_millis(30));
                let configuration: Arc<[u8]> = Arc::from(&b""[..]);
                let mut create = std::pin::pin!(rig.configured_instance(
                    store,
                    &instance_pre,
                    &configuration,
                    None
                ));
                // `SEGMENTS` 回目の譲りの後（ほかのタスクが走った後）は、次の区間を始めない
                let created = poll_fn(|cx| {
                    if yields.get() >= SEGMENTS {
                        return Poll::Ready(None);
                    }
                    let r = create.as_mut().poll(cx);
                    if r.is_pending() {
                        yields.set(yields.get() + 1);
                    }
                    r.map(Some)
                })
                .await;
                assert!(
                    created.is_none(),
                    "{metering:?}: the start function ended after {} yields",
                    yields.get()
                );
                let (ran_at, yields) = (ran_at.get(), yields.get());
                assert!(yields > 2, "{metering:?}: only {yields} yields");
                assert!(
                    ran_at.is_some_and(|at| at <= 2),
                    "{metering:?}: the task waiting for a timer ran after yield {ran_at:?} of {yields}"
                );
            });
        }
    }

    /// 終わらない start 関数は、インスタンスの作成の道でも上限で切れる。譲りの回数は見ない（機械が止まって 1 回も
    /// 譲らずに切れても、実時間の上限で切れても通る）
    #[test]
    fn b1067_an_endless_start_function_is_cut() {
        use crate::wasm::types::Metering;

        #[cfg(veil_rt_uring)]
        if crate::runtime::ring::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping b1067_an_endless_start_function_is_cut");
            return;
        }
        for metering in [Metering::Clock, Metering::Fuel] {
            let config = WasmConfig {
                metering: Some(metering),
                defaults: WasmDefaults {
                    max_execution_time_ms: 10,
                    yield_interval_us: 1_000,
                    ..Default::default()
                },
                ..Default::default()
            };
            let engine = crate::wasm::registry::ModuleRegistry::test_engine(&config);
            // 起動時の CPU の上限 = 10 倍の 100 ms で切れる
            let module =
                wasmtime::Module::new(&engine, "(module (func $s (loop $l (br $l))) (start $s))")
                    .expect("module");
            let instance_pre = wasmtime::Linker::new(&engine)
                .instantiate_pre(&module)
                .expect("instance_pre");
            let limits = Limits::new(&config);
            let ticker = super::super::metering::spawn_ticker(&engine, &limits).expect("ticker");
            crate::runtime::block_on(async move {
                let rig = Rig {
                    engine: &engine,
                    limits,
                    ticker: &ticker,
                };
                let store = rig.new_store(HostState::new(HttpContext::new(
                    1,
                    ModuleCapabilities::default(),
                )));
                let configuration: Arc<[u8]> = Arc::from(&b""[..]);
                let e = rig
                    .configured_instance(store, &instance_pre, &configuration, None)
                    .await
                    .err()
                    .expect("an endless start function must be cut");
                assert!(
                    matches!(
                        e.downcast_ref::<wasmtime::Trap>(),
                        Some(wasmtime::Trap::OutOfFuel | wasmtime::Trap::Interrupt)
                    ),
                    "{metering:?}: {e:#}"
                );
            });
        }
    }
}

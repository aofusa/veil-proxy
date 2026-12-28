//! インスタンスのエクスポートの関数を引いたまま持つ（F-318）。
//!
//! wasmtime の `Instance::get_typed_func`・`Func::typed` は、呼ぶたびにエンジンの型レジストリのロック（読み取り）を
//! 取り、関数の型（`RegisteredType`。エンジン・型・再帰グループの `Arc` と登録数）を複製して捨てる。どれも全ワーカーが
//! 同じ行へ書く操作で、要求ごとに十数回呼ぶとコアが増えるほど 1 回が遅くなる。引いた `TypedFunc` はストアのデータ
//! （[`HostState`]）に置いてインスタンスの寿命の間使い回す。`TypedFunc` の複製も型の複製なので、呼ぶ間だけ取り出して
//! 移し、呼んだ後に戻す（取り出している間に同じ関数を呼ぶ入れ子の呼び出しは、引き直して呼ぶ）。
//!
//! ホスト関数がゲストのメモリを取る確保関数は、同期のホスト関数から今のファイバーの上で呼ぶ
//! （[`allocate_guest_memory`]）。続けて呼ぶコールバックも 1 回のファイバーの出入りで呼ぶ（[`run_set_chain`]）。

use wasmtime::{Caller, Func, Instance, Memory, Store, TypedFunc, ValRaw, WasmParams, WasmResults};

use super::context::HostState;
use super::metering::{call_guest, Limits, Window};
use super::types::LocalResponse;

/// 1 つのエクスポートの状態
#[derive(Default)]
pub(crate) enum Export<P, R> {
    /// まだ引いていない（呼んでいる間は取り出しているのでこの状態）
    #[default]
    Unknown,
    /// 無い・型が合わない（呼ばない。引き直さない）
    Absent,
    /// 引いた関数
    Present(TypedFunc<P, R>),
}

/// 要求ごとに呼ぶエクスポート
#[derive(Default)]
pub(crate) struct GuestExports {
    pub(crate) on_context_create: Export<(i32, i32), ()>,
    pub(crate) on_delete: Export<i32, ()>,
    pub(crate) on_request_headers: Export<(i32, i32, i32), i32>,
    pub(crate) on_response_headers: Export<(i32, i32, i32), i32>,
    pub(crate) on_request_body: Export<(i32, i32, i32), i32>,
    pub(crate) on_response_body: Export<(i32, i32, i32), i32>,
    pub(crate) on_request_trailers: Export<(i32, i32), i32>,
    pub(crate) on_response_trailers: Export<(i32, i32), i32>,
    pub(crate) on_log: Export<i32, ()>,
    pub(crate) on_http_call_response: Export<(i32, i32, i32, i32, i32), ()>,
    /// ゲストのメモリの確保（`proxy_on_memory_allocate`、無ければ `malloc`）
    memory_allocate: Export<i32, i32>,
    /// 確保関数を呼んでいる（確保の中からの再入は確保の失敗にする。[`allocate_guest_memory`]）
    allocating: bool,
    /// ゲストの線形メモリ（[`GuestMemory`]）
    memory: Option<Memory>,
    /// 段を続けて呼ぶホスト関数（ストアごとに 1 つ。初めて使うときに作る。[`run_set_chain`]）
    chain: Export<(), ()>,
    /// [`set_chain`]・[`run_set_chain`] とホスト関数が受け渡すもの
    pub(crate) chain_io: ChainIo,
}

/// 続けて呼ぶ段（[`set_chain`]）・入れ直す上限（`metering::arm`）・結果。
///
/// ストアの中に置いたまま、呼び出し元とホスト関数（[`run_chain`]）が直に読み書きする。段と結果は合わせて約 500 バイトあり、
/// フューチャの引数・戻り値で渡すと、フューチャの入れ子ごとに写す（B-1153）
#[derive(Default)]
pub(crate) struct ChainIo {
    steps: [Option<Step>; MAX_STEPS],
    arm: Option<(Limits, Window)>,
    /// 終わった（飛ばしたものを含む）段の数。`failed` なら、この番号の段（段に入る前の失敗も含む）で止まった。
    /// `failed` でなく段の数より小さければ、この番号の段（`RequestBody`・`LogLocal`）の条件を満たさずにそこで止めた
    /// （以後の段は呼んでいない）
    pub(crate) done: usize,
    /// 段の戻り値（`proxy_on_request_headers`・`proxy_on_request_body` の action。戻り値の無い段・エクスポートの無い段は `None`）
    pub(crate) values: [Option<i32>; MAX_STEPS],
    /// 段を終えた時点で、最後に上限を入れてから使った燃料（`fuel` のときだけ。段の燃料のメトリクス）
    pub(crate) fuel: [Option<u64>; MAX_STEPS],
    /// 条件を満たさずに飛ばした段（ビット `i` が段 `i`。`RequestBody` はローカル応答が決まっていれば飛ばして次の段へ進む）
    skipped: u8,
    /// エラーで止まった
    failed: bool,
    /// `RequestBody` の段で context に置く本文
    body: Option<bytes::Bytes>,
    /// `RequestBody` の段をエクスポートが無くて呼ばずに終えたときの、上流へ送る要求ヘッダ（ヘッダの段の後のもの）。
    /// 段を呼んだときは context にある（F-330。`HttpContext::take_upstream_request_headers`）
    pub(crate) upstream_headers: Option<Vec<(Vec<u8>, Vec<u8>)>>,
    /// `LogLocal` の段に入ったときの、決まっていたローカル応答（context から取り出したもの）
    pub(crate) local: Option<LocalResponse>,
    /// `Log` の段に見せる応答（F-336。ヘッダは段が失敗しても残っているので、呼び出し元が取り出す）
    pub(crate) log: LogView,
}

impl ChainIo {
    /// 段 `i` を呼んだ（終えたか、そこで失敗した）か
    pub(crate) fn entered(&self, i: usize) -> bool {
        (self.done > i || (self.done == i && self.failed)) && self.skipped & (1 << i) == 0
    }

    /// 段 `i` を呼んで終えたか
    pub(crate) fn completed(&self, i: usize) -> bool {
        self.done > i && self.skipped & (1 << i) == 0
    }

    /// 要求へ渡す物（本文・上流へ送るヘッダ・ローカル応答・ログ用のヘッダ）が残っているか。インスタンスを返す前には
    /// 取り出してある（`debug_assert!`。B-1153）
    pub(crate) fn holds_results(&self) -> bool {
        self.body.is_some()
            || self.upstream_headers.is_some()
            || self.local.is_some()
            || !self.log.headers.is_empty()
    }

    /// 終えた削除の段の context の ID
    pub(crate) fn deleted(&self) -> Option<i32> {
        self.steps.iter().enumerate().find_map(|(i, s)| match s {
            Some(Step::Delete(id)) if self.completed(i) => Some(*id),
            _ => None,
        })
    }
}

/// ログの段（[`Step::Log`]）に見せる応答（F-336。[`set_chain`]）
#[derive(Default)]
pub(crate) struct LogView {
    /// 応答のステータス（0 は無い）
    pub(crate) status: u16,
    /// 読み取り専用で貸す応答ヘッダ（ローカル応答のヘッダ。プロキシした応答は空）
    pub(crate) headers: Vec<(Vec<u8>, Vec<u8>)>,
}

/// 1 回のファイバーの出入りで続けて呼べる段の数（作成・ヘッダ・本文・ログ・削除）
pub(crate) const MAX_STEPS: usize = 5;

/// 1 回のファイバーの出入りで続けて呼ぶコールバック（[`run_set_chain`]）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// `proxy_on_context_create(context_id, parent_context_id)`
    ContextCreate(i32, i32),
    /// `proxy_on_request_headers(context_id, num_headers, end_of_stream)`
    RequestHeaders(i32, i32, i32),
    /// `proxy_on_request_body(context_id, body_size, 1)`（本文の全量。F-329）。要求がまだ続く（ローカル応答が決まって
    /// おらず、保留の外部呼び出しが無い）ときだけ呼ぶ。呼ぶ前に、燃料と締切を入れ直し、上流へ送る要求ヘッダを context に
    /// 置き（F-330: 写さない。本文の段のヘッダの書き換えは上流へ届かない。`HttpContext::enter_request_body`）、
    /// [`set_chain`] に預けた本文を置く（ヘッダの段からは本文が見えない）。別の呼び出しで呼んでいたときと同じ
    RequestBody(i32, i32),
    /// `proxy_on_log(context_id)`。呼ぶ間だけ [`LogView`] の応答を context に貸す（F-336）
    Log(i32),
    /// ローカル応答の要求の `proxy_on_log(context_id)`（F-329）。ローカル応答が決まっていて、保留の外部呼び出しが無い
    /// ときだけ呼ぶ。呼ぶ前に、燃料と締切を入れ直し、ローカル応答を [`ChainIo::local`] へ取り出し（ログの段で
    /// `proxy_send_local_response` を呼ばれても決まった応答は変わらない）、context を応答の後のログの段と同じ見え方に
    /// する（[`super::context::HttpContext::enter_log`]）
    LogLocal(i32),
    /// `proxy_on_delete(context_id)`。前に段があれば燃料と締切を入れ直してから呼ぶ（別に呼んでいたときと同じ）
    Delete(i32),
}

/// [`GuestExports`] のどのエクスポートか
pub(crate) type Pick<P, R> = for<'a> fn(&'a mut GuestExports) -> &'a mut Export<P, R>;

/// エクスポートを取り出す（無ければ `None`）。呼んだ後に [`put`] で戻す
pub(crate) fn take<P, R>(
    store: &mut Store<HostState>,
    instance: Instance,
    pick: Pick<P, R>,
    name: &str,
) -> Option<TypedFunc<P, R>>
where
    P: WasmParams,
    R: WasmResults,
{
    let slot = pick(&mut store.data_mut().exports);
    match std::mem::take(slot) {
        Export::Present(f) => Some(f),
        Export::Absent => {
            *slot = Export::Absent;
            None
        }
        Export::Unknown => match instance.get_typed_func::<P, R>(&mut *store, name) {
            Ok(f) => Some(f),
            Err(_) => {
                *pick(&mut store.data_mut().exports) = Export::Absent;
                None
            }
        },
    }
}

/// [`take`] で取り出した関数を戻す
pub(crate) fn put<P, R>(store: &mut Store<HostState>, pick: Pick<P, R>, func: TypedFunc<P, R>) {
    *pick(&mut store.data_mut().exports) = Export::Present(func);
}

/// エクスポート `name` を呼ぶ。無ければ（型が合わなければ）`None`
pub(crate) async fn call<P, R>(
    store: &mut Store<HostState>,
    instance: Instance,
    pick: Pick<P, R>,
    name: &str,
    params: P,
) -> Option<anyhow::Result<R>>
where
    P: WasmParams + Sync,
    R: WasmResults + Sync,
{
    let func = take(store, instance, pick, name)?;
    let r = call_guest(&func, &mut *store, params).await;
    put(store, pick, func);
    Some(r)
}

/// 1 つのエクスポートの呼び出し（[`call_one`]。引数は ABI の順）
#[derive(Clone, Copy, Debug)]
pub(crate) enum Callback {
    ContextCreate(i32, i32),
    RequestHeaders(i32, i32, i32),
    RequestBody(i32, i32, i32),
    RequestTrailers(i32, i32),
    ResponseHeaders(i32, i32, i32),
    ResponseBody(i32, i32, i32),
    ResponseTrailers(i32, i32),
    HttpCallResponse(i32, i32, i32, i32, i32),
    Log(i32),
    Delete(i32),
    Tick(i32),
}

/// `callback` のエクスポートを呼ぶ。無ければ `None`、戻り値の無いものは 0
pub(crate) async fn call_one(
    store: &mut Store<HostState>,
    instance: Instance,
    callback: Callback,
) -> Option<anyhow::Result<i32>> {
    match callback {
        Callback::ContextCreate(c, parent) => unit(
            call(
                store,
                instance,
                |e| &mut e.on_context_create,
                "proxy_on_context_create",
                (c, parent),
            )
            .await,
        ),
        Callback::RequestHeaders(c, n, eos) => {
            call(
                store,
                instance,
                |e| &mut e.on_request_headers,
                "proxy_on_request_headers",
                (c, n, eos),
            )
            .await
        }
        Callback::RequestBody(c, n, eos) => {
            call(
                store,
                instance,
                |e| &mut e.on_request_body,
                "proxy_on_request_body",
                (c, n, eos),
            )
            .await
        }
        Callback::RequestTrailers(c, n) => {
            call(
                store,
                instance,
                |e| &mut e.on_request_trailers,
                "proxy_on_request_trailers",
                (c, n),
            )
            .await
        }
        Callback::ResponseHeaders(c, n, eos) => {
            call(
                store,
                instance,
                |e| &mut e.on_response_headers,
                "proxy_on_response_headers",
                (c, n, eos),
            )
            .await
        }
        Callback::ResponseBody(c, n, eos) => {
            call(
                store,
                instance,
                |e| &mut e.on_response_body,
                "proxy_on_response_body",
                (c, n, eos),
            )
            .await
        }
        Callback::ResponseTrailers(c, n) => {
            call(
                store,
                instance,
                |e| &mut e.on_response_trailers,
                "proxy_on_response_trailers",
                (c, n),
            )
            .await
        }
        Callback::HttpCallResponse(root, token, headers, body, trailers) => unit(
            call(
                store,
                instance,
                |e| &mut e.on_http_call_response,
                "proxy_on_http_call_response",
                (root, token, headers, body, trailers),
            )
            .await,
        ),
        Callback::Log(c) => unit(call(store, instance, |e| &mut e.on_log, "proxy_on_log", c).await),
        Callback::Delete(c) => {
            unit(call(store, instance, |e| &mut e.on_delete, "proxy_on_delete", c).await)
        }
        // 周期に 1 回だけなので、覚えずに毎回引く（使わないモジュールのストアに場所を足さない）
        Callback::Tick(root) => {
            let tick = instance.get_typed_func::<i32, ()>(&mut *store, "proxy_on_tick");
            let tick = tick.ok()?;
            unit(Some(call_guest(&tick, &mut *store, root).await))
        }
    }
}

/// 戻り値の無いコールバックの結果を 0 にする
fn unit(r: Option<anyhow::Result<()>>) -> Option<anyhow::Result<i32>> {
    r.map(|r| r.map(|()| 0))
}

/// 同じエクスポートを続けて呼ぶ（`ids` の順に 1 回ずつ。最初のエラーで止める）。無ければ何もしない
pub(crate) async fn call_each<P>(
    store: &mut Store<HostState>,
    instance: Instance,
    pick: Pick<P, ()>,
    name: &str,
    ids: impl IntoIterator<Item = P>,
) -> anyhow::Result<()>
where
    P: WasmParams + Sync,
{
    let Some(func) = take(store, instance, pick, name) else {
        return Ok(());
    };
    let mut r = Ok(());
    for id in ids {
        r = call_guest(&func, &mut *store, id).await;
        if r.is_err() {
            break;
        }
    }
    put(store, pick, func);
    r
}

/// ゲストの線形メモリ（`memory` のエクスポート）を引いたまま持つ（F-319。ホスト関数は呼ばれるたびに名前の表を
/// 引いていた）。ストアにはゲストのインスタンスが 1 つだけなので、最初に引いたものがそのストアの間ずっと使える
pub(crate) trait GuestMemory {
    fn guest_memory(&mut self) -> Option<Memory>;
}

impl GuestMemory for Caller<'_, HostState> {
    fn guest_memory(&mut self) -> Option<Memory> {
        if let Some(m) = self.data().exports.memory {
            return Some(m);
        }
        let m = self.get_export("memory")?.into_memory()?;
        self.data_mut().exports.memory = Some(m);
        Some(m)
    }
}

/// まだ引いていなければ引いておく（無い・型が合わなければ `Absent`）
fn resolve<P, R>(store: &mut Store<HostState>, instance: Instance, pick: Pick<P, R>, name: &str)
where
    P: WasmParams,
    R: WasmResults,
{
    if matches!(pick(&mut store.data_mut().exports), Export::Unknown) {
        let found = match instance.get_typed_func::<P, R>(&mut *store, name) {
            Ok(f) => Export::Present(f),
            Err(_) => Export::Absent,
        };
        *pick(&mut store.data_mut().exports) = found;
    }
}

fn present<P, R>(e: &Export<P, R>) -> Option<Func>
where
    P: WasmParams,
    R: WasmResults,
{
    match e {
        Export::Present(f) => Some(*f.func()),
        _ => None,
    }
}

/// 続けて呼ぶ段を [`run_set_chain`] のために置く。
///
/// - `arm` は `RequestBody`・`LogLocal`・`Delete`（最初の段でなければ）の前に入れ直す燃料と締切（別に呼んでいたときと同じ上限）。
/// - `body` は `RequestBody` の段で context に置く本文。
/// - `Log`・`LogLocal` の段を呼ぶ間だけ、応答のステータスとヘッダを読み取り専用で context に貸す（F-336。`LogLocal` は
///   その要求のローカル応答、`Log` は `log`）。
pub(crate) fn set_chain(
    store: &mut Store<HostState>,
    steps: &[Step],
    arm: (Limits, Window),
    body: Option<bytes::Bytes>,
    log: LogView,
) {
    // B-1153: 前の段の物はストアに残るので、全部の欄を置き直す。全部の欄を分解する（欄を足して置き忘れたら
    // コンパイルで分かる。`..` を使わない）
    let ChainIo {
        steps: next_steps,
        arm: next_arm,
        done,
        values,
        fuel,
        skipped,
        failed,
        body: next_body,
        upstream_headers,
        local,
        log: next_log,
    } = &mut store.data_mut().exports.chain_io;
    *next_steps = [None; MAX_STEPS];
    for (slot, step) in next_steps.iter_mut().zip(steps) {
        *slot = Some(*step);
    }
    *next_arm = Some(arm);
    *done = 0;
    *values = [None; MAX_STEPS];
    *fuel = [None; MAX_STEPS];
    *skipped = 0;
    *failed = false;
    *next_body = body;
    *upstream_headers = None;
    *local = None;
    *next_log = log;
}

/// 続けて呼ぶ段の結果が持っているもの（本文・ヘッダ・ローカル応答）を捨てる（受け取る要求が落ちた）
pub(crate) fn clear_chain(store: &mut Store<HostState>) {
    store.data_mut().exports.chain_io = ChainIo::default();
}

/// [`set_chain`] で置いた段を順に、1 回のファイバーの出入りで続けて呼ぶ（F-319）。最初のエラーで止める。結果は
/// [`GuestExports::chain_io`] に残る。
///
/// wasmtime は `call_async` ごとにファイバーを作り、エンジンの `Arc`（全ワーカー共有）を複製して捨てる。要求ごとの
/// `proxy_on_context_create` → `proxy_on_request_headers`、`proxy_on_log` → `proxy_on_delete` を別々に呼ぶと、1 要求で
/// ファイバーの出入りが 4 回になる。ストアに置いた同期のホスト関数を 1 回 `call_async` し、その中から各コールバックを
/// 今のファイバーの上で呼ぶ（[`allocate_guest_memory`] と同じ）。
///
/// - fuel の区切りでは外側のファイバーごと止まって再開する。取り消されたら段はエラーで戻るので、そこで止めて返す
///   （続けて呼ぶと wasmtime の後始末の再開〈1 回で終わる前提〉の後にまた止まる）。
/// - 段と確保関数の入れ子は、最初にファイバーへ入ったときのスタックの上限をそのまま使う（wasmtime 36.0.25 から。
///   36.0.24 までは入るたびに測り直した。B-692）。ファイバーの大きさは `registry::ASYNC_STACK_SIZE`。
/// - `RequestBody`・`LogLocal` は条件つきの段（[`Step`]）。満たさなければそこで止める（エラーではない）。
pub(crate) async fn run_set_chain(
    store: &mut Store<HostState>,
    instance: Instance,
) -> anyhow::Result<()> {
    // ホスト関数の中では呼び出し元のインスタンスを引けないので、段のエクスポートを先に引いておく
    for i in 0..MAX_STEPS {
        let Some(step) = store.data().exports.chain_io.steps[i] else {
            break;
        };
        match step {
            Step::ContextCreate(..) => resolve(
                store,
                instance,
                |e| &mut e.on_context_create,
                "proxy_on_context_create",
            ),
            Step::RequestHeaders(..) => resolve(
                store,
                instance,
                |e| &mut e.on_request_headers,
                "proxy_on_request_headers",
            ),
            Step::RequestBody(..) => resolve(
                store,
                instance,
                |e| &mut e.on_request_body,
                "proxy_on_request_body",
            ),
            Step::Log(_) | Step::LogLocal(_) => {
                resolve(store, instance, |e| &mut e.on_log, "proxy_on_log")
            }
            Step::Delete(_) => resolve(store, instance, |e| &mut e.on_delete, "proxy_on_delete"),
        }
    }
    let chain = match std::mem::take(&mut store.data_mut().exports.chain) {
        Export::Present(f) => f,
        _ => match Func::wrap(&mut *store, run_chain).typed::<(), ()>(&*store) {
            Ok(f) => f,
            Err(e) => {
                store.data_mut().exports.chain_io.failed = true;
                return Err(e);
            }
        },
    };
    let r = call_guest(&chain, &mut *store, ()).await;
    let e = &mut store.data_mut().exports;
    e.chain = Export::Present(chain);
    e.chain_io.failed = r.is_err();
    // 本文の段まで進まなければ、置いた本文が残っている
    e.chain_io.body = None;
    r
}

/// [`run_set_chain`] のホスト関数（ファイバーの上で段を続けて呼ぶ）
fn run_chain(mut caller: Caller<'_, HostState>) -> anyhow::Result<()> {
    let steps = caller.data().exports.chain_io.steps;
    let arm = caller.data().exports.chain_io.arm;
    for (i, step) in steps.into_iter().enumerate() {
        let Some(step) = step else {
            break;
        };
        let rearm = match step {
            Step::RequestBody(..) | Step::LogLocal(_) => match enter_step(&mut caller, step) {
                Enter::Run => true,
                Enter::Pass => {
                    // 呼ばずに終えた（燃料のメトリクスは別に呼んでいたときと同じく 0）
                    let io = &mut caller.data_mut().exports.chain_io;
                    io.fuel[i] = arm.and_then(|(limits, _)| limits.uses_fuel().then_some(0));
                    io.done = i + 1;
                    continue;
                }
                Enter::Skip => {
                    let io = &mut caller.data_mut().exports.chain_io;
                    io.skipped |= 1 << i;
                    io.done = i + 1;
                    continue;
                }
                Enter::Stop => break,
            },
            // エクスポートが無ければ呼ばないので入れ直さない
            Step::Delete(_) => i > 0 && present(&caller.data().exports.on_delete).is_some(),
            _ => false,
        };
        if rearm {
            if let Some((limits, window)) = arm {
                super::metering::arm(&mut caller, &limits, window)?;
            }
        }
        // F-336: ログの段の間だけ応答のステータスとヘッダ（読み取り専用）を context に貸す。トラップ・燃料切れ・締切でも
        // `r?` の前に戻す（戻し忘れると空のヘッダの応答を送る）
        let log = matches!(step, Step::Log(_) | Step::LogLocal(_));
        if log {
            lend_log(caller.data_mut(), step, true);
        }
        let r = run_step(&mut caller, step);
        if log {
            lend_log(caller.data_mut(), step, false);
        }
        // 段が失敗しても燃料は記録する（本文の段を別に呼んでいたときはトラップでも記録した）
        let fuel = arm.and_then(|(limits, _)| super::metering::fuel_consumed(&caller, &limits));
        let io = &mut caller.data_mut().exports.chain_io;
        io.fuel[i] = fuel;
        io.values[i] = r?;
        io.done = i + 1;
    }
    Ok(())
}

/// ログの段の前後（[`run_chain`]）に応答のヘッダを context と貸し借りする（F-336。`enter` で貸し、`!enter` で戻す）。
/// `LogLocal` はその要求のローカル応答、`Log` は呼び出し元が渡した [`LogView`] を見せる
fn lend_log(state: &mut HostState, step: Step, enter: bool) {
    let io = &mut state.exports.chain_io;
    // B-564: 応答の出どころ（`response.code_details`）は context のまま（ローカル応答はそれを決めたフィルタが
    // `proxy_send_local_response` で置いた値、プロキシした応答は段の前に要求の並びから写した値）
    let (status, headers) = match (step, io.local.as_mut()) {
        (Step::LogLocal(_), Some(local)) => (local.status_code, &mut local.headers),
        (Step::LogLocal(_), None) => return,
        _ => (io.log.status, &mut io.log.headers),
    };
    if enter {
        state.http_ctx.enter_log_phase(status, headers);
    } else {
        state.http_ctx.leave_log_phase(headers);
    }
}

/// 条件つきの段をどうするか（[`enter_step`]）
enum Enter {
    /// 呼ぶ（context は段の前の状態にした）
    Run,
    /// 段を終えたことにして次の段へ進む（エクスポートが無い。別に呼んでいたときも何もせずに続けた）
    Pass,
    /// 呼ばずに次の段へ進む（段を終えたことにはしない）
    Skip,
    /// ここで止める（以後の段も呼ばない）
    Stop,
}

/// 条件つきの段（[`Step::RequestBody`]・[`Step::LogLocal`]）の条件を見て、呼ぶなら context を段の前の状態にする
/// （止める・飛ばすなら何も変えない）。
///
/// - 保留の外部呼び出しがあれば止める（呼び出し元が今の経路で解決して続ける）。ゲストが要求のパス・メソッドを書き換えて
///   いても止める（別に呼んでいたときは段ごとに元の値へ戻っていた。今の経路で続けて同じ見え方にする）。
/// - 本文の段は、ローカル応答が決まっていれば飛ばす（続くログの段がその応答を記録する）。
/// - エクスポートの無い段は、context を作り直さず（ヘッダを写さず）に終えたことにする。
fn enter_step(caller: &mut Caller<'_, HostState>, step: Step) -> Enter {
    let state = caller.data_mut();
    let ctx = &mut state.http_ctx;
    if ctx.has_pending_calls() || ctx.request_line_overridden {
        return Enter::Stop;
    }
    let exports = &mut state.exports;
    match step {
        Step::RequestBody(..) => {
            if ctx.local_response.is_some() {
                return Enter::Skip;
            }
            if exports.chain_io.body.is_none() {
                return Enter::Stop;
            }
            // 上流へ送るのはヘッダの段の後のヘッダ（B-746: 枠付け・接続の行はフィルタが触れる前のものに戻す）
            let headers = ctx.take_request_headers();
            if present(&exports.on_request_body).is_none() {
                // ヘッダの段で本文のバッファに書いていても、本文は変えていない
                ctx.request_body_modified = false;
                exports.chain_io.body = None;
                exports.chain_io.upstream_headers = Some(headers);
                return Enter::Pass;
            }
            let body = exports.chain_io.body.take().unwrap_or_default();
            // 本文の段の見え方は別に呼んでいたときの写し（`to_vec()`）と同じ（本文の段でのヘッダの書き換えは上流へ届かない）。
            // F-330: 写さずに置き、ゲストが書き換えるときだけ前の表を取っておく。上流へ送る表は呼び出し元が段の後で
            // context から取り出す（`HttpContext::take_upstream_request_headers`）
            ctx.enter_request_body(headers, body);
            Enter::Run
        }
        Step::LogLocal(_) => {
            // 決まった応答は取り出しておく（ログの段の `proxy_send_local_response` は応答を変えない。別に呼んでいたときも
            // 応答を書いた後で、捨てられていた）
            let Some(local) = ctx.local_response.take() else {
                return Enter::Stop;
            };
            exports.chain_io.local = Some(local);
            // B-563: ログの段の大きさは本文の全体（要求の並びも呼び出し元が同じにする）
            ctx.finish_request_sizes();
            if present(&exports.on_log).is_none() {
                // 続く削除の段にもログの段と同じ見え方を渡す（別に呼んでいたときは応答の後の 1 回の呼び出しで、
                // ログ・削除とも要求の属性だけが見えた）。どちらも無ければ context を作り直さない
                if present(&exports.on_delete).is_some() {
                    ctx.enter_log();
                }
                return Enter::Pass;
            }
            // 応答のステータスとヘッダは段を呼ぶ間だけ貸す（F-336。`lend_log`）
            ctx.enter_log();
            Enter::Run
        }
        _ => Enter::Run,
    }
}

/// 1 つの段を今のファイバーの上で呼ぶ（エクスポートが無ければ呼ばずに `None`）
fn run_step(caller: &mut Caller<'_, HostState>, step: Step) -> anyhow::Result<Option<i32>> {
    let e = &caller.data().exports;
    let (func, args, params, result) = match step {
        Step::ContextCreate(c, p) => (present(&e.on_context_create), [c, p, 0], 2, false),
        Step::RequestHeaders(c, n, eos) => (present(&e.on_request_headers), [c, n, eos], 3, true),
        Step::RequestBody(c, n) => (present(&e.on_request_body), [c, n, 1], 3, true),
        Step::Log(c) | Step::LogLocal(c) => (present(&e.on_log), [c, 0, 0], 1, false),
        Step::Delete(c) => (present(&e.on_delete), [c, 0, 0], 1, false),
    };
    let Some(func) = func else {
        return Ok(None);
    };
    let mut vals = args.map(ValRaw::i32);
    let vals: &mut [ValRaw] = &mut vals[..params];
    // SAFETY: `func` はこのストアのインスタンスのエクスポートで、段の型（`ContextCreate` は `(i32, i32) -> ()`、
    // `RequestHeaders`・`RequestBody` は `(i32, i32, i32) -> i32`、`Log`・`LogLocal`・`Delete` は `(i32) -> ()`）であることを
    // `typed` で確かめてある
    // （`resolve`。型が合わなければ `Absent` で呼ばない）。`vals` の長さは引数の数で、戻り値（0〜1 個）より短くない。
    unsafe { func.call_unchecked(&mut *caller, vals) }?;
    Ok(result.then(|| vals[0].get_i32()))
}

/// ゲストのメモリを `size` バイト確保する（ホスト関数がゲストへ値を返すとき）。`Ok(None)` は確保できなかった
/// （ゲストのアロケータが 0 を返した〈B-320。以前は有効な場所として先頭からクライアントのバイトを書き込んでいた。F49〉・
/// アロケータが無い・確保の中からの再入）。`Err` は確保の呼び出しがトラップした・取り消された（ホスト関数はそのまま
/// トラップとして返す）。
///
/// F-318: 同期のホスト関数から、今のファイバーの上で呼ぶ（`Func::call_unchecked`）。以前は非同期のホスト関数から
/// `call_async` で呼んでいた（B-20）。wasmtime は `call_async` ごとに新しいファイバーを作り、ストアが持ち越すスタックは
/// 1 本だけなので、入れ子の呼び出しのスタックは毎回プーリングアロケータ（全ワーカーで共有する Mutex と添字の表）から
/// 取って返していた（コアが増えるほど競合する）。
///
/// - 同期のホスト関数の中では、wasmtime がファイバーを止めて再開するための文脈はストアに残っている（非同期のホスト関数の
///   中では取り出されている）。確保の途中で fuel の区切りに当たれば、外側の呼び出しのファイバーごと止まって再開する。
///   取り消されたら確保はエラーで戻るので、ホスト関数はトラップとして返す（外側のゲストを走らせ続けると、wasmtime の
///   後始末の再開〈1 回で終わる前提〉の後にまた止まる）。
/// - 入れ子は 1 段だけにする（`allocating`）。wasmtime 36.0.25 からは、入れ子の確保関数は外側の呼び出しのスタックの
///   上限をそのまま使う（外側と同じ `max_wasm_stack` 分を分け合う。外側が上限の近くで確保を呼べば、確保関数は
///   スタックあふれのトラップになり、ホスト関数はそれをトラップとして返す。B-692）。36.0.24 までは入るたびに今の
///   スタックポインタから測り直したので、ファイバーのスタックを外側と入れ子の 2 回分より大きくしてある
///   （`registry::ASYNC_STACK_SIZE`。そのまま残す）。
///
/// B-1014: `size` が 0（空の値）なら、確保関数を呼ばずに番地 0 を返す（呼ぶ側は番地 0・長さ 0 を書いて OK。
/// proxy-wasm-cpp-host の `copyToPointerSize` と同じ）。大きさ 0 の確保はゲストにとって失敗し得る（Go の SDK の確保関数は
/// panic するので、空の値のヘッダを送るだけでフィルタを失敗させられた）。
pub(crate) fn allocate_guest_memory(
    caller: &mut Caller<'_, HostState>,
    size: usize,
) -> anyhow::Result<Option<i32>> {
    if size == 0 {
        return Ok(Some(0));
    }
    let Ok(size) = i32::try_from(size) else {
        return Ok(None);
    };
    if caller.data().exports.allocating {
        return Ok(None);
    }
    let func = match &caller.data().exports.memory_allocate {
        Export::Present(f) => *f.func(),
        Export::Absent => return Ok(None),
        Export::Unknown => {
            // `proxy_on_memory_allocate` があれば型が合わなくても `malloc` へは移らない（以前と同じ）
            let found = caller
                .get_export("proxy_on_memory_allocate")
                .or_else(|| caller.get_export("malloc"))
                .and_then(|e| e.into_func())
                .and_then(|f| f.typed::<i32, i32>(&*caller).ok());
            let Some(f) = found else {
                caller.data_mut().exports.memory_allocate = Export::Absent;
                return Ok(None);
            };
            let func = *f.func();
            caller.data_mut().exports.memory_allocate = Export::Present(f);
            func
        }
    };
    let mut vals = [ValRaw::i32(size)];
    caller.data_mut().exports.allocating = true;
    // SAFETY: `func` はこのストアのインスタンスのエクスポートで、型が `(i32) -> i32` であることを `typed` で確かめてある。
    // 引数と戻り値は 1 つずつで、`vals` はどちらにも足りる（引数を入れて渡し、戻り値で上書きされる）。
    let r = unsafe { func.call_unchecked(&mut *caller, &mut vals) };
    caller.data_mut().exports.allocating = false;
    r?;
    let p = vals[0].get_i32();
    Ok((p != 0).then_some(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm::capabilities::ModuleCapabilities;
    use crate::wasm::context::HttpContext;

    /// [`call_chain`] の結果
    struct Chain {
        io: ChainIo,
        error: Option<anyhow::Error>,
    }

    impl std::ops::Deref for Chain {
        type Target = ChainIo;

        fn deref(&self) -> &ChainIo {
            &self.io
        }
    }

    /// 段を置いて呼び、結果を取り出す
    async fn call_chain(
        store: &mut Store<HostState>,
        instance: Instance,
        steps: &[Step],
        arm: (Limits, Window),
        body: Option<bytes::Bytes>,
    ) -> Chain {
        set_chain(store, steps, arm, body, LogView::default());
        let error = run_set_chain(store, instance).await.err();
        Chain {
            io: std::mem::take(&mut store.data_mut().exports.chain_io),
            error,
        }
    }

    const WAT: &str = r#"(module
      (global $n (mut i32) (i32.const 0))
      (func (export "proxy_on_log") (param i32)
        (global.set $n (i32.add (global.get $n) (local.get 0))))
      (func (export "proxy_on_delete") (param i32)
        (global.set $n (i32.add (global.get $n) (local.get 0))))
      ;; 型が合わない（本当は (i32 i32 i32) -> i32）
      (func (export "proxy_on_request_body") (param i32 i32) (result i32) (i32.const 0))
      (func (export "count") (result i32) (global.get $n)))"#;

    /// 製品と同じ設定のエンジン（`registry::ModuleRegistry::test_engine`）で、計り方を `metering` にしたもの（B-634）
    fn engine(metering: crate::wasm::Metering) -> wasmtime::Engine {
        crate::wasm::registry::ModuleRegistry::test_engine(&crate::wasm::WasmConfig {
            metering: Some(metering),
            ..Default::default()
        })
    }

    /// `engine` のストア。エポックはどこも進めないので、締切は 1 で足りる（入れないと最初の検査でトラップする）
    fn store(engine: &wasmtime::Engine) -> Store<HostState> {
        let mut store = Store::new(
            engine,
            HostState::new(HttpContext::new(1, ModuleCapabilities::default())),
        );
        store.set_epoch_deadline(1);
        store
    }

    fn instance() -> (Store<HostState>, Instance) {
        // fuel を入れない（`clock` のエンジンは fuel を数えない）
        let engine = engine(crate::wasm::Metering::Clock);
        let module = wasmtime::Module::new(&engine, WAT).unwrap();
        let mut store = store(&engine);
        let instance =
            futures::executor::block_on(Instance::new_async(&mut store, &module, &[])).unwrap();
        (store, instance)
    }

    fn count(store: &mut Store<HostState>, instance: Instance) -> i32 {
        let f = instance
            .get_typed_func::<(), i32>(&mut *store, "count")
            .unwrap();
        futures::executor::block_on(f.call_async(&mut *store, ())).unwrap()
    }

    /// B-1153: ストアに残った前の段の物は、次の段を置くと全部の欄で置き直される（取り出さずに残したままでも）。欄を
    /// 足したら、ここの組み立てと分解がコンパイルの誤りになる
    #[test]
    fn b1153_set_chain_leaves_nothing_of_the_previous_chain() {
        let engine = engine(crate::wasm::Metering::Clock);
        let mut store = store(&engine);
        let limits = Limits::new(&crate::wasm::WasmConfig::default());
        let headers = |name: &str| vec![(name.as_bytes().to_vec(), b"1".to_vec())];
        store.data_mut().exports.chain_io = ChainIo {
            steps: [Some(Step::Delete(9)); MAX_STEPS],
            arm: Some((limits, Window::Lifecycle)),
            done: MAX_STEPS,
            values: [Some(9); MAX_STEPS],
            fuel: [Some(9); MAX_STEPS],
            skipped: u8::MAX,
            failed: true,
            body: Some(bytes::Bytes::from_static(b"old")),
            upstream_headers: Some(headers("x-old-upstream")),
            local: Some(LocalResponse {
                status_code: 599,
                headers: headers("x-old-local"),
                body: b"old".to_vec(),
                close: true,
            }),
            log: LogView {
                status: 599,
                headers: headers("x-old-log"),
            },
        };
        let next = LogView {
            status: 200,
            headers: headers("x-new-log"),
        };
        set_chain(
            &mut store,
            &[Step::Log(3)],
            (limits, Window::Callback),
            Some(bytes::Bytes::from_static(b"new")),
            next,
        );
        let ChainIo {
            steps,
            arm,
            done,
            values,
            fuel,
            skipped,
            failed,
            body,
            upstream_headers,
            local,
            log,
        } = std::mem::take(&mut store.data_mut().exports.chain_io);
        assert_eq!(steps[0], Some(Step::Log(3)));
        assert_eq!(steps[1..], [None; MAX_STEPS - 1]);
        assert_eq!(arm.map(|(_, window)| window), Some(Window::Callback));
        assert_eq!(done, 0);
        assert_eq!(values, [None; MAX_STEPS]);
        assert_eq!(fuel, [None; MAX_STEPS]);
        assert_eq!(skipped, 0);
        assert!(!failed);
        assert_eq!(body.as_deref(), Some(&b"new"[..]));
        assert_eq!(upstream_headers, None);
        assert!(local.is_none(), "{local:?}");
        assert_eq!(log.status, 200);
        assert_eq!(log.headers, headers("x-new-log"));
    }

    // F-318: 一度引いたエクスポートはストアに残り、次の呼び出しで引き直さない
    #[test]
    fn present_export_is_kept_after_the_call() {
        let (mut store, instance) = instance();
        assert!(matches!(store.data().exports.on_log, Export::Unknown));
        for _ in 0..2 {
            let r = futures::executor::block_on(call(
                &mut store,
                instance,
                |e| &mut e.on_log,
                "proxy_on_log",
                5,
            ));
            assert!(matches!(r, Some(Ok(()))));
            assert!(matches!(store.data().exports.on_log, Export::Present(_)));
        }
        assert_eq!(count(&mut store, instance), 10);
    }

    // 無いエクスポート・型の合わないエクスポートは呼ばず、引き直さない
    #[test]
    fn missing_or_mistyped_export_is_remembered_as_absent() {
        let (mut store, instance) = instance();
        for _ in 0..2 {
            let r = futures::executor::block_on(call(
                &mut store,
                instance,
                |e| &mut e.on_request_trailers,
                "proxy_on_request_trailers",
                (2, 0),
            ));
            assert!(r.is_none());
            assert!(matches!(
                store.data().exports.on_request_trailers,
                Export::Absent
            ));
            let r = futures::executor::block_on(call(
                &mut store,
                instance,
                |e| &mut e.on_request_body,
                "proxy_on_request_body",
                (2, 0, 1),
            ));
            assert!(r.is_none());
            assert!(matches!(
                store.data().exports.on_request_body,
                Export::Absent
            ));
        }
    }

    // 取り出している間は空き（入れ子の呼び出しは引き直す）。戻すと次から使い回す。続けて呼ぶ形も同じ関数を使う
    #[test]
    fn take_put_and_call_each_reuse_one_function() {
        let (mut store, instance) = instance();
        let f = take(
            &mut store,
            instance,
            |e| &mut e.on_delete,
            "proxy_on_delete",
        )
        .unwrap();
        assert!(matches!(store.data().exports.on_delete, Export::Unknown));
        futures::executor::block_on(f.call_async(&mut store, 1)).unwrap();
        put(&mut store, |e| &mut e.on_delete, f);
        assert!(matches!(store.data().exports.on_delete, Export::Present(_)));

        futures::executor::block_on(call_each(
            &mut store,
            instance,
            |e| &mut e.on_delete,
            "proxy_on_delete",
            [2, 3, 4],
        ))
        .unwrap();
        assert!(matches!(store.data().exports.on_delete, Export::Present(_)));
        assert_eq!(count(&mut store, instance), 10);

        // 無ければ何もしない
        futures::executor::block_on(call_each(
            &mut store,
            instance,
            |e| &mut e.on_context_create,
            "proxy_on_context_create",
            [(2, 1)],
        ))
        .unwrap();
        assert!(matches!(
            store.data().exports.on_context_create,
            Export::Absent
        ));
    }

    /// `env.alloc` から確保関数を呼ぶモジュール（`run(n)` が `env.alloc(n)` の戻り値を返す）
    fn alloc_instance(wat: &str, yield_interval: u64) -> (Store<HostState>, Instance) {
        let engine = engine(crate::wasm::Metering::Fuel);
        let module = wasmtime::Module::new(&engine, wat).unwrap();
        let mut linker = wasmtime::Linker::<HostState>::new(&engine);
        linker
            .func_wrap(
                "env",
                "alloc",
                |mut caller: Caller<'_, HostState>, n: i32| -> anyhow::Result<i32> {
                    Ok(allocate_guest_memory(&mut caller, n as usize)?.unwrap_or(0))
                },
            )
            .unwrap();
        let mut store = store(&engine);
        store.set_fuel(1_000_000_000).unwrap();
        store
            .fuel_async_yield_interval(Some(yield_interval))
            .unwrap();
        let instance =
            futures::executor::block_on(linker.instantiate_async(&mut store, &module)).unwrap();
        (store, instance)
    }

    /// 終わるまで poll し、`Pending` の回数も返す
    fn poll_to_end<F: std::future::Future>(f: F) -> (F::Output, usize) {
        let mut f = std::pin::pin!(f);
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        let mut pending = 0;
        loop {
            match f.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(v) => return (v, pending),
                std::task::Poll::Pending => pending += 1,
            }
        }
    }

    fn run_func(store: &mut Store<HostState>, instance: Instance) -> TypedFunc<i32, i32> {
        instance
            .get_typed_func::<i32, i32>(&mut *store, "run")
            .unwrap()
    }

    /// fuel を使う確保関数（呼ぶたびに `n` バイト進めた番地を返す）
    const BUSY_ALLOCATOR: &str = r#"(module
      (import "env" "alloc" (func $alloc (param i32) (result i32)))
      (memory (export "memory") 1)
      (global $next (mut i32) (i32.const 1024))
      (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
        (local $i i32)
        (block $done
          (loop $l
            (br_if $done (i32.ge_u (local.get $i) (i32.const 2000)))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br $l)))
        (global.get $next)
        (global.set $next (i32.add (global.get $next) (local.get $n))))
      (func (export "run") (param $n i32) (result i32)
        (call $alloc (local.get $n))))"#;

    // F-318: 確保関数は同じファイバーの上で同期に呼ぶ。途中で fuel の区切りに当たれば外側の呼び出しごと止まり、
    // 再開して続きを走る（番地は正しく返る）
    #[test]
    fn nested_allocation_yields_and_resumes_on_the_same_fiber() {
        let (mut store, instance) = alloc_instance(BUSY_ALLOCATOR, 100);
        let run = run_func(&mut store, instance);
        let (r, pending) = poll_to_end(run.call_async(&mut store, 8));
        assert_eq!(r.unwrap(), 1024);
        assert!(pending > 0, "the nested allocation must yield");
        let (r, _) = poll_to_end(run.call_async(&mut store, 8));
        assert_eq!(r.unwrap(), 1032);
        assert!(!store.data().exports.allocating);
    }

    // 確保関数の中からの再入は確保の失敗（入れ子を 1 段に保つ。再帰でファイバーのスタックを使い切らない）
    #[test]
    fn reentrant_allocation_fails_instead_of_recursing() {
        let wat = r#"(module
          (import "env" "alloc" (func $alloc (param i32) (result i32)))
          (memory (export "memory") 1)
          (func (export "proxy_on_memory_allocate") (param $n i32) (result i32)
            (call $alloc (local.get $n)))
          (func (export "run") (param $n i32) (result i32)
            (call $alloc (local.get $n))))"#;
        let (mut store, instance) = alloc_instance(wat, 1_000_000);
        let run = run_func(&mut store, instance);
        let (r, _) = poll_to_end(run.call_async(&mut store, 8));
        assert_eq!(r.unwrap(), 0);
        assert!(!store.data().exports.allocating);
    }

    // 確保関数の無限再帰はスタック溢れのトラップになり、ホスト関数がそのまま外側へ返す（プロセスは落ちない。
    // ファイバーのスタックは外側と入れ子の 2 回分の上限より大きい）
    #[test]
    fn allocator_stack_overflow_traps_the_callback() {
        let wat = r#"(module
          (import "env" "alloc" (func $alloc (param i32) (result i32)))
          (memory (export "memory") 1)
          (func $rec (export "proxy_on_memory_allocate") (param $n i32) (result i32)
            (call $rec (i32.add (local.get $n) (i32.const 1))))
          (func (export "run") (param $n i32) (result i32)
            (call $alloc (local.get $n))))"#;
        let (mut store, instance) = alloc_instance(wat, 1_000_000);
        let run = run_func(&mut store, instance);
        let (r, _) = poll_to_end(run.call_async(&mut store, 8));
        let e = r.unwrap_err();
        assert!(
            matches!(
                e.downcast_ref::<wasmtime::Trap>(),
                Some(wasmtime::Trap::StackOverflow)
            ),
            "{e:?}"
        );
        assert!(!store.data().exports.allocating);
    }

    /// 呼ばれた順を `trace` に 10 進で積むモジュール（context_create=1・request_headers=2・log=3・delete=4・request_body=5）。
    /// `proxy_on_request_headers` は context の ID を、`proxy_on_request_body` は `本文の長さ * 10 + end_of_stream` を action
    /// として返し、`proxy_on_log` は context 9 でトラップする。
    /// `$spin` は fuel を使う（fuel の区切りを試す）
    const CHAIN_MODULE: &str = r#"(module
      (memory (export "memory") 1)
      (global $trace (mut i32) (i32.const 0))
      (func $push (param $v i32)
        (global.set $trace (i32.add (i32.mul (global.get $trace) (i32.const 10)) (local.get $v))))
      (func $spin
        (local $i i32)
        (block $done
          (loop $l
            (br_if $done (i32.ge_u (local.get $i) (i32.const 2000)))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br $l))))
      (func (export "proxy_on_context_create") (param i32 i32)
        (call $spin) (call $push (i32.const 1)))
      (func (export "proxy_on_request_headers") (param $c i32) (param i32 i32) (result i32)
        (call $spin) (call $push (i32.const 2)) (local.get $c))
      (func (export "proxy_on_request_body") (param $c i32) (param $n i32) (param $eos i32) (result i32)
        (call $spin) (call $push (i32.const 5))
        (i32.add (i32.mul (local.get $n) (i32.const 10)) (local.get $eos)))
      (func (export "proxy_on_log") (param $c i32)
        (if (i32.eq (local.get $c) (i32.const 9)) (then unreachable))
        (call $spin) (call $push (i32.const 3)))
      (func (export "proxy_on_delete") (param i32)
        (call $spin) (call $push (i32.const 4)))
      (func (export "trace") (result i32) (global.get $trace))
      (func (export "reset") (global.set $trace (i32.const 0))))"#;

    fn chain_instance(yield_interval: u64) -> (Store<HostState>, Instance) {
        let engine = engine(crate::wasm::Metering::Fuel);
        let module = wasmtime::Module::new(&engine, CHAIN_MODULE).unwrap();
        let linker = wasmtime::Linker::<HostState>::new(&engine);
        let mut store = store(&engine);
        store.set_fuel(1_000_000_000).unwrap();
        store
            .fuel_async_yield_interval(Some(yield_interval))
            .unwrap();
        let instance =
            futures::executor::block_on(linker.instantiate_async(&mut store, &module)).unwrap();
        (store, instance)
    }

    fn trace(store: &mut Store<HostState>, instance: Instance) -> i32 {
        let f = instance
            .get_typed_func::<(), i32>(&mut *store, "trace")
            .unwrap();
        poll_to_end(f.call_async(&mut *store, ())).0.unwrap()
    }

    /// fuel の方式の上限（燃料 `fuel`・燃料 `fuel_yield` ごとに譲る）
    fn fuel_arm(fuel: u64, fuel_yield: u64) -> (Limits, Window) {
        (Limits::with_fuel(fuel, fuel_yield), Window::Callback)
    }

    fn arm() -> (Limits, Window) {
        fuel_arm(1_000_000_000, 100)
    }

    // F-319: 段は順に 1 回のファイバーの出入りで呼ばれ、`proxy_on_request_headers` の action が返る。fuel の区切りで
    // 止まっても続きから再開する。ホスト関数は 2 回目以降は作り直さない
    #[test]
    fn chain_runs_the_steps_in_order_and_resumes_after_yields() {
        let (mut store, instance) = chain_instance(100);
        let steps = [Step::ContextCreate(5, 1), Step::RequestHeaders(5, 3, 1)];
        let (chain, pending) = poll_to_end(call_chain(&mut store, instance, &steps, arm(), None));
        assert!(chain.error.is_none(), "{:?}", chain.error);
        assert_eq!(chain.done, 2);
        assert_eq!(chain.values[..2], [None, Some(5)]);
        assert!(pending > 0, "the steps must yield on the fuel interval");
        assert_eq!(trace(&mut store, instance), 12);
        assert!(matches!(store.data().exports.chain, Export::Present(_)));

        let steps = [Step::Log(5), Step::Delete(5)];
        let (chain, _) = poll_to_end(call_chain(&mut store, instance, &steps, arm(), None));
        assert!(chain.error.is_none());
        assert_eq!(chain.done, 2);
        assert_eq!(trace(&mut store, instance), 1234);
    }

    // 最初のエラーで止め、後の段は呼ばない（`done` は止まった段の番号）
    #[test]
    fn chain_stops_at_the_first_error() {
        let (mut store, instance) = chain_instance(1_000_000);
        let steps = [Step::ContextCreate(9, 1), Step::Log(9), Step::Delete(9)];
        let (chain, _) = poll_to_end(call_chain(&mut store, instance, &steps, arm(), None));
        let e = chain.error.as_ref().expect("proxy_on_log traps");
        assert!(
            matches!(
                e.downcast_ref::<wasmtime::Trap>(),
                Some(wasmtime::Trap::UnreachableCodeReached)
            ),
            "{e:?}"
        );
        assert_eq!(chain.done, 1);
        assert_eq!(trace(&mut store, instance), 1);
    }

    // エクスポートの無い段は呼ばずに飛ばす（値は `None`）
    #[test]
    fn chain_skips_missing_exports() {
        let (mut store, instance) = chain_instance(1_000_000);
        store.data_mut().exports.on_log = Export::Absent;
        let steps = [Step::Log(5), Step::Delete(5)];
        let (chain, _) = poll_to_end(call_chain(&mut store, instance, &steps, arm(), None));
        assert!(chain.error.is_none());
        assert_eq!(chain.done, 2);
        assert_eq!(chain.values[..2], [None, None]);
        assert_eq!(trace(&mut store, instance), 4);
    }

    // `Delete` の前に燃料を入れ直す（前の段で使い切っても `proxy_on_delete` は別に呼んだときと同じ上限で走る）
    #[test]
    fn chain_rearms_fuel_before_delete() {
        let (mut store, instance) = chain_instance(1_000_000);
        // 1 段が使う燃料を測り、その 1.5 倍だけ入れる: 1 段は走れるが、続けて 2 段は走れない
        let (chain, _) = poll_to_end(call_chain(
            &mut store,
            instance,
            &[Step::Log(5)],
            arm(),
            None,
        ));
        assert!(chain.error.is_none());
        let fuel = (1_000_000_000 - store.get_fuel().unwrap()) * 3 / 2;
        let reset = instance
            .get_typed_func::<(), ()>(&mut store, "reset")
            .unwrap();
        poll_to_end(reset.call_async(&mut store, ())).0.unwrap();

        store.set_fuel(fuel).unwrap();
        let steps = [Step::Log(5), Step::Delete(5)];
        let (chain, _) = poll_to_end(call_chain(
            &mut store,
            instance,
            &steps,
            fuel_arm(fuel, 1_000_000),
            None,
        ));
        assert!(chain.error.is_none(), "{:?}", chain.error);
        assert_eq!(trace(&mut store, instance), 34);

        // 入れ直さなければ 2 段目で燃料が尽きる
        store.set_fuel(1_000_000).unwrap();
        poll_to_end(reset.call_async(&mut store, ())).0.unwrap();
        store.set_fuel(fuel).unwrap();
        let steps = [Step::Log(5), Step::Log(6)];
        let (chain, _) = poll_to_end(call_chain(
            &mut store,
            instance,
            &steps,
            fuel_arm(fuel, 1_000_000),
            None,
        ));
        assert!(matches!(
            chain
                .error
                .as_ref()
                .and_then(|e| e.downcast_ref::<wasmtime::Trap>()),
            Some(wasmtime::Trap::OutOfFuel)
        ));
        assert_eq!(chain.done, 1);
    }

    // 段の途中で止まっている呼び出しを捨てても、ファイバーは終わり、ストアは続けて使える
    #[test]
    fn dropping_a_chain_suspended_in_a_step_finishes_the_fiber() {
        let (mut store, instance) = chain_instance(100);
        {
            let steps = [Step::ContextCreate(5, 1), Step::RequestHeaders(5, 3, 1)];
            let mut f = std::pin::pin!(call_chain(&mut store, instance, &steps, arm(), None));
            let waker = futures::task::noop_waker();
            let mut cx = std::task::Context::from_waker(&waker);
            assert!(std::future::Future::poll(f.as_mut(), &mut cx).is_pending());
        }
        // 取り出していたホスト関数は戻らない（次に作り直す）
        assert!(!matches!(store.data().exports.chain, Export::Present(_)));
        let steps = [Step::Log(5)];
        let (chain, _) = poll_to_end(call_chain(&mut store, instance, &steps, arm(), None));
        assert!(chain.error.is_none(), "{:?}", chain.error);
        assert_eq!(chain.done, 1);
    }

    // 確保の途中で止まっている呼び出しを捨てると、wasmtime はファイバーを 1 回だけ再開して終わらせる。確保の失敗が
    // トラップとして外側まで伝わるので、ファイバーは終わる（走らせ続けて再び止まると wasmtime が panic する）
    #[test]
    fn dropping_a_call_suspended_in_allocation_finishes_the_fiber() {
        let (mut store, instance) = alloc_instance(BUSY_ALLOCATOR, 100);
        let run = run_func(&mut store, instance);
        {
            let mut f = std::pin::pin!(run.call_async(&mut store, 8));
            let waker = futures::task::noop_waker();
            let mut cx = std::task::Context::from_waker(&waker);
            assert!(std::future::Future::poll(f.as_mut(), &mut cx).is_pending());
        }
        assert!(!store.data().exports.allocating);
        // ストアは続けて使える
        let (r, _) = poll_to_end(run.call_async(&mut store, 8));
        assert!(r.unwrap() >= 1024);
    }

    fn local(status: u16) -> crate::wasm::types::LocalResponse {
        crate::wasm::types::LocalResponse {
            status_code: status,
            headers: vec![(b"x".to_vec(), b"y".to_vec())],
            body: b"denied".to_vec(),
            close: false,
        }
    }

    // F-329: 本文の段は預けた本文を全量（end_of_stream = 1）で見る。context はヘッダの段で置いた値を消して本文の段を別に
    // 呼んでいたときと同じ見え方にし、上流へ送るヘッダ（ヘッダの段の後）は context から取り出す（F-330: 写さない）
    #[test]
    fn chain_body_step_sees_the_body_like_a_separate_call() {
        let (mut store, instance) = chain_instance(100);
        {
            let ctx = &mut store.data_mut().http_ctx;
            ctx.request_headers = vec![(b"a".to_vec(), b"1".to_vec())];
            ctx.request_headers_modified = true;
            ctx.client_ip = std::sync::Arc::from("192.0.2.1");
            ctx.custom_properties.insert("k".into(), b"v".to_vec());
        }
        let steps = [Step::RequestHeaders(5, 1, 0), Step::RequestBody(5, 3)];
        let body = bytes::Bytes::from_static(b"abc");
        let (chain, pending) =
            poll_to_end(call_chain(&mut store, instance, &steps, arm(), Some(body)));
        assert!(chain.error.is_none(), "{:?}", chain.error);
        assert!(pending > 0);
        assert_eq!(chain.done, 2);
        assert_eq!(chain.values[..2], [Some(5), Some(31)]);
        assert!(chain.completed(0) && chain.completed(1) && chain.entered(1));
        assert!(chain.fuel[0].is_some_and(|f| f > 0) && chain.fuel[1].is_some_and(|f| f > 0));
        assert!(chain.upstream_headers.is_none());
        assert!(chain.local.is_none());
        assert_eq!(trace(&mut store, instance), 25);
        let ctx = &mut store.data_mut().http_ctx;
        assert_eq!(ctx.request_body.as_slice(), b"abc");
        assert!(ctx.request_body_complete);
        assert_eq!(ctx.request_headers, vec![(b"a".to_vec(), b"1".to_vec())]);
        assert!(!ctx.request_headers_modified && ctx.custom_properties.is_empty());
        assert_eq!(&*ctx.client_ip, "192.0.2.1");
        assert_eq!(
            ctx.take_upstream_request_headers(),
            Some(vec![(b"a".to_vec(), b"1".to_vec())])
        );
        assert_eq!(ctx.context_id, 1);
    }

    // ローカル応答が決まっていれば本文の段は飛ばし、ログの段は応答を取り出してから呼ぶ（context は要求の属性だけ）。
    // 削除の段も続けて呼ぶ
    #[test]
    fn chain_skips_the_body_after_a_local_response_and_logs_it() {
        let (mut store, instance) = chain_instance(1_000_000);
        {
            let ctx = &mut store.data_mut().http_ctx;
            ctx.local_response = Some(local(401));
            ctx.request_headers = vec![(b"a".to_vec(), b"1".to_vec())];
            ctx.client_ip = std::sync::Arc::from("192.0.2.1");
            ctx.set_request_line(std::sync::Arc::from("POST"), std::sync::Arc::from("/p?q=1"));
        }
        let steps = [Step::RequestBody(5, 3), Step::LogLocal(5), Step::Delete(5)];
        let (chain, _) = poll_to_end(call_chain(
            &mut store,
            instance,
            &steps,
            arm(),
            Some(bytes::Bytes::from_static(b"abc")),
        ));
        assert!(chain.error.is_none(), "{:?}", chain.error);
        assert_eq!(chain.done, 3);
        assert!(!chain.entered(0) && !chain.completed(0));
        assert!(chain.completed(1) && chain.completed(2));
        assert!(chain.upstream_headers.is_none());
        let l = chain.io.local.expect("the local response is taken out");
        assert_eq!((l.status_code, &l.body[..]), (401, &b"denied"[..]));
        assert_eq!(trace(&mut store, instance), 34);
        let ctx = &store.data().http_ctx;
        assert!(ctx.local_response.is_none() && ctx.request_headers.is_empty());
        assert!(ctx.client_ip.is_empty() && ctx.request_body.is_empty());
        assert_eq!(
            (&*ctx.request_method, &*ctx.request_path),
            ("POST", "/p?q=1")
        );
        assert_eq!(ctx.response_status, 0);
    }

    // 保留の外部呼び出しがあれば条件つきの段の前で止める（呼び出し元が今の経路で解決して続ける）。本文も context も変えない
    #[test]
    fn chain_stops_before_conditional_steps_while_calls_are_pending() {
        let (mut store, instance) = chain_instance(1_000_000);
        store.data_mut().http_ctx.pending_http_calls.insert(
            7,
            crate::wasm::types::PendingHttpCall {
                token: 7,
                upstream: "up".into(),
                timeout_ms: 1000,
                headers: Vec::new(),
                body: Vec::new(),
                trailers: Vec::new(),
            },
        );
        store.data_mut().http_ctx.local_response = Some(local(403));
        let steps = [
            Step::RequestHeaders(5, 1, 0),
            Step::RequestBody(5, 3),
            Step::LogLocal(5),
            Step::Delete(5),
        ];
        let (chain, _) = poll_to_end(call_chain(
            &mut store,
            instance,
            &steps,
            arm(),
            Some(bytes::Bytes::from_static(b"abc")),
        ));
        assert!(chain.error.is_none(), "{:?}", chain.error);
        assert_eq!(chain.done, 1);
        assert!(!chain.entered(1) && !chain.entered(2));
        assert!(chain.local.is_none() && chain.upstream_headers.is_none());
        assert_eq!(trace(&mut store, instance), 2);
        let ctx = &store.data().http_ctx;
        assert!(ctx.local_response.is_some() && ctx.request_body.is_empty());
    }

    // ローカル応答が無ければログの段で止める（後の削除の段も呼ばない）。本文が無ければ本文の段で止める
    #[test]
    fn chain_stops_at_conditional_steps_without_their_input() {
        let (mut store, instance) = chain_instance(1_000_000);
        let steps = [
            Step::RequestHeaders(5, 1, 0),
            Step::LogLocal(5),
            Step::Delete(5),
        ];
        let (chain, _) = poll_to_end(call_chain(&mut store, instance, &steps, arm(), None));
        assert!(chain.error.is_none());
        assert_eq!(chain.done, 1);
        assert!(chain.local.is_none());
        assert_eq!(trace(&mut store, instance), 2);

        let steps = [Step::RequestBody(5, 3), Step::Delete(5)];
        let (chain, _) = poll_to_end(call_chain(&mut store, instance, &steps, arm(), None));
        assert!(chain.error.is_none());
        assert_eq!(chain.done, 0);
        assert!(!chain.entered(0));
        assert_eq!(trace(&mut store, instance), 2);
    }

    // ログの段のトラップ: 応答は取り出してあり、`done` はログの段（削除の段は呼ばない）
    #[test]
    fn chain_log_local_trap_keeps_the_local_response() {
        let (mut store, instance) = chain_instance(1_000_000);
        store.data_mut().http_ctx.local_response = Some(local(429));
        let steps = [
            Step::RequestHeaders(9, 1, 1),
            Step::LogLocal(9),
            Step::Delete(9),
        ];
        let (chain, _) = poll_to_end(call_chain(&mut store, instance, &steps, arm(), None));
        assert!(chain.error.is_some());
        assert_eq!(chain.done, 1);
        assert!(chain.entered(1) && !chain.completed(1));
        assert_eq!(chain.io.local.map(|l| l.status_code), Some(429));
        assert_eq!(trace(&mut store, instance), 2);
    }

    // エクスポートの無い段は呼ばずに終えたことにする: 本文の段は context を作り直さずに上流のヘッダを返し、ログの段は
    // 応答を取り出すだけ（どちらも context を作り直さない）
    #[test]
    fn chain_passes_steps_without_exports() {
        let (mut store, instance) = chain_instance(1_000_000);
        store.data_mut().exports.on_request_body = Export::Absent;
        store.data_mut().exports.on_log = Export::Absent;
        {
            let ctx = &mut store.data_mut().http_ctx;
            ctx.request_headers = vec![(b"a".to_vec(), b"1".to_vec())];
            ctx.client_ip = std::sync::Arc::from("192.0.2.1");
            // ヘッダの段で本文のバッファに書いていても本文は変えていない
            ctx.request_body_modified = true;
        }
        let steps = [Step::RequestHeaders(5, 1, 0), Step::RequestBody(5, 3)];
        let (chain, _) = poll_to_end(call_chain(
            &mut store,
            instance,
            &steps,
            arm(),
            Some(bytes::Bytes::from_static(b"abc")),
        ));
        assert!(chain.error.is_none(), "{:?}", chain.error);
        assert_eq!(chain.done, 2);
        assert!(chain.completed(1));
        assert_eq!(chain.values[..2], [Some(5), None]);
        assert_eq!(chain.fuel[1], Some(0));
        assert_eq!(
            chain.upstream_headers,
            Some(vec![(b"a".to_vec(), b"1".to_vec())])
        );
        assert_eq!(trace(&mut store, instance), 2);
        let ctx = &store.data().http_ctx;
        assert!(!ctx.request_body_modified && ctx.request_body.is_empty());
        assert_eq!(&*ctx.client_ip, "192.0.2.1");

        // ログの段が無くても、削除の段はログの段と同じ見え方（要求の属性だけ）で呼ぶ
        store.data_mut().http_ctx.local_response = Some(local(401));
        let steps = [Step::LogLocal(5), Step::Delete(5)];
        let (chain, _) = poll_to_end(call_chain(&mut store, instance, &steps, arm(), None));
        assert!(chain.error.is_none());
        assert_eq!(chain.done, 2);
        assert_eq!(chain.io.local.map(|l| l.status_code), Some(401));
        assert_eq!(trace(&mut store, instance), 24);
        assert!(store.data().http_ctx.client_ip.is_empty());

        // ログ・削除とも無ければ context を作り直さない
        store.data_mut().exports.on_delete = Export::Absent;
        {
            let ctx = &mut store.data_mut().http_ctx;
            ctx.client_ip = std::sync::Arc::from("192.0.2.1");
            ctx.local_response = Some(local(402));
        }
        let (chain, _) = poll_to_end(call_chain(&mut store, instance, &steps, arm(), None));
        assert!(chain.error.is_none());
        assert_eq!(chain.done, 2);
        assert_eq!(chain.io.local.map(|l| l.status_code), Some(402));
        // 何も呼んでいない（記録は前のまま）
        assert_eq!(trace(&mut store, instance), 24);
        assert_eq!(&*store.data().http_ctx.client_ip, "192.0.2.1");
    }

    // ゲストが要求のパス・メソッドを書き換えたら条件つきの段の前で止める（呼び出し元の今の経路が段ごとに元の値へ戻す）
    #[test]
    fn chain_stops_after_the_request_line_is_overridden() {
        let (mut store, instance) = chain_instance(1_000_000);
        store.data_mut().http_ctx.request_line_overridden = true;
        let steps = [Step::RequestHeaders(5, 1, 0), Step::RequestBody(5, 3)];
        let (chain, _) = poll_to_end(call_chain(
            &mut store,
            instance,
            &steps,
            arm(),
            Some(bytes::Bytes::from_static(b"abc")),
        ));
        assert!(chain.error.is_none());
        assert_eq!(chain.done, 1);
        assert!(chain.upstream_headers.is_none());
        assert_eq!(trace(&mut store, instance), 2);
    }

    // 本文の段の前にも燃料を入れ直す（ヘッダの段で使い切っても本文の段は別に呼んだときと同じ上限で走る）
    #[test]
    fn chain_rearms_fuel_before_the_body_step() {
        let (mut store, instance) = chain_instance(1_000_000);
        let (chain, _) = poll_to_end(call_chain(
            &mut store,
            instance,
            &[Step::RequestHeaders(5, 1, 0)],
            arm(),
            None,
        ));
        assert!(chain.error.is_none());
        let fuel = (1_000_000_000 - store.get_fuel().unwrap()) * 3 / 2;
        store.set_fuel(fuel).unwrap();
        let steps = [Step::RequestHeaders(5, 1, 0), Step::RequestBody(5, 3)];
        let (chain, _) = poll_to_end(call_chain(
            &mut store,
            instance,
            &steps,
            fuel_arm(fuel, 1_000_000),
            Some(bytes::Bytes::from_static(b"abc")),
        ));
        assert!(chain.error.is_none(), "{:?}", chain.error);
        assert_eq!(chain.done, 2);
    }
}

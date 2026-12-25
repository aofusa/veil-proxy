//! 1 つの要求の間の状態（要求の属性・応答の出どころ・使い回すインスタンスに持つ http context。F-271・B-177）。
//!
//! 使い回すインスタンスそのものの持ち方と借り方は [`super::resident`]。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use super::resident::InstanceSlot;

/// 1 つの要求が `instance_reuse` のモジュールに持つ http context（B-177）。
///
/// 要求の最初のフェーズで作り、`on_log`（[`super::engine::FilterEngine::on_log_with_modules_async`]）で
/// `proxy_on_delete` して空にする。そこまで行かずに捨てられたら、context はインスタンスの次の利用時に消す。
#[derive(Default)]
pub struct RequestSessions {
    entries: RefCell<Vec<SessionEntry>>,
    /// 要求の属性（B-408。プロトコルの経路がモジュールを走らせる前に 1 回だけ置く）
    request_info: std::cell::OnceCell<super::RequestInfo>,
    /// 要求のメソッドとパス（B-408。要求ヘッダの段が置き、要求を持たない応答の段・`on_log` の context へ写す）
    request_line: std::cell::OnceCell<(Arc<str>, Arc<str>)>,
    /// ログの段を呼んだ（ローカル応答の要求の要求の段の続き〈F-329〉か `on_log`。後の `on_log` は何もしない。B-504）
    logged: std::cell::Cell<bool>,
    /// 応答ヘッダの段のフィルタが `connection: close` を書いた（B-746。HTTP/1.1 は応答の後に閉じる。HTTP/2・HTTP/3 は見ない）
    close_requested: std::cell::Cell<bool>,
    /// 応答のステータス（F-336。`on_log` の context の `response.code`・`:status`。0 はまだ無い）。エンジンが応答ヘッダの段の
    /// 入口とローカル応答を決めたときに置き、プロトコルの側が送った値で上書きする（`on_request_complete_async`）
    response_status: std::cell::Cell<u16>,
    /// 応答の出どころ（B-564。`response.code_details`）。エンジンが上流の応答・ローカル応答で置き、どれも置かなかった応答
    /// （veil 自身の応答）はプロトコルの側が送ったステータスから選ぶ（`on_request_complete_async`）。`Copy` の印だけを
    /// `Cell` に持ち（要求ごとの段の写しを借用の検査と enum の複製にしない）、フィルタの details の本体は別に持つ
    code_details: std::cell::Cell<DetailsMark>,
    /// フィルタが `send_local_response` に渡した details（`code_details` が [`DetailsMark::Filter`] のときだけ）
    filter_details: RefCell<Option<std::sync::Arc<[u8]>>>,
    /// 要求の大きさ（B-563。`request.size`・`request.total_size`。大きさを読めるルートでだけプロトコルの側が要求の入口で置き、
    /// 本文の長さは本文の段が受けた本文の長さで置き直す）
    request_sizes: std::cell::Cell<super::RequestSizes>,
    /// ルートのモジュールのどれかが読める属性の群（[`super::attr_group`]）。要求の並びを作るときに置く
    /// （[`crate::wasm_plugin_config::WasmModules::for_request`]）。群の無い属性の値は作らない
    attrs: std::cell::Cell<u8>,
}

/// [`RequestSessions`] の応答の出どころの印（B-564）
#[derive(Clone, Copy, Default)]
enum DetailsMark {
    /// まだ無い
    #[default]
    Unset,
    /// veil の値（`via_upstream` 等）
    Static(&'static str),
    /// フィルタの details（本体は `filter_details`）
    Filter,
}

pub(crate) struct SessionEntry {
    /// モジュール（`LoadedModule` のアドレス）
    pub(crate) module: usize,
    pub(crate) slot: Rc<InstanceSlot>,
    pub(crate) context_id: i32,
    /// インスタンスが捨てられた失敗を数えた（1 つの要求・1 つのモジュールで 1 回だけ数える。F-425）
    counted: bool,
}

thread_local! {
    /// 使い終わった要求の状態（F-331。要求ごとに `Rc` と表を確保し直さない）
    static FREE_SESSIONS: RefCell<Vec<Rc<RequestSessions>>> = const { RefCell::new(Vec::new()) };
}

/// スレッドに持っておく使い終わった要求の状態の数の上限
const FREE_SESSIONS_MAX: usize = 64;

impl RequestSessions {
    /// 要求の状態を 1 つ（使い終わったものがあれば使い回す。F-331）
    pub(crate) fn take() -> Rc<Self> {
        FREE_SESSIONS
            .try_with(|f| f.borrow_mut().pop())
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// 要求の状態を手放す（F-331）。最後の参照なら要求の終わりの片付け（[`Drop`] と同じ）をして空にし、次の要求に
    /// 使い回す。ほかに参照があれば数を減らすだけ（最後の参照を手放すところで使い回す）
    pub(crate) fn give_back(mut rc: Rc<Self>) {
        let Some(s) = Rc::get_mut(&mut rc) else {
            return;
        };
        s.reset();
        let _ = FREE_SESSIONS.try_with(move |f| {
            let mut f = f.borrow_mut();
            if f.len() < FREE_SESSIONS_MAX {
                f.push(rc);
            }
        });
    }

    /// 使い終わった要求の状態を手放す（ワーカーのスレッドの終わり。B-118 と同じく、スレッドローカルの破棄より前に）
    pub(crate) fn release_free() {
        let _ = FREE_SESSIONS.try_with(|f| std::mem::take(&mut *f.borrow_mut()));
    }

    /// 要求の終わりの片付けをして、[`Default`] と同じ空の状態へ戻す。全フィールドを列挙する（足したフィールドを戻し
    /// 忘れたらコンパイルで分かる。前の要求の値を次の要求に見せない）
    fn reset(&mut self) {
        let RequestSessions {
            entries,
            request_info,
            request_line,
            logged,
            close_requested,
            response_status,
            code_details,
            filter_details,
            request_sizes,
            // 要求の並びを作るたびに置き直すので戻さない（`for_request`）
            attrs,
        } = self;
        Self::finish(entries.get_mut());
        *request_info = std::cell::OnceCell::new();
        *request_line = std::cell::OnceCell::new();
        logged.set(false);
        close_requested.set(false);
        response_status.set(0);
        // 属性の群の値は、その群を読めるルートの要求でだけ置く（`set_request_info_and_sizes`・`count_request_body`・
        // `set_code_details`・`set_code_details_if_unset` の呼び出し元が群を見る）ので、戻すのも同じ群のときだけでよい
        // （既定の `allowed_properties = []` のルートは群の検査 1 回だけ）
        let attrs = attrs.get();
        if attrs & (super::attr_group::DETAILS | super::attr_group::SIZES) != 0 {
            code_details.set(DetailsMark::Unset);
            *filter_details.get_mut() = None;
            request_sizes.set(super::RequestSizes::default());
        }
    }

    /// 要求の終わり: `proxy_on_delete` していない context は、インスタンスを次に使うときに消す
    fn finish(entries: &mut Vec<SessionEntry>) {
        for e in entries.drain(..) {
            e.slot.end_context(e.context_id);
        }
    }

    /// ルートのモジュールのどれかが読める属性の群を置く（[`crate::wasm_plugin_config::WasmModules::for_request`]）
    #[inline]
    pub(crate) fn set_attrs(&self, attrs: u8) {
        self.attrs.set(attrs);
    }

    /// ルートのモジュールのどれかが読める属性の群（[`super::attr_group`]）
    #[inline]
    pub fn attrs(&self) -> u8 {
        self.attrs.get()
    }

    /// 要求の属性を置く（B-408。2 回目以降は無視する）
    #[inline]
    pub fn set_request_info(&self, info: super::RequestInfo) {
        let _ = self.request_info.set(info);
    }

    /// 要求の属性と大きさを置く（B-563。ルートのモジュールのどれかが大きさを読めるときだけ呼ぶ。2 回目以降は無視する）
    pub fn set_request_info_and_sizes(&self, info: super::RequestInfo, sizes: super::RequestSizes) {
        if self.request_info.get().is_none() {
            self.request_sizes.set(sizes);
        }
        let _ = self.request_info.set(info);
    }

    /// 要求本文の段が受けた本文のバイト数を足す（B-563。Envoy の `bytesReceived`。以後の段の `request.total_size`・
    /// `request.size` に入る）。どのモジュールも大きさを読めないルートでは何もしない
    #[inline]
    pub(crate) fn count_request_body(&self, len: usize) {
        if self.attrs.get() & super::attr_group::SIZES != 0 {
            let mut sizes = self.request_sizes.get();
            sizes.received = sizes.received.saturating_add(len as u64);
            sizes.body = sizes.body.max(sizes.received);
            self.request_sizes.set(sizes);
        }
    }

    /// 本文の全体の長さを知った（B-563。本文の全量を手元に置いてから要求の段を呼ぶ経路。要求ヘッダの段にはまだ見せず、
    /// 本文を受け終えた後の段〈[`super::RequestSizes::finished`]〉で見せる）。どのモジュールも大きさを読めないルートでは
    /// 何もしない
    #[inline]
    pub(crate) fn know_request_body(&self, len: usize) {
        if self.attrs.get() & super::attr_group::SIZES != 0 {
            let mut sizes = self.request_sizes.get();
            sizes.body = sizes.body.max(len as u64);
            self.request_sizes.set(sizes);
        }
    }

    /// 要求の本文を受け終えた（B-563。要求トレーラの段の入口。以後の段の大きさは本文の全体）。どのモジュールも大きさを
    /// 読めないルートでは何もしない
    #[inline]
    pub(crate) fn finish_request_body(&self) {
        if self.attrs.get() & super::attr_group::SIZES != 0 {
            self.request_sizes.set(self.request_sizes.get().finished());
        }
    }

    /// 今の段から見える要求の大きさ（B-563。`request.size`・`request.total_size`）。応答のステータスが決まった・ログの段に
    /// 入った後は、本文の全体（Envoy でも応答・ログの段では要求の本文を受け終えている）
    pub(crate) fn request_sizes(&self) -> super::RequestSizes {
        let sizes = self.request_sizes.get();
        if self.response_status.get() != 0 || self.logged.get() {
            sizes.finished()
        } else {
            sizes
        }
    }

    /// 応答の出どころを置く（B-564。後に置いた値が勝つ。`None`・どのモジュールも `response.code_details` を読めない
    /// ルートでは何もしない）
    pub(crate) fn set_code_details(&self, details: Option<super::types::CodeDetails>) {
        if self.attrs.get() & super::attr_group::DETAILS == 0 {
            return;
        }
        match details {
            None => {}
            Some(super::types::CodeDetails::Static(s)) => {
                self.code_details.set(DetailsMark::Static(s))
            }
            Some(super::types::CodeDetails::Local(b)) => {
                *self.filter_details.borrow_mut() = Some(b);
                self.code_details.set(DetailsMark::Filter);
            }
        }
    }

    /// まだ何も置いていなければ応答の出どころを置く（B-564。上流の応答・veil 自身の応答）
    #[inline]
    pub(crate) fn set_code_details_if_unset(&self, details: &'static str) {
        if let DetailsMark::Unset = self.code_details.get() {
            self.code_details.set(DetailsMark::Static(details));
        }
    }

    /// 応答の出どころが置かれているか（B-564。要求の段では置かれていないので、段ごとの写しはこれだけで済む）
    #[inline]
    pub(crate) fn has_code_details(&self) -> bool {
        !matches!(self.code_details.get(), DetailsMark::Unset)
    }

    /// 応答の出どころ（B-564。`response.code_details`）
    pub(crate) fn code_details(&self) -> Option<super::types::CodeDetails> {
        match self.code_details.get() {
            DetailsMark::Unset => None,
            DetailsMark::Static(s) => Some(super::types::CodeDetails::Static(s)),
            DetailsMark::Filter => self
                .filter_details
                .borrow()
                .clone()
                .map(super::types::CodeDetails::Local),
        }
    }

    /// 要求の属性（B-408）
    pub fn request_info(&self) -> Option<&super::RequestInfo> {
        self.request_info.get()
    }

    /// 要求のメソッドとパスを置く（B-408。2 回目以降は無視する）
    pub(crate) fn set_request_line(&self, method: &Arc<str>, path: &Arc<str>) {
        let _ = self.request_line.set((method.clone(), path.clone()));
    }

    /// 要求のメソッドとパス（B-408）
    pub(crate) fn request_line(&self) -> Option<&(Arc<str>, Arc<str>)> {
        self.request_line.get()
    }

    /// ログの段を呼んだ（F-329・B-504）
    pub(crate) fn set_logged(&self) {
        self.logged.set(true);
    }

    /// ログの段を呼んだか（F-329・B-504。後の `on_log` を飛ばす）
    pub fn logged(&self) -> bool {
        self.logged.get()
    }

    /// 応答ヘッダの段のフィルタが閉じるよう求めた（真）・その応答を別の応答に替えた（偽。B-746）
    pub(crate) fn set_close_requested(&self, close: bool) {
        self.close_requested.set(close);
    }

    /// 応答ヘッダの段のフィルタが、応答の後に接続を閉じるよう求めたか（B-746）
    #[inline]
    pub fn close_requested(&self) -> bool {
        self.close_requested.get()
    }

    /// 応答のステータスを置く（F-336。後に置いた値が勝つ。0 は「分からない」なので何もしない）
    pub fn set_response_status(&self, status: u16) {
        if status != 0 {
            self.response_status.set(status);
        }
    }

    /// 応答のステータス（F-336。0 はまだ無い）
    pub fn response_status(&self) -> u16 {
        self.response_status.get()
    }

    pub(crate) fn find(
        &self,
        module: usize,
        configuration: &Arc<[u8]>,
    ) -> Option<(Rc<InstanceSlot>, i32)> {
        self.entries
            .borrow()
            .iter()
            .find(|e| e.module == module && Arc::ptr_eq(&e.slot.configuration, configuration))
            .map(|e| (e.slot.clone(), e.context_id))
    }

    pub(crate) fn insert(&self, module: usize, slot: Rc<InstanceSlot>, context_id: i32) {
        self.entries.borrow_mut().push(SessionEntry {
            module,
            slot,
            context_id,
            counted: false,
        });
    }

    /// `module` の以後の段を呼ばない印（初めから死んでいる枠）を載せる。前の段の context があれば、そのインスタンスを次に
    /// 使うときに消す
    pub(crate) fn mark_lost(&self, module: usize, configuration: &Arc<[u8]>) {
        let lost = InstanceSlot::lost(Arc::clone(configuration));
        let mut entries = self.entries.borrow_mut();
        let known = entries
            .iter_mut()
            .find(|e| e.module == module && Arc::ptr_eq(&e.slot.configuration, configuration));
        let Some(e) = known else {
            drop(entries);
            self.insert(module, lost, 0);
            return;
        };
        let slot = std::mem::replace(&mut e.slot, lost);
        let context_id = std::mem::replace(&mut e.context_id, 0);
        drop(entries);
        if !super::resident::mutant(37) {
            slot.end_context(context_id);
        }
    }

    /// `module` のインスタンスが捨てられていて、その失敗をもう数えたか。捨てられていれば数えた印を付ける（F-425）。
    /// `failing` は、この要求自身の失敗で、これから捨てるインスタンス
    pub(crate) fn lost_counted(&self, module: usize, failing: Option<&Rc<InstanceSlot>>) -> bool {
        self.entries
            .borrow_mut()
            .iter_mut()
            .filter(|e| {
                e.module == module
                    && (e.slot.is_dead() || failing.is_some_and(|s| Rc::ptr_eq(s, &e.slot)))
            })
            .fold(false, |counted, e| {
                counted | std::mem::replace(&mut e.counted, true)
            })
    }

    /// 終わった（`proxy_on_delete` 済み、またはインスタンスを捨てた）context を外す
    pub(crate) fn remove(&self, module: usize, slot: &Rc<InstanceSlot>) {
        self.entries
            .borrow_mut()
            .retain(|e| !(e.module == module && Rc::ptr_eq(&e.slot, slot)));
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.borrow().len()
    }
}

impl Drop for RequestSessions {
    fn drop(&mut self) {
        Self::finish(self.entries.get_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B-563・B-564: ルートのどのモジュールも大きさ・応答の出どころを読めない（群が無い）要求は、その値を要求の状態に
    /// 置かない（読めるモジュールのあるルートは置く）
    #[test]
    fn values_outside_the_route_groups_are_not_kept() {
        use crate::wasm::attr_group::{ALL, DETAILS, SIZES};
        use crate::wasm::types::CodeDetails;
        for (attrs, sizes, details) in [
            (0, false, false),
            (SIZES, true, false),
            (DETAILS, false, true),
            (ALL, true, true),
        ] {
            let s = RequestSessions::default();
            s.set_attrs(attrs);
            assert_eq!(s.attrs(), attrs);
            s.count_request_body(5);
            s.set_code_details(Some(CodeDetails::Static("x")));
            assert_eq!(s.request_sizes().body, if sizes { 5 } else { 0 }, "{attrs}");
            assert_eq!(
                s.request_sizes().received,
                if sizes { 5 } else { 0 },
                "{attrs}"
            );
            assert_eq!(s.has_code_details(), details, "{attrs}");
        }
    }

    /// B-563: 要求の大きさの本文のバイト数は Envoy の `bytesReceived` と同じく「その段までに受けた分」: 要求ヘッダの段は
    /// 0、本文の段は受けた分（本文の段を呼ぶたびに足す）、要求トレーラの段・応答のステータスが決まった後・ログの段は本文の
    /// 全体（本文の全量を手元に置いてから呼ぶ経路が知らせた長さを含む）
    #[test]
    fn request_sizes_follow_the_phase() {
        use crate::wasm::RequestSizes;
        let info = || crate::wasm::RequestInfo {
            authority: Arc::from("a.example"),
            scheme: "https",
            protocol: "HTTP/1.1",
            start: std::time::Instant::now(),
            conn: None,
            attrs: crate::wasm::attr_group::SIZES,
        };
        let sizes = |content_length: u64, body: u64| RequestSizes {
            header: 40,
            content_length,
            body,
            received: 0,
        };
        let seen = |s: &RequestSessions| s.request_sizes().received;

        // 本文を段ごとに受ける（chunked: 全体は分からない）
        let s = RequestSessions::default();
        s.set_attrs(crate::wasm::attr_group::SIZES);
        s.set_request_info_and_sizes(info(), sizes(0, 0));
        assert_eq!(seen(&s), 0);
        s.count_request_body(3);
        assert_eq!(seen(&s), 3);
        s.count_request_body(4);
        assert_eq!(seen(&s), 7);
        s.finish_request_body();
        assert_eq!(seen(&s), 7);
        assert_eq!(s.request_sizes().header, 40);

        // 全体を知っている（Content-Length・受け終えた本文）: 本文の段を呼ばなくても応答・ログの段は全体
        for finish in [0, 1, 2] {
            let s = RequestSessions::default();
            s.set_attrs(crate::wasm::attr_group::SIZES);
            s.set_request_info_and_sizes(info(), sizes(9, 9));
            assert_eq!(seen(&s), 0);
            match finish {
                0 => s.set_response_status(200),
                1 => s.set_logged(),
                _ => s.finish_request_body(),
            }
            assert_eq!(seen(&s), 9, "{finish}");
        }

        // 本文の全量を手元に置いてから要求の段を呼ぶ: 要求ヘッダの段は 0 のまま、受け終えた後は全体
        let s = RequestSessions::default();
        s.set_attrs(crate::wasm::attr_group::SIZES);
        s.set_request_info_and_sizes(info(), sizes(0, 0));
        s.know_request_body(6);
        assert_eq!(seen(&s), 0);
        s.set_response_status(200);
        assert_eq!(seen(&s), 6);
    }

    #[test]
    fn dropped_sessions_queue_context_deletes_on_live_slots_only() {
        let cfg: Arc<[u8]> = Arc::from(&b""[..]);
        let live = InstanceSlot::for_test(cfg.clone());
        let dead = InstanceSlot::for_test(cfg.clone());
        dead.discard();
        let s = RequestSessions::default();
        s.insert(1, live.clone(), 7);
        s.insert(2, dead.clone(), 8);
        assert_eq!(s.find(1, &cfg).map(|(_, id)| id), Some(7));
        // 別の設定の context は別物
        let other: Arc<[u8]> = Arc::from(&b"x"[..]);
        assert!(s.find(1, &other).is_none());
        drop(s);
        assert_eq!(live.take_pending_deletes(usize::MAX), vec![7]);
        assert!(live.take_pending_deletes(usize::MAX).is_empty());
        assert!(dead.take_pending_deletes(usize::MAX).is_empty());
    }

    /// 使い回す要求の状態は、前の要求の context の片付けを済ませ、前の要求の値を持たない（F-331）
    #[test]
    fn given_back_sessions_are_reset_and_reused() {
        RequestSessions::release_free();
        let cfg: Arc<[u8]> = Arc::from(&b""[..]);
        let slot = InstanceSlot::for_test(cfg.clone());
        let s = RequestSessions::take();
        s.insert(1, slot.clone(), 9);
        // 大きさ（B-563）と応答の出どころ（B-564）も置く（それを読めるモジュールのルートの要求）
        s.set_attrs(crate::wasm::attr_group::ALL);
        s.set_request_info_and_sizes(
            crate::wasm::RequestInfo {
                authority: Arc::from("a.example"),
                scheme: "https",
                protocol: "HTTP/1.1",
                start: std::time::Instant::now(),
                conn: Some(Arc::new(crate::wasm::ConnAddrs::new(
                    "192.0.2.7:40000".parse().unwrap(),
                    None,
                    true,
                ))),
                attrs: crate::wasm::attr_group::ALL,
            },
            crate::wasm::RequestSizes {
                header: 40,
                content_length: 7,
                body: 7,
                received: 0,
            },
        );
        s.count_request_body(7);
        s.set_code_details(Some(crate::wasm::types::CodeDetails::Local(Arc::from(
            &b"denied_by_filter"[..],
        ))));
        s.set_request_line(&Arc::from("POST"), &Arc::from("/p"));
        s.set_logged();
        // F-336: 0 は「分からない」で、置いた値を消さない
        s.set_response_status(502);
        s.set_response_status(0);
        assert_eq!(s.response_status(), 502);
        assert_eq!(s.request_sizes().received, 7);
        assert_eq!(s.request_sizes().header, 40);
        assert!(matches!(
            s.code_details(),
            Some(crate::wasm::types::CodeDetails::Local(ref d)) if &d[..] == b"denied_by_filter"
        ));
        let addr = Rc::as_ptr(&s);
        // ほかに参照があるうちは使い回さない
        let other = Rc::clone(&s);
        RequestSessions::give_back(s);
        assert!(slot.take_pending_deletes(usize::MAX).is_empty());
        RequestSessions::give_back(other);
        assert_eq!(slot.take_pending_deletes(usize::MAX), vec![9]);
        let s = RequestSessions::take();
        assert_eq!(Rc::as_ptr(&s), addr);
        assert_eq!(s.len(), 0);
        assert!(s.request_info().is_none() && s.request_line().is_none() && !s.logged());
        assert_eq!(s.response_status(), 0);
        // 前の要求の大きさ・応答の出どころ（フィルタの details も）は残らない（B-563・B-564。次の要求が同じ群のルートでも、
        // 前の要求の値を自分のものとして読まない）
        assert_eq!(s.request_sizes(), crate::wasm::RequestSizes::default());
        assert!(!s.has_code_details() && s.code_details().is_none());
        assert!(s.filter_details.borrow().is_none());
        // 次の要求の値は置ける
        s.set_request_line(&Arc::from("GET"), &Arc::from("/g"));
        assert_eq!(&*s.request_line().unwrap().1, "/g");
        RequestSessions::give_back(s);
        assert_eq!(FREE_SESSIONS.with(|f| f.borrow().len()), 1);
        RequestSessions::release_free();
        assert!(FREE_SESSIONS.with(|f| f.borrow().is_empty()));
    }

    /// 使い終わった要求の状態はスレッドに上限までしか持たないが、上限を超えた分も片付けはする。捨てたインスタンスの
    /// context は消す予定に積まない（F-331）
    #[test]
    fn the_free_list_is_bounded_and_dead_slots_are_not_queued() {
        RequestSessions::release_free();
        let cfg: Arc<[u8]> = Arc::from(&b""[..]);
        let live = InstanceSlot::for_test(cfg.clone());
        let dead = InstanceSlot::for_test(cfg);
        dead.discard();
        let all: Vec<_> = (0..FREE_SESSIONS_MAX + 1)
            .map(|i| {
                let s = RequestSessions::take();
                s.insert(1, live.clone(), i as i32 + 1);
                s.insert(2, dead.clone(), 1000);
                s
            })
            .collect();
        for s in all {
            RequestSessions::give_back(s);
        }
        assert_eq!(FREE_SESSIONS.with(|f| f.borrow().len()), FREE_SESSIONS_MAX);
        let mut ids = live.take_pending_deletes(usize::MAX);
        ids.sort_unstable();
        assert_eq!(ids, (1..=FREE_SESSIONS_MAX as i32 + 1).collect::<Vec<_>>());
        assert!(dead.take_pending_deletes(usize::MAX).is_empty());
        assert!(FREE_SESSIONS.with(|f| f.borrow().iter().all(|s| s.len() == 0)));
        RequestSessions::release_free();
    }

    #[test]
    fn removed_session_is_not_queued() {
        let cfg: Arc<[u8]> = Arc::from(&b""[..]);
        let slot = InstanceSlot::for_test(cfg);
        let s = RequestSessions::default();
        s.insert(1, slot.clone(), 3);
        s.remove(1, &slot);
        assert_eq!(s.len(), 0);
        drop(s);
        assert!(slot.take_pending_deletes(usize::MAX).is_empty());
    }
}

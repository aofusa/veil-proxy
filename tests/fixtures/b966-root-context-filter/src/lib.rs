//! root のコンテキストの動きを見る試験用のフィルタ（B-966・B-967。Rust SDK 0.2.5 をそのまま使う）。
//! `tests/standalone/b966_root_callbacks_tests.rs` が試験の中で組み立てる。
//!
//! 設定（空白区切りの `key=value`）:
//! - `up=<上流>`・`calls=<n>`（`on_configure` で出す `http_call` の数。パスは `/cfg`）
//! - `tick=<ms>`（`on_configure` で `set_tick_period`）・`vmtick=<ms>`（`on_vm_start` で）・`tickcall=1`（`on_tick` で `/tick` を出す）
//! - `queue=1`（root がキューを登録し、要求の段が 1 件入れる）
//! - `cont=1`（答えた後に Continue を返す）・`reject=1`（`on_configure` が false を返す）
//! - `mark=<値>`（応答の `x-mark` にそのまま出す）
//! - `own=1`（要求の段が `/own` を出して待ち、応答で答える）・`postpone=1`（Go SDK の postpone_requests の形）
//!
//! 数えは shared data（全インスタンスの合計）と、root のフィールド（そのインスタンスだけ）の両方に置き、応答の見出しに出す。

use proxy_wasm::hostcalls;
use proxy_wasm::traits::*;
use proxy_wasm::types::*;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

proxy_wasm::main! {{
    proxy_wasm::set_log_level(LogLevel::Info);
    proxy_wasm::set_root_context(|_| -> Box<dyn RootContext> { Box::new(Root::default()) });
}}

const COUNTERS: [&str; 7] = [
    "vmstart",
    "configure",
    "tick",
    "rootresp",
    "httpresp",
    "queue",
    "noconf",
];

/// shared data の数えを 1 増やす
fn bump(key: &str) {
    loop {
        let (value, cas) = hostcalls::get_shared_data(key).unwrap();
        let n = value.map_or(0, |v| String::from_utf8(v).unwrap().parse::<u64>().unwrap()) + 1;
        if hostcalls::set_shared_data(key, Some(n.to_string().as_bytes()), cas).is_ok() {
            return;
        }
    }
}

fn read(key: &str) -> String {
    let (value, _) = hostcalls::get_shared_data(key).unwrap();
    value.map_or("0".into(), |v| String::from_utf8_lossy(&v).into_owned())
}

fn call(up: &str, path: &str) -> Result<u32, Status> {
    hostcalls::dispatch_http_call(
        up,
        vec![(":method", "GET"), (":path", path), (":authority", "x")],
        None,
        vec![],
        Duration::from_secs(5),
    )
}

/// root のフィールドのうち、要求のコンテキストと参照で共有するもの
#[derive(Default)]
struct Shared {
    /// このインスタンスの root が最初に見た時刻（インスタンスの印）
    born: u128,
    /// `on_configure`・`on_tick`・応答のコールバックが書いた値
    value: String,
    ticks: u32,
    /// 要求の段が root のフィールドへ書いた回数
    hits: u32,
    postponed: Vec<u32>,
    queue: Option<u32>,
}

#[derive(Default)]
struct Root {
    id: u32,
    conf: String,
    shared: Rc<RefCell<Shared>>,
}

impl Root {
    fn get(&self, key: &str) -> Option<&str> {
        self.conf
            .split(' ')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v)
    }
    fn num(&self, key: &str) -> u64 {
        self.get(key).map_or(0, |v| v.parse().unwrap())
    }
}

impl Context for Root {
    fn on_http_call_response(&mut self, token: u32, _: usize, size: usize, _: usize) {
        bump("rootresp");
        let body = self
            .get_http_call_response_body(0, size)
            .unwrap_or_default();
        let body = String::from_utf8_lossy(&body).into_owned();
        log::warn!("probe root response token={token} body={body}");
        self.set_shared_data("fetched", Some(body.as_bytes()), None)
            .unwrap();
        self.shared.borrow_mut().value = body;
    }
}

impl RootContext for Root {
    fn on_vm_start(&mut self, _: usize) -> bool {
        self.shared.borrow_mut().born = hostcalls::get_current_time()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        bump("vmstart");
        self.conf = String::from_utf8(self.get_plugin_configuration().unwrap_or_default()).unwrap();
        if self.num("vmtick") > 0 {
            self.set_tick_period(Duration::from_millis(self.num("vmtick")));
        }
        true
    }

    fn on_configure(&mut self, size: usize) -> bool {
        bump("configure");
        self.conf = String::from_utf8(self.get_plugin_configuration().unwrap_or_default()).unwrap();
        if size > 0 && self.conf.is_empty() {
            // 長さは渡されたのに、中身が読めない
            bump("noconf");
        }
        if self.num("reject") > 0 {
            return false;
        }
        self.shared.borrow_mut().value = "configured".into();
        self.set_shared_data("fromroot", Some(b"configured"), None)
            .unwrap();
        if self.num("tick") > 0 {
            self.set_tick_period(Duration::from_millis(self.num("tick")));
        }
        for _ in 0..self.num("calls") {
            if let Err(e) = call(self.get("up").unwrap(), "/cfg") {
                log::warn!("probe on_configure call failed: {e:?}");
            }
        }
        if self.num("queue") > 0 {
            self.shared.borrow_mut().queue = Some(self.register_shared_queue("q"));
        }
        true
    }

    fn on_tick(&mut self) {
        bump("tick");
        {
            let mut s = self.shared.borrow_mut();
            s.ticks += 1;
        }
        if self.num("tickcall") > 0 {
            let _ = call(self.get("up").unwrap(), "/tick");
        }
        let postponed = std::mem::take(&mut self.shared.borrow_mut().postponed);
        for id in postponed {
            hostcalls::set_effective_context(id).unwrap();
            hostcalls::resume_http_request().unwrap();
        }
        hostcalls::set_effective_context(self.id.max(1)).unwrap();
    }

    fn on_queue_ready(&mut self, _: u32) {
        bump("queue");
    }

    fn get_type(&self) -> Option<ContextType> {
        Some(ContextType::HttpContext)
    }

    fn create_http_context(&self, id: u32) -> Option<Box<dyn HttpContext>> {
        Some(Box::new(Http {
            id,
            copy: self.shared.borrow().value.clone(),
            mark: self.get("mark").unwrap_or("").into(),
            up: self.get("up").unwrap_or("").into(),
            own: self.num("own") > 0,
            postpone: self.num("postpone") > 0,
            cont: self.num("cont") > 0,
            shared: self.shared.clone(),
        }))
    }
}

struct Http {
    id: u32,
    /// 作った時の root のフィールドの写し
    copy: String,
    mark: String,
    up: String,
    own: bool,
    postpone: bool,
    /// 答えた後に Continue を返す（既定は Pause。SDK の例はどちらの形も在る）
    cont: bool,
    shared: Rc<RefCell<Shared>>,
}

impl Http {
    fn answer(&self) {
        let s = self.shared.borrow();
        let mut rows: Vec<(String, String)> = COUNTERS
            .iter()
            .map(|k| (format!("x-shared-{k}"), read(k)))
            .collect();
        rows.push(("x-shared-fromroot".into(), read("fromroot")));
        rows.push(("x-shared-fetched".into(), read("fetched")));
        rows.push(("x-mark".into(), self.mark.clone()));
        rows.push(("x-root-born".into(), s.born.to_string()));
        rows.push(("x-root-copy".into(), self.copy.clone()));
        rows.push(("x-root-value".into(), s.value.clone()));
        rows.push(("x-root-ticks".into(), s.ticks.to_string()));
        rows.push(("x-root-hits".into(), s.hits.to_string()));
        rows.push(("x-http-id".into(), self.id.to_string()));
        let rows = rows.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.send_http_response(200, rows, Some(b"probe"));
    }
}

impl Context for Http {
    fn on_http_call_response(&mut self, _: u32, _: usize, _: usize, _: usize) {
        bump("httpresp");
        self.answer();
    }
}

impl HttpContext for Http {
    fn on_http_request_headers(&mut self, _: usize, _: bool) -> Action {
        let queue = {
            let mut s = self.shared.borrow_mut();
            s.hits += 1;
            s.queue
        };
        if let Some(q) = queue {
            self.enqueue_shared_queue(q, Some(b"m")).unwrap();
        }
        if self.postpone {
            self.shared.borrow_mut().postponed.push(self.id);
            return Action::Pause;
        }
        if self.own {
            call(&self.up, "/own").unwrap();
            return Action::Pause;
        }
        self.answer();
        if self.cont {
            Action::Continue
        } else {
            Action::Pause
        }
    }
}

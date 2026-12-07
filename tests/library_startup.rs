//! ライブラリの起動の結果（`App::run`・`veil::serve`・`veil::serve_blocking`）を呼び出し元へ返す試験。
//!
//! 起動はプロセスで共有する状態（ログ・ハンドラの登録表・停止の印）を使い、同じプロセスで 2 回は起動できないので、
//! 場面ごとにこの試験の実行ファイルを子プロセスとして起動し、子の中で `run` を呼ぶ（`child_entry`。環境変数で場面を
//! 受け取ったときだけ動く）。
//!
//! `cargo test --test library_startup --features full,handler`（reactor は `full,epoll,handler`）。`handler` の無い
//! ビルドでは空になる。
// B-517: 起動に失敗しても `Ok(())` が返っていた（ポートが使用中・証明書が読めない等）
// B-560: 起動に失敗して `Err` が返った後も、先に起動したリスナーのワーカーと背景のスレッドが動き続けていた
// 理由付き allow: テストハーネスは同期 I/O・sleep・std::net を意図的に使う（データプレーンとは別プロセス）。
#![cfg(feature = "handler")]
#![allow(clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use veil::api::Listener;
use veil::api::{App, Config, Request};

/// 子プロセスに場面を渡す環境変数
const SCENARIO: &str = "VEIL_LIBRARY_STARTUP_SCENARIO";
/// 子プロセスが使うポート
const PORT: &str = "VEIL_LIBRARY_STARTUP_PORT";
/// 2 つ目のポート（TLS の場面の平文の待ち受け。既定の 127.0.0.1:8080 を開かないため）
const PORT2: &str = "VEIL_LIBRARY_STARTUP_PORT2";
/// 子プロセスが結果を書く行の印
const RESULT: &str = "library-startup-result: ";
/// 成功の場面で子プロセスが受けた応答の行の印
const RESPONSE: &str = "library-startup-response: ";
/// 2 回目の `run` の前に、1 回目の `run` の結果を書く行の印
const FIRST_RESULT: &str = "library-startup-first-result: ";
/// 起動に失敗した後の、先のリスナーの TCP のポートの様子（`refused` か `answered <状態行>`）を書く行の印
#[cfg(unix)]
const TCP_AFTER: &str = "library-startup-tcp-after: ";
/// UDS のリスナーのソケットファイルの有無（起動に失敗した後・止まった後）を書く行の印
#[cfg(unix)]
const SOCKET_FILE_AFTER: &str = "library-startup-socket-file-after: ";
/// 起動に失敗した後に残ったスレッド（`run` の前に無かったもの。名前を `,` で区切る）を書く行の印
#[cfg(target_os = "linux")]
const THREADS_AFTER: &str = "library-startup-threads-after: ";
/// 起動に失敗した後の、INET の待ち受けのソケットの様子を書く行の印（1 行に 1 個）
#[cfg(all(unix, feature = "http3", feature = "l4-proxy"))]
const SOCKET_AFTER: &str = "library-startup-socket-after: ";
/// 子プロセスが終わるまでの上限（起動の失敗はすぐ返る。超えたら戻らなかったものとして落とす）
const CHILD_TIMEOUT: Duration = Duration::from_secs(60);
/// 起動の失敗が「すぐ」返ったとみなす上限（子プロセスの起動・乱数の初期化・ログの初期化を含む）
const PROMPT: Duration = Duration::from_secs(20);

fn config(port: u16) -> Config {
    Config::new()
        .builder()
        .listen_cleartext(&format!("127.0.0.1:{port}"))
        .threads(1)
        .set("access_log.enabled = false")
        .expect("override")
        .build()
}

fn app(port: u16) -> App {
    App::new()
        .config(config(port))
        .without_macro_routes()
        .get("/ping", |_req: Request| async { "pong" })
}

fn env_port(name: &str) -> u16 {
    std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} is not set"))
        .parse()
        .expect("port number")
}

/// 子プロセスの入口。親が `SCENARIO` を渡したときだけ動く（普段の `cargo test` では何もしない）。
#[test]
fn child_entry() {
    let Ok(scenario) = std::env::var(SCENARIO) else {
        return;
    };
    let port = env_port(PORT);
    let result = match scenario.as_str() {
        "app_run" => app(port).run(),
        "serve" => veil::api::block_on(veil::serve(config(port))),
        "broken_tls" => {
            // 中身の壊れた PEM。ライブラリが起動の前に行う設定の検査（ファイルの有無まで）は通り、起動の途中の設定の
            // 読み込み（TLS の設定の組み立て）で失敗する
            std::fs::write(
                "cert.pem",
                "-----BEGIN CERTIFICATE-----\nnot base64 !!\n-----END CERTIFICATE-----\n",
            )
            .expect("write cert.pem");
            std::fs::write(
                "key.pem",
                "-----BEGIN PRIVATE KEY-----\nnot base64 !!\n-----END PRIVATE KEY-----\n",
            )
            .expect("write key.pem");
            let config = config(env_port(PORT2))
                .builder()
                .listen(&format!("127.0.0.1:{port}"))
                .tls("cert.pem", "key.pem")
                .build();
            veil::serve_blocking(config)
        }
        "start_stop" => {
            std::thread::spawn(move || {
                let line = request_ping(port);
                println!("{RESPONSE}{line}");
                veil::shutdown();
            });
            app(port).run()
        }
        // B-560: TCP のリスナーの後ろの UDS のリスナー（無いディレクトリ）の bind で起動が止まる。`Err` の後に、先の TCP の
        // ポートが閉じていること・サーバのスレッドが残っていないこと（Linux）を見る。アクセスログ（ライブラリの既定で有効）と
        // OpenTelemetry（送り先は閉じたポート）も有効にして、それぞれのスレッドも残らないことを見る
        #[cfg(unix)]
        "uds_after_tcp" => {
            #[cfg(target_os = "linux")]
            let before = thread_names();
            let missing = std::env::current_dir()
                .expect("current_dir")
                .join("missing")
                .join("x.sock");
            let config = Config::new()
                .builder()
                .threads(1)
                .listener(Listener::cleartext(&format!("127.0.0.1:{port}")))
                .listener(Listener::cleartext(&format!("unix:{}", missing.display())))
                .set("opentelemetry.enabled = true")
                .expect("override")
                .set(&format!(
                    "opentelemetry.endpoint = \"http://127.0.0.1:{}\"",
                    env_port(PORT2)
                ))
                .expect("override")
                .build();
            let result = App::new()
                .config(config)
                .without_macro_routes()
                .get("/ping", |_req: Request| async { "pong" })
                .run();
            println!("{TCP_AFTER}{}", tcp_after_failure(port));
            #[cfg(target_os = "linux")]
            println!("{THREADS_AFTER}{}", threads_left_after(&before).join(","));
            result
        }
        // B-560: 起動の段を分けた後も、TCP と UDS のリスナーで起動して答え、止まった後に UDS のソケットファイルを消す
        // （UDS は 1 度だけ bind し、2 本のワーカーで共有する）
        #[cfg(unix)]
        "uds_serves" => {
            let cwd = std::env::current_dir().expect("current_dir");
            let sock = cwd.join("ok.sock");
            let config = Config::new()
                .builder()
                .threads(2)
                .listener(Listener::cleartext(&format!("127.0.0.1:{port}")))
                .listener(Listener::cleartext(&format!("unix:{}", sock.display())))
                .set("access_log.enabled = false")
                .expect("override")
                .build();
            let client_sock = sock.clone();
            std::thread::spawn(move || {
                println!("{RESPONSE}tcp {}", request_ping(port));
                println!("{RESPONSE}unix {}", request_ping_unix(&client_sock));
                veil::shutdown();
            });
            let result = App::new()
                .config(config)
                .without_macro_routes()
                .get("/ping", |_req: Request| async { "pong" })
                .run();
            let exists = std::fs::symlink_metadata(&sock).is_ok();
            println!(
                "{SOCKET_FILE_AFTER}{}",
                if exists { "exists" } else { "absent" }
            );
            result
        }
        // B-560: UDS のリスナー 2 本で、2 本目（無いディレクトリ）の bind で起動が止まる。1 本目のソケットファイルが残らないこと
        #[cfg(unix)]
        "uds_after_uds" => {
            let cwd = std::env::current_dir().expect("current_dir");
            let config = Config::new()
                .builder()
                .threads(1)
                .listener(Listener::cleartext(&format!(
                    "unix:{}",
                    cwd.join("first.sock").display()
                )))
                .listener(Listener::cleartext(&format!(
                    "unix:{}",
                    cwd.join("missing").join("second.sock").display()
                )))
                .set("access_log.enabled = false")
                .expect("override")
                .build();
            let result = App::new()
                .config(config)
                .without_macro_routes()
                .get("/ping", |_req: Request| async { "pong" })
                .run();
            let exists = std::fs::symlink_metadata(cwd.join("first.sock")).is_ok();
            println!(
                "{SOCKET_FILE_AFTER}{}",
                if exists { "exists" } else { "absent" }
            );
            result
        }
        // B-560: INET の待ち受け（TLS の TCP と HTTP/3 の UDP・平文の TCP・`[[l4]]` の TCP と UDP）を bind した後に UDS の bind で
        // 起動が止まる。`Err` の後に、どのポートも閉じていること（TCP は接続が拒否され、UDP は SO_REUSEPORT の無いソケットで
        // bind できる）
        #[cfg(all(unix, feature = "http3", feature = "l4-proxy"))]
        "inet_sockets" => {
            let rcgen::CertifiedKey { cert, signing_key } =
                rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
                    .expect("self-signed certificate");
            std::fs::write("cert.pem", cert.pem()).expect("write cert.pem");
            std::fs::write("key.pem", signing_key.serialize_pem()).expect("write key.pem");
            let missing = std::env::current_dir()
                .expect("current_dir")
                .join("missing")
                .join("x.sock");
            let (cleartext, l4_tcp, l4_udp, upstream) =
                (free_port(), free_port(), free_port(), free_port());
            let toml = format!(
                r#"
[server]
threads = 2
[tls]
cert_path = "cert.pem"
key_path = "key.pem"
[access_log]
enabled = false
[[listener]]
listen = "127.0.0.1:{port}"
tls = true
http3 = true
[[listener]]
listen = "127.0.0.1:{cleartext}"
tls = false
[[listener]]
listen = "unix:{missing}"
tls = false
[[l4]]
name = "l4-tcp"
listen = "127.0.0.1:{l4_tcp}"
[[l4.upstreams]]
addr = "127.0.0.1:{upstream}"
[[l4]]
name = "l4-udp"
listen = "127.0.0.1:{l4_udp}"
protocol = "udp"
[[l4.upstreams]]
addr = "127.0.0.1:{upstream}"
"#,
                missing = missing.display()
            );
            let config = Config::from_toml_str(&toml).expect("config");
            let result = App::new()
                .config(config)
                .without_macro_routes()
                .get("/ping", |_req: Request| async { "pong" })
                .run();
            for (name, p) in [("tls", port), ("cleartext", cleartext), ("l4-tcp", l4_tcp)] {
                println!("{SOCKET_AFTER}tcp {name} {}", tcp_after_failure(p));
            }
            for (name, p) in [("http3", port), ("l4-udp", l4_udp)] {
                let state = match std::net::UdpSocket::bind(("127.0.0.1", p)) {
                    Ok(_) => "free".to_string(),
                    Err(e) => format!("held ({e})"),
                };
                println!("{SOCKET_AFTER}udp {name} {state}");
            }
            result
        }
        // 同じプロセスで 2 回目の `run`（起動に失敗した後・起動して止めた後）は、すぐに `Err` を返す（プロセスにつき 1 回。
        // B-560 で起動に失敗した後も停止の印が立つようになったが、2 回目が起動してすぐ止まる「成功」にならないこと）
        "twice_after_failure" => {
            let first = app(port).run();
            println!("{FIRST_RESULT}{}", describe(&first));
            veil::serve_blocking(config(free_port()))
        }
        "twice_after_shutdown" => {
            std::thread::spawn(move || {
                let line = request_ping(port);
                println!("{RESPONSE}{line}");
                veil::shutdown();
            });
            let first = app(port).run();
            println!("{FIRST_RESULT}{}", describe(&first));
            veil::serve_blocking(config(free_port()))
        }
        other => panic!("unknown scenario {other}"),
    };
    println!("{RESULT}{}", describe(&result));
    let _ = std::io::stdout().flush();
    // サーバが作ったスレッド（ログ・ハンドラのプール・設定の監視）を待たずに終わる
    std::process::exit(0);
}

/// `run` の結果の 1 行（`ok` か `err: <文>`）
fn describe(result: &Result<(), veil::api::Error>) -> String {
    match result {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("err: {e}"),
    }
}

/// 起動に失敗した後の TCP のポートの様子。接続が拒否されたら `refused`。5 秒の間、接続できる限り `GET /ping` を送り直し、
/// 最後まで拒否されなければ `answered <最後の状態行か誤り>` を返す（閉じるのが遅れても 5 秒以内なら `refused`）
#[cfg(unix)]
fn tcp_after_failure(port: u16) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let last = match TcpStream::connect_timeout(&addr, Duration::from_secs(1)) {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                return "refused".to_string()
            }
            Err(e) => format!("connect error: {e}"),
            Ok(mut s) => {
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = s.write_all(
                    b"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                );
                let mut response = Vec::new();
                let _ = s.read_to_end(&mut response);
                let text = String::from_utf8_lossy(&response);
                text.lines().next().unwrap_or("(no response)").to_string()
            }
        };
        if Instant::now() >= deadline {
            return format!("answered {last}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// このプロセスのスレッドの名前（`/proc/self/task/*/comm`。名前の無いスレッドは作ったスレッドの名前を継ぐ）
#[cfg(target_os = "linux")]
fn thread_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir("/proc/self/task")
        .expect("read /proc/self/task")
        .filter_map(|e| std::fs::read_to_string(e.ok()?.path().join("comm")).ok())
        .map(|s| s.trim_end().to_string())
        .collect();
    names.sort();
    names
}

/// 起動に失敗した後も残ってよいスレッド（名前と理由）。どちらもプロセスで 1 本で、起動して止めた後も残る
#[cfg(target_os = "linux")]
const THREADS_ALLOWED_TO_REMAIN: [(&str, &str); 2] = [
    (
        "logger",
        "ftlog's writer: the process-wide logger stays installed",
    ),
    (
        "veil-signal",
        "the SIGINT/SIGTERM thread of signal-hook: it also remains after a normal shutdown",
    ),
];

/// `before`（`run` の前）に無かったスレッドの名前。残ってよいもの（[`THREADS_ALLOWED_TO_REMAIN`]）だけになるまで 10 秒待つ
#[cfg(target_os = "linux")]
fn threads_left_after(before: &[String]) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut extra = thread_names();
        for name in before {
            if let Some(i) = extra.iter().position(|n| n == name) {
                extra.remove(i);
            }
        }
        if unexpected_threads(&extra).is_empty() || Instant::now() >= deadline {
            return extra;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `extra` から残ってよいスレッドを 1 本ずつ除いたもの
#[cfg(target_os = "linux")]
fn unexpected_threads(extra: &[String]) -> Vec<String> {
    let mut rest = extra.to_vec();
    for (allowed, _) in THREADS_ALLOWED_TO_REMAIN {
        if let Some(i) = rest.iter().position(|n| n == allowed) {
            rest.remove(i);
        }
    }
    rest
}

/// 待ち受けが開くまで待ってから `GET /ping` を送り、応答の状態行と本文を 1 行にして返す。
fn request_ping(port: u16) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut stream = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return format!("connect failed: {e}"),
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    if let Err(e) =
        stream.write_all(b"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    {
        return format!("write failed: {e}");
    }
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let text = String::from_utf8_lossy(&response);
    let status = text.lines().next().unwrap_or("").to_string();
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
    format!("{status} | {body}")
}

/// UDS のリスナーへ `GET /ping` を送り、`<状態行> | <本文>` を返す
#[cfg(unix)]
fn request_ping_unix(path: &std::path::Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut stream = loop {
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return format!("connect failed: {e}"),
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    if let Err(e) =
        stream.write_all(b"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    {
        return format!("write failed: {e}");
    }
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let text = String::from_utf8_lossy(&response);
    let status = text.lines().next().unwrap_or("").to_string();
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
    format!("{status} | {body}")
}

/// 子プロセスの結果
struct ChildRun {
    /// `RESULT` の行（`ok` か `err: <文>`）
    result: String,
    /// 子プロセスの標準出力と標準エラー
    output: String,
    /// 起動から終了までの時間
    elapsed: Duration,
}

impl ChildRun {
    /// `prefix` で始まる最初の行の残り
    fn line(&self, prefix: &str) -> Option<&str> {
        self.output.lines().find_map(|l| l.strip_prefix(prefix))
    }

    /// `prefix` で始まる最初の行の残り（無ければ落とす）
    fn expect_line(&self, prefix: &str, scenario: &str) -> &str {
        self.line(prefix).unwrap_or_else(|| {
            panic!(
                "scenario {scenario}: no line {prefix:?}; output:\n{}",
                self.output
            )
        })
    }
}

/// この実行ファイルを `child_entry` だけ走らせる子プロセスとして起動し、終わるまで待つ。
fn run_child(scenario: &str, port: u16, port2: u16, dir: &Path) -> ChildRun {
    let out_path = dir.join(format!("{scenario}-{port}.out"));
    let out = std::fs::File::create(&out_path).expect("create output file");
    let err = out.try_clone().expect("clone output file");
    let mut cmd = Command::new(std::env::current_exe().expect("current_exe"));
    cmd.args(["child_entry", "--exact", "--nocapture", "--test-threads=1"])
        .env(SCENARIO, scenario)
        .env(PORT, port.to_string())
        .env(PORT2, port2.to_string())
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    // 試験を回す環境の上書きを子プロセスへ持ち込まない
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("VEIL_OVERRIDE_") {
            cmd.env_remove(key);
        }
    }
    let started = Instant::now();
    let mut child = cmd.spawn().expect("spawn the test executable");
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for the child") {
            break status;
        }
        if started.elapsed() > CHILD_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "scenario {scenario}: run did not return within {CHILD_TIMEOUT:?}; output:\n{}",
                std::fs::read_to_string(&out_path).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let elapsed = started.elapsed();
    let output = std::fs::read_to_string(&out_path).unwrap_or_default();
    assert!(
        status.success(),
        "scenario {scenario}: the child exited with {status}; output:\n{output}"
    );
    let result = output
        .lines()
        .find_map(|l| l.strip_prefix(RESULT))
        .unwrap_or_else(|| panic!("scenario {scenario}: no result line; output:\n{output}"))
        .to_string();
    ChildRun {
        result,
        output,
        elapsed,
    }
}

/// 空いているポート。カーネルが外向きの接続・`bind(0)` に配る一時ポートの範囲（Linux の既定は 32768 から）より下の
/// 20000〜31999 から、プロセス番号で決めた起点で探す（閉じてから子プロセスが bind するまでの間に、並列の試験の接続に
/// 取られないように。同じ考えは tests/standalone/mod.rs の `free_port`）。
fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU32, Ordering};
    const LO: u32 = 20000;
    const SIZE: u32 = 12000;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let start = std::process::id().wrapping_mul(2_654_435_761) % SIZE;
    for _ in 0..SIZE {
        let port = (LO + (start + NEXT.fetch_add(1, Ordering::Relaxed)) % SIZE) as u16;
        // HTTP/3・`[[l4]]` の UDP にも使うので、UDP でも空いていること
        if TcpListener::bind(("127.0.0.1", port)).is_ok()
            && std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok()
        {
            return port;
        }
    }
    panic!("no free port in {LO}..{}", LO + SIZE);
}

/// 起動の途中で止まったことを示す `Err` が、すぐに返ったこと
fn assert_startup_failed(run: &ChildRun, scenario: &str, reason_in_output: &str) {
    assert!(
        run.result.starts_with("err: ") && run.result.contains("failed to start"),
        "scenario {scenario}: want a startup error, got {:?}; output:\n{}",
        run.result,
        run.output
    );
    assert!(
        run.output.contains(reason_in_output),
        "scenario {scenario}: the reason {reason_in_output:?} is not in the output:\n{}",
        run.output
    );
    assert!(
        run.elapsed < PROMPT,
        "scenario {scenario}: the error came after {:?}",
        run.elapsed
    );
    println!(
        "scenario {scenario}: {} after {:?}",
        run.result, run.elapsed
    );
}

/// ポートが使用中（SO_REUSEPORT の無い別のソケットが持っている）なら、`App::run` は `Err` を返す
#[test]
fn app_run_returns_err_when_port_is_in_use() {
    let dir = tempfile::tempdir().expect("tempdir");
    let holder = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    let port = holder.local_addr().expect("local_addr").port();
    let run = run_child("app_run", port, free_port(), dir.path());
    drop(holder);
    assert_startup_failed(&run, "app_run", "Bind error");
}

/// `veil::serve` も同じ
#[test]
fn serve_returns_err_when_port_is_in_use() {
    let dir = tempfile::tempdir().expect("tempdir");
    let holder = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    let port = holder.local_addr().expect("local_addr").port();
    let run = run_child("serve", port, free_port(), dir.path());
    drop(holder);
    assert_startup_failed(&run, "serve", "Bind error");
}

/// 起動前の検査を通り、起動の途中の読み込みで失敗する設定（壊れた証明書）でも `veil::serve_blocking` は `Err` を返す
#[test]
fn serve_blocking_returns_err_when_config_fails_to_load() {
    let dir = tempfile::tempdir().expect("tempdir");
    let run = run_child("broken_tls", free_port(), free_port(), dir.path());
    assert_startup_failed(&run, "broken_tls", "Config load error");
}

/// 起動して止めたサーバは今までどおり `Ok(())` を返す
#[test]
fn app_run_returns_ok_after_start_and_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let run = run_child("start_stop", free_port(), free_port(), dir.path());
    assert_eq!(
        run.result, "ok",
        "a server that started and stopped must return Ok; output:\n{}",
        run.output
    );
    let response = run
        .output
        .lines()
        .find_map(|l| l.strip_prefix(RESPONSE))
        .unwrap_or_else(|| panic!("no response line; output:\n{}", run.output));
    assert!(
        response.starts_with("HTTP/1.1 200") && response.ends_with("pong"),
        "unexpected response {response:?}; output:\n{}",
        run.output
    );
    println!(
        "start_stop: {response} -> {} after {:?}",
        run.result, run.elapsed
    );
}

/// B-560: 後ろのリスナー（UDS）の bind で起動が止まったら、`Err` の後に先のリスナー（TCP）のポートは閉じている
/// （以前は先のリスナーのワーカーが動き続け、`Err` の後も 200 で答えた）
#[cfg(unix)]
#[test]
fn uds_bind_failure_closes_the_earlier_tcp_listener() {
    let dir = tempfile::tempdir().expect("tempdir");
    let run = run_child("uds_after_tcp", free_port(), free_port(), dir.path());
    assert_startup_failed(&run, "uds_after_tcp", "Bind error on listener");
    let tcp = run.expect_line(TCP_AFTER, "uds_after_tcp");
    assert_eq!(
        tcp, "refused",
        "the TCP listener of the failed start still accepts connections; output:\n{}",
        run.output
    );
    println!("uds_after_tcp: the earlier TCP port is {tcp}");
}

/// B-560: 全リスナーの待ち受けを用意してからワーカーを起動するようにした後も、TCP と UDS のリスナーで起動して答え、
/// 止まった後に UDS のソケットファイルを消す
#[cfg(unix)]
#[test]
fn tcp_and_uds_listeners_serve_and_the_socket_file_is_removed_after_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let run = run_child("uds_serves", free_port(), free_port(), dir.path());
    assert_eq!(
        run.result, "ok",
        "a server that started and stopped must return Ok; output:\n{}",
        run.output
    );
    let responses: Vec<&str> = run
        .output
        .lines()
        .filter_map(|l| l.strip_prefix(RESPONSE))
        .collect();
    assert_eq!(responses.len(), 2, "responses; output:\n{}", run.output);
    for r in &responses {
        assert!(
            r.contains("HTTP/1.1 200") && r.ends_with("pong"),
            "unexpected response {r:?}; output:\n{}",
            run.output
        );
    }
    assert_eq!(
        run.expect_line(SOCKET_FILE_AFTER, "uds_serves"),
        "absent",
        "the socket file remains after the shutdown; output:\n{}",
        run.output
    );
    println!("uds_serves: {responses:?}");
}

/// B-560: UDS のリスナー 2 本の 2 本目の bind で起動が止まったら、1 本目のソケットファイルは残らない
#[cfg(unix)]
#[test]
fn uds_bind_failure_removes_the_earlier_socket_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let run = run_child("uds_after_uds", free_port(), free_port(), dir.path());
    assert_startup_failed(&run, "uds_after_uds", "Bind error on listener");
    let state = run.expect_line(SOCKET_FILE_AFTER, "uds_after_uds");
    assert_eq!(
        state, "absent",
        "the socket file of the first listener remains after the failed start; output:\n{}",
        run.output
    );
    assert!(
        std::fs::symlink_metadata(dir.path().join("first.sock")).is_err(),
        "first.sock still exists after the child exited"
    );
    println!("uds_after_uds: the first socket file is {state}");
}

/// B-560: 起動に失敗した後、サーバのスレッド（ワーカー・リロード・ヘルスチェック・キャッシュの掃除・Proxy-Wasm の tick と
/// gRPC・アクセスログ・OpenTelemetry）は残らない（`run` の前と比べる。残ってよいのは [`THREADS_ALLOWED_TO_REMAIN`] だけ）
#[cfg(target_os = "linux")]
#[test]
fn failed_start_leaves_no_server_threads() {
    let dir = tempfile::tempdir().expect("tempdir");
    let run = run_child("uds_after_tcp", free_port(), free_port(), dir.path());
    assert_startup_failed(&run, "uds_after_tcp", "Bind error on listener");
    let line = run.expect_line(THREADS_AFTER, "uds_after_tcp");
    let extra: Vec<String> = line
        .split(',')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let unexpected = unexpected_threads(&extra);
    let allowed: Vec<String> = THREADS_ALLOWED_TO_REMAIN
        .iter()
        .map(|(name, why)| format!("{name} ({why})"))
        .collect();
    assert!(
        unexpected.is_empty(),
        "threads of the failed start are still running 10 s after the error: {unexpected:?} \
         (all new threads: {extra:?}; allowed to remain: {}); output:\n{}",
        allowed.join("; "),
        run.output
    );
    println!("failed start: threads left after the error: {extra:?}");
}

/// B-560: 起動に失敗した後、bind 済みだった INET の待ち受け（TLS の TCP・HTTP/3 の UDP・平文の TCP・`[[l4]]` の TCP と UDP）は
/// 全部閉じている（起動のスレッドが bind して持っていたものは、起動の失敗で戻るときに落ちる）
#[cfg(all(unix, feature = "http3", feature = "l4-proxy"))]
#[test]
fn failed_start_closes_every_inet_socket() {
    let dir = tempfile::tempdir().expect("tempdir");
    let run = run_child("inet_sockets", free_port(), free_port(), dir.path());
    assert_startup_failed(&run, "inet_sockets", "Bind error on listener");
    let lines: Vec<&str> = run
        .output
        .lines()
        .filter_map(|l| l.strip_prefix(SOCKET_AFTER))
        .collect();
    assert_eq!(lines.len(), 5, "socket lines; output:\n{}", run.output);
    for l in &lines {
        assert!(
            l.ends_with(" refused") || l.ends_with(" free"),
            "a socket of the failed start is still open: {l}; output:\n{}",
            run.output
        );
    }
    println!("inet_sockets: {lines:?}");
}

/// 同じプロセスで 2 回目の `run` は、1 回目が起動に失敗した後も、起動して止めた後も、すぐに `Err` を返す
/// （起動してすぐ止まる `Ok` にも、止まらない待ちにもならない）
#[test]
fn second_run_in_the_same_process_is_an_error() {
    for scenario in ["twice_after_failure", "twice_after_shutdown"] {
        let dir = tempfile::tempdir().expect("tempdir");
        // 1 回目が起動に失敗する場面は、ポートを SO_REUSEPORT の無いソケットで持っておく
        let holder = (scenario == "twice_after_failure")
            .then(|| TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0"));
        let port = match &holder {
            Some(h) => h.local_addr().expect("local_addr").port(),
            None => free_port(),
        };
        let run = run_child(scenario, port, free_port(), dir.path());
        drop(holder);
        let first = run.expect_line(FIRST_RESULT, scenario);
        let want_first_ok = scenario == "twice_after_shutdown";
        assert!(
            if want_first_ok {
                first == "ok"
            } else {
                first.contains("failed to start")
            },
            "scenario {scenario}: unexpected first result {first:?}; output:\n{}",
            run.output
        );
        assert!(
            run.result.starts_with("err: ") && run.result.contains("once per process"),
            "scenario {scenario}: the second run must fail with a clear error, got {:?}; output:\n{}",
            run.result,
            run.output
        );
        assert!(
            run.elapsed < PROMPT,
            "scenario {scenario}: the second run returned after {:?}",
            run.elapsed
        );
        println!(
            "{scenario}: first {first}, second {} after {:?}",
            run.result, run.elapsed
        );
    }
}

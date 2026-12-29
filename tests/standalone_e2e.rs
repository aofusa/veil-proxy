//! 自己完結型 E2E（veil バイナリをテストごとに一時設定で起動する）。
//!
//! `tests/e2e_setup.sh` が立てる共有環境（`e2e_tests.rs`）とは別に、プロセスの起動条件
//! （環境変数・設定ファイルの差し替え・シグナル）そのものを検証したいテストをここに置く。
//! バイナリは cargo が `CARGO_BIN_EXE_veil` で渡す（`cargo test --test standalone_e2e --features full`）。
//!
//! - F-179: 環境変数 `VEIL_OVERRIDE_<n>` による設定上書き（SIGHUP 後も保たれる）
//! - F-180: 証明書の Kubernetes Secret 形式（`..data` シンボリックリンク差し替え）への追従
//! - F-188 / F-200: TLS 無しの平文専用サーバ（`[server].listen_cleartext`）、`allow_http` / `allow_h2c` /
//!   `enable_secure_redirect`、削除されたキーのエラー、HTTP/3 の検証規則
// 理由付き allow: テストハーネスは同期 I/O・sleep・std::net を意図的に使う（データプレーンとは別プロセス）。
#![allow(clippy::disallowed_methods)]

mod standalone;
// B-266〜B-277・F-285〜F-287: プロトコル間の機能の差の回帰試験
#[path = "standalone/parity_tests.rs"]
mod parity_tests;
// B-481〜B-488・F-312〜F-316: 機能 × プロトコルの網羅性の確認で見つけた差分の回帰試験
#[path = "standalone/protocol_parity_tests.rs"]
mod protocol_parity_tests;
// feat/beat-nginx: 機能 × プロトコルのマトリックス（HTTP/1.1 平文・TLS・h2c・HTTP/2・HTTP/3）
#[cfg(all(
    feature = "compression",
    feature = "cache",
    feature = "metrics",
    feature = "wasm"
))]
#[path = "standalone/matrix_tests.rs"]
mod matrix_tests;
// F-322: HTTP/1.1 のパイプラインの応答をまとめて送る経路
#[path = "standalone/pipeline_tests.rs"]
mod pipeline_tests;

// B-497: 忙しいワーカーへ多数の接続が一度に来たときの受理
#[path = "standalone/accept_burst_tests.rs"]
mod accept_burst_tests;

// B-781: IP・CIDR の一覧の項目は、検査を通ったら適用される
#[path = "standalone/ip_list_tests.rs"]
mod ip_list_tests;

// B-507: INET のリスナーを特権の降格の前に bind する・bind の失敗は起動の失敗
#[path = "standalone/privilege_tests.rs"]
mod privilege_tests;

// B-524: HTTP/3 のワーカーの UDP ソケット（SO_REUSEPORT のグループ）の数が変わるとき
#[path = "standalone/http3_group_tests.rs"]
mod http3_group_tests;

// B-518: 停止のとき `[[l4]]` のスレッドを join し、開いている TCP の接続を停止の猶予の期限まで待つ
#[path = "standalone/l4_shutdown_tests.rs"]
mod l4_shutdown_tests;

// B-774: L4 の TLS 終端の中継で、片側だけが続けて送る
#[path = "standalone/l4_tls_relay_tests.rs"]
mod l4_tls_relay_tests;

// B-859: L4 の UDP の中継で、1 つの送り手が送り続ける間、別のセッションが進む
#[cfg(all(unix, feature = "l4-proxy"))]
#[path = "standalone/b859_udp_relay_tests.rs"]
mod b859_udp_relay_tests;

// B-510・B-511・B-521: 管理 API の応答の長さ・証明書の再読み込み（SIGHUP・管理 API）・アクセスログの status
#[path = "standalone/admin_reload_tests.rs"]
mod admin_reload_tests;

// B-516: 組み立てられないルートは `veil -t`・起動・リロードの誤り（要求を後ろのルートへ流さない）
#[path = "standalone/route_build_tests.rs"]
mod route_build_tests;

// B-494・B-570: プロキシのキャッシュのストアはルートの `max_memory_size` ごと・上限は入れるときに守る・`disk_path` は警告
#[path = "standalone/cache_store_tests.rs"]
mod cache_store_tests;

// B-522: File のルートの `path` のシンボリックリンクを付け替えてリロードすると、新しい先を配信する
#[cfg(unix)]
#[path = "standalone/static_root_reload_tests.rs"]
mod static_root_reload_tests;

// B-550・B-551: 本文を待たずに中継を始める要求は下見で検査したルートで中継する・疑似ヘッダの名前の header 条件は誤り・
// 重み付き分割は下見でも引く
#[path = "standalone/route_preview_tests.rs"]
mod route_preview_tests;

// F-329: Proxy-Wasm のコールバックが要求ごとに 1 回ずつ（続けて呼ぶ経路・段ごとに呼ぶ経路、全プロトコル）
#[cfg(feature = "wasm")]
#[path = "standalone/wasm_chain_tests.rs"]
mod wasm_chain_tests;

// F-336: Proxy-Wasm のログの段から見える応答のステータス・ローカル応答のヘッダ・クライアントのアドレス（全プロトコル）
#[cfg(feature = "wasm")]
#[path = "standalone/wasm_on_log_tests.rs"]
mod wasm_on_log_tests;

// B-758: Proxy-Wasm の応答ヘッダの段の `end_of_stream` と、応答の本文を待つ Pause（全プロトコル）
#[cfg(feature = "wasm")]
#[path = "standalone/wasm_response_eos_tests.rs"]
mod wasm_response_eos_tests;

// B-562・B-563・B-564: Proxy-Wasm の接続のアドレス・要求の大きさ・応答の出どころの属性（全プロトコル）
#[cfg(feature = "wasm")]
#[path = "standalone/wasm_attribute_tests.rs"]
mod wasm_attribute_tests;

// B-746: Proxy-Wasm のフィルタが書いた枠付け・接続のヘッダと値（全プロトコル）
#[cfg(feature = "wasm")]
#[path = "standalone/wasm_framing_tests.rs"]
mod wasm_framing_tests;

// B-851: 上流の早い応答（本文の途中で 413・401 を返して閉じる）
#[cfg(unix)]
#[path = "standalone/b851_tests.rs"]
mod b851_tests;

// B-885・B-928: HTTP/2 の下流の本文を溜める経路の、上流への書き込み（早い応答・期限）
#[cfg(all(unix, feature = "http2"))]
#[path = "standalone/b885_tests.rs"]
mod b885_tests;

// B-886: HTTP/2 の下流の本文を流す経路の、上流への書き込みの期限
#[cfg(unix)]
#[path = "standalone/b886_tests.rs"]
mod b886_tests;

// B-911: 上りの本文の途中の早い応答・切断に、書き込みの失敗を待たずに気づく
#[cfg(unix)]
#[path = "standalone/b911_tests.rs"]
mod b911_tests;

// B-884: 上流の 1xx を HTTP/2 の下流へ最終の応答として返さない
#[cfg(unix)]
#[path = "standalone/b884_tests.rs"]
mod b884_tests;

// B-896: 頼んでいない 101 を HTTP/1.1 の下流へ返さず、上流の接続を使い回さない
#[cfg(unix)]
#[path = "standalone/b896_tests.rs"]
mod b896_tests;

// B-901: HTTP/3 の下流 → 黙った上流の応答の期限
#[cfg(all(unix, feature = "http3"))]
#[path = "standalone/b901_h3_upstream_silent_tests.rs"]
mod b901_h3_upstream_silent_tests;

// 素の HTTP/2 のクライアントと、時間・メモリを測る試験の共有の道具（b893_・f408_）
#[cfg(all(unix, feature = "http2"))]
#[path = "standalone/h2_raw_client.rs"]
mod h2_raw_client;

// B-893: HTTP/2・HTTP/3 の静的配信が大きいファイルを丸ごと読む（RSS は /proc を読むので Linux だけ）
#[cfg(all(target_os = "linux", feature = "http2"))]
#[path = "standalone/b893_static_large_file_tests.rs"]
mod b893_static_large_file_tests;

// F-408: HTTP/2 の静的配信が大きいファイルを塊で読んで送る（全 unix。/proc を読む試験はファイルの中で Linux に限る）
#[cfg(all(unix, feature = "http2"))]
#[path = "standalone/f408_h2_static_streaming_tests.rs"]
mod f408_h2_static_streaming_tests;

// F-408: HTTP/3 の静的配信も同じ（道具と、プロトコルによらない確かめは上のモジュールの物を使う）
#[cfg(all(unix, feature = "http2", feature = "http3"))]
#[path = "standalone/f408_h3_static_streaming_tests.rs"]
mod f408_h3_static_streaming_tests;

// B-941: CONNECT の形ごとに、応答と上流へ届く要求を見る
#[cfg(all(unix, feature = "http2"))]
#[path = "standalone/b941_connect_tests.rs"]
mod b941_connect_tests;

// B-950: Proxy-Wasm の http_call（全体の期限・応答の量の上限・待つ間のワーカー・上流の TLS の設定とホスト名）
#[cfg(feature = "wasm")]
#[path = "standalone/b950_http_call_tests.rs"]
mod b950_http_call_tests;

// F-425: instance_reuse のインスタンスを処理中の要求で共有する（http_call を待つ間・トラップの及ぶ範囲・切れた接続）
#[cfg(feature = "wasm")]
#[path = "standalone/f425_resident_tests.rs"]
mod f425_resident_tests;
#[cfg(feature = "wasm")]
#[path = "standalone/f425_startup_tests.rs"]
mod f425_startup_tests;

// B-1067: 重いコールバックが譲る間に、同じワーカーの Wasm を使わない要求が進む
#[cfg(feature = "wasm")]
#[path = "standalone/b1067_wasm_yield_io_tests.rs"]
mod b1067_wasm_yield_io_tests;

// B-966: root のコンテキストが出す呼び出しと、root へ届くコールバック（フィルタを rustup の wasm32 のターゲットで組み立てる）
#[cfg(all(feature = "wasm", target_os = "linux"))]
#[path = "standalone/b966_root_callbacks_tests.rs"]
mod b966_root_callbacks_tests;

// B-997: 公式の C++ SDK で組んだフィルタ（組んだモジュールを `tests/fixtures/wasm` に置く）
#[cfg(feature = "wasm")]
#[path = "standalone/b997_cpp_sdk_tests.rs"]
mod b997_cpp_sdk_tests;

// B-1014: 空の値を渡すとき、ゲストの確保関数を呼ばない
#[cfg(feature = "wasm")]
#[path = "standalone/b1014_empty_value_tests.rs"]
mod b1014_empty_value_tests;

// B-975: 公式の Go で組んだ Go の SDK のフィルタ（`go` で組み立てる）
#[cfg(all(feature = "wasm", target_os = "linux"))]
#[path = "standalone/b975_go_sdk_tests.rs"]
mod b975_go_sdk_tests;

// B-936: 本文を返さない応答のために 64 KiB 超〜256 KiB のファイルを丸ごと読まない（読んだ量は /proc を読むので Linux だけ）
#[cfg(all(target_os = "linux", feature = "http2"))]
#[path = "standalone/b936_static_band_tests.rs"]
mod b936_static_band_tests;

// B-926: HTTP/2 の受信の接続ウィンドウは設定の値まで補充する
#[cfg(all(unix, feature = "http2"))]
#[path = "standalone/b926_h2_conn_window_tests.rs"]
mod b926_h2_conn_window_tests;

// B-1038: HTTP/2 の要求の本文は、上流が受け取らない間、受信ウィンドウの分までしか受け取らない
#[cfg(all(unix, feature = "http2"))]
#[path = "standalone/b1038_h2_upload_backpressure_tests.rs"]
mod b1038_h2_upload_backpressure_tests;

// B-1266〜B-1269: 中継と静的配信の「圧縮してよい応答」（206・no-transform・ETag・deflate）
#[cfg(all(feature = "compression", feature = "http2"))]
#[path = "standalone/b1266_compression_eligibility_tests.rs"]
mod b1266_compression_eligibility_tests;

// B-1234: 圧縮する中継が、応答を読まない 1 接続のために持つメモリ（RSS は /proc を読むので Linux だけ）
#[cfg(all(target_os = "linux", feature = "compression", feature = "http2"))]
#[path = "standalone/b1234_compress_memory_bound_tests.rs"]
mod b1234_compress_memory_bound_tests;

// B-1353: 普通の GET への HTTP/2 の上流の応答は、決まった量を超えたら溜めずに流す
#[cfg(all(unix, feature = "compression", feature = "http2"))]
#[path = "standalone/b1353_h2_upstream_get_tests.rs"]
mod b1353_h2_upstream_get_tests;

// B-1354: HTTP/2 の上流の少しずつ届く応答（SSE・gRPC の server streaming）は、集め終わる前に届ける
#[cfg(all(unix, feature = "compression", feature = "grpc", feature = "http2"))]
#[path = "standalone/b1354_h2_upstream_progressive_tests.rs"]
mod b1354_h2_upstream_progressive_tests;

// B-1363: HTTP/2 の上流の応答を流す道は、届いている断片をまとめて 1 回で下流へ書く（上流の偽物は b1353_ の台も使う）
#[cfg(all(unix, feature = "compression", feature = "http2"))]
#[path = "standalone/b1363_open_response_relay_tests.rs"]
mod b1363_open_response_relay_tests;

// B-598: HTTP/1.0 の要求への応答に Transfer-Encoding を付けない（HTTP/2 の上流の偽物は b1354_ の台を使う）
#[cfg(all(unix, feature = "compression", feature = "grpc", feature = "http2"))]
#[path = "standalone/b598_http10_framing_tests.rs"]
mod b598_http10_framing_tests;

use standalone::*;
use std::time::Duration;

// ===================== F-179 =====================

/// 環境変数で listen を上書きして起動し、SIGHUP で設定ファイルを読み直しても上書きが保たれる。
#[test]
fn f179_env_override_listen_and_survives_sighup() {
    let dir = tempfile::tempdir().unwrap();
    let www = dir.path().join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("index.html"), "v1").unwrap();

    let file_port = free_port();
    let env_port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{file_port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
"#,
        www = tp(&www),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, &config).unwrap();

    let veil = VeilProcess::spawn(
        &cfg_path,
        &[(
            "VEIL_OVERRIDE_1",
            format!(r#"server.listen_cleartext = "127.0.0.1:{env_port}""#).as_str(),
        )],
        &[],
    );
    assert!(
        wait_for_port(env_port, Duration::from_secs(20)),
        "veil did not listen on the env-overridden port; log:\n{}",
        veil.log()
    );
    let resp = http1_get(env_port, "/index.html").expect("request on overridden port");
    assert_eq!(resp.status, 200, "{:?}", resp);
    assert_eq!(resp.body, b"v1");
    assert!(
        http1_get(file_port, "/index.html").is_err(),
        "the TOML port must not be bound when overridden"
    );

    // 設定ファイルのルートを変えて SIGHUP。listen の上書きは保たれ、ルートの変更は反映される。
    // Windows に SIGHUP は無い。
    #[cfg(unix)]
    reload_keeps_env_override(&veil, &dir, &cfg_path, &config, &www, env_port);
}

#[cfg(unix)]
fn reload_keeps_env_override(
    veil: &VeilProcess,
    dir: &tempfile::TempDir,
    cfg_path: &std::path::Path,
    config: &str,
    www: &std::path::Path,
    env_port: u16,
) {
    let www2 = dir.path().join("www2");
    std::fs::create_dir_all(&www2).unwrap();
    std::fs::write(www2.join("index.html"), "v2").unwrap();
    std::fs::write(cfg_path, config.replace(&tp(www), &tp(&www2))).unwrap();
    veil.sighup();
    let ok = wait_until(Duration::from_secs(10), || {
        http1_get(env_port, "/index.html")
            .map(|r| r.body == b"v2")
            .unwrap_or(false)
    });
    assert!(ok, "reload not applied; log:\n{}", veil.log());
}

// ===================== B-383 =====================

/// 応答ヘッダに `x-b383: 1` を足す Proxy-Wasm モジュール（WAT）
#[cfg(all(unix, feature = "wasm"))]
const B383_HEADER_ADDER: &str = r#"
(module
  (import "env" "proxy_add_header_map_value"
    (func $add (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 16) "x-b383")
  (data (i32.const 32) "1")
  (global $bump (mut i32) (i32.const 65536))
  (func (export "proxy_on_memory_allocate") (param $size i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $size)))
    (local.get $p))
  (func (export "proxy_on_response_headers") (param $ctx i32) (param $n i32) (param $eos i32) (result i32)
    (drop (call $add (i32.const 2) (i32.const 16) (i32.const 6) (i32.const 32) (i32.const 1)))
    (i32.const 0))
)
"#;

/// B-383: SIGHUP のリロードで足した WASM のモジュール・ルートのフィルタが走る（以前は起動時のエンジンを使い続け、
/// 起動時に `[wasm]` が無ければ足したフィルタは黙って飛ばされていた）。モジュールを並べたまま `[wasm]` を消す
/// リロードは断られ、前の設定（フィルタ有り）のまま動く。
#[cfg(all(unix, feature = "wasm"))]
#[test]
fn b383_wasm_filter_added_by_reload_runs() {
    let dir = tempfile::tempdir().unwrap();
    let wat = dir.path().join("adder.wat");
    std::fs::write(&wat, B383_HEADER_ADDER).unwrap();
    let (up, _seen) =
        standalone::parity::spawn_recording_upstream(|_| (200, String::new(), b"up".to_vec()));
    let port = free_port();
    let base = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
"#
    );
    let route = |modules: &str| {
        format!(
            r#"
[[route]]
{modules}
[route.conditions]
path = "/"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/"
"#
        )
    };
    let wasm = format!(
        r#"
[wasm]
enabled = true
[[wasm.modules]]
name = "adder"
path = "{wat}"
[wasm.modules.capabilities]
allow_response_headers_read = true
allow_response_headers_write = true
"#,
        wat = tp(&wat)
    );
    // 起動時は [wasm] も無い
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, format!("{base}{}", route(""))).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    let r = http1_get(port, "/x").expect("request before reload");
    assert_eq!(r.status, 200, "{:?}", r);
    assert_eq!(r.header("x-b383"), None);

    // [wasm] とルートのフィルタを足してリロード
    std::fs::write(
        &cfg_path,
        format!("{base}{wasm}{}", route(r#"modules = ["adder"]"#)),
    )
    .unwrap();
    veil.sighup();
    let ok = wait_until(Duration::from_secs(10), || {
        http1_get(port, "/x")
            .map(|r| r.status == 200 && r.header("x-b383") == Some("1"))
            .unwrap_or(false)
    });
    assert!(
        ok,
        "filter added by reload did not run; log:\n{}",
        veil.log()
    );

    // フィルタを並べたまま [wasm] を消したリロードは断られ、フィルタは走り続ける
    std::fs::write(
        &cfg_path,
        format!("{base}{}", route(r#"modules = ["adder"]"#)),
    )
    .unwrap();
    veil.sighup();
    let rejected = wait_until(Duration::from_secs(10), || {
        veil.log()
            .contains("lists WASM modules but [wasm] is not enabled")
    });
    assert!(rejected, "reload was not rejected; log:\n{}", veil.log());
    let r = http1_get(port, "/x").expect("request after rejected reload");
    assert_eq!(r.header("x-b383"), Some("1"), "{:?}", r);
}

// ===================== B-404 =====================

/// B-404: seccomp（strict）を掛けた後の SIGHUP のリロードは、WASM のモジュールをネイティブのコードへコンパイルし直さない
/// （`mprotect(PROT_EXEC)` が拒否され、プロセスごと落ちていた）。`[wasm]` もファイルも同じなら起動時のエンジンを使い続けて
/// 他の変更を反映し、`[wasm]` が変わったリロードは断って前の設定のまま動く。`interpreter = true`（Pulley）なら作り直せる。
#[cfg(all(target_os = "linux", feature = "wasm"))]
#[test]
fn b404_reload_under_seccomp_keeps_compiled_wasm() {
    let dir = tempfile::tempdir().unwrap();
    let wat = dir.path().join("adder.wat");
    std::fs::write(&wat, B383_HEADER_ADDER).unwrap();
    let www = dir.path().join("www");
    std::fs::create_dir(&www).unwrap();
    std::fs::write(www.join("a.txt"), "static").unwrap();
    let (up, _seen) =
        standalone::parity::spawn_recording_upstream(|_| (200, String::new(), b"up".to_vec()));
    let port = free_port();
    let config = |wasm_extra: &str, static_prefix: Option<&str>| {
        let static_route = static_prefix
            .map(|p| {
                format!(
                    r#"
[[route]]
[route.conditions]
path = "/{p}/*"
[route.action]
type = "File"
path = "{www}"
"#,
                    www = tp(&www)
                )
            })
            .unwrap_or_default();
        format!(
            r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
[security]
enable_seccomp = true
seccomp_mode = "strict"
[wasm]
enabled = true
{wasm_extra}
[[wasm.modules]]
name = "adder"
path = "{wat}"
[wasm.modules.capabilities]
allow_response_headers_read = true
allow_response_headers_write = true
{static_route}
[[route]]
modules = ["adder"]
[route.conditions]
path = "/"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{up}/"
"#,
            wat = tp(&wat)
        )
    };
    let filtered = || {
        http1_get(port, "/x")
            .map(|r| r.status == 200 && r.header("x-b383") == Some("1"))
            .unwrap_or(false)
    };
    let served = |prefix: &str| {
        http1_get(port, &format!("/{prefix}/a.txt"))
            .map(|r| r.status == 200 && r.body == b"static")
            .unwrap_or(false)
    };
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config("", None)).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(wait_for_port(port, WASM_STARTUP), "{}", veil.log());
    assert!(
        filtered(),
        "filter did not run at startup; log:\n{}",
        veil.log()
    );

    // `[wasm]` は同じでルートを足したリロード: 反映され、フィルタも走り続ける（プロセスは落ちない）
    std::fs::write(&cfg_path, config("", Some("s1"))).unwrap();
    veil.sighup();
    assert!(
        wait_until(Duration::from_secs(10), || served("s1")),
        "reload with the same [wasm] was not applied; log:\n{}",
        veil.log()
    );
    assert!(filtered(), "filter lost after reload; log:\n{}", veil.log());

    // `[wasm]` を変えたリロード: 断られ、前の設定（フィルタ有り・s1 有り）のまま
    std::fs::write(
        &cfg_path,
        config("[wasm.defaults]\nmax_execution_time_ms = 50", Some("s2")),
    )
    .unwrap();
    veil.sighup();
    assert!(
        wait_until(Duration::from_secs(10), || veil
            .log()
            .contains("seccomp forbids executable memory")),
        "reload changing [wasm] was not rejected; log:\n{}",
        veil.log()
    );
    assert!(
        filtered(),
        "filter lost after rejected reload; log:\n{}",
        veil.log()
    );
    assert!(served("s1"), "previous routes lost; log:\n{}", veil.log());
    assert!(
        !served("s2"),
        "rejected routes applied; log:\n{}",
        veil.log()
    );

    // Pulley へ切り替えるリロード: 実行可能なメモリが要らないので作り直せる
    std::fs::write(&cfg_path, config("interpreter = true", Some("s3"))).unwrap();
    veil.sighup();
    assert!(
        wait_until(Duration::from_secs(20), || served("s3")),
        "reload switching to the interpreter was not applied; log:\n{}",
        veil.log()
    );
    assert!(
        filtered(),
        "filter did not run on the interpreter; log:\n{}",
        veil.log()
    );
}

/// 環境変数で `route.0.action.path` のような配列添字つきのパスも上書きできる。
/// CLI の `--override` は環境変数より優先される。
#[test]
fn f179_env_override_array_index_and_cli_priority() {
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in [("a", "A"), ("b", "B"), ("c", "C")] {
        let d = dir.path().join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("index.html"), body).unwrap();
    }
    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{a}"
"#,
        a = tp(&dir.path().join("a")),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, &config).unwrap();

    let b = tp(&dir.path().join("b"));
    let c = tp(&dir.path().join("c"));
    let env_value = format!(r#"route.0.action.path = "{b}""#);
    let cli_value = format!(r#"route.0.action.path = "{c}""#);

    // 環境変数だけ → B
    {
        let veil = VeilProcess::spawn(&cfg_path, &[("VEIL_OVERRIDE_7", env_value.as_str())], &[]);
        assert!(
            wait_for_port(port, Duration::from_secs(20)),
            "{}",
            veil.log()
        );
        let resp = http1_get(port, "/index.html").unwrap();
        assert_eq!(resp.body, b"B", "{}", veil.log());
    }
    assert!(wait_until(Duration::from_secs(10), || http1_get(port, "/").is_err()));
    // 環境変数 + CLI → CLI（C）が勝つ
    {
        let veil = VeilProcess::spawn(
            &cfg_path,
            &[("VEIL_OVERRIDE_7", env_value.as_str())],
            &["--override", cli_value.as_str()],
        );
        assert!(
            wait_for_port(port, Duration::from_secs(20)),
            "{}",
            veil.log()
        );
        let resp = http1_get(port, "/index.html").unwrap();
        assert_eq!(resp.body, b"C", "{}", veil.log());
    }
}

/// 不正な名前の環境変数は起動エラーになる（黙って無視しない）。
#[test]
fn f179_env_override_bad_name_fails_startup() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, "[server]\nlisten = \"127.0.0.1:1\"\n").unwrap();
    let out = std::process::Command::new(veil_bin())
        .arg("-c")
        .arg(&cfg_path)
        .arg("-t")
        .env("VEIL_OVERRIDE_X", "server.threads = 1")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("VEIL_OVERRIDE_X"), "{}", stderr);
}

// ===================== F-180 =====================

/// Kubernetes Secret のボリューム形式（`tls.crt -> ..data/tls.crt`、`..data -> ..<timestamp>`）で
/// 証明書を渡し、`..data` を付け替えると `auto_reload` で新しい証明書に替わる。
#[cfg(unix)]
#[test]
fn f180_k8s_secret_symlink_swap_reloads_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("secret");
    let v1 = secret.join("..2026_10_12_01");
    let v2 = secret.join("..2026_10_12_02");
    std::fs::create_dir_all(&v1).unwrap();
    std::fs::create_dir_all(&v2).unwrap();
    write_self_signed_named(&v1, "tls.crt", "tls.key", "v1.example");
    write_self_signed_named(&v2, "tls.crt", "tls.key", "v2.example");
    let data = secret.join("..data");
    std::os::unix::fs::symlink("..2026_10_12_01", &data).unwrap();
    std::os::unix::fs::symlink("..data/tls.crt", secret.join("tls.crt")).unwrap();
    std::os::unix::fs::symlink("..data/tls.key", secret.join("tls.key")).unwrap();

    let www = dir.path().join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("index.html"), "ok").unwrap();
    let port = free_port();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{port}"
threads = 1
[tls]
cert_path = "{secret}/tls.crt"
key_path = "{secret}/tls.key"
auto_reload = true
reload_interval_secs = 1
[logging]
level = "info"
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
"#,
        secret = tp(&secret),
        www = tp(&www),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );

    let first = tls_peer_cert(port, "localhost").expect("handshake");
    let v1_der = pem_to_der(&std::fs::read_to_string(v1.join("tls.crt")).unwrap());
    let v2_der = pem_to_der(&std::fs::read_to_string(v2.join("tls.crt")).unwrap());
    assert_eq!(first, v1_der);

    // kubelet と同じ手順（一時リンク → rename）で付け替える。
    let tmp = secret.join("..data_tmp");
    std::os::unix::fs::symlink("..2026_10_12_02", &tmp).unwrap();
    std::fs::rename(&tmp, &data).unwrap();

    let ok = wait_until(Duration::from_secs(15), || {
        tls_peer_cert(port, "localhost")
            .map(|c| c == v2_der)
            .unwrap_or(false)
    });
    if !ok {
        let last = tls_peer_cert(port, "localhost").map(|c| c == v1_der);
        veil.terminate(Duration::from_secs(10));
        panic!(
            "certificate was not reloaded (still v1: {:?}); log:\n{}",
            last,
            veil.log()
        );
    }
}

#[cfg(unix)]
fn pem_to_der(pem: &str) -> Vec<u8> {
    use rustls::pki_types::pem::PemObject;
    rustls::pki_types::CertificateDer::from_pem_slice(pem.as_bytes())
        .unwrap()
        .as_ref()
        .to_vec()
}

// ===================== F-188（本体側の小改修） =====================

/// 平文専用サーバの設定（`listen_cleartext` のみ・`[tls]` 無し）を書き出して起動する。
fn spawn_cleartext(dir: &std::path::Path, port: u16, server_extra: &str) -> VeilProcess {
    let www = dir.join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("index.html"), "plain").unwrap();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
threads = 1
{server_extra}
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
"#,
        www = tp(&www)
    );
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    veil
}

/// `[tls]` を省略した平文専用サーバ（`listen_cleartext` のみ）で、同じポートに
/// 平文 HTTP/1.1 と h2c（prior knowledge）の両方が来ても処理できる。
#[test]
fn f188_plaintext_only_server_without_tls_serves_http1_and_h2c() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let veil = spawn_cleartext(dir.path(), port, "enable_secure_redirect = false");

    let resp = http1_get(port, "/index.html").expect("plain HTTP/1.1");
    assert_eq!(resp.status, 200, "{}", veil.log());
    assert_eq!(resp.text(), "plain");
    assert!(resp
        .header("content-type")
        .unwrap_or("")
        .starts_with("text/html"));

    let (status, body) = h2c_get(port, "/index.html");
    assert_eq!(status, 200);
    assert_eq!(body, b"plain");
}

/// B-430: ディレクトリへの要求で返す index がルートの外を指すシンボリックリンクなら、どのプロトコルでも返さない
/// （以前は HTTP/1.1 だけ、index の解決が canonicalize に回ると封じ込めの検査無しで返し得た）
#[cfg(unix)]
#[test]
fn b430_index_symlink_outside_root_is_not_served() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let secret = dir.path().join("secret.txt");
    std::fs::write(&secret, "top-secret").unwrap();
    let d = dir.path().join("www").join("d");
    std::fs::create_dir_all(&d).unwrap();
    std::os::unix::fs::symlink(&secret, d.join("index.html")).unwrap();
    let veil = spawn_cleartext(dir.path(), port, "enable_secure_redirect = false");

    let resp = http1_get(port, "/d/").expect("plain HTTP/1.1");
    assert_ne!(resp.status, 200, "{}", veil.log());
    assert!(!resp.text().contains("top-secret"));
    let (status, body) = h2c_get(port, "/d/");
    assert_ne!(status, 200);
    assert!(!String::from_utf8_lossy(&body).contains("top-secret"));
    // ルートの中の index は従来どおり返す
    let resp = http1_get(port, "/").expect("plain HTTP/1.1");
    assert_eq!(resp.status, 200, "{}", veil.log());
}

/// B-431: リロードで足した入れ子の File のルート（dirfd を登録していない）の下は、外側のルートの dirfd で開かない。
/// 内側のルートの外（外側のルートだけが配る場所）を指す相対シンボリックリンクは返さない
#[cfg(unix)]
#[test]
fn b431_nested_root_added_by_reload_keeps_its_containment() {
    let dir = tempfile::tempdir().unwrap();
    let srv = dir.path().join("srv");
    std::fs::create_dir_all(srv.join("public")).unwrap();
    std::fs::create_dir_all(srv.join("private")).unwrap();
    std::fs::write(srv.join("private/secret.txt"), "top-secret").unwrap();
    std::fs::write(srv.join("public/hello.txt"), "hello").unwrap();
    std::os::unix::fs::symlink("../private", srv.join("public/shared")).unwrap();
    let port = free_port();
    let base = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/internal/*"
source_ip = ["192.0.2.1"]
[route.action]
type = "File"
path = "{srv}"
"#,
        srv = tp(&srv)
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, &base).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    std::fs::write(
        &cfg_path,
        format!(
            r#"{base}
[[route]]
[route.conditions]
path = "/pub/*"
[route.action]
type = "File"
path = "{public}"
"#,
            public = tp(&srv.join("public"))
        ),
    )
    .unwrap();
    veil.sighup();
    let ok = wait_until(Duration::from_secs(10), || {
        http1_get(port, "/pub/hello.txt")
            .map(|r| r.status == 200)
            .unwrap_or(false)
    });
    assert!(
        ok,
        "route added by reload is not served; log:\n{}",
        veil.log()
    );

    let resp = http1_get(port, "/pub/shared/secret.txt").expect("plain HTTP/1.1");
    assert_ne!(resp.status, 200, "{}", veil.log());
    assert!(!resp.text().contains("top-secret"));
    let (status, body) = h2c_get(port, "/pub/shared/secret.txt");
    assert_ne!(status, 200);
    assert!(!String::from_utf8_lossy(&body).contains("top-secret"));
}

/// B-122: 平文リスナーは接続してから最初のバイトが届くまで待つ（以前は 200ms で打ち切り、HTTP/1.1 の
/// クライアントへ HTTP/2 の GOAWAY を返していた）。最初の断片が判別に足りなくても続きを待ち、
/// 何も送らずに閉じた接続（TCP のヘルスチェック）は WARN を出さずに閉じる。
#[test]
fn b122_cleartext_waits_for_late_and_fragmented_first_bytes() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let veil = spawn_cleartext(dir.path(), port, "enable_secure_redirect = false");

    let get = |chunks: &[(&[u8], u64)]| -> String {
        let mut s = connect(port).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        for (bytes, delay_ms) in chunks {
            std::thread::sleep(Duration::from_millis(*delay_ms));
            s.write_all(bytes).unwrap();
        }
        let mut buf = [0u8; 512];
        let n = s.read(&mut buf).unwrap_or(0);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    };
    let req: &[u8] = b"GET /index.html HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";

    // 接続後 1 秒たってから要求を送る（ブラウザの事前接続・接続プール）
    let resp = get(&[(req, 1000)]);
    assert!(
        resp.starts_with("HTTP/1.1 200"),
        "late request: {resp:?}\n{}",
        veil.log()
    );
    // 判別に足りない断片（3 バイト）のあとに続き
    let resp = get(&[(&req[..3], 0), (&req[3..], 50)]);
    assert!(
        resp.starts_with("HTTP/1.1 200"),
        "fragmented request: {resp:?}\n{}",
        veil.log()
    );

    // 何も送らずに閉じる接続（TCP のヘルスチェック）を繰り返しても、その後の要求は通り WARN も出ない
    for _ in 0..5 {
        drop(connect(port).unwrap());
    }
    let resp = http1_get(port, "/index.html").expect("plain HTTP/1.1 after empty connections");
    assert_eq!(resp.status, 200, "{}", veil.log());
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !veil.log().contains("Unknown protocol"),
        "empty connections must not be logged as unknown protocol:\n{}",
        veil.log()
    );
}

/// B-123: HTTP/2 の要求本文を読み捨てる経路（上流に繋がらず 502 を返す等）でも、消費のたびに
/// メインループを起こして recv ウィンドウを補充する。以前は補充されず、接続の初期ウィンドウ（1MiB）を
/// 超える本文を送るクライアントが止まったまま応答が返らなかった（reactor で必ず固まる）。
#[test]
fn b123_h2c_large_body_to_failing_upstream_gets_502() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    // 誰も listen していないポート（接続は拒否される）
    let dead = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/up"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{dead}"
"#
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    for _ in 0..2 {
        let status = h2c_post(port, "/up", 3 * 1024 * 1024, Duration::from_secs(20));
        assert_eq!(status, Some(502), "{}", veil.log());
    }
}

/// F-200: `allow_http = false` は平文 HTTP/1.1 を 426 で拒否し、h2c は受ける。
#[test]
fn f200_allow_http_false_rejects_http1_with_426_but_serves_h2c() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let veil = spawn_cleartext(
        dir.path(),
        port,
        "enable_secure_redirect = false\nallow_http = false",
    );
    let resp = http1_get(port, "/index.html").expect("HTTP/1.1 is answered with 426");
    assert_eq!(resp.status, 426, "{}", veil.log());
    let (status, body) = h2c_get(port, "/index.html");
    assert_eq!(status, 200);
    assert_eq!(body, b"plain");
}

/// F-200: `allow_h2c = false` は h2c を拒否し、平文 HTTP/1.1 は受ける。
#[test]
fn f200_allow_h2c_false_rejects_h2c_but_serves_http1() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let veil = spawn_cleartext(
        dir.path(),
        port,
        "enable_secure_redirect = false\nallow_h2c = false",
    );
    let resp = http1_get(port, "/index.html").expect("plain HTTP/1.1");
    assert_eq!(resp.status, 200, "{}", veil.log());
    assert_eq!(resp.text(), "plain");
    let rejected = std::panic::catch_unwind(|| h2c_get(port, "/index.html"));
    assert!(
        rejected.is_err(),
        "h2c must be rejected when allow_h2c = false"
    );
}

/// F-200: `enable_secure_redirect = true`（要 `listen`）なら平文の HTTP/1.1・h2c とも
/// `https://<Host>:<listen のポート>` へ 301 を返す。
#[test]
fn f200_secure_redirect_answers_301_for_http1_and_h2c() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let www = dir.path().join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("index.html"), "plain").unwrap();
    let tls_port = free_port();
    let port = free_port();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls_port}"
listen_cleartext = "127.0.0.1:{port}"
threads = 1
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
"#,
        cert = tp(&cert),
        key = tp(&key),
        www = tp(&www)
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    assert!(
        wait_for_port(tls_port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );

    let want = format!("https://localhost:{tls_port}/index.html");
    let resp = http1_get(port, "/index.html").expect("HTTP/1.1");
    assert_eq!(resp.status, 301, "{}", veil.log());
    assert_eq!(resp.header("location"), Some(want.as_str()));

    let (status, headers, _) = h2c_get_with_headers(port, "/index.html");
    assert_eq!(status, 301, "{}", veil.log());
    let location = headers
        .iter()
        .find(|(n, _)| n == "location")
        .map(|(_, v)| v.as_str());
    assert_eq!(location, Some(want.as_str()));
}

/// HTTP/3 のワーカーを複数本指定しても、全部のワーカーが正常に動き、`bind` の失敗のエラーログが出ない。
/// Windows は UDP のポートを共有できないのでリスナーごとに 1 本で動く（B-351）。
#[cfg(feature = "http3")]
#[test]
fn b351_http3_with_several_workers_starts_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let tls_port = free_port();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls_port}"
threads = 3
[logging]
level = "info"
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[http3]
enabled = true

[[route]]
[route.conditions]
path = "/ok"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#,
        cert = tp(&cert),
        key = tp(&key),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(tls_port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    for i in 0..8 {
        let (status, body) = h3_request(tls_port, "GET", "/ok", b"");
        assert_eq!(
            (status, body.as_slice()),
            (200, b"ok".as_slice()),
            "request {i}"
        );
    }
    // ログは非同期に書かれるので、起動の行が見えるまで待ってから見る
    let log_has_workers = wait_until(Duration::from_secs(10), || {
        veil.log().contains("(UDP) workers=")
    });
    assert!(log_has_workers, "{}", veil.log());
    let log = veil.log();
    assert!(!log.contains("Server error"), "{log}");
    let want = if cfg!(windows) {
        "workers=1"
    } else {
        "workers=3"
    };
    assert!(log.contains(want), "{log}");
}

/// `[security] blocked_ips` は HTTP/3 の新しい接続と L4（TCP）のリスナーにも掛かる（以前は TCP の HTTP の
/// リスナーだけで、ブロックした送信元も HTTP/3・L4 なら通れた）。同じ設定で 127.0.0.1 を外したときは通る。
#[cfg(feature = "http3")]
#[test]
fn blocked_ips_apply_to_http3_and_l4() {
    use std::io::{Read, Write};
    // L4 の上流: 受けたものをそのまま返す
    let echo = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(echo);
    std::thread::spawn(move || {
        for mut s in incoming.flatten() {
            std::thread::spawn(move || {
                let mut buf = [0u8; 64];
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 || s.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    let l4_echo = |port: u16| -> Option<Vec<u8>> {
        let mut c = connect(port).ok()?;
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.write_all(b"ping").ok()?;
        let mut got = [0u8; 4];
        c.read_exact(&mut got).ok()?;
        Some(got.to_vec())
    };

    for blocked in ["192.0.2.1", "127.0.0.1"] {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = write_self_signed(dir.path());
        let tls_port = free_port();
        let l4_port = free_port();
        let config = format!(
            r#"
[server]
listen = "127.0.0.1:{tls_port}"
threads = 1
[security]
blocked_ips = ["{blocked}"]
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[http3]
enabled = true

[[route]]
[route.conditions]
path = "/ok"
[route.action]
type = "Respond"
status = 200
body = "ok"

[[l4]]
name = "echo"
listen = "127.0.0.1:{l4_port}"
  [[l4.upstreams]]
  addr = "127.0.0.1:{echo_port}"
"#,
            cert = tp(&cert),
            key = tp(&key),
        );
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, config).unwrap();
        let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
        assert!(
            wait_for_port(tls_port, Duration::from_secs(20))
                && wait_for_port(l4_port, Duration::from_secs(20)),
            "{}",
            veil.log()
        );
        let h3 = h3_get_status(tls_port, "/ok");
        let l4 = l4_echo(l4_port);
        if blocked == "127.0.0.1" {
            assert!(
                h3.is_err(),
                "HTTP/3 from a blocked IP must not be served: {h3:?}"
            );
            assert_eq!(l4, None, "L4 from a blocked IP must be closed");
        } else {
            assert_eq!(h3, Ok(200), "{}", veil.log());
            assert_eq!(l4.as_deref(), Some(b"ping".as_slice()), "{}", veil.log());
        }
    }
}

/// F-200: 削除されたキーは移行先を示すエラーで起動しない（`-t`）。
#[test]
fn f200_removed_keys_are_rejected_with_migration_hint() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    for (line, hint) in [
        ("http = \"127.0.0.1:18080\"", "listen_cleartext"),
        ("tls_only = false", "listen_cleartext"),
        ("h2c_enabled = true", "listen_cleartext"),
        ("h2c_listen = \"127.0.0.1:18081\"", "listen_cleartext"),
        ("h2c_http1 = true", "listen_cleartext"),
        ("http3_enabled = true", "[http3]"),
    ] {
        std::fs::write(
            &cfg_path,
            format!("[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n{line}\n"),
        )
        .unwrap();
        let out = std::process::Command::new(veil_bin())
            .arg("-t")
            .arg("-c")
            .arg(&cfg_path)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{line} must be rejected");
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(all.contains(hint), "{line}: no migration hint in: {all}");
    }
}

/// F-200: `[tls]` が要るのは `listen`（TLS）か HTTP/3 があるときだけ。
/// 平文だけなら省略でき、`listen` があって無ければ -t で失敗する。
#[test]
fn f188_missing_tls_is_rejected_unless_plaintext_only() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let check = |cfg: &str| {
        std::fs::write(&cfg_path, cfg).unwrap();
        std::process::Command::new(veil_bin())
            .arg("-t")
            .arg("-c")
            .arg(&cfg_path)
            .output()
            .unwrap()
    };
    let out = check("[server]\nlisten = \"127.0.0.1:18443\"\n");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("TLS certificate is required"), "{}", stderr);

    let out =
        check("[server]\nlisten_cleartext = \"127.0.0.1:18443\"\nenable_secure_redirect = false\n");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// F-200: 規則違反（リスナー無し・同一アドレス・リダイレクト先無し・HTTP/3 に listen 無し・両方拒否）。
#[test]
fn f200_listener_rules_are_validated() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let cfg_path = dir.path().join("config.toml");
    let tls = format!(
        "[tls]\ncert_path = \"{}\"\nkey_path = \"{}\"\n",
        tp(&cert),
        tp(&key)
    );
    let run = |cfg: String| {
        std::fs::write(&cfg_path, cfg).unwrap();
        std::process::Command::new(veil_bin())
            .arg("-t")
            .arg("-c")
            .arg(&cfg_path)
            .output()
            .unwrap()
    };
    // リスナー無し
    assert!(!run(format!("[server]\nthreads = 1\n{tls}"))
        .status
        .success());
    // listen と listen_cleartext が同じ
    assert!(!run(format!(
        "[server]\nlisten = \"127.0.0.1:18443\"\nlisten_cleartext = \"127.0.0.1:18443\"\nenable_secure_redirect = false\n{tls}"
    ))
    .status
    .success());
    // enable_secure_redirect（既定 true）なのに listen が無い
    assert!(!run(format!(
        "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\n{tls}"
    ))
    .status
    .success());
    // allow_http / allow_h2c が両方 false
    assert!(!run(format!(
        "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\nallow_http = false\nallow_h2c = false\n{tls}"
    ))
    .status
    .success());
    // HTTP/3 は listen が要る
    assert!(!run(format!(
        "[server]\nlisten_cleartext = \"127.0.0.1:18080\"\nenable_secure_redirect = false\n[http3]\nenabled = true\n{tls}"
    ))
    .status
    .success());
    // listen + listen_cleartext + HTTP/3（listen の既定アドレス）は通る
    let ok = run(format!(
        "[server]\nlisten = \"127.0.0.1:18443\"\nlisten_cleartext = \"127.0.0.1:18080\"\n[http3]\nenabled = true\n{tls}"
    ));
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
}

// ===================== F-04 VDS =====================

/// 参照制御プレーン（tools/vds/vds_server.py、REST の長輪詢）からルートを配信し、反映・NACK・トークン認証を確かめる。
#[cfg(feature = "vds")]
#[test]
fn f04_vds_delivers_routes_and_keeps_previous_on_nack() {
    vds_scenario(VdsControlPlane::Python, "rest", false);
}

/// Rust の参照制御プレーン（tools/vds/server）の REST で同じ結果になる（F-199）。
#[cfg(feature = "vds")]
#[test]
fn f199_vds_rest_on_rust_control_plane() {
    vds_scenario(VdsControlPlane::Rust, "rest", false);
}

/// gRPC の双方向ストリーム（h2c）で同じ結果になる。制御プレーンの再起動から再接続する（F-199）。
#[cfg(feature = "vds")]
#[test]
fn f199_vds_grpc_stream_h2c() {
    vds_scenario(VdsControlPlane::Rust, "grpc", false);
}

/// gRPC の双方向ストリーム（TLS + ALPN h2、追加 CA、Bearer トークン）。
#[cfg(feature = "vds")]
#[test]
fn f199_vds_grpc_stream_tls() {
    vds_scenario(VdsControlPlane::Rust, "grpc", true);
}

#[cfg(feature = "vds")]
#[derive(Clone, Copy, PartialEq)]
enum VdsControlPlane {
    Python,
    Rust,
}

/// 参照制御プレーンをビルドする cargo に足す `--config`（B-662）。
///
/// 本体の `.cargo/config.toml` の `[env]` は、Linux で `AWS_LC_SYS_NO_PREFIX_<ターゲット> = 1` を強制する（quiche と
/// aws-lc-sys を共有するため）。この設定は本体のディレクトリから呼ぶ cargo にも効くので、参照制御プレーンの aws-lc-sys も
/// 接頭辞なしの束縛を求められる。参照制御プレーンは quiche を使わず、aws-lc-rs の `bindgen` の feature も入れていない
/// ので、束縛を作るには bindgen の CLI が要り、入っていない機械（GitHub のランナー等）ではビルドできなかった。この
/// ビルドだけ接頭辞あり（既製の束縛）へ戻す。Linux 以外は元から 0 なので変わらない
#[cfg(feature = "vds")]
fn vds_server_cargo_config() -> Vec<String> {
    [
        "x86_64_unknown_linux_gnu",
        "x86_64_unknown_linux_musl",
        "aarch64_unknown_linux_gnu",
        "aarch64_unknown_linux_musl",
    ]
    .iter()
    .flat_map(|target| {
        [
            "--config".to_string(),
            format!("env.AWS_LC_SYS_NO_PREFIX_{target}.value=\"0\""),
        ]
    })
    .collect()
}

/// Rust の参照制御プレーンをビルドしてバイナリのパスを返す（テスト全体で 1 回）。
#[cfg(feature = "vds")]
fn vds_server_bin() -> std::path::PathBuf {
    static BUILT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
            let target = root.join("target/examples-api");
            let st = std::process::Command::new(env!("CARGO"))
                .args(["build", "-q", "--manifest-path"])
                .arg(root.join("tools/vds/server/Cargo.toml"))
                .args(vds_server_cargo_config())
                .env("CARGO_TARGET_DIR", &target)
                .status()
                .expect("cargo");
            assert!(st.success(), "failed to build tools/vds/server");
            target.join(format!(
                "debug/veil-vds-server{}",
                std::env::consts::EXE_SUFFIX
            ))
        })
        .clone()
}

#[cfg(feature = "vds")]
fn spawn_vds_control_plane(
    kind: VdsControlPlane,
    snap: &std::path::Path,
    port: u16,
    token: &std::path::Path,
    tls: Option<(&std::path::Path, &std::path::Path)>,
) -> ChildGuard {
    let mut cmd = match kind {
        VdsControlPlane::Python => {
            // python3 の名前が違う環境（Windows の Store スタブ等）は PYTHON3 で指定する
            let py = std::env::var("PYTHON3").unwrap_or_else(|_| "python3".into());
            let mut c = std::process::Command::new(py);
            c.arg("-I")
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tools/vds/vds_server.py"
                ))
                .args(["--watch-interval", "0.2"]);
            c
        }
        VdsControlPlane::Rust => std::process::Command::new(vds_server_bin()),
    };
    cmd.arg("--snapshot")
        .arg(snap)
        .arg("--listen")
        .arg(format!("127.0.0.1:{}", port))
        .arg("--token-file")
        .arg(token)
        .args(["--hold", "5"]);
    if let Some((cert, key)) = tls {
        cmd.arg("--tls-cert").arg(cert).arg("--tls-key").arg(key);
    }
    let child = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("failed to start the VDS control plane");
    let mut guard = ChildGuard(child);
    // 負荷の高いホスト（VM の同時実行・初回の .pyc 生成）では Python の起動に 15 秒を超えることがある。
    // 終了したらすぐ失敗にし、待つのは最大 60 秒。
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(Some(st)) = guard.0.try_wait() {
            panic!("control plane exited: {st}");
        }
        if connect_once(port, Duration::from_millis(200)).is_ok() {
            return guard;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "control plane did not start in 60s"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 動いている制御プレーンが監視しているファイルを置き換える（B-587）。`std::fs::write` は切り詰めてから書くので、
/// 制御プレーンが途中で読むと空のスナップショットを配信してしまう。同じディレクトリの一時ファイルに書いて `rename` する。
/// Windows は読み手が開いている間は `rename` が失敗し得るので数回やり直す。
#[cfg(feature = "vds")]
fn replace_file_atomically(path: &std::path::Path, contents: &str) {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, contents).unwrap();
    let mut last = None;
    for _ in 0..20 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return,
            Err(e) => last = Some(e),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("could not replace {}: {:?}", path.display(), last);
}

/// 配信 → 更新 → NACK（前の版のまま）→ 修正、gRPC では制御プレーンの再起動からの再接続も確かめる。
#[cfg(feature = "vds")]
fn vds_scenario(kind: VdsControlPlane, transport: &str, tls: bool) {
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in [("base", "base"), ("a", "A"), ("b", "B")] {
        let d = dir.path().join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("index.html"), body).unwrap();
    }
    let snap = dir.path().join("snapshot.toml");
    let route = |p: &std::path::Path| {
        format!(
            "[[route]]\n[route.conditions]\npath = \"/\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\n",
            tp(p)
        )
    };
    std::fs::write(&snap, route(&dir.path().join("a"))).unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "s3cret\n").unwrap();
    let certs = tls.then(|| write_self_signed(dir.path()));
    let cp_tls = certs.as_ref().map(|(c, k)| (c.as_path(), k.as_path()));

    let cp_port = free_port();
    let mut cp = spawn_vds_control_plane(kind, &snap, cp_port, &token, cp_tls);

    let port = free_port();
    let scheme = if tls { "https" } else { "http" };
    let ca = certs
        .as_ref()
        .map(|(c, _)| format!("ca_cert = \"{}\"\n", tp(c)))
        .unwrap_or_default();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[vds]
enabled = true
transport = "{transport}"
server = "{scheme}://127.0.0.1:{cp_port}"
node_id = "e2e"
token_file = "{token}"
poll_timeout_secs = 5
retry_initial_ms = 100
retry_max_ms = 1000
{ca}{base_route}"#,
        token = tp(&token),
        base_route = route(&dir.path().join("base")),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );

    let body_is = |want: &'static str| {
        move || {
            http1_get(port, "/index.html")
                .map(|r| r.text() == want)
                .unwrap_or(false)
        }
    };
    let status = |cp_port: u16| -> String {
        if tls {
            // 状態は TLS の向こう（このテストのクライアントは平文のみ）なので見ない
            return String::new();
        }
        http1_request(
            cp_port,
            "GET",
            "/v1/status",
            &[("Authorization", "Bearer s3cret")],
            b"",
        )
        .map(|r| r.text())
        .unwrap_or_default()
    };
    assert!(
        wait_until(Duration::from_secs(15), body_is("A")),
        "VDS snapshot A not applied ({}); log:\n{}",
        transport,
        veil.log()
    );

    // 配信内容を変える → 新しいリクエストに反映される
    replace_file_atomically(&snap, &route(&dir.path().join("b")));
    assert!(
        wait_until(Duration::from_secs(15), body_is("B")),
        "VDS snapshot B not applied; log:\n{}",
        veil.log()
    );

    // 不正な版（存在しないディレクトリ）→ NACK され、前の版（B）のまま
    replace_file_atomically(&snap, &route(&dir.path().join("missing")));
    let nacked = wait_until(Duration::from_secs(15), || {
        if tls {
            veil.log().contains("rejected snapshot")
        } else {
            let s = status(cp_port);
            s.contains("\"nacks\": 1") || s.contains("\"nacks\":1")
        }
    });
    assert!(nacked, "NACK not reported; log:\n{}", veil.log());
    assert!(body_is("B")(), "previous snapshot must stay after NACK");

    // 直すと再び反映される
    replace_file_atomically(&snap, &route(&dir.path().join("a")));
    assert!(
        wait_until(Duration::from_secs(15), body_is("A")),
        "{}",
        veil.log()
    );
    if kind == VdsControlPlane::Rust && !tls {
        let s = status(cp_port);
        assert!(
            s.contains(&format!("\"transport\":\"{}\"", transport)),
            "status: {}",
            s
        );
    }
    if !tls {
        // B-456: 状態（ノードの一覧・NACK の文）もトークンが要る
        let r = http1_get(cp_port, "/v1/status").expect("status without a token");
        assert_eq!(r.status, 401, "status must need the token: {}", r.text());
    }

    if transport == "grpc" {
        // 制御プレーンを止めている間に内容を変え、起動し直すと再接続して届く
        drop(cp);
        replace_file_atomically(&snap, &route(&dir.path().join("b")));
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            body_is("A")(),
            "must keep the last snapshot while disconnected"
        );
        cp = spawn_vds_control_plane(kind, &snap, cp_port, &token, cp_tls);
        assert!(
            wait_until(Duration::from_secs(20), body_is("B")),
            "not re-applied after the control plane restarted; log:\n{}",
            veil.log()
        );
    }
    drop(cp);
}

/// F-211: 制御プレーンの冗長化（1 台目を止めると 2 台目から配信が続く）と、状態のメトリクス・管理 API。
#[cfg(feature = "vds")]
#[test]
fn f211_vds_failover_status_metrics_admin() {
    for transport in ["grpc", "rest"] {
        vds_failover(transport);
    }
}

#[cfg(feature = "vds")]
fn vds_failover(transport: &str) {
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in [("base", "base"), ("a", "A"), ("b", "B")] {
        let d = dir.path().join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("index.html"), body).unwrap();
    }
    let route = |p: &std::path::Path| {
        format!(
            "[[route]]\n[route.conditions]\npath = \"/\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\n",
            tp(p)
        )
    };
    // 2 台の制御プレーンは別の内容を配る（どちらから届いたかが本文でわかる）
    let snap1 = dir.path().join("snap1.toml");
    let snap2 = dir.path().join("snap2.toml");
    std::fs::write(&snap1, route(&dir.path().join("a"))).unwrap();
    std::fs::write(&snap2, route(&dir.path().join("b"))).unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "s3cret\n").unwrap();
    let (p1, p2) = (free_port(), free_port());
    let cp1 = spawn_vds_control_plane(VdsControlPlane::Rust, &snap1, p1, &token, None);
    let cp2 = spawn_vds_control_plane(VdsControlPlane::Rust, &snap2, p2, &token, None);

    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[admin]
enabled = true
secret = "adm"
allowed_ips = ["127.0.0.1"]
[prometheus]
enabled = true
path = "/metrics"
allowed_ips = ["127.0.0.1"]
[vds]
enabled = true
transport = "{transport}"
servers = ["http://127.0.0.1:{p1}", "http://127.0.0.1:{p2}"]
node_id = "e2e"
token_file = "{token}"
poll_timeout_secs = 2
retry_initial_ms = 100
retry_max_ms = 500
{base_route}"#,
        token = tp(&token),
        base_route = route(&dir.path().join("base")),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    let body_is = |want: &'static str| {
        move || {
            http1_get(port, "/index.html")
                .map(|r| r.text() == want)
                .unwrap_or(false)
        }
    };
    let admin_vds = || {
        http1_request(
            port,
            "GET",
            "/__admin/vds",
            &[("Authorization", "Bearer adm")],
            b"",
        )
        .map(|r| r.text())
        .unwrap_or_default()
    };
    assert!(
        wait_until(Duration::from_secs(15), body_is("A")),
        "{}: snapshot from the first control plane not applied; log:\n{}",
        transport,
        veil.log()
    );
    let s = admin_vds();
    assert!(
        s.contains("\"enabled\":true")
            && s.contains("\"connected\":true")
            && s.contains(&format!("127.0.0.1:{}", p1))
            && s.contains("\"updates_acked\":1"),
        "{}: /__admin/vds: {}",
        transport,
        s
    );
    // 認証が要る
    let r = http1_get(port, "/__admin/vds").unwrap();
    assert_eq!(r.status, 401, "{}", r.text());

    // 1 台目を止める → 2 台目から配信が続く
    drop(cp1);
    assert!(
        wait_until(Duration::from_secs(20), body_is("B")),
        "{}: did not fail over to the second control plane; log:\n{}",
        transport,
        veil.log()
    );
    let s = admin_vds();
    assert!(
        s.contains(&format!("127.0.0.1:{}", p2)) && s.contains("\"updates_acked\":2"),
        "{}: /__admin/vds after failover: {}",
        transport,
        s
    );
    let m = http1_get(port, "/metrics")
        .map(|r| r.text())
        .unwrap_or_default();
    for want in [
        "veil_proxy_vds_connected 1",
        "veil_proxy_vds_updates_total{result=\"applied\"} 2",
        "veil_proxy_vds_updates_total{result=\"rejected\"} 0",
        "veil_proxy_vds_applied_info{version_info=",
        "veil_proxy_vds_last_update_timestamp_seconds ",
    ] {
        assert!(
            m.contains(want),
            "{}: metrics lack {:?}:\n{}",
            transport,
            want,
            m
        );
    }
    drop(cp2);
}

/// F-391: 制御プレーンから実行時の値（`Runtime`）を配る。`blocked_ips` を配ると新しい接続から断られ、消すと戻る。
/// 表の外・`[vds] runtime_keys` の外のキーは、名前の入った NACK になり、同じスナップショットのほかの値も入らない。
#[cfg(feature = "vds")]
#[test]
fn f391_vds_runtime_values_grpc() {
    vds_runtime_values("grpc");
}

#[cfg(feature = "vds")]
#[test]
fn f391_vds_runtime_values_rest() {
    vds_runtime_values("rest");
}

#[cfg(feature = "vds")]
fn vds_runtime_values(transport: &str) {
    let dir = tempfile::tempdir().unwrap();
    let snap = dir.path().join("snapshot.toml");
    std::fs::write(&snap, "[runtime.prometheus]\nenabled = true\n").unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "s3cret\n").unwrap();
    let cp_port = free_port();
    let _cp = spawn_vds_control_plane(VdsControlPlane::Rust, &snap, cp_port, &token, None);

    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[admin]
enabled = true
secret = "adm"
allowed_ips = ["127.0.0.1"]
[prometheus]
path = "/metrics"
allowed_ips = ["127.0.0.1"]
[vds]
enabled = true
transport = "{transport}"
server = "http://127.0.0.1:{cp_port}"
node_id = "e2e"
token_file = "{token}"
poll_timeout_secs = 5
retry_initial_ms = 100
retry_max_ms = 1000
runtime_keys = ["security.blocked_ips", "prometheus.enabled"]
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "local"
"#,
        token = tp(&token),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    // ファイルのルートで応答するか（断られた接続は、応答が無い）
    let served = || {
        http1_get(port, "/x")
            .map(|r| r.status == 200 && r.text() == "local")
            .unwrap_or(false)
    };
    // メトリクスのエンドポイントが開いているか（閉じていれば、同じパスがファイルのルートに当たる）
    let metrics = || {
        http1_get(port, "/metrics")
            .map(|r| r.text().contains("veil_proxy_vds_connected 1"))
            .unwrap_or(false)
    };
    let admin_vds = || {
        http1_request(
            port,
            "GET",
            "/__admin/vds",
            &[("Authorization", "Bearer adm")],
            b"",
        )
        .map(|r| r.text())
        .unwrap_or_default()
    };
    let cp_status = || {
        http1_request(
            cp_port,
            "GET",
            "/v1/status",
            &[("Authorization", "Bearer s3cret")],
            b"",
        )
        .map(|r| r.text())
        .unwrap_or_default()
    };
    let wait = Duration::from_secs(20);

    // Runtime だけのスナップショット: 値が効き、ルートはファイルのまま
    assert!(
        wait_until(wait, metrics),
        "{transport}: prometheus.enabled not applied: {}; log:\n{}",
        admin_vds(),
        veil.log()
    );
    assert!(served(), "{transport}: the routes of the file must stay");
    let s = admin_vds();
    assert!(
        s.contains(r#""runtime":["prometheus.enabled"]"#) && s.contains(r#""overridden":[]"#),
        "{transport}: /__admin/vds: {s}"
    );

    // blocked_ips を配ると、新しい接続から断られる
    replace_file_atomically(&snap, "[runtime.security]\nblocked_ips = [\"127.0.0.1\"]\n");
    assert!(
        wait_until(wait, || !served()) && !served() && !served(),
        "{transport}: blocked_ips not applied; log:\n{}",
        veil.log()
    );

    // 消すと戻る（前に配った prometheus.enabled も、ファイルの値〈無効〉へ戻っている）
    replace_file_atomically(&snap, "[runtime]\n");
    assert!(
        wait_until(wait, served),
        "{transport}: blocked_ips stayed after its removal; log:\n{}",
        veil.log()
    );
    assert!(!metrics(), "{transport}: prometheus.enabled stayed");
    let s = admin_vds();
    assert!(
        s.contains(r#""runtime":[]"#) && s.contains(r#""updates_nacked":0"#),
        "{transport}: /__admin/vds after the removal: {s}"
    );

    // 許していないキー・表に無いキー: 名前の入った NACK。同じスナップショットの許したキーも入らない
    for (table, key) in [
        (
            "[runtime.security]\npath_normalization = \"off\"\n",
            "security.path_normalization",
        ),
        ("[runtime.server]\nthreads = 4\n", "server.threads"),
    ] {
        replace_file_atomically(
            &snap,
            &format!("[runtime.prometheus]\nenabled = true\n{table}"),
        );
        assert!(
            wait_until(wait, || cp_status().contains(key)),
            "{transport}: no NACK naming {key}: {}; log:\n{}",
            cp_status(),
            veil.log()
        );
        let s = admin_vds();
        assert!(
            s.contains(key) && s.contains(r#""runtime":[]"#),
            "{transport}: /__admin/vds after the NACK of {key}: {s}"
        );
        assert!(
            served() && !metrics(),
            "{transport}: the refused snapshot ({key}) changed something"
        );
    }
}

/// F-391: `[vds] runtime_keys` は起動時だけ読む。起動の後に許しを足して SIGHUP しても、警告が 1 回出るだけで許しは
/// 変わらない（足したキーは NACK のまま）。Windows に SIGHUP は無い。
#[cfg(all(unix, feature = "vds"))]
#[test]
fn f391_vds_runtime_keys_are_read_only_at_startup() {
    const WARNING: &str = "[vds] runtime_keys changed";
    let dir = tempfile::tempdir().unwrap();
    let snap = dir.path().join("snapshot.toml");
    std::fs::write(&snap, "[runtime.prometheus]\nenabled = true\n").unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "s3cret\n").unwrap();
    let cp_port = free_port();
    let _cp = spawn_vds_control_plane(VdsControlPlane::Rust, &snap, cp_port, &token, None);

    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[vds]
enabled = true
server = "http://127.0.0.1:{cp_port}"
node_id = "e2e"
token_file = "{token}"
retry_initial_ms = 100
retry_max_ms = 1000
runtime_keys = ["prometheus.enabled"]
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "local"
"#,
        token = tp(&token),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, &config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    let wait = Duration::from_secs(20);
    assert!(
        wait_until(wait, || veil.log().contains("[VDS] applied")),
        "the first snapshot was not applied; log:\n{}",
        veil.log()
    );
    assert!(!veil.log().contains(WARNING), "{}", veil.log());

    std::fs::write(
        &cfg_path,
        config.replace(
            r#"["prometheus.enabled"]"#,
            r#"["prometheus.enabled", "security.blocked_ips"]"#,
        ),
    )
    .unwrap();
    veil.sighup();
    assert!(
        wait_until(wait, || veil.log().contains(WARNING)),
        "no warning after SIGHUP; log:\n{}",
        veil.log()
    );

    // 許しは起動時のまま: 足したキーは名前を挙げて NACK され、接続は断られない
    replace_file_atomically(&snap, "[runtime.security]\nblocked_ips = [\"127.0.0.1\"]\n");
    let refused =
        "these keys are not listed in [vds] runtime_keys of this node: security.blocked_ips";
    assert!(
        wait_until(wait, || veil.log().contains(refused)),
        "no NACK for the added key; log:\n{}",
        veil.log()
    );
    assert!(
        http1_get(port, "/x")
            .map(|r| r.status == 200 && r.text() == "local")
            .unwrap_or(false),
        "the refused snapshot changed something; log:\n{}",
        veil.log()
    );
    // 断ったスナップショットは設定を読み直さないので、警告は SIGHUP の 1 回だけ
    assert_eq!(veil.log().matches(WARNING).count(), 1, "{}", veil.log());
}

/// F-211: `initial_fetch_timeout_ms` の間は最初のスナップショットが届くまでリスナーを開かない。
/// 期限を過ぎたらファイルの設定で開始する。
#[cfg(feature = "vds")]
#[test]
fn f211_vds_initial_fetch_wait() {
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in [("base", "base"), ("a", "A")] {
        let d = dir.path().join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("index.html"), body).unwrap();
    }
    let route = |p: &std::path::Path| {
        format!(
            "[[route]]\n[route.conditions]\npath = \"/\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\n",
            tp(p)
        )
    };
    let snap = dir.path().join("snap.toml");
    std::fs::write(&snap, route(&dir.path().join("a"))).unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "s3cret\n").unwrap();
    let write_config = |name: &str, port: u16, cp_port: u16, wait_ms: u64| {
        let config = format!(
            r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[vds]
enabled = true
server = "http://127.0.0.1:{cp_port}"
node_id = "e2e"
token_file = "{token}"
retry_initial_ms = 100
retry_max_ms = 300
initial_fetch_timeout_ms = {wait_ms}
{base_route}"#,
            token = tp(&token),
            base_route = route(&dir.path().join("base")),
        );
        let p = dir.path().join(name);
        std::fs::write(&p, config).unwrap();
        p
    };

    // 1. 制御プレーンが後から起動する: それまでリスナーは開かず、開いたときには VDS の内容
    let (port, cp_port) = (free_port(), free_port());
    let cfg = write_config("wait.toml", port, cp_port, 60_000);
    let veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        !wait_for_port(port, Duration::from_secs(2)),
        "listener opened before the initial snapshot; log:\n{}",
        veil.log()
    );
    let cp = spawn_vds_control_plane(VdsControlPlane::Rust, &snap, cp_port, &token, None);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "listener did not open after the initial snapshot; log:\n{}",
        veil.log()
    );
    let r = http1_get(port, "/index.html").unwrap();
    assert_eq!(
        r.text(),
        "A",
        "the first response must use the VDS snapshot"
    );
    drop(veil);
    drop(cp);

    // 2. 制御プレーンが無い: 期限でファイルの設定のまま開始する
    let (port, cp_port) = (free_port(), free_port());
    let cfg = write_config("timeout.toml", port, cp_port, 1_500);
    let start = std::time::Instant::now();
    let veil = VeilProcess::spawn(&cfg, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "listener did not open after initial_fetch_timeout_ms; log:\n{}",
        veil.log()
    );
    assert!(
        start.elapsed() >= Duration::from_millis(1_400),
        "listener opened before initial_fetch_timeout_ms"
    );
    assert_eq!(http1_get(port, "/index.html").unwrap().text(), "base");
    assert!(
        veil.log().contains("initial_fetch_timeout_ms"),
        "{}",
        veil.log()
    );
}

/// B-597: `initial_fetch_timeout_ms` の待ちの間に SIGTERM を受けたら、待ち受けを開かずに、停止と同じ終了コード 0 で
/// すぐに終わる。制御プレーンは起動しない（待ちは期限の 60 秒まで続く）。待ちに入ったこと（ログの "waiting up to"）を
/// 確かめてから SIGTERM を送り、終わるまで待ち受けのポートに一度も繋がらないことを 10 ms ごとに確かめる。
/// Windows には外から送れる停止の合図が無い（`VeilProcess` は TerminateProcess で止める）ので unix だけ。
#[cfg(all(unix, feature = "vds"))]
#[test]
fn b597_stop_during_vds_initial_wait_does_not_open_listeners() {
    let dir = tempfile::tempdir().unwrap();
    let www = dir.path().join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("index.html"), "base").unwrap();
    let (port, cp_port) = (free_port(), free_port());
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[vds]
enabled = true
server = "http://127.0.0.1:{cp_port}"
node_id = "e2e"
retry_initial_ms = 100
retry_max_ms = 300
initial_fetch_timeout_ms = 60000
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
"#,
        www = tp(&www),
    );
    let cfg = dir.path().join("config.toml");
    std::fs::write(&cfg, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg, &[], &[]);
    // 起動のログの行はロガーのスレッドが書くので待つ（B-638）
    assert!(
        wait_until(Duration::from_secs(60), || veil
            .log()
            .contains("waiting up to")),
        "veil did not start waiting for the initial snapshot; log:\n{}",
        veil.log()
    );
    assert!(
        connect_once(port, Duration::from_millis(200)).is_err(),
        "listener opened before the initial snapshot; log:\n{}",
        veil.log()
    );
    // SAFETY: 自分が起動した子プロセス（まだ回収していない）へシグナルを送るだけ
    unsafe {
        libc::kill(veil.pid(), libc::SIGTERM);
    }
    let sent = std::time::Instant::now();
    let mut opened = false;
    let status = loop {
        if connect_once(port, Duration::from_millis(100)).is_ok() {
            opened = true;
        }
        if let Some(st) = veil.wait_exit(Duration::ZERO) {
            break Some(st);
        }
        if sent.elapsed() > Duration::from_secs(10) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let log = veil.log();
    assert!(
        !opened,
        "the listener opened after the stop signal; log:\n{}",
        log
    );
    let status = status.unwrap_or_else(|| {
        panic!(
            "veil did not exit within 10 s of SIGTERM during the wait; log:\n{}",
            log
        )
    });
    assert_eq!(
        status.code(),
        Some(0),
        "veil must exit as after a normal stop (status {:?}); log:\n{}",
        status,
        log
    );
    assert!(
        log.contains("Stop requested while waiting for the initial VDS snapshot"),
        "{}",
        log
    );
    assert!(
        !log.contains("no snapshot within initial_fetch_timeout_ms"),
        "the timeout warning must not be printed for a stop; log:\n{}",
        log
    );
}

/// B-658: 制御プレーンの TLS の準備（クライアント証明書の鍵を読む）に失敗したら、`initial_fetch_timeout_ms = 60000` でも
/// 待たずに、error を出してファイルの設定ですぐに待ち受けを開く（gRPC・REST とも）。以前は gRPC だけ準備を VDS の
/// スレッドの始めで行い、失敗するとスレッドは終わったまま起動が 60 秒待った（この試験の 20 秒の待ちで落ちる）。
/// 鍵の読み込みは繋ぐ前に失敗するので、制御プレーンは要らない（`https://` のポートは誰も聞いていない）
#[cfg(feature = "vds")]
#[test]
fn b658_vds_tls_setup_failure_does_not_wait() {
    for transport in ["grpc", "rest"] {
        let dir = tempfile::tempdir().unwrap();
        let www = dir.path().join("www");
        std::fs::create_dir_all(&www).unwrap();
        std::fs::write(www.join("index.html"), "base").unwrap();
        let (cert, _key) = write_self_signed(dir.path());
        let missing_key = dir.path().join("no-such-client-key.pem");
        let (port, cp_port) = (free_port(), free_port());
        let config = format!(
            r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "info"
[vds]
enabled = true
transport = "{transport}"
server = "https://127.0.0.1:{cp_port}"
node_id = "e2e"
client_cert = "{cert}"
client_key = "{key}"
retry_initial_ms = 100
retry_max_ms = 300
initial_fetch_timeout_ms = 60000
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
"#,
            cert = tp(&cert),
            key = tp(&missing_key),
            www = tp(&www),
        );
        let cfg = dir.path().join("config.toml");
        std::fs::write(&cfg, config).unwrap();
        let start = std::time::Instant::now();
        let veil = VeilProcess::spawn(&cfg, &[], &[]);
        assert!(
            wait_for_port(port, Duration::from_secs(20)),
            "{transport}: the listener did not open within 20 s (the start waited for the initial snapshot); log:\n{}",
            veil.log()
        );
        assert!(start.elapsed() < Duration::from_secs(20), "{transport}");
        assert_eq!(http1_get(port, "/index.html").unwrap().text(), "base");
        // 起動のログの行はロガーのスレッドが書くので待つ（B-638）
        assert!(
            wait_until(Duration::from_secs(10), || veil
                .log()
                .contains("[VDS] TLS setup failed")),
            "{transport}: {}",
            veil.log()
        );
        let log = veil.log();
        assert!(
            log.contains("no-such-client-key.pem"),
            "{transport}: the error must name the key; log:\n{log}"
        );
        assert!(
            !log.contains("waiting up to") && !log.contains("no snapshot within"),
            "{transport}: the start must not wait; log:\n{log}"
        );
    }
}

/// 子プロセスを Drop で止める（VDS の制御プレーン用）。
#[cfg(feature = "vds")]
struct ChildGuard(std::process::Child);

#[cfg(feature = "vds")]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ===================== F-217（TOML の mTLS） =====================

/// テスト用の CA と、それが発行するサーバ証明書（URI SAN 付き）・クライアント証明書を書き出す。
///
/// 証明書ごとに主体者名（CN）を分ける（rcgen の既定は全部同じ名前で、発行者と同じ名前の証明書を BoringSSL は
/// 自己発行とみなして CA へつながない。HTTP/3 のクライアント証明書の試験。F-312）
fn write_mtls_pki(dir: &std::path::Path) {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, SanType};
    let named = |sans: Vec<String>, cn: &str| {
        let mut p = CertificateParams::new(sans).unwrap();
        p.distinguished_name = rcgen::DistinguishedName::new();
        p.distinguished_name.push(DnType::CommonName, cn);
        p
    };
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = named(Vec::new(), "veil test CA");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    std::fs::write(dir.join("ca.pem"), ca.pem()).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);

    let server_key = KeyPair::generate().unwrap();
    let mut sp = named(vec!["localhost".to_string()], "localhost");
    sp.subject_alt_names
        .push(SanType::IpAddress("127.0.0.1".parse().unwrap()));
    sp.subject_alt_names
        .push(SanType::URI("spiffe://test/server".try_into().unwrap()));
    let server = sp.signed_by(&server_key, &issuer).unwrap();
    std::fs::write(dir.join("server.pem"), server.pem()).unwrap();
    std::fs::write(dir.join("server.key"), server_key.serialize_pem()).unwrap();

    let client_key = KeyPair::generate().unwrap();
    let cp = named(vec!["client.test".to_string()], "client.test");
    let client = cp.signed_by(&client_key, &issuer).unwrap();
    std::fs::write(dir.join("client.pem"), client.pem()).unwrap();
    std::fs::write(dir.join("client.key"), client_key.serialize_pem()).unwrap();

    // 同じ CA が発行した別の ID（F-220 の SAN の許可リストの試験用）
    let other_key = KeyPair::generate().unwrap();
    let op = named(vec!["other.test".to_string()], "other.test");
    let other = op.signed_by(&other_key, &issuer).unwrap();
    std::fs::write(dir.join("other.pem"), other.pem()).unwrap();
    std::fs::write(dir.join("other.key"), other_key.serialize_pem()).unwrap();
}

/// TLS で GET して応答の先頭行を返す（サーバ証明書は検証しない。`client` はクライアント証明書の PEM の組）。
fn tls_get_status_line(
    port: u16,
    path: &str,
    client: Option<(&std::path::Path, &std::path::Path)>,
) -> std::io::Result<String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use std::io::{Read, Write};
    use std::sync::Arc;
    let _ = veil::tls_provider::provider::default_provider().install_default();
    let b = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerifyServer));
    let config = match client {
        Some((cert, key)) => {
            let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
                .unwrap()
                .map(|c| c.unwrap())
                .collect();
            let key = PrivateKeyDer::from_pem_file(key).unwrap();
            b.with_client_auth_cert(certs, key).unwrap()
        }
        None => b.with_no_client_auth(),
    };
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(config), name)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let sock = connect_local(port, Duration::from_secs(2))?;
    sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut tls = rustls::StreamOwned::new(conn, sock);
    write!(
        tls,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )?;
    tls.flush()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match tls.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if buf.is_empty() => return Err(e),
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    Ok(text.lines().next().unwrap_or("").to_string())
}

#[derive(Debug)]
struct NoVerifyServer;

impl rustls::client::danger::ServerCertVerifier for NoVerifyServer {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        veil::tls_provider::provider::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// `[tls] client_auth = "require"` のサーバは証明書の無いクライアントを拒否し、`client_ca` が発行した証明書なら受ける。
/// その前段の veil は `tls_client_cert`・`tls_client_key`・`tls_ca`・`expected_san`（URI SAN）で上流へ mTLS で
/// 接続でき、`expected_san` が合わない上流は 502 になる。
#[test]
fn f217_toml_mtls_server_client_auth_and_upstream_client_cert() {
    let dir = tempfile::tempdir().unwrap();
    let pki = dir.path();
    write_mtls_pki(pki);
    let www = pki.join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("index.html"), "hello").unwrap();
    std::fs::write(www.join("ok"), "hello").unwrap();
    std::fs::write(www.join("bad"), "hello").unwrap();

    // 受け側: mTLS 必須の TLS サーバ
    let up_port = free_port();
    let up_dir = pki.join("up");
    std::fs::create_dir_all(&up_dir).unwrap();
    let up_cfg = format!(
        r#"
[server]
listen = "127.0.0.1:{up_port}"
threads = 1
[tls]
cert_path = "{p}/server.pem"
key_path = "{p}/server.key"
client_auth = "require"
client_ca = "{p}/ca.pem"
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
"#,
        p = tp(pki),
        www = tp(&www),
    );
    std::fs::write(up_dir.join("config.toml"), up_cfg).unwrap();
    let mut up = VeilProcess::spawn(&up_dir.join("config.toml"), &[], &[]);
    assert!(
        wait_for_port(up_port, Duration::from_secs(20)),
        "{}",
        up.log()
    );

    let no_cert = tls_get_status_line(up_port, "/ok", None);
    assert!(
        !matches!(&no_cert, Ok(l) if l.starts_with("HTTP/1.1 200")),
        "client without a certificate must be rejected: {:?}",
        no_cert
    );
    let with_cert = tls_get_status_line(
        up_port,
        "/ok",
        Some((&pki.join("client.pem"), &pki.join("client.key"))),
    )
    .unwrap_or_else(|e| panic!("mTLS request failed: {e}\n{}", up.log()));
    assert!(with_cert.starts_with("HTTP/1.1 200"), "{with_cert}");

    // 送り側: 平文で受けて上流へ mTLS
    let front_port = free_port();
    let front_dir = pki.join("front");
    std::fs::create_dir_all(&front_dir).unwrap();
    let front_cfg = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{front_port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/ok"
[route.action]
type = "Proxy"
url = "https://127.0.0.1:{up_port}"
tls_client_cert = "{p}/client.pem"
tls_client_key = "{p}/client.key"
tls_ca = "{p}/ca.pem"
expected_san = ["spiffe://test/server"]
[[route]]
[route.conditions]
path = "/bad"
[route.action]
type = "Proxy"
url = "https://127.0.0.1:{up_port}"
tls_client_cert = "{p}/client.pem"
tls_client_key = "{p}/client.key"
tls_ca = "{p}/ca.pem"
expected_san = ["spiffe://test/other"]
"#,
        p = tp(pki),
    );
    std::fs::write(front_dir.join("config.toml"), front_cfg).unwrap();
    let mut front = VeilProcess::spawn(&front_dir.join("config.toml"), &[], &[]);
    assert!(
        wait_for_port(front_port, Duration::from_secs(20)),
        "{}",
        front.log()
    );

    let ok = http1_get(front_port, "/ok").expect("front /ok");
    if ok.status != 200 {
        front.terminate(Duration::from_secs(5));
        up.terminate(Duration::from_secs(5));
        panic!(
            "proxy over mTLS failed: {}\nfront:\n{}\nupstream:\n{}",
            ok.status,
            front.log(),
            up.log()
        );
    }
    assert_eq!(ok.text(), "hello");
    let bad = http1_get(front_port, "/bad").expect("front /bad");
    assert_eq!(bad.status, 502, "upstream with a different SAN must fail");
}

/// B-520: `[tls] ktls_enabled = true` の veil が、ルートに書いた上流の mTLS で上流へ kTLS で接続できる。
/// 以前はルートの mTLS の TLS の設定を、起動時には既定値（kTLS 無効）で組み立てたので、kTLS へ鍵を渡せず
/// （ULP を付けた後の鍵の取り出しの失敗は致命的）、そのルートの要求は全部 502 になった。
/// `ktls_fallback_enabled = false` で、kTLS に移れなければ失敗させる（黙って rustls で通らない）。
#[cfg(all(target_os = "linux", feature = "ktls"))]
#[test]
fn b520_route_mtls_upstream_over_ktls() {
    // 飛ばす判定は補助関数へ集めてある（B-694。`VEIL_E2E_REQUIRE_KTLS=1` なら飛ばさずに失敗させる）
    if !ktls_case_runs() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let pki = dir.path();
    write_mtls_pki(pki);
    let www = pki.join("www");
    std::fs::create_dir_all(&www).unwrap();
    // `/ok` の前置きは上流へ渡す前に外れるので、上流は `/`（index.html）を返す
    std::fs::write(www.join("index.html"), "hello").unwrap();

    // 受け側: mTLS 必須の TLS サーバ（kTLS は使わない）
    let up_port = free_port();
    let up_dir = pki.join("up");
    std::fs::create_dir_all(&up_dir).unwrap();
    std::fs::write(
        up_dir.join("config.toml"),
        format!(
            r#"
[server]
listen = "127.0.0.1:{up_port}"
threads = 1
[tls]
cert_path = "{p}/server.pem"
key_path = "{p}/server.key"
client_auth = "require"
client_ca = "{p}/ca.pem"
ktls_enabled = false
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
"#,
            p = tp(pki),
            www = tp(&www),
        ),
    )
    .unwrap();
    let up = VeilProcess::spawn(&up_dir.join("config.toml"), &[], &[]);
    assert!(
        wait_for_port(up_port, Duration::from_secs(20)),
        "{}",
        up.log()
    );

    // 送り側: 平文で受け、ルートに書いた mTLS で上流へ（kTLS 必須）
    let front_port = free_port();
    let front_dir = pki.join("front");
    std::fs::create_dir_all(&front_dir).unwrap();
    let front_cfg = front_dir.join("config.toml");
    // ルートに書いた mTLS（`/ok`）と `[upstreams.mesh]` に書いた mTLS（`/up`）。`/version` はリロードが効いたかの目印
    let write_front = |ktls: bool, version: &str| {
        std::fs::write(
            &front_cfg,
            format!(
                r#"
[server]
listen_cleartext = "127.0.0.1:{front_port}"
enable_secure_redirect = false
threads = 1
[tls]
ktls_enabled = {ktls}
ktls_fallback_enabled = false
[logging]
level = "warn"
[upstreams.mesh]
servers = ["https://127.0.0.1:{up_port}"]
tls_client_cert = "{p}/client.pem"
tls_client_key = "{p}/client.key"
tls_ca = "{p}/ca.pem"
expected_san = ["spiffe://test/server"]
[[route]]
[route.conditions]
path = "/ok"
[route.action]
type = "Proxy"
url = "https://127.0.0.1:{up_port}"
http2 = "off"
tls_client_cert = "{p}/client.pem"
tls_client_key = "{p}/client.key"
tls_ca = "{p}/ca.pem"
expected_san = ["spiffe://test/server"]
[[route]]
[route.conditions]
path = "/up"
[route.action]
type = "Proxy"
upstream = "mesh"
[[route]]
[route.conditions]
path = "/version"
[route.action]
type = "Respond"
body = "{version}"
"#,
                p = tp(pki),
            ),
        )
        .unwrap();
    };
    write_front(true, "v1");
    let front = VeilProcess::spawn(&front_cfg, &[], &[]);
    assert!(
        wait_for_port(front_port, Duration::from_secs(20)),
        "{}",
        front.log()
    );
    let check = |when: &str| {
        for path in ["/ok", "/up", "/ok", "/up"] {
            let r = http1_get(front_port, path).expect("front request");
            assert_eq!(
                (r.status, r.text()),
                (200, "hello".to_string()),
                "{when}: {path} over mTLS with kTLS failed\nfront:\n{}\nupstream:\n{}",
                front.log(),
                up.log()
            );
        }
        assert!(
            !front.log().contains("kTLS"),
            "{when}: the upstream connection did not move to kTLS:\n{}",
            front.log()
        );
    };
    check("startup");

    // kTLS の設定は起動時に決まる（リロードで変わらない）。ファイルの `ktls_enabled` を変えてリロードしても、上流の TLS の
    // 設定は動いている kTLS の値で組み立て、上流への接続は今までどおり kTLS で通る
    write_front(false, "v2");
    front.sighup();
    assert!(
        wait_until(Duration::from_secs(10), || {
            http1_get(front_port, "/version").is_ok_and(|r| r.text() == "v2")
        }),
        "the reload was not applied:\n{}",
        front.log()
    );
    check("after a reload that changes ktls_enabled");
}

// ===================== F-219（TOML のルート単位のトラフィック制御） =====================

/// 固定応答（`type = "Respond"`）・重み付き分割・フォルトの中断・CORS のプリフライトを、HTTP/1.1 と h2c で確かめる。
/// 分割先は同じ veil の別ルート（`/a`・`/b` の固定応答）。
#[test]
fn f219_route_traffic_respond_split_fault_cors() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
allow_h2c = true
threads = 1
[logging]
level = "warn"

[[route]]
[route.conditions]
path = "/a"
[route.action]
type = "Respond"
body = "A"

[[route]]
[route.conditions]
path = "/b"
[route.action]
type = "Respond"
body = "B"

[[route]]
[route.conditions]
path = "/direct"
[route.action]
type = "Respond"
status = 418
body = "teapot"
content_type = "text/plain"

[[route]]
[route.conditions]
path = "/split"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{port}/a"
[route.traffic]
split = [
  {{ url = "http://127.0.0.1:{port}/a", weight = 80 }},
  {{ url = "http://127.0.0.1:{port}/b", weight = 20 }},
]

[[route]]
[route.conditions]
path = "/fault"
[route.action]
type = "Respond"
body = "not aborted"
[route.traffic.fault]
abort_status = 503
abort_percent = 100

[[route]]
[route.conditions]
path = "/cors"
[route.action]
type = "Respond"
body = "actual"
[route.traffic.cors]
allow_origins = ["https://a.example"]
allow_methods = ["GET", "POST"]
max_age_secs = 600
"#
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );

    // 固定応答
    let r = http1_get(port, "/direct").unwrap();
    assert_eq!(r.status, 418);
    assert_eq!(r.text(), "teapot");
    assert_eq!(r.header("content-type"), Some("text/plain"));
    let (st, body) = h2c_get(port, "/direct");
    assert_eq!((st, body.as_slice()), (418, &b"teapot"[..]));

    // 重み付き分割（80:20）
    let mut a = 0;
    let n = 200;
    for _ in 0..n {
        let r = http1_get(port, "/split").unwrap();
        assert_eq!(r.status, 200, "{}", veil.log());
        match r.text().as_str() {
            "A" => a += 1,
            "B" => {}
            other => panic!("unexpected body {other:?}"),
        }
    }
    assert!((130..=190).contains(&a), "A={a} of {n}");
    let (st, _) = h2c_get(port, "/split");
    assert_eq!(st, 200);

    // フォルトの中断（100%）。h2c はストリーミングの下見を通る経路でも 1 回だけ判定する
    assert_eq!(http1_get(port, "/fault").unwrap().status, 503);
    let (st, body) = h2c_get(port, "/fault");
    assert_eq!((st, body.as_slice()), (503, &b"fault filter abort"[..]));

    // CORS のプリフライト（一覧のオリジンだけ）。プリフライトでない要求は action のまま
    let pre = http1_request(
        port,
        "OPTIONS",
        "/cors",
        &[
            ("Origin", "https://a.example"),
            ("Access-Control-Request-Method", "POST"),
        ],
        b"",
    )
    .unwrap();
    assert_eq!(pre.status, 200);
    assert_eq!(
        pre.header("access-control-allow-origin"),
        Some("https://a.example")
    );
    assert_eq!(pre.header("access-control-allow-methods"), Some("GET,POST"));
    assert_eq!(pre.header("access-control-max-age"), Some("600"));
    let other = http1_request(
        port,
        "OPTIONS",
        "/cors",
        &[
            ("Origin", "https://evil.example"),
            ("Access-Control-Request-Method", "POST"),
        ],
        b"",
    )
    .unwrap();
    assert!(other.header("access-control-allow-origin").is_none());
    assert_eq!(http1_get(port, "/cors").unwrap().text(), "actual");
}

// ===================== F-220（TOML の JWT・ID による認可） =====================

/// テスト用: ES256 の鍵で payload に署名したトークンと、その JWKS。
#[cfg(all(feature = "jwt", not(any(target_os = "openbsd", target_os = "netbsd"))))]
fn es256_token(payload: &str) -> (String, String) {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
    fn enc(b: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for ch in b.chunks(3) {
            let n = (ch[0] as u32) << 16
                | (*ch.get(1).unwrap_or(&0) as u32) << 8
                | *ch.get(2).unwrap_or(&0) as u32;
            for i in 0..(ch.len() + 1) {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            }
        }
        out
    }
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref()).unwrap();
    let pt = kp.public_key().as_ref();
    let jwks = format!(
        r#"{{"keys":[{{"kty":"EC","crv":"P-256","kid":"k1","x":"{}","y":"{}"}}]}}"#,
        enc(&pt[1..33]),
        enc(&pt[33..65])
    );
    let input = format!(
        "{}.{}",
        enc(br#"{"alg":"ES256","kid":"k1","typ":"JWT"}"#),
        enc(payload.as_bytes())
    );
    let sig = kp.sign(&rng, input.as_bytes()).unwrap();
    (format!("{}.{}", input, enc(sig.as_ref())), jwks)
}

/// `[route.jwt]`: トークンの無い要求・検証できない要求は 401、claim の条件に合わない要求は 403、正しい要求は
/// action へ（HTTP/1.1・h2c）。`[tls] client_allowed_sans`: 同じ CA の証明書でも一覧に無い ID はハンドシェイクで拒否。
#[cfg(all(feature = "jwt", not(any(target_os = "openbsd", target_os = "netbsd"))))]
#[test]
fn f220_route_jwt_and_client_allowed_sans() {
    let dir = tempfile::tempdir().unwrap();
    let (good, jwks) = es256_token(
        r#"{"iss":"https://issuer.test","aud":"api","exp":4000000000,"sub":"alice","scope":"read write"}"#,
    );
    // 同じ鍵の別のトークンは作れないので、claim 違いは別の鍵で作り JWKS を 2 本にする
    let (no_scope, jwks2) = es256_token(
        r#"{"iss":"https://issuer.test","aud":"api","exp":4000000000,"sub":"bob","scope":"write"}"#,
    );
    let k1: serde_json::Value = serde_json::from_str(&jwks).unwrap();
    let mut k2: serde_json::Value = serde_json::from_str(&jwks2).unwrap();
    k2["keys"][0]["kid"] = serde_json::Value::String("k1".into());
    let both = serde_json::json!({"keys": [k1["keys"][0].clone(), k2["keys"][0].clone()]});
    let jwks_path = dir.path().join("jwks.json");
    std::fs::write(&jwks_path, both.to_string()).unwrap();
    let (other_iss, _) = es256_token(r#"{"iss":"https://evil.test","aud":"api"}"#);

    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
allow_h2c = true
threads = 1
[logging]
level = "warn"

[[route]]
[route.conditions]
path = "/api"
[route.action]
type = "Respond"
body = "secret"
[route.jwt]
issuer = "https://issuer.test"
audiences = ["api"]
jwks_path = "{jwks}"
require_claims = {{ scope = ["read"] }}
"#,
        jwks = tp(&jwks_path)
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );

    let get = |auth: Option<String>| {
        let h: Vec<(&str, String)> = auth.map(|a| vec![("Authorization", a)]).unwrap_or_default();
        let hr: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
        http1_request(port, "GET", "/api", &hr, b"").unwrap()
    };
    let r = get(None);
    assert_eq!(r.status, 401, "{}", veil.log());
    assert!(r.header("www-authenticate").is_some());
    assert_eq!(get(Some("Bearer garbage".into())).status, 401);
    assert_eq!(get(Some(format!("Bearer {other_iss}"))).status, 401);
    assert_eq!(get(Some(format!("Bearer {no_scope}"))).status, 403);
    let ok = get(Some(format!("Bearer {good}")));
    assert_eq!((ok.status, ok.text().as_str()), (200, "secret"));
    // h2c（ストリーミングの下見を通る経路）でもトークンが無ければ 401
    let (st, _) = h2c_get(port, "/api");
    assert_eq!(st, 401);

    // ID による認可（ハンドシェイク）
    let pki = dir.path().join("pki");
    std::fs::create_dir_all(&pki).unwrap();
    write_mtls_pki(&pki);
    let www = pki.join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("index.html"), "hello").unwrap();
    let tls_port = free_port();
    let tls_cfg = format!(
        r#"
[server]
listen = "127.0.0.1:{tls_port}"
threads = 1
[tls]
cert_path = "{p}/server.pem"
key_path = "{p}/server.key"
client_auth = "require"
client_ca = "{p}/ca.pem"
client_allowed_sans = ["client.test"]
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
"#,
        p = tp(&pki),
        www = tp(&www)
    );
    let tls_cfg_path = pki.join("config.toml");
    std::fs::write(&tls_cfg_path, tls_cfg).unwrap();
    let tls_veil = VeilProcess::spawn(&tls_cfg_path, &[], &[]);
    assert!(
        wait_for_port(tls_port, Duration::from_secs(20)),
        "{}",
        tls_veil.log()
    );
    let allowed = tls_get_status_line(
        tls_port,
        "/",
        Some((&pki.join("client.pem"), &pki.join("client.key"))),
    )
    .unwrap_or_else(|e| panic!("allowed identity rejected: {e}\n{}", tls_veil.log()));
    assert!(allowed.starts_with("HTTP/1.1 200"), "{allowed}");
    let denied = tls_get_status_line(
        tls_port,
        "/",
        Some((&pki.join("other.pem"), &pki.join("other.key"))),
    );
    assert!(
        !matches!(&denied, Ok(l) if l.starts_with("HTTP/1.1 200")),
        "identity outside client_allowed_sans must be rejected: {denied:?}"
    );
}

// ===================== F-234 / B-132 =====================

/// HTTP/3 で要求を 1 つ送り、(状態コード, 本文) を返す（F-234 のプロトコルの行列の試験）。
#[cfg(feature = "http3")]
fn h3_request(port: u16, method: &str, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
    h3_request_with_headers(port, method, path, &[], body)
}

/// [`h3_request`] に要求ヘッダを足したもの（B-172）。
#[cfg(feature = "http3")]
fn h3_request_with_headers(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<u8>) {
    use bytes::Buf;
    use std::sync::Arc;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let _ = veil::tls_provider::provider::default_provider().install_default();
        let mut tls = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerifyServer))
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let qc = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(tls)).unwrap();
        let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(qc)));
        let conn = ep
            .connect(([127, 0, 0, 1], port).into(), "localhost")
            .unwrap()
            .await
            .unwrap();
        let (mut driver, mut send) = h3::client::new(h3_quinn::Connection::new(conn))
            .await
            .unwrap();
        let drive = tokio::spawn(async move {
            let _ = driver.wait_idle().await;
        });
        let mut req = http::Request::builder()
            .method(method)
            .uri(format!("https://localhost:{port}{path}"));
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let req = req.body(()).unwrap();
        let mut stream = send.send_request(req).await.unwrap();
        if !body.is_empty() {
            stream
                .send_data(bytes::Bytes::copy_from_slice(body))
                .await
                .unwrap();
        }
        stream.finish().await.unwrap();
        let resp = stream.recv_response().await.unwrap();
        let mut out = Vec::new();
        while let Some(mut chunk) = stream.recv_data().await.unwrap() {
            out.extend_from_slice(chunk.chunk());
            let n = chunk.remaining();
            chunk.advance(n);
        }
        drop(send);
        drive.abort();
        ep.close(0u32.into(), b"");
        (resp.status().as_u16(), out)
    })
}

/// 同じ設定に対して HTTP/1.1・h2c・HTTP/3 が同じ判定をする（F-234 の共通の段）。
/// B-132: 本文の大きさの上限を超えた要求は 413 で、レート制限の枠を使わない（3 経路とも）。
#[test]
fn f234_protocol_matrix_same_decisions() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let port = free_port();
    let tls_port = free_port();
    let mut routes = String::new();
    for p in ["h1", "h2", "h3"] {
        routes.push_str(&format!(
            r#"
[[route]]
[route.conditions]
path = "/big-{p}"
[route.action]
type = "Respond"
body = "small"
[route.security]
max_request_body_size = 4
rate_limit_requests_per_min = 1
"#
        ));
    }
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls_port}"
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
allow_h2c = true
threads = 1
[logging]
level = "warn"
[tls]
cert_path = "{cert}"
key_path = "{key}"
[http3]
enabled = true

[[route]]
[route.conditions]
path = "/ok"
[route.action]
type = "Respond"
body = "ok"

[[route]]
[route.conditions]
path = "/deny"
[route.action]
type = "Respond"
body = "never"
[route.security]
allowed_ips = ["10.0.0.0/8"]

[[route]]
[route.conditions]
path = "/post-only"
[route.action]
type = "Respond"
body = "posted"
[route.security]
allowed_methods = ["POST"]
{routes}"#,
        cert = tp(&cert),
        key = tp(&key),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20))
            && wait_for_port(tls_port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );

    // (経路, 要求) → 状態コード。3 経路で同じでなければならない
    let h1 = |m: &str, p: &str, body: &[u8]| http1_request(port, m, p, &[], body).unwrap().status;
    let h2 = |m: &str, p: &str, body: &[u8]| -> u16 {
        if m == "GET" {
            h2c_get(port, p).0
        } else {
            h2c_post(port, p, body.len(), Duration::from_secs(10)).unwrap_or(0)
        }
    };
    let cases: &[(&str, &str, &[u8], u16)] = &[
        ("GET", "/ok", b"", 200),
        ("GET", "/no-such-route", b"", 404),
        ("GET", "/deny", b"", 403),
        ("GET", "/post-only", b"", 405),
        ("POST", "/post-only", b"x", 200),
    ];
    for &(m, p, body, want) in cases {
        assert_eq!(h1(m, p, body), want, "HTTP/1.1 {m} {p}\n{}", veil.log());
        assert_eq!(h2(m, p, body), want, "h2c {m} {p}\n{}", veil.log());
        #[cfg(feature = "http3")]
        assert_eq!(
            h3_request(tls_port, m, p, body).0,
            want,
            "HTTP/3 {m} {p}\n{}",
            veil.log()
        );
    }

    // 上限超過は何回送っても 413（枠を使わない）→ 小さい要求は 1 回だけ通り、次は 429
    let check_order = |name: &str, send: &dyn Fn(&str, &[u8]) -> u16| {
        let path = format!("/big-{name}");
        for _ in 0..3 {
            assert_eq!(
                send(&path, b"0123456789"),
                413,
                "{name}: oversized\n{}",
                veil.log()
            );
        }
        assert_eq!(
            send(&path, b"ok"),
            200,
            "{name}: first small\n{}",
            veil.log()
        );
        assert_eq!(
            send(&path, b"ok"),
            429,
            "{name}: second small\n{}",
            veil.log()
        );
    };
    check_order("h1", &|p, b| h1("POST", p, b));
    check_order("h2", &|p, b| h2("POST", p, b));
    #[cfg(feature = "http3")]
    check_order("h3", &|p, b| h3_request(tls_port, "POST", p, b).0);
}

// ===================== F-260 =====================

/// HttpArena と同じ 4 ポート（平文 HTTP/1.1 + h2c・TLS で h2 を選ばない HTTP/1.1・h2c だけ・TLS h2 + HTTP/3）と
/// https へのリダイレクトのリスナーを 1 プロセスの `[[listener]]` で立てる。
fn f260_config(dir: &std::path::Path, ports: &F260Ports, plain_extra: &str) -> String {
    let (cert, key) = write_self_signed(dir);
    let www = dir.join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("index.html"), "multi").unwrap();
    let http3 = if cfg!(feature = "http3") {
        "http3 = true"
    } else {
        ""
    };
    format!(
        r#"
[server]
http2_enabled = true
threads = 1
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[logging]
level = "info"

[[listener]]
name = "plain"
listen = "127.0.0.1:{plain}"
tls = false

[[listener]]
name = "h1tls"
listen = "127.0.0.1:{h1tls}"
tls = true
http2 = false

[[listener]]
name = "h2c"
listen = "127.0.0.1:{h2c}"
tls = false
{plain_extra}

[[listener]]
name = "https"
listen = "127.0.0.1:{https}"
tls = true
{http3}

[[listener]]
name = "redirect"
listen = "127.0.0.1:{redirect}"
tls = false
secure_redirect = true
redirect_to = "https"

[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
"#,
        cert = tp(&cert),
        key = tp(&key),
        www = tp(&www),
        plain = ports.plain,
        h1tls = ports.h1tls,
        h2c = ports.h2c,
        https = ports.https,
        redirect = ports.redirect,
    )
}

struct F260Ports {
    plain: u16,
    h1tls: u16,
    h2c: u16,
    https: u16,
    redirect: u16,
}

impl F260Ports {
    fn new() -> Self {
        F260Ports {
            plain: free_port(),
            h1tls: free_port(),
            h2c: free_port(),
            https: free_port(),
            redirect: free_port(),
        }
    }

    fn all(&self) -> [u16; 5] {
        [self.plain, self.h1tls, self.h2c, self.https, self.redirect]
    }
}

/// F-260: 複数の `[[listener]]` を 1 プロセスで待ち受け、リスナーごとのプロトコル・ALPN・リダイレクトを守る。
#[test]
fn f260_multiple_listeners_in_one_process() {
    let dir = tempfile::tempdir().unwrap();
    let ports = F260Ports::new();
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        f260_config(dir.path(), &ports, "allow_http = false"),
    )
    .unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    for p in ports.all() {
        assert!(
            wait_for_port(p, Duration::from_secs(20)),
            "port {p}: {}",
            veil.log()
        );
    }
    // 1 リスナー 1 行の起動ログ。veil は全部のリスナーを bind して（ポートはもう開いている）から、ワーカーを起こすときに
    // この行を積み、ログはロガーのスレッドが後から書き出す。ポートが開いた時点ではまだ無いことがあるので待つ（B-638）
    for name in ["plain", "h1tls", "h2c", "https", "redirect"] {
        let line = format!("listener \"{name}\"");
        assert!(
            wait_until(Duration::from_secs(20), || veil.log().contains(&line)),
            "{name}: {}",
            veil.log()
        );
    }

    // 平文: HTTP/1.1 と h2c
    let resp = http1_get(ports.plain, "/index.html").expect("plain HTTP/1.1");
    assert_eq!(resp.status, 200, "{}", veil.log());
    assert_eq!(resp.text(), "multi");
    assert_eq!(
        h2c_get(ports.plain, "/index.html"),
        (200, b"multi".to_vec())
    );

    // TLS（http2 = false）: h2 を出しても選ばれず HTTP/1.1
    let (alpn, resp) =
        tls_alpn_get(ports.h1tls, &[b"h2", b"http/1.1"], "/index.html").expect("TLS h1");
    assert_ne!(alpn.as_deref(), Some(&b"h2"[..]), "{}", veil.log());
    let resp = resp.expect("HTTP/1.1 over TLS");
    assert_eq!(resp.status, 200, "{}", veil.log());
    assert_eq!(resp.text(), "multi");

    // h2c だけ: HTTP/1.1 は 426、h2c は 200
    let resp = http1_get(ports.h2c, "/index.html").expect("426");
    assert_eq!(resp.status, 426, "{}", veil.log());
    assert_eq!(h2c_get(ports.h2c, "/index.html"), (200, b"multi".to_vec()));

    // TLS（http2 の既定 = [server] http2_enabled）: ALPN で h2
    let (alpn, _) = tls_alpn_get(ports.https, &[b"h2", b"http/1.1"], "/index.html").expect("h2");
    assert_eq!(alpn.as_deref(), Some(&b"h2"[..]), "{}", veil.log());
    let (_, resp) = tls_alpn_get(ports.https, &[b"http/1.1"], "/index.html").expect("TLS h1");
    let resp = resp.expect("HTTP/1.1 over TLS");
    assert_eq!(resp.status, 200, "{}", veil.log());
    #[cfg(feature = "http3")]
    {
        // Alt-Svc は HTTP/3 のリスナーの UDP ポート
        let want = format!("h3=\":{}\"", ports.https);
        assert!(
            resp.header("alt-svc").is_some_and(|v| v.contains(&want)),
            "alt-svc: {:?}",
            resp.headers
        );
        assert_eq!(
            h3_get_status(ports.https, "/index.html"),
            Ok(200),
            "{}",
            veil.log()
        );
    }

    // リダイレクトのリスナー: redirect_to のポートへ 301（HTTP/1.1・h2c とも）
    let want = format!("https://localhost:{}/index.html", ports.https);
    let resp = http1_get(ports.redirect, "/index.html").expect("301");
    assert_eq!(resp.status, 301, "{}", veil.log());
    assert_eq!(resp.header("location"), Some(want.as_str()));
    let (status, headers, _) = h2c_get_with_headers(ports.redirect, "/index.html");
    assert_eq!(status, 301);
    assert_eq!(
        headers
            .iter()
            .find(|(n, _)| n == "location")
            .map(|(_, v)| v.as_str()),
        Some(want.as_str())
    );

    // リロード: 平文の方針は反映され、リスナーの列の変更は警告して待ち受けは起動時のまま
    #[cfg(unix)]
    {
        std::fs::write(
            &cfg_path,
            f260_config(dir.path(), &ports, "allow_http = true"),
        )
        .unwrap();
        veil.sighup();
        assert!(
            wait_until(Duration::from_secs(10), || http1_get(
                ports.h2c,
                "/index.html"
            )
            .is_ok_and(|r| r.status == 200)),
            "allow_http = true must apply on reload: {}",
            veil.log()
        );
        let moved = free_port();
        let text = f260_config(dir.path(), &ports, "allow_http = true").replace(
            &format!("127.0.0.1:{}", ports.plain),
            &format!("127.0.0.1:{moved}"),
        );
        std::fs::write(&cfg_path, text).unwrap();
        veil.sighup();
        assert!(
            wait_until(Duration::from_secs(10), || veil
                .log()
                .contains("Listener settings changed (listener)")),
            "{}",
            veil.log()
        );
        // 古い待ち受けのまま（新しいポートは開かない）。方針の表も起動時の列のまま引かれる
        assert_eq!(
            http1_get(ports.plain, "/index.html").map(|r| r.status).ok(),
            Some(200)
        );
        assert!(http1_get(moved, "/index.html").is_err());
        assert_eq!(
            http1_get(ports.h2c, "/index.html").map(|r| r.status).ok(),
            Some(200)
        );
    }
}

/// F-260: `[[listener]]` の規則違反は `-t` で分かる。
#[test]
fn f260_listener_rules_are_validated() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let run = |cfg: &str| {
        std::fs::write(&cfg_path, cfg).unwrap();
        let out = std::process::Command::new(veil_bin())
            .arg("-t")
            .arg("-c")
            .arg(&cfg_path)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    // 同じポート（ワイルドカードと個別のアドレス）
    let (ok, err) = run(
        "[[listener]]\nlisten = \"0.0.0.0:18080\"\ntls = false\n[[listener]]\nlisten = \"127.0.0.1:18080\"\ntls = false\n",
    );
    assert!(!ok && err.contains("same address"), "{err}");
    // redirect_to の名前が無い
    let (ok, err) = run(
        "[[listener]]\nlisten = \"127.0.0.1:18080\"\ntls = false\nsecure_redirect = true\nredirect_to = \"nope\"\n",
    );
    assert!(!ok && err.contains("names no listener"), "{err}");
    // [server] を書かずに [[listener]] だけ（平文）は通る
    let (ok, err) = run("[[listener]]\nlisten = \"127.0.0.1:18080\"\ntls = false\n");
    assert!(ok, "{err}");
}

// ===================== F-273 =====================

/// h2c（`tls = false`）または TLS 上の h2 で、要求ヘッダ付きの GET を 1 つ送り (状態コード, 応答ヘッダ) を返す。
fn f273_h2_get(
    port: u16,
    tls: bool,
    path: &str,
    req: &[(&str, &str)],
) -> (u16, Vec<(String, String)>) {
    let (status, headers, _) = h2_get_full(port, tls, path, req);
    (status, headers)
}

/// [`f273_h2_get`] の本文も返す版（F-272）
type H2Full = (u16, Vec<(String, String)>, Vec<u8>);
fn h2_get_full(port: u16, tls: bool, path: &str, req: &[(&str, &str)]) -> H2Full {
    h2_request_full(port, tls, "GET", path, req, b"")
}

/// h2c / TLS の h2 で任意のメソッド・本文の要求を 1 つ送る（F-271）
fn h2_request_full(
    port: u16,
    tls: bool,
    method: &str,
    path: &str,
    req: &[(&str, &str)],
    req_body: &[u8],
) -> H2Full {
    use std::sync::Arc;
    let req_body = bytes::Bytes::copy_from_slice(req_body);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let scheme = if tls { "https" } else { "http" };
        let mut b = http::Request::builder()
            .method(method)
            .uri(format!("{scheme}://localhost:{port}{path}"));
        for (k, v) in req {
            b = b.header(*k, *v);
        }
        let request = b.body(()).unwrap();
        async fn go<T>(io: T, request: http::Request<()>, req_body: bytes::Bytes) -> H2Full
        where
            T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
        {
            let (mut client, conn) = h2::client::handshake(io).await.expect("h2 handshake");
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let (resp, mut send) = client
                .send_request(request, req_body.is_empty())
                .expect("send");
            if !req_body.is_empty() {
                send.send_data(req_body, true).expect("send body");
            }
            let resp = resp.await.expect("response");
            let status = resp.status().as_u16();
            let headers = resp
                .headers()
                .iter()
                .map(|(n, v)| {
                    (
                        n.as_str().to_string(),
                        String::from_utf8_lossy(v.as_bytes()).into_owned(),
                    )
                })
                .collect();
            let mut body = resp.into_body();
            let mut out = Vec::new();
            while let Some(chunk) = body.data().await {
                let chunk = chunk.expect("data");
                let _ = body.flow_control().release_capacity(chunk.len());
                out.extend_from_slice(&chunk);
            }
            (status, headers, out)
        }
        if tls {
            let _ = veil::tls_provider::provider::default_provider().install_default();
            let mut cfg = rustls::ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoVerifyServer))
                .with_no_client_auth();
            cfg.alpn_protocols = vec![b"h2".to_vec()];
            let connector = tokio_rustls::TlsConnector::from(Arc::new(cfg));
            let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            let io = connector.connect(name, tcp).await.expect("tls");
            go(io, request, req_body).await
        } else {
            go(tcp, request, req_body).await
        }
    })
}

/// HTTP/3 で要求ヘッダ付きの GET を 1 つ送り (状態コード, 応答ヘッダ) を返す。
#[cfg(feature = "http3")]
fn f273_h3_get(port: u16, path: &str, req: &[(&str, &str)]) -> (u16, Vec<(String, String)>) {
    use bytes::Buf;
    use std::sync::Arc;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let _ = veil::tls_provider::provider::default_provider().install_default();
        let mut tls = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerifyServer))
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let qc = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(tls)).unwrap();
        let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(qc)));
        let conn = ep
            .connect(([127, 0, 0, 1], port).into(), "localhost")
            .unwrap()
            .await
            .unwrap();
        let (mut driver, mut send) = h3::client::new(h3_quinn::Connection::new(conn))
            .await
            .unwrap();
        let drive = tokio::spawn(async move {
            let _ = driver.wait_idle().await;
        });
        let mut b = http::Request::builder()
            .method("GET")
            .uri(format!("https://localhost:{port}{path}"));
        for (k, v) in req {
            b = b.header(*k, *v);
        }
        let mut stream = send.send_request(b.body(()).unwrap()).await.unwrap();
        stream.finish().await.unwrap();
        let resp = stream.recv_response().await.unwrap();
        while let Some(mut chunk) = stream.recv_data().await.unwrap() {
            let n = chunk.remaining();
            chunk.advance(n);
        }
        let headers = resp
            .headers()
            .iter()
            .map(|(n, v)| {
                (
                    n.as_str().to_string(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        drop(send);
        drive.abort();
        ep.close(0u32.into(), b"");
        (resp.status().as_u16(), headers)
    })
}

/// `[route.traffic.cors]` が実際の応答（プリフライト以外）にも効く（F-273）。Respond・File（sendfile / memory）・
/// Proxy（上流が CORS のヘッダを返す・返さない、`override_upstream`）・Redirect を、HTTP/1.1・h2c・TLS の HTTP/2・
/// HTTP/3 で確かめる。許可しないオリジンには付けず、`reject_disallowed` なら 403、CORS の無いルートは変わらない。
#[test]
fn f273_cors_actual_responses_all_protocols() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let www = dir.path().join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("a.txt"), "static file").unwrap();
    let port = free_port();
    let tls_port = free_port();
    let cors = r#"[route.traffic.cors]
allow_origins = ["https://a.example"]
allow_methods = ["GET"]
expose_headers = ["X-Total"]
allow_credentials = true"#;
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls_port}"
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
allow_h2c = true
http2_enabled = true
threads = 1
[logging]
level = "warn"
[tls]
cert_path = "{cert}"
key_path = "{key}"
[http3]
enabled = true

# 上流役（CORS 無し）
[[route]]
[route.conditions]
path = "/plain"
[route.action]
type = "Respond"
body = "plain"

# 上流役（自分で Access-Control-Allow-Origin を返す）
[[route]]
[route.conditions]
path = "/up-acao/*"
[route.action]
type = "File"
path = "{www}"
mode = "sendfile"
[route.security]
add_response_headers = {{ "Access-Control-Allow-Origin" = "https://up.example" }}

[[route]]
[route.conditions]
path = "/respond"
[route.action]
type = "Respond"
body = "respond"
{cors}

[[route]]
[route.conditions]
path = "/static/*"
[route.action]
type = "File"
path = "{www}"
mode = "sendfile"
{cors}

[[route]]
[route.conditions]
path = "/mem"
[route.action]
type = "File"
path = "{www}/a.txt"
mode = "memory"
{cors}

[[route]]
[route.conditions]
path = "/proxy"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{port}/plain"
{cors}

[[route]]
[route.conditions]
path = "/proxy-keep/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{port}/up-acao"
{cors}

[[route]]
[route.conditions]
path = "/proxy-override/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{port}/up-acao"
{cors}
override_upstream = true

[[route]]
[route.conditions]
path = "/redir"
[route.action]
type = "Redirect"
redirect_url = "https://example.com/next"
redirect_status = 302
{cors}

[[route]]
[route.conditions]
path = "/strict"
[route.action]
type = "Respond"
body = "strict"
[route.traffic.cors]
allow_origins = ["https://a.example"]
reject_disallowed = true

[[route]]
[route.conditions]
path = "/any"
[route.action]
type = "Respond"
body = "any"
[route.traffic.cors]
allow_origins = ["*"]
"#,
        cert = tp(&cert),
        key = tp(&key),
        www = tp(&www),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20))
            && wait_for_port(tls_port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );

    type Get<'a> = Box<dyn Fn(&str, &[(&str, &str)]) -> (u16, Vec<(String, String)>) + 'a>;
    // HTTP/3 の無いビルドでは下の push が無くなる
    #[cfg_attr(not(feature = "http3"), allow(unused_mut))]
    let mut protocols: Vec<(&str, Get)> = vec![
        (
            "HTTP/1.1",
            Box::new(|p: &str, h: &[(&str, &str)]| {
                let r = http1_request(port, "GET", p, h, b"").unwrap();
                (r.status, r.headers)
            }),
        ),
        (
            "h2c",
            Box::new(|p: &str, h: &[(&str, &str)]| f273_h2_get(port, false, p, h)),
        ),
        (
            "HTTP/2",
            Box::new(|p: &str, h: &[(&str, &str)]| f273_h2_get(tls_port, true, p, h)),
        ),
    ];
    #[cfg(feature = "http3")]
    protocols.push((
        "HTTP/3",
        Box::new(|p: &str, h: &[(&str, &str)]| f273_h3_get(tls_port, p, h)),
    ));
    let values = |hs: &[(String, String)], name: &str| -> Vec<String> {
        hs.iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
            .collect()
    };
    let ok_origin: &[(&str, &str)] = &[("Origin", "https://a.example")];
    let bad_origin: &[(&str, &str)] = &[("Origin", "https://evil.example")];
    for (proto, get) in &protocols {
        for (path, want_status, want_origin) in [
            ("/respond", 200, "https://a.example"),
            ("/static/a.txt", 200, "https://a.example"),
            ("/mem", 200, "https://a.example"),
            ("/proxy", 200, "https://a.example"),
            ("/proxy-keep/a.txt", 200, "https://up.example"),
            ("/proxy-override/a.txt", 200, "https://a.example"),
            ("/redir", 302, "https://a.example"),
        ] {
            let (st, hs) = get(path, ok_origin);
            let ctx = format!("{proto} {path}: {hs:?}\n{}", veil.log());
            assert_eq!(st, want_status, "{ctx}");
            assert_eq!(
                values(&hs, "access-control-allow-origin"),
                vec![want_origin.to_string()],
                "{ctx}"
            );
            if want_origin == "https://a.example" {
                assert_eq!(
                    values(&hs, "access-control-allow-credentials"),
                    vec!["true".to_string()],
                    "{ctx}"
                );
                assert_eq!(
                    values(&hs, "access-control-expose-headers"),
                    vec!["X-Total".to_string()],
                    "{ctx}"
                );
                assert!(values(&hs, "vary").iter().any(|v| v == "Origin"), "{ctx}");
            }
            // 許可しないオリジン: 処理はするが Access-Control-Allow-Origin は付けない（Vary だけ）
            let (st, hs) = get(path, bad_origin);
            let ctx = format!("{proto} {path} (evil): {hs:?}\n{}", veil.log());
            assert_eq!(st, want_status, "{ctx}");
            if !path.starts_with("/proxy-keep") {
                assert!(
                    values(&hs, "access-control-allow-origin").is_empty(),
                    "{ctx}"
                );
                assert!(values(&hs, "vary").iter().any(|v| v == "Origin"), "{ctx}");
            }
        }
        // reject_disallowed
        assert_eq!(get("/strict", bad_origin).0, 403, "{proto}");
        assert_eq!(get("/strict", ok_origin).0, 200, "{proto}");
        assert_eq!(get("/strict", &[]).0, 200, "{proto}");
        // "*": どのオリジンにも `*`、Vary は付けない
        let (_, hs) = get("/any", bad_origin);
        assert_eq!(
            values(&hs, "access-control-allow-origin"),
            vec!["*".to_string()],
            "{proto}"
        );
        assert!(values(&hs, "vary").is_empty(), "{proto} {hs:?}");
        // CORS の無いルートは変わらない
        let (st, hs) = get("/plain", ok_origin);
        assert_eq!(st, 200);
        assert!(
            hs.iter().all(
                |(n, _)| !n.to_ascii_lowercase().starts_with("access-control")
                    && !n.eq_ignore_ascii_case("vary")
            ),
            "{proto} {hs:?}"
        );
    }
}

// ===================== F-272 =====================

/// 静的配信のキャッシュがディスクの変更に追従する（F-272）。`open_file_cache`・`static_file_cache` を有効期限 600 秒で
/// 有効にし、`watch = true` のルートは同じサイズの `mv` の差し替え・元に戻す・中身の上書き（`cp`）・後から作った
/// ディレクトリの中の差し替えに 2 秒以内に追従し、`watch = false` のルートは古い中身のまま（有効期限まで）なことを、
/// HTTP/1.1・h2c・TLS の HTTP/2・HTTP/3 で確かめる。通知は Linux が inotify、BSD・macOS が kqueue、Windows が
/// ReadDirectoryChangesW（どの OS でも同じ手順で回す）。
#[test]
fn f272_static_cache_follows_disk_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let www_w = dir.path().join("www_w");
    let www_n = dir.path().join("www_n");
    for d in [&www_w, &www_n] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("a.txt"), "AAAA").unwrap();
    }
    let written = std::time::Instant::now();
    let port = free_port();
    let tls_port = free_port();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls_port}"
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
allow_h2c = true
http2_enabled = true
threads = 1
[logging]
level = "warn"
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[http3]
enabled = true
[performance]
open_file_cache_enabled = true
open_file_cache_valid_duration_secs = 600
[static_file_cache]
enabled = true
valid_duration_secs = 600

[[route]]
[route.conditions]
path = "/w/*"
[route.action]
type = "File"
path = "{www_w}"
mode = "sendfile"
[route.open_file_cache]
watch = true
[route.static_file_cache]
watch = true

[[route]]
[route.conditions]
path = "/n/*"
[route.action]
type = "File"
path = "{www_n}"
mode = "sendfile"
[route.open_file_cache]
watch = false
[route.static_file_cache]
watch = false
"#,
        cert = tp(&cert),
        key = tp(&key),
        www_w = tp(&www_w),
        www_n = tp(&www_n),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20))
            && wait_for_port(tls_port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );

    type Get<'a> = Box<dyn Fn(&str) -> (u16, Vec<u8>) + 'a>;
    // HTTP/3 の無いビルドでは下の push が無くなる
    #[cfg_attr(not(feature = "http3"), allow(unused_mut))]
    let mut protocols: Vec<(&str, Get)> = vec![
        (
            "HTTP/1.1",
            Box::new(|p: &str| {
                let r = http1_request(port, "GET", p, &[], b"").unwrap();
                (r.status, r.body)
            }),
        ),
        (
            "h2c",
            Box::new(|p: &str| {
                let (st, _, body) = h2_get_full(port, false, p, &[]);
                (st, body)
            }),
        ),
        (
            "HTTP/2",
            Box::new(|p: &str| {
                let (st, _, body) = h2_get_full(tls_port, true, p, &[]);
                (st, body)
            }),
        ),
    ];
    #[cfg(feature = "http3")]
    protocols.push((
        "HTTP/3",
        Box::new(|p: &str| h3_request(tls_port, "GET", p, b"")),
    ));

    let body_of = |get: &Get, p: &str| -> String {
        let (st, body) = get(p);
        assert_eq!(st, 200, "{p}\n{}", veil.log());
        String::from_utf8_lossy(&body).into_owned()
    };
    // 全プロトコルで `want` になるのを待つ
    let wait_all = |p: &str, want: &str, what: &str| {
        let t = std::time::Instant::now();
        for (proto, get) in &protocols {
            loop {
                let got = body_of(get, p);
                if got == want {
                    break;
                }
                // B-808: 通知が届かなければ有効期限（600 秒）まで古いままなので、上限は長くてよい
                // （機械が数秒止まっても落ちない）
                assert!(
                    t.elapsed() < Duration::from_secs(60),
                    "{proto} {p}: still {got:?} after {what} (want {want:?})\n{}",
                    veil.log()
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    // 同じサイズで `mv` の差し替え（inode が変わる）
    let mv_replace = |root: &std::path::Path, name: &str, body: &str| {
        let tmp = dir.path().join(format!(".tmp-{name}"));
        std::fs::write(&tmp, body).unwrap();
        std::fs::rename(&tmp, root.join(name)).unwrap();
    };

    // B-1220（B-1247）: 変わって 2 秒（`RECENT_SECS`）たたないファイルの本体は、2 秒で確かめ直す。版の時刻は更新時刻と
    // ctime の新しい方で、ctime は過去へ動かせないので、温める前に書いてから 3 秒（2 秒 + 余裕）待つしか無い。待たないと、
    // 期限切れの後にどのプロトコルが先に聞くかで結果が変わる: HTTP/1.1（Linux）は開いた fd と比べて古い本体を保ち、
    // HTTP/2・HTTP/3 は名前で開き直して新しい中身を返す
    std::thread::sleep(Duration::from_secs(3).saturating_sub(written.elapsed()));

    // キャッシュを温める（各プロトコルで 2 回）
    for (_, get) in &protocols {
        for _ in 0..2 {
            assert_eq!(body_of(get, "/w/a.txt"), "AAAA");
            assert_eq!(body_of(get, "/n/a.txt"), "AAAA");
        }
    }

    mv_replace(&www_w, "a.txt", "BBBB");
    mv_replace(&www_n, "a.txt", "BBBB");
    wait_all("/w/a.txt", "BBBB", "same-size mv");
    // 監視しないルートは有効期限（600 秒）まで古い中身のまま
    std::thread::sleep(Duration::from_millis(500));
    for (proto, get) in &protocols {
        assert_eq!(body_of(get, "/n/a.txt"), "AAAA", "{proto} unwatched route");
    }

    // 元に戻す
    mv_replace(&www_w, "a.txt", "AAAA");
    wait_all("/w/a.txt", "AAAA", "mv back");

    // 中身の上書き（同じ inode）
    std::fs::write(www_w.join("a.txt"), "CCCC").unwrap();
    wait_all("/w/a.txt", "CCCC", "in-place overwrite");

    // 起動後に作ったディレクトリの中の差し替え
    std::fs::create_dir(www_w.join("sub")).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    std::fs::write(www_w.join("sub").join("b.txt"), "x1").unwrap();
    wait_all("/w/sub/b.txt", "x1", "new file in a new directory");
    mv_replace(&www_w.join("sub"), "b.txt", "x2");
    wait_all("/w/sub/b.txt", "x2", "mv in a new directory");
}

// ===================== B-348・B-349 =====================

/// 静的配信の 2 つのキャッシュ（open_file_cache のメタデータと fd、static_file_cache の本体）が、ファイルを差し替えた後も
/// 応答ごとに 1 つの版（`Content-Length`・`ETag` と本文が同じ版）を返す（B-348・B-349）。HTTP/1.1 と h2c で同じファイルを
/// 交互に取る。
///
/// - `/a/`（本体キャッシュ無し、open_file_cache は 600 秒）: h2c の読み直し（Linux・FreeBSD の高速経路）が open_file_cache の
///   エントリを fd の無いものに置き換えると、HTTP/1.1 は `mv` で差し替えた後のファイルをパスで開き、エントリの古い大きさで
///   切って返していた（どの版にも無い本文。B-348）。
/// - `/b/`（open_file_cache は 2 秒、本体キャッシュは 600 秒）: 期限の切れた open_file_cache だけが新しい版になると、HTTP/1.1 は
///   古い本体を新しい大きさで切って返し、h2c は新しい版のヘッダで古い本体を返していた（B-349）。
#[test]
fn b348_b349_static_caches_answer_one_version_per_response() {
    let dir = tempfile::tempdir().unwrap();
    let www_a = dir.path().join("www_a");
    let www_b = dir.path().join("www_b");
    for d in [&www_a, &www_b] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(www_a.join("f.txt"), "AAAA").unwrap();
    std::fs::write(www_b.join("f.txt"), "AAAAAAAA").unwrap();
    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
allow_h2c = true
http2_enabled = true
threads = 1
[logging]
level = "warn"
[performance]
open_file_cache_enabled = true
open_file_cache_valid_duration_secs = 600
[static_file_cache]
enabled = true
valid_duration_secs = 600

[[route]]
[route.conditions]
path = "/a/*"
[route.action]
type = "File"
path = "{www_a}"
mode = "sendfile"
[route.static_file_cache]
enabled = false

[[route]]
[route.conditions]
path = "/b/*"
[route.action]
type = "File"
path = "{www_b}"
mode = "sendfile"
[route.open_file_cache]
valid_duration_secs = 2
"#,
        www_a = tp(&www_a),
        www_b = tp(&www_b),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );

    // (本文, ETag)。Content-Length は本文の長さと一致すること
    let h1 = |p: &str| -> (String, Option<String>) {
        let r = http1_request(port, "GET", p, &[], b"").unwrap();
        assert_eq!(r.status, 200, "HTTP/1.1 {p}\n{}", veil.log());
        let body = r.text();
        assert_eq!(
            r.header("content-length"),
            Some(body.len().to_string().as_str()),
            "HTTP/1.1 {p}: the body {body:?} does not match its Content-Length\n{}",
            veil.log()
        );
        (body, r.header("etag").map(str::to_string))
    };
    let h2 = |p: &str| -> (String, Option<String>) {
        let (st, headers, body) = h2_get_full(port, false, p, &[]);
        assert_eq!(st, 200, "h2c {p}\n{}", veil.log());
        let find = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
        let body = String::from_utf8_lossy(&body).into_owned();
        if let Some(cl) = find("content-length") {
            assert_eq!(
                cl,
                body.len().to_string(),
                "h2c {p}: the body {body:?} does not match its Content-Length\n{}",
                veil.log()
            );
        }
        (body, find("etag"))
    };
    // `mv` での差し替え（inode が変わる）
    let mv_replace = |root: &std::path::Path, body: &str| {
        let tmp = dir.path().join(".tmp-f.txt");
        std::fs::write(&tmp, body).unwrap();
        std::fs::rename(&tmp, root.join("f.txt")).unwrap();
    };

    // B-348: HTTP/1.1 がエントリを作り、h2c が読み直す
    assert_eq!(h1("/a/f.txt").0, "AAAA");
    for _ in 0..2 {
        assert_eq!(h2("/a/f.txt").0, "AAAA");
    }
    mv_replace(&www_a, "BBBBBBBB");
    // 有効期限内のエントリは古い版のまま。本文もその版（エントリの fd から送る）
    assert_eq!(h1("/a/f.txt").0, "AAAA", "{}", veil.log());
    // h2c は Linux・FreeBSD では開き直して新しい版を返し、エントリも新しい版にする（ほかの OS はエントリの版のまま）
    let (after, _) = h2("/a/f.txt");
    assert!(
        after == "AAAA" || after == "BBBBBBBB",
        "h2c /a/f.txt: {after:?}"
    );
    assert_eq!(h1("/a/f.txt").0, after, "{}", veil.log());

    // B-349: 本体キャッシュ（600 秒）より先に open_file_cache（2 秒）が期限切れになる
    for _ in 0..2 {
        assert_eq!(h2("/b/f.txt").0, "AAAAAAAA");
    }
    for (body, what) in [("BB", "shrunk"), ("CCCCCCCCCCCC", "grown")] {
        mv_replace(&www_b, body);
        std::thread::sleep(Duration::from_millis(2500));
        // HTTP/1.1 が open_file_cache だけを新しい版にする
        let (got1, etag1) = h1("/b/f.txt");
        assert_eq!(got1, body, "HTTP/1.1 after the file {what}\n{}", veil.log());
        // h2c は新しい版のエントリ（2 秒以内）と同じ版の本文を返す
        let (got2, etag2) = h2("/b/f.txt");
        assert_eq!(got2, body, "h2c after the file {what}\n{}", veil.log());
        assert_eq!(etag2, etag1, "h2c after the file {what}");
    }
}

// ===================== F-271 =====================

/// 1 本の接続で生の HTTP/1.1 の要求を順に送り、応答を Content-Length で区切って読む（F-271。keep-alive の確認用）
#[cfg(feature = "wasm")]
fn http1_raw_keepalive(port: u16, reqs: &[Vec<u8>]) -> Vec<HttpResponse> {
    use std::io::{Read, Write};
    let mut s = connect_local(port, Duration::from_secs(2)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut out = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    for req in reqs {
        s.write_all(req).unwrap();
        loop {
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                let cl: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map(|v| v.trim().parse().unwrap())
                    .unwrap_or(0);
                if buf.len() >= end + 4 + cl {
                    let rest = buf.split_off(end + 4 + cl);
                    out.push(parse_http1_response(&buf).unwrap());
                    buf = rest;
                    break;
                }
            }
            let mut tmp = [0u8; 4096];
            let n = s.read(&mut tmp).unwrap();
            assert!(n > 0, "connection closed after {} responses", out.len());
            buf.extend_from_slice(&tmp[..n]);
        }
    }
    out
}

/// 要求の本文を返すだけの上流（F-271 の `/rewrite`。`Connection: close`）
#[cfg(feature = "wasm")]
fn spawn_body_echo() -> u16 {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(mut s) = s else { continue };
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let (end, cl) = loop {
                    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                        let cl: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        break (end + 4, cl);
                    }
                    match s.read(&mut tmp) {
                        Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                        _ => return,
                    }
                };
                while buf.len() < end + cl {
                    match s.read(&mut tmp) {
                        Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                        _ => return,
                    }
                }
                let body = &buf[end..end + cl];
                let mut resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                resp.extend_from_slice(body);
                let _ = s.write_all(&resp);
            });
        }
    });
    port
}

/// Proxy-Wasm（F-271）: `type = "Respond"` のルートに付けたモジュールが、HTTP/1.1（Content-Length・chunked・
/// keep-alive）・h2c・TLS の HTTP/2・HTTP/3 で要求ヘッダと要求本文のフェーズから答える。`data_files` がプロパティで
/// 読め、本文の書き換えが上流に届く。`instance_reuse = true` は `on_configure` が 1 回だけで http context が増え、
/// トラップの後は新しいインスタンスになる。`false` は要求ごとに新しいインスタンス。
#[cfg(feature = "wasm")]
#[test]
fn f271_wasm_respond_body_phase_reuse_and_data_files() {
    let wasm = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/wasm/baseline_filter.wasm");
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    // 生成される .cwasm を作業ツリーに残さないよう一時ディレクトリへ写す
    let wasm_copy = dir.path().join("baseline_filter.wasm");
    std::fs::copy(&wasm, &wasm_copy).unwrap();
    let dataset = dir.path().join("dataset.json");
    std::fs::write(&dataset, r#"{"items":[1,2,3]}"#).unwrap();
    let echo = spawn_body_echo();
    let port = free_port();
    let tls_port = free_port();
    let caps = r#"
allow_send_local_response = true
allow_request_headers_read = true
allow_request_body_read = true
allow_request_body_write = true
allowed_properties = ["request.*", "plugin_data.*"]
"#;
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls_port}"
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
allow_h2c = true
http2_enabled = true
threads = 1
[logging]
level = "warn"
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[http3]
enabled = true
[wasm]
enabled = true

[[wasm.modules]]
name = "baseline"
path = "{wasm}"
instance_reuse = true
data_files = {{ dataset = "{dataset}" }}
[wasm.modules.capabilities]
{caps}

[[wasm.modules]]
name = "fresh"
path = "{wasm}"
[wasm.modules.capabilities]
{caps}

[[route]]
modules = ["fresh"]
[route.conditions]
path = "/fresh/baseline11"
[route.action]
type = "Respond"
status = 404

[[route]]
modules = ["baseline"]
[route.conditions]
path = "/baseline11"
[route.action]
type = "Respond"
status = 404

[[route]]
modules = ["baseline"]
[route.conditions]
path = "/dataset"
[route.action]
type = "Respond"
status = 404

[[route]]
modules = ["baseline"]
[route.conditions]
path = "/trap"
[route.action]
type = "Respond"
status = 503
body = "fallback"

[[route]]
modules = ["baseline"]
[route.conditions]
path = "/rewrite"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{echo}"
"#,
        cert = tp(&cert),
        key = tp(&key),
        wasm = tp(&wasm_copy),
        dataset = tp(&dataset),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, WASM_STARTUP) && wait_for_port(tls_port, Duration::from_secs(30)),
        "{}",
        veil.log()
    );

    // (メソッド, パス, 本文) → (状態, 本文)
    type Req<'a> = Box<dyn Fn(&str, &str, &[u8]) -> (u16, String) + 'a>;
    let text = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
    // HTTP/3 の分は feature があるときだけ足す（all_protos と同じ）
    #[allow(unused_mut)]
    let mut protocols: Vec<(&str, Req)> = vec![
        (
            "HTTP/1.1",
            Box::new(|m: &str, p: &str, b: &[u8]| {
                let r = http1_request(port, m, p, &[], b).unwrap();
                (r.status, text(r.body))
            }),
        ),
        (
            "h2c",
            Box::new(|m: &str, p: &str, b: &[u8]| {
                let (st, _, body) = h2_request_full(port, false, m, p, &[], b);
                (st, text(body))
            }),
        ),
        (
            "HTTP/2",
            Box::new(|m: &str, p: &str, b: &[u8]| {
                let (st, _, body) = h2_request_full(tls_port, true, m, p, &[], b);
                (st, text(body))
            }),
        ),
    ];
    #[cfg(feature = "http3")]
    protocols.push((
        "HTTP/3",
        Box::new(|m: &str, p: &str, b: &[u8]| {
            let (st, body) = h3_request(tls_port, m, p, b);
            (st, text(body))
        }),
    ));

    for (proto, req) in &protocols {
        let ctx = |what: &str| format!("{proto} {what}\n{}", veil.log());
        // 要求ヘッダのフェーズ（本文なし）
        assert_eq!(
            req("GET", "/baseline11?a=1&b=2", b""),
            (200, "3".into()),
            "{}",
            ctx("GET")
        );
        // 要求本文のフェーズ
        assert_eq!(
            req("POST", "/baseline11?a=1&b=2", b"10"),
            (200, "13".into()),
            "{}",
            ctx("POST")
        );
        // data_files
        assert_eq!(
            req("GET", "/dataset", b""),
            (200, r#"{"items":[1,2,3]}"#.into()),
            "{}",
            ctx("dataset")
        );
        // 本文の書き換えが上流に届く
        assert_eq!(
            req("POST", "/rewrite", b"hello"),
            (200, "rewritten:hello".into()),
            "{}",
            ctx("rewrite")
        );
    }

    // HTTP/1.1 の chunked と keep-alive（フィルタの応答の後も接続を続ける）
    let rs = http1_raw_keepalive(
        port,
        &[
            b"GET /baseline11?a=1&b=2 HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
            b"POST /baseline11?a=5 HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n2\r\n1\r\n0\r\n0\r\n\r\n".to_vec(),
            b"POST /baseline11?a=1 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1\r\n\r\n9".to_vec(),
            b"POST /rewrite HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n0\r\n\r\n".to_vec(),
        ],
    );
    let bodies: Vec<String> = rs.iter().map(|r| r.text()).collect();
    assert_eq!(bodies, ["3", "25", "10", "rewritten:ab"], "{}", veil.log());

    // instance_reuse = true: on_configure は 1 回、http context は増えていく（同じワーカーの HTTP/1.1）
    let seq = |r: &HttpResponse| -> (u32, u32) {
        (
            r.header("x-configure-count").unwrap().parse().unwrap(),
            r.header("x-instance-seq").unwrap().parse().unwrap(),
        )
    };
    let rs = http1_raw_keepalive(
        port,
        &[
            b"GET /baseline11 HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
            b"GET /baseline11 HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
        ],
    );
    let (c1, s1) = seq(&rs[0]);
    let (c2, s2) = seq(&rs[1]);
    assert_eq!((c1, c2), (1, 1), "{}", veil.log());
    assert!(s2 > s1 && s1 > 1, "{s1} {s2}\n{}", veil.log());

    // トラップしたら既定の failure_policy（fail_closed）で本文の無い 503 になり（F-293 からルートの固定応答の
    // "fallback" には落ちない。B-347）、次の要求は新しいインスタンス（http context の数が振り出しに戻る。
    // トラップした要求の on_log が新しいインスタンスで 1 つ作るので 2 以下）
    let r = http1_request(port, "GET", "/trap", &[], b"").unwrap();
    assert_eq!((r.status, r.text()), (503, String::new()), "{}", veil.log());
    let r = http1_request(port, "GET", "/baseline11", &[], b"").unwrap();
    let (c3, s3) = seq(&r);
    assert!(
        c3 == 1 && s3 <= 2 && s3 < s2,
        "{c3} {s3} (before {s2})\n{}",
        veil.log()
    );

    // instance_reuse = false: 毎回新しいインスタンス
    for _ in 0..2 {
        let r = http1_request(port, "GET", "/fresh/baseline11?a=4", &[], b"").unwrap();
        assert_eq!(r.text(), "4", "{}", veil.log());
        assert_eq!(seq(&r), (1, 1), "{}", veil.log());
    }
}

// ===================== B-172 =====================

/// ルートのキャッシュが、前にある header・query 条件のルートを飛ばさない（B-172）。同じ path の 3 つのルート
/// （header 条件・query 条件・条件なし）へ、条件なしの要求を先に送ってから条件に合う要求を送り、first-match の
/// とおり前のルートに行くことを HTTP/1.1・h2c・TLS の HTTP/2・HTTP/3 で確かめる。
#[test]
fn b172_route_cache_keeps_earlier_header_and_query_routes() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let port = free_port();
    let tls_port = free_port();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls_port}"
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
allow_h2c = true
http2_enabled = true
threads = 1
[logging]
level = "warn"
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[http3]
enabled = true

[[route]]
[route.conditions]
path = "/a"
header = {{ "x-mode" = "fresh" }}
[route.action]
type = "Respond"
body = "header"

[[route]]
[route.conditions]
path = "/a"
query = {{ "v" = "1" }}
[route.action]
type = "Respond"
body = "query"

[[route]]
[route.conditions]
path = "/a"
[route.action]
type = "Respond"
body = "plain"
"#,
        cert = tp(&cert),
        key = tp(&key),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20))
            && wait_for_port(tls_port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );

    type Get<'a> = Box<dyn Fn(&str, &[(&str, &str)]) -> (u16, Vec<u8>) + 'a>;
    // HTTP/3 の無いビルドでは下の push が無くなる
    #[cfg_attr(not(feature = "http3"), allow(unused_mut))]
    let mut protocols: Vec<(&str, Get)> = vec![
        (
            "HTTP/1.1",
            Box::new(|p: &str, h: &[(&str, &str)]| {
                let r = http1_request(port, "GET", p, h, b"").unwrap();
                (r.status, r.body)
            }),
        ),
        (
            "h2c",
            Box::new(|p: &str, h: &[(&str, &str)]| {
                let (st, _, body) = h2_get_full(port, false, p, h);
                (st, body)
            }),
        ),
        (
            "HTTP/2",
            Box::new(|p: &str, h: &[(&str, &str)]| {
                let (st, _, body) = h2_get_full(tls_port, true, p, h);
                (st, body)
            }),
        ),
    ];
    #[cfg(feature = "http3")]
    protocols.push((
        "HTTP/3",
        Box::new(|p: &str, h: &[(&str, &str)]| h3_request_with_headers(tls_port, "GET", p, h, b"")),
    ));

    for (proto, get) in &protocols {
        for round in 0..3 {
            for (path, headers, want) in [
                ("/a", &[][..], "plain"),
                ("/a", &[("x-mode", "fresh")][..], "header"),
                ("/a?v=1", &[][..], "query"),
                ("/a?v=2", &[("x-mode", "stale")][..], "plain"),
            ] {
                let (st, body) = get(path, headers);
                assert_eq!(st, 200, "{proto} {path} {headers:?}\n{}", veil.log());
                assert_eq!(
                    String::from_utf8_lossy(&body),
                    want,
                    "{proto} round {round}: {path} {headers:?}"
                );
            }
        }
    }
}

// ===================== B-186・B-188・B-189（Proxy-Wasm の HTTP/1.1 の接続の継続） =====================

/// baseline-filter（F-271）のルートを平文の HTTP/1.1 で待ち受ける veil を起動する（`/rewrite` の上流は本文のエコー）
#[cfg(feature = "wasm")]
fn spawn_baseline_wasm(dir: &std::path::Path) -> (VeilProcess, u16) {
    let wasm = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/wasm/baseline_filter.wasm");
    // 生成される .cwasm を作業ツリーに残さないよう一時ディレクトリへ写す
    let wasm_copy = dir.join("baseline_filter.wasm");
    std::fs::copy(&wasm, &wasm_copy).unwrap();
    let echo = spawn_body_echo();
    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
[wasm]
enabled = true

[[wasm.modules]]
name = "baseline"
path = "{wasm}"
[wasm.modules.capabilities]
allow_send_local_response = true
allow_request_headers_read = true
allow_request_body_read = true
allow_request_body_write = true
allowed_properties = ["request.*", "plugin_data.*"]

[[route]]
modules = ["baseline"]
[route.conditions]
path = "/baseline11"
[route.action]
type = "Respond"
status = 404

[[route]]
modules = ["baseline"]
[route.conditions]
path = "/dataset"
[route.action]
type = "Respond"
status = 404

[[route]]
modules = ["baseline"]
[route.conditions]
path = "/rewrite"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{echo}"
"#,
        wasm = tp(&wasm_copy),
    );
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let mut veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    wait_baseline_wasm_serving(&mut veil, port);
    (veil, port)
}

/// [`spawn_baseline_wasm`] の veil との接続と読み取りの期限（B-808: 届くのを待つだけなので長くする。機械が数秒止まっても
/// 落ちない）
#[cfg(feature = "wasm")]
const BASELINE_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// 起動した veil が要求に答えるまで待つ（B-808）。ポートが受けるだけでは足りない（FreeBSD のゲストで、受けたのを見た直後の
/// connect が拒否された）ので、応答まで確かめる。veil が終わったら待たずに落とす。上限は固まった veil を切り上げるためだけ
#[cfg(feature = "wasm")]
fn wait_baseline_wasm_serving(veil: &mut VeilProcess, port: u16) {
    use std::io::Write;
    let started = std::time::Instant::now();
    // 接続の失敗の回数・そのうち一度受けた後の回数・最後の種類。受ける前の拒否は起動中なら起きるが、受けた後の拒否は
    // 起きないはずなので、待ちの終わりに残す（成功した試験の出力にも残るように、標準エラーへ直接書く）
    let (mut failures, mut after_accept, mut last_error) = (0u32, 0u32, None);
    let mut accepted = false;
    let failed = loop {
        if let Some(status) = veil.wait_exit(Duration::ZERO) {
            break Some(format!("veil exited during startup: {status:?}"));
        }
        match connect_once(port, Duration::from_secs(1)) {
            Ok(mut s) => {
                accepted = true;
                let _ = s.set_read_timeout(Some(BASELINE_IO_TIMEOUT));
                let sent = s.write_all(
                    b"GET /baseline11?a=1 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                );
                if sent.is_ok()
                    && read_one_response(&mut s, &mut Vec::new(), false)
                        .is_some_and(|r| r.status == 200 && r.text() == "1")
                {
                    break None;
                }
            }
            Err(e) => {
                failures += 1;
                after_accept += u32::from(accepted);
                last_error = Some(e.kind());
            }
        }
        if started.elapsed() >= WASM_STARTUP {
            break Some(format!("veil did not answer within {WASM_STARTUP:?}"));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if let Some(last) = last_error {
        let _ = writeln!(
            std::io::stderr(),
            "veil startup wait on port {port}: {failures} failed connects \
             ({after_accept} after a connect had succeeded), last error {last:?}"
        );
    }
    if let Some(why) = failed {
        panic!("{why}\n{}", veil.log());
    }
}

/// [`spawn_baseline_wasm`] の veil へ接続する（失敗は veil のログを添えて落とす）
#[cfg(feature = "wasm")]
fn connect_baseline(veil: &VeilProcess, port: u16) -> std::net::TcpStream {
    let s = connect_local(port, BASELINE_IO_TIMEOUT)
        .unwrap_or_else(|e| panic!("connect to veil: {e}\n{}", veil.log()));
    s.set_read_timeout(Some(BASELINE_IO_TIMEOUT)).unwrap();
    s
}

/// HTTP/1.1 の応答を 1 つ読む（`head` は HEAD の応答＝Content-Length があっても本文を読まない）。
/// `buf` は前の応答の後ろに読んだ分を持ち越す。接続が閉じた・時間切れなら `None`
#[cfg(feature = "wasm")]
fn read_one_response(
    s: &mut std::net::TcpStream,
    buf: &mut Vec<u8>,
    head: bool,
) -> Option<HttpResponse> {
    use std::io::Read;
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let h = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let cl: usize = if head || h.starts_with("http/1.1 1") {
                0
            } else {
                h.lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map(|v| v.trim().parse().unwrap())
                    .unwrap_or(0)
            };
            if buf.len() >= end + 4 + cl {
                let rest = buf.split_off(end + 4 + cl);
                let mut r = parse_http1_response(buf).unwrap();
                if head {
                    r.body.clear();
                }
                *buf = rest;
                return Some(r);
            }
        }
        let mut tmp = [0u8; 4096];
        match s.read(&mut tmp) {
            Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
            _ => return None,
        }
    }
}

/// B-186: 本文の末尾と次の要求が同じ書き込みで届いても、次の要求を失わない（Wasm の要求本文の段の
/// ローカル応答・本文を書き換えて上流へ送る経路・要求ヘッダの段のローカル応答の本文の読み捨て。
/// 以前は本文の残りを読むときに次の要求を捨て、クライアントは応答を待ったまま止まった）
#[cfg(feature = "wasm")]
#[test]
fn b186_wasm_paths_keep_pipelined_request_after_body() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let (veil, port) = spawn_baseline_wasm(dir.path());
    let next = b"GET /baseline11?a=7 HTTP/1.1\r\nHost: localhost\r\n\r\n";
    for (name, first, rest, want) in [
        (
            "body phase local response (Content-Length)",
            &b"POST /baseline11?a=1 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n1"[..],
            &b"0"[..],
            "11",
        ),
        (
            "body phase local response (chunked)",
            &b"POST /baseline11?a=1 HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n1"[..],
            &b"0\r\n0\r\n\r\n"[..],
            "11",
        ),
        (
            "body rewritten and proxied",
            &b"POST /rewrite HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\na"[..],
            &b"b"[..],
            "rewritten:ab",
        ),
        (
            "header phase local response drains the body",
            &b"POST /dataset HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\na"[..],
            &b"b"[..],
            "",
        ),
    ] {
        let mut s = connect_baseline(&veil, port);
        s.write_all(first).unwrap();
        // veil がヘッダと本文の先頭を読んでから、本文の残りと次の要求を 1 回で送る
        std::thread::sleep(Duration::from_millis(300));
        let mut tail = rest.to_vec();
        tail.extend_from_slice(next);
        s.write_all(&tail).unwrap();
        let mut buf = Vec::new();
        let r1 = read_one_response(&mut s, &mut buf, false)
            .unwrap_or_else(|| panic!("{name}: no first response\n{}", veil.log()));
        assert_eq!(r1.status, 200, "{name}\n{}", veil.log());
        if !want.is_empty() {
            assert_eq!(r1.text(), want, "{name}");
        }
        let r2 = read_one_response(&mut s, &mut buf, false)
            .unwrap_or_else(|| panic!("{name}: the pipelined request was lost\n{}", veil.log()));
        assert_eq!((r2.status, r2.text()), (200, "7".into()), "{name}");
    }
}

/// B-188: HEAD の要求へのフィルタのローカル応答に本文を書かない（接続を続けるので、書くと次の応答がずれる）
#[cfg(feature = "wasm")]
#[test]
fn b188_wasm_local_response_to_head_has_no_body() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let (veil, port) = spawn_baseline_wasm(dir.path());
    let mut s = connect_baseline(&veil, port);
    s.write_all(b"HEAD /baseline11?a=12345 HTTP/1.1\r\nHost: localhost\r\n\r\nGET /baseline11?a=7 HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    let mut buf = Vec::new();
    let r1 = read_one_response(&mut s, &mut buf, true).expect("HEAD response");
    assert_eq!(r1.status, 200, "{}", veil.log());
    assert_eq!(r1.header("content-length"), Some("5"), "{:?}", r1.headers);
    let r2 = read_one_response(&mut s, &mut buf, false).expect("GET response");
    assert_eq!((r2.status, r2.text()), (200, "7".into()), "{}", veil.log());
}

/// B-189: chunked + `Expect: 100-continue` の要求に、Wasm の要求本文の段が本文を読む前に 100 Continue を返す
/// （以前は返さずに本文を待ち、100 Continue を待つクライアントと互いに待って止まった）
#[cfg(feature = "wasm")]
#[test]
fn b189_wasm_body_phase_sends_100_continue_for_chunked() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let (veil, port) = spawn_baseline_wasm(dir.path());
    let mut s = connect_baseline(&veil, port);
    s.write_all(b"POST /baseline11?a=1 HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nExpect: 100-continue\r\n\r\n").unwrap();
    // 本文を送る前に 100 Continue が届く
    let mut got = Vec::new();
    while !got.windows(4).any(|w| w == b"\r\n\r\n") {
        let mut tmp = [0u8; 256];
        let n = s.read(&mut tmp).unwrap_or_else(|e| {
            panic!(
                "no 100 Continue ({e}): {:?}\n{}",
                String::from_utf8_lossy(&got),
                veil.log()
            )
        });
        assert!(n > 0, "closed: {:?}", String::from_utf8_lossy(&got));
        got.extend_from_slice(&tmp[..n]);
    }
    assert!(
        got.starts_with(b"HTTP/1.1 100"),
        "{:?}",
        String::from_utf8_lossy(&got)
    );
    let end = got.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let mut buf = got.split_off(end + 4);
    s.write_all(b"2\r\n41\r\n0\r\n\r\n").unwrap();
    let r = read_one_response(&mut s, &mut buf, false).expect("final response");
    assert_eq!((r.status, r.text()), (200, "42".into()), "{}", veil.log());
}

// ===================== B-192 =====================

/// B-192: 起動時の設定に `watch = true` があっても、静的配信の監視スレッドは seccomp を掛けた後に作られ、
/// フィルタの下で動く（以前は設定のロード＝サンドボックスの前に作られ、制限の外で動き続けた）
#[cfg(target_os = "linux")]
#[test]
fn b192_fswatch_thread_runs_under_seccomp() {
    let dir = tempfile::tempdir().unwrap();
    let www = dir.path().join("www");
    std::fs::create_dir(&www).unwrap();
    std::fs::write(www.join("a.txt"), b"hello").unwrap();
    let port = free_port();
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
[security]
enable_seccomp = true
seccomp_mode = "log"
[static_file_cache]
enabled = true
watch = true

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "File"
path = "{www}"
"#,
        www = tp(&www),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    let task_dir = format!("/proc/{}/task", veil.pid());
    // (スレッド名, Seccomp の値)
    let threads = || -> Vec<(String, String)> {
        std::fs::read_dir(&task_dir)
            .unwrap()
            .flatten()
            .filter_map(|t| {
                let status = std::fs::read_to_string(t.path().join("status")).ok()?;
                let field = |k: &str| {
                    status
                        .lines()
                        .find_map(|l| l.strip_prefix(k))
                        .map(|v| v.trim().to_string())
                };
                Some((field("Name:")?, field("Seccomp:")?))
            })
            .collect()
    };
    let mut found = None;
    assert!(
        wait_until(Duration::from_secs(10), || {
            found = threads().into_iter().find(|(n, _)| n == "veil-fswatch");
            found.is_some()
        }),
        "no veil-fswatch thread: {:?}\n{}",
        threads(),
        veil.log()
    );
    let (_, seccomp) = found.unwrap();
    if threads().iter().all(|(_, s)| s == "0") {
        // seccomp を掛けられない環境（allow_security_failures 無しなら起動しないので、ここには来ない）
        eprintln!("seccomp is not applied in this environment; skipping");
        return;
    }
    assert_eq!(
        seccomp,
        "2",
        "veil-fswatch runs outside the seccomp filter: {:?}",
        threads()
    );
}

/// B-181: fd の上限（EMFILE）で accept が失敗し続けても、ワーカーは空回りせずに他の接続を進め、
/// 接続が閉じて fd が空いたら受理を再開する（以前は reactor で accept のループが Pending を返さず、
/// 閉じられた接続も片付かないまま固まった）。
#[cfg(unix)]
#[test]
fn b181_accept_recovers_after_running_out_of_file_descriptors() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let www = dir.path().join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("index.html"), "plain").unwrap();
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
"#,
            www = tp(&www)
        ),
    )
    .unwrap();
    // veil は soft を hard まで上げるので、hard ごと下げてから exec する
    let bin = veil_bin();
    let veil = VeilProcess::spawn_with(
        std::path::Path::new("/bin/sh"),
        std::path::Path::new(""),
        &[],
        &[
            "-c",
            "ulimit -n 128 && exec \"$0\" -c \"$1\"",
            bin.to_str().unwrap(),
            cfg_path.to_str().unwrap(),
        ],
    );
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    assert_eq!(http1_get(port, "/").expect("before").status, 200);
    // 上限を超える数の接続を張る（受理されない分はバックログに残る）
    let mut held = Vec::new();
    for _ in 0..200 {
        if let Ok(s) = connect_once(port, Duration::from_secs(2)) {
            held.push(s);
        }
    }
    std::thread::sleep(Duration::from_secs(1));
    drop(held);
    // 閉じた接続が片付けば、新しい要求は受理される
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut last = None;
    while std::time::Instant::now() < deadline {
        match http1_get(port, "/") {
            Ok(r) if r.status == 200 => {
                last = None;
                break;
            }
            other => last = Some(format!("{:?}", other.map(|r| r.status))),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        last.is_none(),
        "not served after the descriptors were freed: {:?}\n{}",
        last,
        veil.log()
    );
}

/// B-210: `Expect: 100-continue` の要求がルートの本文の上限（`[route.security] max_request_body_size`）を超えるなら、
/// 100 Continue を返さずに 413 を返す（以前は先に 100 Continue を返し、クライアントが本文を送り始めてから 413 で閉じたため、
/// Windows では未読の本文で RST になり 413 が届かなかった）。上限内の要求には従来どおり 100 Continue を返す。
#[test]
fn b210_expect_continue_waits_for_route_body_limit() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let www = dir.path().join("www");
    std::fs::create_dir_all(&www).unwrap();
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
[route.security]
max_request_body_size = 1000
"#,
            www = tp(&www)
        ),
    )
    .unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "{}",
        veil.log()
    );
    // 本文を送らずに最初の応答行を読む
    let first_line = |len: usize| -> String {
        let mut s = connect(port).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "POST /upload HTTP/1.1\r\nHost: x\r\nContent-Length: {len}\r\nExpect: 100-continue\r\n\r\n"
        )
        .unwrap();
        let mut buf = [0u8; 256];
        let n = s.read(&mut buf).unwrap_or(0);
        String::from_utf8_lossy(&buf[..n])
            .lines()
            .next()
            .unwrap_or("")
            .to_string()
    };
    let over = first_line(5000);
    assert!(over.starts_with("HTTP/1.1 413"), "{over:?}\n{}", veil.log());
    let under = first_line(100);
    assert!(
        under.starts_with("HTTP/1.1 100"),
        "{under:?}\n{}",
        veil.log()
    );
}

/// 受けた要求のヘッダ部をそのまま本文で返す上流（B-232: 上流に届いた転送ヘッダを見る）。
fn spawn_head_echo() -> u16 {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let incoming = incoming_until_test_end(l);
    std::thread::spawn(move || {
        for s in incoming {
            let Ok(mut s) = s else { continue };
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                // 1 接続で複数の要求（上流の接続の再利用）を受ける
                loop {
                    let end = loop {
                        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break end + 4;
                        }
                        match s.read(&mut tmp) {
                            Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                            _ => return,
                        }
                    };
                    let head: Vec<u8> = buf.drain(..end).collect();
                    let mut resp =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", head.len())
                            .into_bytes();
                    resp.extend_from_slice(&head);
                    if s.write_all(&resp).is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

/// B-682: 断られたリロード（`Server`・`Via`・`Alt-Svc` を変え、同じリロードでルートの解決が開けない File のルート
/// 〈`mode = "memory"` でディレクトリを指す〉を足す）の後も、応答の `Server`・`Alt-Svc` と上流への要求の `Via` は前の
/// 値のまま。無いパスの File のルートは検証（3 つを書き換えていた所より前）が断るので、ルートの解決で断られるものを
/// 使う。以前は読み込みがルートの解決の前にこの 3 つのプロセス全体の値を書き換え、ルートは前のままなのに 3 つだけ
/// 断られた設定の値になった。通った
/// リロードの後は新しい値になり、読み込みで作る固定応答（`type = "Respond"`。HTTP/1.1 は応答全体をロード時に作る）も
/// 新しい値を持つ。HTTP/1.1・h2c・HTTP/2・HTTP/3 で、上流へ中継する経路と固定応答の経路を確かめる（`Alt-Svc` は起動時に
/// 付いていた応答だけ）
#[cfg(unix)]
#[test]
fn b682_rejected_reload_keeps_server_via_and_alt_svc() {
    use standalone::parity::{all_protos, fetch, Ports, Proto};
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let echo = spawn_head_echo();
    let ports = Ports::alloc();
    // memory のルートはファイルだけを読む。ディレクトリはルートの解決で断られる（在るので検証は通る）
    let not_a_file = dir.path().join("www");
    std::fs::create_dir_all(&not_a_file).unwrap();
    let config = |tag: &str, ma: u32, bad_route: bool| {
        let bad = if bad_route {
            format!(
                "[[route]]\n[route.conditions]\npath = \"/bad\"\n[route.action]\ntype = \"File\"\npath = \"{}\"\nmode = \"memory\"\n",
                tp(&not_a_file)
            )
        } else {
            String::new()
        };
        format!(
            r#"
[server]
listen = "127.0.0.1:{tls}"
listen_cleartext = "127.0.0.1:{clear}"
enable_secure_redirect = false
allow_h2c = true
http2_enabled = true
threads = 1
server_header_enabled = true
server_header_value = "veil-{tag}"
[logging]
level = "info"
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
[http3]
enabled = true
alt_svc = 'h3=":{tls}"; ma={ma}'
[performance]
via_header_enabled = true
via_header_hostname = "via-{tag}"
[[route]]
[route.conditions]
path = "/echo"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{echo}"
{bad}
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "fixed"
"#,
            tls = ports.tls,
            clear = ports.clear,
            cert = tp(&cert),
            key = tp(&key),
        )
    };
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config("before", 111, false)).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(ports.clear, Duration::from_secs(30))
            && wait_for_port(ports.tls, Duration::from_secs(10)),
        "{}",
        veil.log()
    );
    // プロトコル・経路ごとの (Server, Alt-Svc, 上流が受けた要求の `Via` の印〈中継の経路だけ〉)
    type Seen = Vec<(
        Proto,
        &'static str,
        Option<String>,
        Option<String>,
        Option<String>,
    )>;
    let observe = || -> Seen {
        let mut seen = Vec::new();
        for proto in all_protos() {
            for path in ["/echo", "/fixed"] {
                let r = fetch(proto, ports, "GET", path, &[], b"");
                assert_eq!(r.status, 200, "{proto:?} {path}\n{}", veil.log());
                let via = (path == "/echo").then(|| {
                    let body = r.text();
                    ["before", "rejected", "after"]
                        .into_iter()
                        .find(|t| body.contains(&format!("via-{t}")))
                        .unwrap_or("none")
                        .to_string()
                });
                seen.push((
                    proto,
                    path,
                    r.header("server").map(str::to_string),
                    r.header("alt-svc").map(str::to_string),
                    via,
                ));
            }
        }
        seen
    };
    let alt_svc = |ma: u32| format!("h3=\":{}\"; ma={ma}", ports.tls);
    let before = observe();
    for (proto, path, server, alt, via) in &before {
        assert_eq!(server.as_deref(), Some("veil-before"), "{proto:?} {path}");
        if let Some(via) = via {
            assert_eq!(via, "before", "{proto:?} {path}");
        }
        if *proto == Proto::H1 {
            assert_eq!(
                alt.as_deref(),
                Some(alt_svc(111).as_str()),
                "{proto:?} {path}"
            );
        }
    }
    let reload = |done: &str| {
        let count = || veil.log().matches(done).count();
        let n = count();
        veil.sighup();
        assert!(
            wait_until(Duration::from_secs(20), || count() > n),
            "no {done:?} after SIGHUP\n{}",
            veil.log()
        );
    };

    // 断られるリロード: 3 つとも前の値のまま
    std::fs::write(&cfg_path, config("rejected", 222, true)).unwrap();
    reload("Failed to reload configuration");
    assert!(
        veil.log()
            .contains("Memory mode not supported for directories"),
        "the reload was not refused for the route that cannot be opened\n{}",
        veil.log()
    );
    let after_rejected = observe();
    assert_eq!(
        after_rejected,
        before,
        "a refused reload changed Server, Via or Alt-Svc\n{}",
        veil.log()
    );

    // 通るリロード: 新しい値（固定応答の HTTP/1.1 の応答全体も）
    std::fs::write(&cfg_path, config("after", 333, false)).unwrap();
    reload("New requests will use updated routes");
    let after = observe();
    for ((proto, path, server, alt, via), (_, _, _, alt_before, _)) in after.iter().zip(&before) {
        assert_eq!(
            server.as_deref(),
            Some("veil-after"),
            "{proto:?} {path}\n{}",
            veil.log()
        );
        if let Some(via) = via {
            assert_eq!(via, "after", "{proto:?} {path}");
        }
        if alt_before.is_some() {
            assert_eq!(
                alt.as_deref(),
                Some(alt_svc(333).as_str()),
                "{proto:?} {path}"
            );
        }
    }
}

/// B-232: 既定（append）では、信頼しないクライアントが送った X-Forwarded-For・X-Real-IP・X-Forwarded-Proto・
/// Forwarded は上流へ届かず、X-Forwarded-For にクライアントの IP が入る。`trusted_proxies` に入る送信元からは
/// 受けた値が残り、X-Forwarded-For が足される。`passthrough` は以前のまま。HTTP/1.1・h2c・TLS の HTTP/2 で同じ。
#[test]
fn b232_forwarded_headers_append_trusted_and_passthrough() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let echo = spawn_head_echo();
    let port = free_port();
    let tls_port = free_port();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls_port}"
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
allow_h2c = true
http2_enabled = true
threads = 1
[logging]
level = "warn"
[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false

[[route]]
[route.conditions]
path = "/trusted/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{echo}"
[route.security]
trusted_proxies = ["127.0.0.0/8"]

[[route]]
[route.conditions]
path = "/pass/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{echo}"
[route.security]
forwarded_headers = "passthrough"

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:{echo}"
"#,
        cert = tp(&cert),
        key = tp(&key),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(30))
            && wait_for_port(tls_port, Duration::from_secs(30)),
        "{}",
        veil.log()
    );
    let sent: &[(&str, &str)] = &[
        ("X-Forwarded-For", "1.2.3.4"),
        ("X-Real-IP", "1.2.3.4"),
        ("X-Forwarded-Proto", "gopher"),
        ("Forwarded", "for=1.2.3.4"),
    ];
    type Req<'a> = Box<dyn Fn(&str) -> String + 'a>;
    let protocols: Vec<(&str, Req)> = vec![
        (
            "HTTP/1.1",
            Box::new(|p: &str| {
                let r = http1_request(port, "GET", p, sent, b"").unwrap();
                String::from_utf8_lossy(&r.body).to_ascii_lowercase()
            }),
        ),
        (
            "h2c",
            Box::new(|p: &str| {
                let (_, _, b) = h2_request_full(port, false, "GET", p, sent, b"");
                String::from_utf8_lossy(&b).to_ascii_lowercase()
            }),
        ),
        (
            "HTTP/2",
            Box::new(|p: &str| {
                let (_, _, b) = h2_request_full(tls_port, true, "GET", p, sent, b"");
                String::from_utf8_lossy(&b).to_ascii_lowercase()
            }),
        ),
    ];
    for (proto, req) in &protocols {
        let head = req("/plain/x");
        assert!(
            head.contains("x-forwarded-for: 127.0.0.1\r\n"),
            "{proto}: {head}"
        );
        assert!(!head.contains("1.2.3.4"), "{proto}: {head}");
        assert!(!head.contains("gopher"), "{proto}: {head}");

        let head = req("/trusted/x");
        assert!(
            head.contains("x-forwarded-for: 1.2.3.4\r\n"),
            "{proto}: {head}"
        );
        assert!(
            head.contains("x-forwarded-for: 127.0.0.1\r\n"),
            "{proto}: {head}"
        );
        assert!(
            head.contains("x-forwarded-proto: gopher"),
            "{proto}: {head}"
        );

        let head = req("/pass/x");
        assert!(
            head.contains("x-forwarded-for: 1.2.3.4\r\n"),
            "{proto}: {head}"
        );
        assert!(!head.contains("127.0.0.1\r\n"), "{proto}: {head}");
        assert!(head.contains("x-real-ip: 1.2.3.4"), "{proto}: {head}");
    }
}

// ===================== B-343 =====================

/// B-343: 標準出力・標準エラーへ書けなくても（ディスク満杯・`/dev/full`）落ちずに要求を処理し続け、
/// SIGTERM で正常に終わる。以前は ftlog のロガースレッドが書き込みの失敗を `eprintln!` で報告しようとして
/// panic し、次のログの呼び出しが panic → `LoggerGuard` の Drop の中で再び panic して abort していた。
#[cfg(target_os = "linux")]
#[test]
fn b343_unwritable_log_output_does_not_abort() {
    use std::process::{Child, Command, Stdio};

    // 失敗したアサーションでプロセスを残さない
    struct KillOnDrop(Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let www = dir.path().join("www");
    std::fs::create_dir_all(&www).unwrap();
    std::fs::write(www.join("index.html"), "full").unwrap();
    // info のログ・アクセスログの両方を毎回書こうとさせる
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 2
[logging]
level = "info"
[access_log]
enabled = true
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "{www}"
"#,
        www = tp(&www)
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let full = || {
        Stdio::from(
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
    };
    let mut veil = KillOnDrop(
        Command::new(veil_bin())
            .arg("-c")
            .arg(&cfg_path)
            .stdout(full())
            .stderr(full())
            .spawn()
            .expect("failed to spawn veil"),
    );
    // 落ちたら 20 秒待たずに分かるように、終了も見ながら待つ（修正前は起動中に 134 で abort した）
    wait_until(Duration::from_secs(20), || {
        connect_once(port, Duration::from_millis(200)).is_ok()
            || !matches!(veil.0.try_wait(), Ok(None))
    });
    assert!(
        matches!(veil.0.try_wait(), Ok(None)) && wait_for_port(port, Duration::from_secs(1)),
        "veil did not start: {:?}",
        veil.0.try_wait()
    );
    for i in 0..50 {
        let resp = http1_get(port, "/index.html")
            .unwrap_or_else(|e| panic!("request {i}: {e} ({:?})", veil.0.try_wait()));
        assert_eq!(resp.status, 200);
        assert_eq!(resp.text(), "full");
    }
    // ロガースレッドは 200ms ごとに flush を試みる。その後も生きていて要求を処理できる
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        veil.0.try_wait().unwrap().is_none(),
        "veil exited while its log output was full: {:?}",
        veil.0.try_wait()
    );
    assert_eq!(http1_get(port, "/index.html").unwrap().status, 200);

    unsafe {
        libc::kill(veil.0.id() as i32, libc::SIGTERM);
    }
    let status = wait_until(Duration::from_secs(20), || {
        matches!(veil.0.try_wait(), Ok(Some(_)))
    });
    assert!(status, "veil did not exit after SIGTERM");
    let status = veil.0.wait().unwrap();
    assert!(status.success(), "exit status after SIGTERM: {status:?}");
}

// B-816: ユーザー空間の TLS の HTTP/2 で相手が送り続ける間、同じワーカーのほかの接続が進む
#[cfg(all(feature = "http2", feature = "http3"))]
#[path = "standalone/coop_budget_tests.rs"]
mod coop_budget_tests;

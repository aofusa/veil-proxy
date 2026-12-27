//! 静的配信（[`h2_sendfile`]）が要求のタスクから渡すものの試験（B-936・B-948）

use super::*;

/// 応答の本文の渡し方
#[derive(Debug, PartialEq)]
enum Sent {
    /// 見出しで終わり
    Nothing,
    /// 丸ごと読んだ本文
    Whole(Vec<u8>),
    /// 接続のループが塊で引き取る
    Pulled,
}

/// `/<name>` を求める。ランタイムの無い新しいスレッドで動かすので offload はその場で終わり、1 回の poll で、送り終えるか引き取りの
/// 許しを待つ所まで進む
fn get(
    slot: &std::sync::Arc<cache::RootSlot>,
    method: &'static str,
    name: &str,
    headers: &[(&'static str, &str)],
    precompressed: &[&str],
) -> (u16, Vec<(Bytes, Bytes)>, Sent) {
    let (status, headers, sent, _) =
        get_with(slot, method, name, headers, precompressed, Setup::default());
    (status, headers, sent)
}

/// 求め方
#[derive(Clone, Copy, Default)]
struct Setup {
    /// 丸ごと読む枠を使い切っておく
    exhausted: bool,
    /// その場の圧縮（gzip）のあるルート
    gzip: bool,
    /// この大きさのファイルの全体の読みを失敗させる
    unreadable: Option<u64>,
    /// `RWF_NOWAIT` を使えないことにする（Linux。ほかの OS はいつもワーカーの上で読まない）
    #[cfg(feature = "cache")]
    no_nowait: bool,
    /// 応答を 1 つしか積めない相手（見出しの後、本文の送りが待つ）
    stalled: bool,
    /// その場の圧縮のための読みの枠（プロセス全体）を使い切っておく
    no_compress_budget: bool,
    /// 圧縮した結果の場所（プロセス全体）を使い切っておく
    no_result_room: bool,
}

/// 1 つの応答のためにしたこと（最初の要求で埋まるスレッドごとの覚えを除くため、同じスレッドの 2 回目を数える）
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Cost {
    /// 事前圧縮の兄弟を開いた（開こうとした）回数
    sibling_opens: u32,
    /// ワーカーの上の待たない読みを呼んだ回数
    #[cfg(feature = "cache")]
    worker_reads: u32,
    /// offload の回数
    #[cfg(feature = "cache")]
    hops: u64,
    /// 要求のタスクを作ってから止まるまでの確保の回数
    #[cfg(feature = "alloc-stats")]
    allocs: u64,
}

/// [`get`] の、求め方を選べて、費用も返す版
fn get_with(
    slot: &std::sync::Arc<cache::RootSlot>,
    method: &'static str,
    name: &str,
    headers: &[(&'static str, &str)],
    precompressed: &[&str],
    setup: Setup,
) -> (u16, Vec<(Bytes, Bytes)>, Sent, Cost) {
    let run_once = || {
        let root = cache::RootBinding::new(std::sync::Arc::clone(slot));
        let ctx = H2RequestCtx {
            method: Bytes::from_static(method.as_bytes()),
            path: Bytes::from(format!("/{name}")),
            authority: Bytes::new(),
            protocol: None,
            headers: headers
                .iter()
                .map(|(n, v)| crate::http2::hpack::HeaderField::new(n.as_bytes(), v.to_string()))
                .collect(),
            header_size: 0,
            header_count: headers.len(),
            body: Bytes::new(),
            #[cfg(feature = "wasm")]
            trailers: Vec::new(),
            client: std::rc::Rc::new(H2Client::new(
                "127.0.0.1",
                SocketAddr::from(([127, 0, 0, 1], 1)),
                -1,
            )),
            redirect_https: None,
            #[cfg(feature = "handler")]
            tls: false,
            start: crate::logging::request_start_instant(),
            route: None,
            denied: None,
        };
        let content = cache::StaticContentCacheRouteConfig {
            enabled: Some(false),
            ..Default::default()
        };
        let security = SecurityConfig::default();
        let compression = CompressionConfig {
            enabled: setup.gzip,
            preferred_encodings: vec!["gzip".into()],
            ..Default::default()
        };
        let precompressed = crate::config::Precompressed::parse(precompressed).unwrap();
        #[cfg(feature = "wasm")]
        let wasm_modules = crate::wasm_plugin_config::WasmModules::default();
        let cap = if setup.stalled {
            1
        } else {
            H2_RESP_CHANNEL_CAP
        };
        let (tx, rx) = crate::stream_channel::channel::<H2RespMsg>(cap);
        let notify = crate::stream_channel::Notify::new();
        let mut msgs = Vec::new();
        #[cfg(feature = "cache")]
        crate::runtime::offload::reset_offload_call_count();
        let sibling_opens = cache::test_hooks::sibling_opens();
        #[cfg(feature = "cache")]
        let worker_reads = cache::test_hooks::worker_reads();
        #[cfg(feature = "alloc-stats")]
        let allocs = crate::alloc_stats::allocs_here();
        let cost = {
            let mut task = std::pin::pin!(h2_sendfile(
                &ctx,
                &root,
                true,
                None,
                b"/",
                &security,
                &compression,
                None,
                Some(&content),
                precompressed,
                #[cfg(feature = "wasm")]
                &wasm_modules,
                &tx,
                &notify,
            ));
            use std::future::Future;
            let waker = futures::task::noop_waker();
            let mut cx = std::task::Context::from_waker(&waker);
            let mut waits = task.as_mut().poll(&mut cx).is_pending();
            let cost = Cost {
                sibling_opens: cache::test_hooks::sibling_opens() - sibling_opens,
                #[cfg(feature = "cache")]
                worker_reads: cache::test_hooks::worker_reads() - worker_reads,
                #[cfg(feature = "cache")]
                hops: crate::runtime::offload::offload_call_count(),
                #[cfg(feature = "alloc-stats")]
                allocs: crate::alloc_stats::allocs_here() - allocs,
            };
            // B-1209: タスクが生きているうちに見る（`stalled` なら、本文の送りを待っている間）
            if !setup.no_compress_budget {
                cache::assert_compress_budget_is_released();
            }
            if setup.stalled {
                assert!(waits, "the body waits for the peer");
                while waits {
                    while let crate::stream_channel::TryRecv::Item(m) = rx.try_recv() {
                        msgs.push(m);
                    }
                    waits = task.as_mut().poll(&mut cx).is_pending();
                }
            }
            cost
        };
        while let crate::stream_channel::TryRecv::Item(m) = rx.try_recv() {
            msgs.push(m);
        }
        let mut msgs = msgs.into_iter();
        let Some(H2RespMsg::Head {
            status,
            headers,
            end_stream,
        }) = msgs.next()
        else {
            panic!("the response starts with a head");
        };
        let sent = match msgs.next() {
            None => Sent::Nothing,
            Some(H2RespMsg::Body(b)) => Sent::Whole(b.to_vec()),
            Some(H2RespMsg::Pull(_)) => Sent::Pulled,
            Some(_) => panic!("unexpected message"),
        };
        assert_eq!(end_stream, sent == Sent::Nothing);
        (status, headers, sent, cost)
    };
    let run = || {
        cache::test_hooks::fail_reads_of(setup.unreadable);
        #[cfg(feature = "cache")]
        if setup.no_nowait {
            crate::runtime::io::assume_nowait_unsupported();
        }
        let _held = setup.exhausted.then(cache::exhaust_worker_stream_budget);
        let _compress = setup
            .no_compress_budget
            .then(cache::exhaust_compress_budget);
        let _results = setup.no_result_room.then(cache::exhaust_result_room);
        run_once();
        run_once()
    };
    std::thread::scope(|s| s.spawn(run).join().expect("test thread panicked"))
}

/// B-936: 64 KiB 超〜256 KiB のファイルを開くだけにした後でも、全体を返す応答は（塊の経路へ回さずに）丸ごと読んで送り、範囲は
/// 範囲だけを引き取りで送り、HEAD・304 は本文を持たない
#[test]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn b936_h2_whole_midsize_answers_are_read_in_one_go() {
    let dir = tempfile::tempdir().unwrap();
    let data: Vec<u8> = (0..100 * 1024u32).map(|i| (i % 251) as u8).collect();
    let br = vec![b'b'; 90 * 1024];
    for (name, content) in [("alone.js", &data), ("app.js", &data), ("app.js.br", &br)] {
        std::fs::write(dir.path().join(name), content).unwrap();
    }
    let slot = cache::RootSlot::opened_for_test(dir.path(), cache::RootKind::Dir);

    let (status, headers, sent) = get(&slot, "GET", "alone.js", &[], &[]);
    assert_eq!(status, 200);
    assert!(sent == Sent::Whole(data.clone()), "a plain GET");
    let etag = headers.iter().find(|(n, _)| &n[..] == b"etag").unwrap();
    let etag = std::str::from_utf8(&etag.1).unwrap();

    let check = |what: &str, got: (u16, Vec<(Bytes, Bytes)>, Sent), status, sent| {
        assert_eq!(got.0, status, "{what}");
        assert!(got.2 == sent, "{what}: the body was sent another way");
    };
    let br_ok = ("accept-encoding", "br");
    let r = get(&slot, "HEAD", "alone.js", &[], &[]);
    check("HEAD", r, 200, Sent::Nothing);
    let r = get(&slot, "GET", "alone.js", &[("if-none-match", etag)], &[]);
    check("a matching condition", r, 304, Sent::Nothing);
    let r = get(&slot, "GET", "alone.js", &[("if-none-match", "\"x\"")], &[]);
    check("no match", r, 200, Sent::Whole(data.clone()));
    let r = get(&slot, "GET", "alone.js", &[("range", "bytes=5-70000")], &[]);
    check("a range", r, 206, Sent::Pulled);
    let r = get(&slot, "GET", "alone.js", &[br_ok], &["br"]);
    check("no sibling", r, 200, Sent::Whole(data.clone()));
    let r = get(&slot, "GET", "app.js", &[br_ok], &["br"]);
    check("a sibling", r, 200, Sent::Whole(br.clone()));
    let r = get(&slot, "HEAD", "app.js", &[br_ok], &["br"]);
    check("HEAD of a sibling", r, 200, Sent::Nothing);
    let r = get(
        &slot,
        "GET",
        "app.js",
        &[br_ok, ("range", "bytes=0-9")],
        &["br"],
    );
    check("a range of a sibling", r, 206, Sent::Pulled);
}

/// ルートの下のディレクトリの名前（`/` で終わる）。Linux はワーカーの上で開ける長さを超えるので、カーネルのキャッシュの具合に
/// よらず、どの OS でも offload で開く（往復の回数が決まる）
fn offload_only_dir() -> String {
    if cfg!(target_os = "linux") {
        format!("{}/", "d".repeat(200)).repeat(6)
    } else {
        "d/".to_string()
    }
}

/// 兄弟を返す時に、事前圧縮の無いルートで元のファイルを返す時より多く確保してよい回数（測った値。箱・元のファイルの
/// `Arc<File>`・兄弟の検証子など。名前の確保は無く、元と兄弟のファイルの検証子は表から使い回す。B-968）
#[cfg(all(feature = "cache", feature = "alloc-stats"))]
const SIBLING_ALLOCS: u64 = 7;

/// B-948: 事前圧縮のルートの 64 KiB 超〜256 KiB のファイルは、兄弟を探すのも、返すもの（兄弟か元のファイル）を読むのも、開くのと同じ
/// 1 回の仕事の中で済む。兄弟が無ければ、事前圧縮の無いルートと同じ費用になる
#[test]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn b948_h2_siblings_are_looked_up_in_the_same_job() {
    let tmp = tempfile::tempdir().unwrap();
    let data: Vec<u8> = (0..100 * 1024u32).map(|i| (i % 251) as u8).collect();
    let br = vec![b'b'; 90 * 1024];
    let small = vec![b's'; 3000];
    let slot = cache::RootSlot::opened_for_test(tmp.path(), cache::RootKind::Dir);
    let plain = Setup::default();
    let all: &[&str] = &["br", "gzip", "zstd"];
    for dir in [String::new(), offload_only_dir()] {
        let www = tmp.path().join(&dir);
        std::fs::create_dir_all(&www).unwrap();
        for (name, content) in [
            ("alone.js", &data),
            ("app.js", &data),
            ("app.js.br", &br),
            ("lib.js", &data),
            ("lib.js.gz", &small),
        ] {
            std::fs::write(www.join(name), content).unwrap();
        }
        std::fs::create_dir_all(www.join("alone.js.zst")).unwrap();
        let ask = |name: &str, accept: &str, pre: &[&str], setup| {
            get_with(
                &slot,
                "GET",
                &format!("{dir}{name}"),
                &[("accept-encoding", accept)],
                pre,
                setup,
            )
        };
        let encoding = |headers: &[(Bytes, Bytes)]| {
            let value = headers.iter().find(|(n, _)| &n[..] == b"content-encoding");
            value.map(|(_, v)| v.to_vec())
        };

        let (status, _, sent, base) = ask("alone.js", "br", &[], plain);
        assert!((status, sent) == (200, Sent::Whole(data.clone())));
        #[cfg(feature = "cache")]
        assert!(base.hops <= 1, "{base:?}");
        // 兄弟が無い（`.zst` はディレクトリなので使えない）・どの方式も受けない: 費用も同じ
        for (accept, pre) in [
            ("br", &["br"][..]),
            ("gzip, br, zstd", all),
            ("deflate", all),
        ] {
            let (status, headers, sent, cost) = ask("alone.js", accept, pre, plain);
            assert_eq!((status, encoding(&headers)), (200, None), "{accept}");
            assert!(headers.iter().any(|(n, _)| &n[..] == b"vary"), "{accept}");
            assert!(sent == Sent::Whole(data.clone()), "{accept}");
            // 名前がワーカーの上で開ける長さを超えると、開くたびに名前を写す領域を確保する。費用を比べるのは往復の回数だけ
            #[cfg(feature = "cache")]
            if !dir.is_empty() {
                assert_eq!((cost.hops, base.hops), (1, 1), "{accept}");
                continue;
            }
            // 往復の回数が違うのは、無い名前をカーネルが覚えないファイルシステム（tmpfs）で、確保を比べられない
            #[cfg(all(feature = "cache", feature = "alloc-stats"))]
            if cost.hops == base.hops {
                let cost = Cost {
                    sibling_opens: 0,
                    ..cost
                };
                assert_eq!(cost, base, "{accept}");
            }
            let _ = (cost, base);
        }
        // 兄弟が有る: 帯の兄弟も小さい兄弟も、元のファイルを読まずに 1 回で
        for (name, accept, body) in [
            ("app.js", "gzip, br", &br),
            ("app.js", "gzip;q=0.5, br;q=0.1", &br),
            ("lib.js", "gzip, br", &small),
        ] {
            let (status, headers, sent, cost) = ask(name, accept, all, plain);
            let want: &[u8] = if name == "app.js" { b"br" } else { b"gzip" };
            assert_eq!((status, encoding(&headers).as_deref()), (200, Some(want)));
            assert!(sent == Sent::Whole(body.clone()), "{name}: {accept}");
            #[cfg(feature = "cache")]
            assert!(cost.hops <= 1, "{name}: {accept}: {cost:?}");
            // 名前は確保しない（元のファイルを返す時との差の上限。直す前は 2 多い）
            #[cfg(all(feature = "cache", feature = "alloc-stats"))]
            if dir.is_empty() && cost.hops == base.hops {
                let more = cost.allocs - base.allocs;
                assert!(more <= SIBLING_ALLOCS, "{name}: {more} more: {cost:?}");
            }
            let _ = cost;
        }
        // その場の圧縮の方をクライアントが好むなら、兄弟を使わない
        #[cfg(feature = "compression")]
        {
            let gzip = Setup {
                gzip: true,
                ..plain
            };
            // `br` の兄弟は開かない（同点の `gzip` の兄弟は探す）
            for (pre, opens) in [(&["br"][..], 0), (all, 1)] {
                let (status, headers, sent, cost) = ask("app.js", "gzip, br;q=0.5", pre, gzip);
                assert_eq!(status, 200);
                assert_eq!(encoding(&headers).as_deref(), Some(&b"gzip"[..]));
                assert!(matches!(sent, Sent::Whole(b) if b[..2] == [0x1f, 0x8b]));
                // ワーカーの上で決まらなければ offload で開き直すので、いつも offload の名前で比べる
                if opens == 0 || !dir.is_empty() {
                    assert_eq!(cost.sibling_opens, opens, "{pre:?}: {cost:?}");
                }
            }
        }
    }
}

/// B-960: `RWF_NOWAIT` を使えないプロセス（受け付けないファイルを一度読んだ後）では、ワーカーの上で兄弟を開いて捨てず、
/// offload の仕事の中で 1 回だけ開く。確保の回数の上限もワーカーの上で読める時と同じ
#[cfg(feature = "cache")]
#[test]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn b960_h2_without_nowait_the_sibling_is_opened_once() {
    let tmp = tempfile::tempdir().unwrap();
    let data = vec![b'd'; 100 * 1024];
    let br = vec![b'b'; 90 * 1024];
    for (name, content) in [("alone.js", &data), ("app.js", &data), ("app.js.br", &br)] {
        std::fs::write(tmp.path().join(name), content).unwrap();
    }
    let slot = cache::RootSlot::opened_for_test(tmp.path(), cache::RootKind::Dir);
    let setup = Setup {
        no_nowait: true,
        ..Default::default()
    };
    let br_ok = [("accept-encoding", "br")];
    // 旗が無ければ、受け付けるファイルシステムの Linux はワーカーの上で読む（下の 0 回の断言が空振りでないことの確かめ）
    let (.., warm) = get_with(&slot, "GET", "alone.js", &br_ok, &[], Setup::default());
    if let Some(reads) = cache::test_hooks::expected_worker_reads(&tmp.path().join("alone.js")) {
        assert_eq!(warm.worker_reads, reads, "{warm:?}");
    }
    let (status, _, sent, base) = get_with(&slot, "GET", "alone.js", &br_ok, &[], setup);
    assert!((status, sent) == (200, Sent::Whole(data.clone())));
    let (status, _, sent, cost) = get_with(&slot, "GET", "app.js", &br_ok, &["br"], setup);
    assert!((status, sent) == (200, Sent::Whole(br.clone())));
    assert_eq!(cost.sibling_opens, 1, "{cost:?}");
    // 兄弟の有無によらず、本体のバッファを確保する口は呼ばない
    assert_eq!((cost.worker_reads, base.worker_reads), (0, 0), "{cost:?}");
    assert_eq!((cost.hops, base.hops), (1, 1), "{cost:?}");
    #[cfg(feature = "alloc-stats")]
    {
        let more = cost.allocs - base.allocs;
        assert!(more <= SIBLING_ALLOCS, "{more} more: {cost:?}");
    }
    let _ = (cost, base);
}

/// B-960: 長さ 0 のファイルは、旗の立ったスレッドでも offload へ回さない（読むものが無いので、ワーカーの上で返せる）。
/// Linux 以外はワーカーの上で開かないので、開いて読むのに 1 回。帯より小さいファイルの兄弟は同じ仕事の中で探さないので
/// （B-948 の範囲は帯だけ）、事前圧縮のルートは候補の兄弟ごとにもう 1 回
#[cfg(feature = "cache")]
#[test]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn b960_h2_without_nowait_an_empty_file_is_answered_on_the_worker() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("empty.js"), b"").unwrap();
    let slot = cache::RootSlot::opened_for_test(tmp.path(), cache::RootKind::Dir);
    let setup = Setup {
        no_nowait: true,
        ..Default::default()
    };
    let br_ok = [("accept-encoding", "br")];
    for precompressed in [&[][..], &["br"][..]] {
        let (status, _, sent, cost) =
            get_with(&slot, "GET", "empty.js", &br_ok, precompressed, setup);
        assert_eq!(status, 200);
        assert!(matches!(&sent, Sent::Nothing) || sent == Sent::Whole(Vec::new()));
        let hops = if cfg!(target_os = "linux") {
            0
        } else {
            1 + precompressed.len() as u64
        };
        assert_eq!(cost.hops, hops, "{precompressed:?}: {cost:?}");
    }
}

/// 枠が尽きている間、64 KiB 超〜256 KiB のファイルは 503 でなく引き取りで送る（事前圧縮のルートの、兄弟の無い・帯の兄弟の有る
/// ファイルも）。64 KiB までの兄弟は枠を使わない
#[test]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn b948_h2_an_exhausted_budget_still_answers() {
    let dir = tempfile::tempdir().unwrap();
    let data = vec![b'd'; 100 * 1024];
    let br = vec![b'b'; 90 * 1024];
    let small = vec![b's'; 3000];
    for (name, content) in [
        ("alone.js", &data),
        ("app.js", &data),
        ("app.js.br", &br),
        ("lib.js", &data),
        ("lib.js.br", &small),
    ] {
        std::fs::write(dir.path().join(name), content).unwrap();
    }
    let slot = cache::RootSlot::opened_for_test(dir.path(), cache::RootKind::Dir);
    let exhausted = Setup {
        exhausted: true,
        ..Default::default()
    };
    let br_ok = [("accept-encoding", "br")];
    for (name, pre, length, sent) in [
        ("alone.js", &[][..], "102400", Sent::Pulled),
        ("alone.js", &["br"][..], "102400", Sent::Pulled),
        ("app.js", &["br"][..], "92160", Sent::Pulled),
        ("lib.js", &["br"][..], "3000", Sent::Whole(small.clone())),
    ] {
        let got = get_with(&slot, "GET", name, &br_ok, pre, exhausted);
        assert_eq!(got.0, 200, "{name} {pre:?}");
        let len = got.1.iter().find(|(n, _)| &n[..] == b"content-length");
        assert_eq!(&len.unwrap().1[..], length.as_bytes(), "{name} {pre:?}");
        assert!(
            got.2 == sent,
            "{name} {pre:?}: the body was sent another way"
        );
    }
}

/// F-408: その場で圧縮する応答は、ファイルを読む枠（プロセス全体）を圧縮し終えるまでしか持たない。まだ受け取られていない本文も、
/// 送りを待っているタスク（B-1209）も枠を持たない = 読まないクライアントは握れない（確かめは `get_with` の中。ワーカーの枠を
/// 使い切って、読みをその枠へ回す）
#[cfg(feature = "compression")]
#[test]
#[serial_test::serial(compress_budget)]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn f408_h2_a_compressed_answer_does_not_hold_the_read_budget() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.js"), vec![b'd'; 100 * 1024]).unwrap();
    let slot = cache::RootSlot::opened_for_test(dir.path(), cache::RootKind::Dir);
    let ae = [("accept-encoding", "gzip")];
    for stalled in [false, true] {
        let setup = Setup {
            exhausted: true,
            gzip: true,
            stalled,
            ..Default::default()
        };
        let (status, _, sent, _) = get_with(&slot, "GET", "app.js", &ae, &[], setup);
        assert_eq!(status, 200);
        assert!(matches!(sent, Sent::Whole(b) if b[..2] == [0x1f, 0x8b]));
    }
}

/// B-1206: その場の圧縮のための読みの枠が尽きていれば、503 でなく、圧縮せずに塊で送る（`Vary` は付く）
#[cfg(feature = "compression")]
#[test]
#[serial_test::serial(compress_budget)]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn b1206_h2_without_the_compress_budget_the_file_is_sent_uncompressed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.js"), vec![b'd'; 300 * 1024]).unwrap();
    let slot = cache::RootSlot::opened_for_test(dir.path(), cache::RootKind::Dir);
    let ae = [("accept-encoding", "gzip")];
    for (no_compress_budget, encoded, length) in [(true, false, "307200"), (false, true, "")] {
        let setup = Setup {
            gzip: true,
            no_compress_budget,
            ..Default::default()
        };
        let (status, headers, sent, _) = get_with(&slot, "GET", "app.js", &ae, &[], setup);
        assert_eq!(status, 200);
        let value = |name: &[u8]| headers.iter().find(|(n, _)| &n[..] == name);
        assert!(value(b"vary").is_some());
        assert_eq!(value(b"content-encoding").is_some(), encoded);
        assert_eq!(sent == Sent::Pulled, !encoded);
        if !encoded {
            let sent = value(b"content-length").map(|(_, v)| &v[..]);
            assert_eq!(sent, Some(length.as_bytes()));
        }
    }
}

/// B-903: 圧縮した結果を持つ場所が無ければ、読まずに・圧縮せずに送る（`Vary` は付く）。丸ごと読んで送る大きさ（256 KiB まで。
/// ワーカーの枠も尽きている）も、塊で送る大きさも
#[cfg(feature = "compression")]
#[test]
#[serial_test::serial(compress_budget)]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn b903_h2_without_room_for_the_result_the_file_is_sent_uncompressed() {
    let dir = tempfile::tempdir().unwrap();
    let slot = cache::RootSlot::opened_for_test(dir.path(), cache::RootKind::Dir);
    let ae = [("accept-encoding", "gzip")];
    for (exhausted, len) in [(true, 100 * 1024usize), (false, 300 * 1024)] {
        std::fs::write(dir.path().join("app.js"), vec![b'd'; len]).unwrap();
        for no_result_room in [true, false] {
            let setup = Setup {
                gzip: true,
                exhausted,
                no_result_room,
                ..Default::default()
            };
            let (status, headers, sent, _) = get_with(&slot, "GET", "app.js", &ae, &[], setup);
            assert_eq!(status, 200);
            let value = |name: &[u8]| headers.iter().find(|(n, _)| &n[..] == name);
            assert!(value(b"vary").is_some());
            assert_eq!(value(b"content-encoding").is_none(), no_result_room);
            assert_eq!(sent == Sent::Pulled, no_result_room, "{len}");
            if no_result_room {
                let sent = value(b"content-length").map(|(_, v)| &v[..]);
                assert_eq!(sent, Some(len.to_string().as_bytes()));
            }
        }
    }
}

/// B-948: 兄弟を開けたのに読めなければ、元のファイルを返す。元のファイルが読めなければ、事前圧縮の無いルートと同じ 404
#[test]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn b948_h2_an_unreadable_sibling_falls_back_to_the_original() {
    let tmp = tempfile::tempdir().unwrap();
    let data = vec![b'd'; 100 * 1024];
    let small = vec![b's'; 3000];
    for (name, content) in [
        ("alone.js", &data),
        ("lib.js", &data),
        ("lib.js.br", &small),
    ] {
        std::fs::write(tmp.path().join(name), content).unwrap();
    }
    let slot = cache::RootSlot::opened_for_test(tmp.path(), cache::RootKind::Dir);
    let ask = |name: &str, pre: &[&str], len: u64| {
        let setup = Setup {
            unreadable: Some(len),
            ..Default::default()
        };
        get_with(&slot, "GET", name, &[("accept-encoding", "br")], pre, setup)
    };
    let (status, headers, sent, cost) = ask("lib.js", &["br"], 3000);
    assert!(cost.sibling_opens > 0);
    assert_eq!(status, 200);
    assert!(!headers.iter().any(|(n, _)| &n[..] == b"content-encoding"));
    assert!(headers.iter().any(|(n, _)| &n[..] == b"vary"));
    assert!(sent == Sent::Whole(data.clone()));
    for pre in [&[][..], &["br"][..]] {
        assert_eq!(ask("alone.js", pre, 100 * 1024).0, 404, "{pre:?}");
    }
}

/// B-948: ディレクトリの索引のファイルも、兄弟を同じ仕事の中で探す
#[test]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn b948_h2_an_index_file_is_answered_with_its_sibling() {
    let tmp = tempfile::tempdir().unwrap();
    let data = vec![b'd'; 100 * 1024];
    let br = vec![b'b'; 90 * 1024];
    for dir in ["alone", "site"] {
        std::fs::create_dir(tmp.path().join(dir)).unwrap();
        std::fs::write(tmp.path().join(dir).join("index.html"), &data).unwrap();
    }
    std::fs::write(tmp.path().join("site/index.html.br"), &br).unwrap();
    let slot = cache::RootSlot::opened_for_test(tmp.path(), cache::RootKind::Dir);
    let br_ok = [("accept-encoding", "br")];
    for (path, exhausted, encoded, want) in [
        ("site/", false, true, Sent::Whole(br.clone())),
        ("site/", true, true, Sent::Pulled),
        ("alone/", false, false, Sent::Whole(data.clone())),
        ("alone/", true, false, Sent::Pulled),
    ] {
        let setup = Setup {
            exhausted,
            ..Default::default()
        };
        let (status, headers, sent, cost) = get_with(&slot, "GET", path, &br_ok, &["br"], setup);
        assert_eq!(status, 200, "{path}");
        let has = |name: &[u8]| headers.iter().any(|(n, _)| &n[..] == name);
        assert_eq!(has(b"content-encoding"), encoded, "{path}");
        assert!(has(b"vary"), "{path}");
        assert!(sent == want, "{path}: the body was sent another way");
        // ディレクトリで 1 回、索引で 1 回まで
        #[cfg(feature = "cache")]
        assert!(exhausted || cost.hops <= 2, "{path}: {cost:?}");
        let _ = cost;
    }
}

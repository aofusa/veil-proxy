//! 管理 API の応答と TLS 証明書の再読み込みの回帰試験。
//!
//! - B-510: HTTP/1.1 の管理 API の応答の `Content-Length` が本文の長さと一致する（以前は `{"ok":true}`（11 バイト）に
//!   対して 10 を付け、Content-Length ちょうどだけ読むクライアントは最後の `}` を失った（応答の後に接続は閉じるので、次の応答は無い））
//! - B-511: `[tls] auto_reload = false`（既定）でも SIGHUP と管理 API の `POST .../tls/reload` で証明書を再読み込みする。
//!   TLS の無い構成の `tls/reload` は 409（以前は黙って 200 を返した）
//! - B-521: 管理 API の応答のアクセスログの status は実際の値（以前は 200・401・403 以外を全部 400 と記録した）

#![cfg(feature = "admin")]
// 理由付き allow: テストのクライアントは同期 I/O・sleep を意図的に使う（データプレーンとは別プロセス）。
#![allow(clippy::disallowed_methods)]

use super::standalone::*;
use std::io::{Read, Write};
use std::time::Duration;

/// 生の HTTP/1.1 で要求し、`(status, Content-Length, 本文)` を返す。本文はちょうど `Content-Length` バイトだけ読み、
/// その後に EOF（`Connection: close`）が来ること（= 本文が長さより長くない）を確かめる
fn raw_request(port: u16, method: &str, path: &str, secret: &str) -> (u16, usize, String) {
    let mut s = connect_local(port, Duration::from_secs(5)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {secret}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = s.read(&mut tmp).unwrap();
        assert!(
            n > 0,
            "closed before the head: {:?}",
            String::from_utf8_lossy(&buf)
        );
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("bad status line: {head}"));
    let len: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().unwrap())
        })
        .unwrap_or_else(|| panic!("no Content-Length: {head}"));
    let mut body = buf[head_end..].to_vec();
    while body.len() < len {
        let n = s.read(&mut tmp).unwrap();
        assert!(
            n > 0,
            "closed before the full body ({} of {len})",
            body.len()
        );
        body.extend_from_slice(&tmp[..n]);
    }
    assert_eq!(
        body.len(),
        len,
        "the body is longer than Content-Length: {head}{}",
        String::from_utf8_lossy(&body)
    );
    // 本文の後には何も来ない（Connection: close なので EOF）
    let n = s.read(&mut tmp).unwrap_or(0);
    assert_eq!(n, 0, "extra bytes after the body: {:?}", &tmp[..n]);
    (status, len, String::from_utf8(body).unwrap())
}

/// B-510・B-511・B-521: TLS の無いサーバの管理 API。応答の長さが正確で、`tls/reload` は 409、
/// アクセスログの status は実際の値になる
#[test]
fn b510_admin_http1_responses_carry_the_exact_content_length() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let access_log = dir.path().join("access.log");
    let config = format!(
        r#"
[server]
listen_cleartext = "127.0.0.1:{port}"
enable_secure_redirect = false
threads = 1

[admin]
enabled = true
secret = "s3cret"

[access_log]
enabled = true
format = "json"
file_path = "{access_log}"
flush_interval_ms = 100

[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "Respond"
status = 200
body = "ok"
"#,
        access_log = tp(&access_log),
    );
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, config).unwrap();
    let veil = VeilProcess::spawn(&cfg_path, &[], &[]);
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "veil did not start\n{}",
        veil.log()
    );

    // 11 バイトの `{"ok":true}` に 10 を付けていた
    let (status, len, body) = raw_request(port, "POST", "/__admin/reload", "s3cret");
    assert_eq!(status, 200, "{}", veil.log());
    assert_eq!(body, r#"{"ok":true}"#);
    assert_eq!(len, 11);

    let (status, _, body) = raw_request(port, "GET", "/__admin/stats", "s3cret");
    assert_eq!(status, 200);
    assert!(body.starts_with(r#"{"uptime_secs":"#), "{body}");

    let (status, _, body) = raw_request(port, "GET", "/__admin/config", "s3cret");
    assert_eq!(status, 200);
    assert!(body.starts_with('{') && body.ends_with('}'), "{body}");

    let (status, _, body) = raw_request(port, "GET", "/__admin/stats", "wrong");
    assert_eq!(status, 401);
    assert_eq!(body, r#"{"error":"401"}"#);

    // B-511: TLS の無い構成の証明書の再読み込みは 409（読み込む相手がいない）
    let (status, _, body) = raw_request(port, "POST", "/__admin/tls/reload", "s3cret");
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("TLS is not configured"), "{body}");

    // B-521: アクセスログの status は 409（以前は 400 と記録した）
    assert!(
        wait_until(Duration::from_secs(5), || {
            std::fs::read_to_string(&access_log)
                .unwrap_or_default()
                .lines()
                .any(|l| l.contains("/__admin/tls/reload") && l.contains("\"status\":409"))
        }),
        "no status 409 for tls/reload in the access log:\n{}",
        std::fs::read_to_string(&access_log).unwrap_or_default()
    );
}

/// 証明書と鍵を新しい自己署名のペアへ置き換える（`*.new` へ書いてから rename。鍵が先）
#[cfg(unix)]
fn replace_cert_pair(cert: &std::path::Path, key: &std::path::Path) {
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let key_new = key.with_extension("new");
    let cert_new = cert.with_extension("new");
    std::fs::write(&key_new, ck.signing_key.serialize_pem()).unwrap();
    std::fs::write(&cert_new, ck.cert.pem()).unwrap();
    std::fs::rename(&key_new, key).unwrap();
    std::fs::rename(&cert_new, cert).unwrap();
}

/// B-511: `auto_reload` を付けなくても（既定 false）、定期の確認はせず、SIGHUP と管理 API で再読み込みする。
/// 以前は `auto_reload = false` だと再読み込みのスレッドが起きず、どちらも効かなかった
#[cfg(unix)]
#[test]
fn b511_sighup_and_admin_api_reload_the_certificate_without_auto_reload() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_self_signed(dir.path());
    let tls = free_port();
    let clear = free_port();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{tls}"
listen_cleartext = "127.0.0.1:{clear}"
enable_secure_redirect = false
threads = 1

[logging]
level = "info"

[tls]
cert_path = "{cert}"
key_path = "{key}"
ktls_enabled = false
reload_interval_secs = 1

[admin]
enabled = true
secret = "s3cret"

[[route]]
[route.conditions]
path = "/*"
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
        wait_for_port(tls, Duration::from_secs(20))
            && wait_for_port(clear, Duration::from_secs(20)),
        "veil did not start\n{}",
        veil.log()
    );

    let first = tls_peer_cert(tls, "localhost").unwrap();

    // 定期の確認は無い: 置き換えても自然には変わらない
    replace_cert_pair(&cert, &key);
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(
        tls_peer_cert(tls, "localhost").unwrap(),
        first,
        "the certificate changed without a reload request\n{}",
        veil.log()
    );

    // SIGHUP
    veil.sighup();
    assert!(
        wait_until(Duration::from_secs(15), || {
            tls_peer_cert(tls, "localhost").is_ok_and(|c| c != first)
        }),
        "SIGHUP did not reload the certificate\n{}",
        veil.log()
    );
    let second = tls_peer_cert(tls, "localhost").unwrap();

    // 管理 API
    replace_cert_pair(&cert, &key);
    let (status, _, body) = raw_request(clear, "POST", "/__admin/tls/reload", "s3cret");
    assert_eq!(status, 200, "{body}\n{}", veil.log());
    assert_eq!(body, r#"{"ok":true}"#);
    assert!(
        wait_until(Duration::from_secs(15), || {
            tls_peer_cert(tls, "localhost").is_ok_and(|c| c != second)
        }),
        "the admin API did not reload the certificate\n{}",
        veil.log()
    );

    assert!(
        veil.log()
            .contains("TLS certificate reload on SIGHUP enabled"),
        "{}",
        veil.log()
    );
}

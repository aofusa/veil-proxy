//! B-1167 の切り分け（main へ入れない）: 門の上流へ呼び出しが届かないときの診断。
//!
//! 門へ何も送らない接続を 1 本張る（突く）。足りない呼び出しがそれで届けば、上流の `accept` が起こされていなかった。

use super::standalone::connect_once;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// 突く接続の期限と、突いた後に知らせを待つ時間
const POKE_WAIT: Duration = Duration::from_secs(2);
/// OS の状態の、コマンドごとの出力の行の上限
const MAX_LINES: usize = 60;

/// 期限切れの後に呼ぶ。門を突き、OpenBSD では接続とスレッドの状態を足して、panic の文に入れる行を返す
pub(super) fn diagnose(
    asked: &mpsc::Receiver<()>,
    arrived: usize,
    expected: usize,
    gate_port: u16,
    veil_port: u16,
    accepted: &AtomicUsize,
) -> String {
    let before = accepted.load(Ordering::SeqCst);
    let poke = connect_once(gate_port, POKE_WAIT);
    let woke = asked.recv_timeout(POKE_WAIT).is_ok();
    let after = accepted.load(Ordering::SeqCst);
    let poked = match (&poke, woke) {
        (Ok(_), true) => format!(
            "POKE: the missing call arrived after one extra connection (accept was not woken) \
             (accepted before={before} after={after})"
        ),
        (Ok(_), false) => format!("POKE: no call; accepted before={before} after={after}"),
        (Err(e), woke) => format!(
            "POKE: the extra connection failed ({e}); call arrived={woke}; accepted \
             before={before} after={after}"
        ),
    };
    // 突いた接続は、状態を読み終わるまで開いておく
    let state = os_state(gate_port, veil_port);
    drop(poke);
    format!(
        "arrived {arrived}/{expected}, gate port {gate_port}, veil clear port {veil_port}\n\
         {poked}\n{state}"
    )
}

/// OpenBSD だけ: 門と veil のポートの接続と、試験のプロセスのスレッドの眠りの場所。ほかの OS では空
fn os_state(gate_port: u16, veil_port: u16) -> String {
    // 型の検査がどの OS でも掛かるように、`cfg` の属性でなく値で分ける
    if !cfg!(target_os = "openbsd") {
        return String::new();
    }
    // OpenBSD の netstat は、アドレスを `127.0.0.1.<port>` と書く
    let ports = [format!(".{gate_port}"), format!(".{veil_port}")];
    let netstat = run("netstat", &["-an", "-f", "inet"], |line| {
        line.split_whitespace()
            .any(|word| ports.iter().any(|p| word.ends_with(p.as_str())))
    });
    let pid = std::process::id().to_string();
    let ps = run("ps", &["-H", "-o", "tid,stat,wchan", "-p", &pid], |_| true);
    format!("{netstat}\n{ps}")
}

/// コマンドの出力のうち `keep` が選ぶ行。動かせない・失敗したときは、その旨の 1 行
fn run(program: &str, args: &[&str], keep: impl Fn(&str) -> bool) -> String {
    match Command::new(program).args(args).output() {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let lines: Vec<&str> = text.lines().filter(|l| keep(l)).take(MAX_LINES).collect();
            format!("--- {program} ---\n{}", lines.join("\n"))
        }
        Ok(out) => format!(
            "--- {program} failed: {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or("")
        ),
        Err(e) => format!("--- {program} could not run: {e}"),
    }
}

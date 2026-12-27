//! B-1129: 上流を選ぶ道の試験（以前の `Vec` を使う選び方との一致・排除の期限・ワーカーごとの数え・並行）

use super::*;
use crate::resilience::CircuitBreaker;
use std::sync::atomic::fence;
use std::time::{Duration, Instant};

/// 再現できる乱数（xorshift64）
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 16) % n
    }
}

fn algorithms() -> [LoadBalanceAlgorithm; 6] {
    [
        LoadBalanceAlgorithm::RoundRobin,
        LoadBalanceAlgorithm::LeastConnections,
        LoadBalanceAlgorithm::IpHash,
        LoadBalanceAlgorithm::Weighted,
        LoadBalanceAlgorithm::ConsistentHash {
            hash_key: HashKey::Ip,
        },
        LoadBalanceAlgorithm::ConsistentHash {
            hash_key: HashKey::Header("x-user".into()),
        },
    ]
}

fn group(algorithm: LoadBalanceAlgorithm, weights: &[u32]) -> UpstreamGroup {
    let entries = weights
        .iter()
        .enumerate()
        .map(|(i, &weight)| UpstreamServerEntry {
            url: format!("http://s{i}.example:80"),
            sni_name: None,
            use_h2c: false,
            http2: None,
            weight,
        })
        .collect();
    UpstreamGroup::new("b1129".into(), entries, algorithm, None, false).unwrap()
}

fn equal(algorithm: LoadBalanceAlgorithm, n: usize) -> UpstreamGroup {
    group(algorithm, &vec![1; n])
}

fn breaker(open_duration_secs: u64, tripped: bool) -> CircuitBreaker {
    let cb = CircuitBreaker::new(CircuitBreakerConfig {
        enabled: true,
        failure_threshold: 1,
        failure_window_secs: 60,
        open_duration_secs,
        half_open_probes: 1,
        success_threshold: 1,
        trip_on_timeout: true,
    });
    if tripped {
        cb.record_failure();
    }
    cb
}

fn set_healthy(s: &UpstreamServer, healthy: bool) {
    s.state.read.0.healthy.store(healthy, Ordering::Relaxed);
}

fn set_ejected_until(s: &UpstreamServer, ms: u64) {
    s.state.read.0.ejected_until_ms.store(ms, Ordering::Relaxed);
}

/// 排除が期限で解けるのを待つ（解けなければ 10 秒で落ちる）
fn wait_ejection_end(s: &UpstreamServer) {
    let started = Instant::now();
    while s.is_ejected() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "still ejected after the deadline"
        );
        std::thread::yield_now();
    }
}

/// 以前の選び方（候補を `Vec` に集めてから選ぶ）の写し。`counter` は以前の `rr_counter`
fn reference(
    g: &UpstreamGroup,
    counter: &mut usize,
    client_ip: &str,
    hash_value: Option<&str>,
) -> Option<usize> {
    use xxhash_rust::xxh3::xxh3_64_with_seed;
    let servers = || g.servers.iter().enumerate();
    let mut candidates: Vec<usize> = servers()
        .filter(|(_, s)| s.is_healthy() && !s.is_ejected())
        .filter(|(_, s)| s.circuit_breaker.as_ref().is_none_or(|cb| cb.would_allow()))
        .map(|(i, _)| i)
        .collect();
    if candidates.is_empty() {
        candidates = servers()
            .filter(|(_, s)| s.is_healthy())
            .map(|(i, _)| i)
            .collect();
    }
    if candidates.is_empty() {
        return None;
    }
    let mut take = || {
        *counter += 1;
        *counter - 1
    };
    let at = match &g.algorithm {
        LoadBalanceAlgorithm::RoundRobin => take() % candidates.len(),
        LoadBalanceAlgorithm::LeastConnections => candidates
            .iter()
            .enumerate()
            .min_by_key(|(_, &i)| g.servers[i].connections())
            .map(|(at, _)| at)
            .unwrap(),
        LoadBalanceAlgorithm::IpHash => {
            let mut h: u64 = 14695981039346656037;
            for &b in client_ip.as_bytes() {
                h = (h ^ u64::from(b)).wrapping_mul(1099511628211);
            }
            h as usize % candidates.len()
        }
        LoadBalanceAlgorithm::Weighted => {
            let mut sum = 0u32;
            let ends: Vec<u32> = candidates
                .iter()
                .map(|&i| {
                    sum = sum.saturating_add(g.weight_of(i));
                    sum
                })
                .collect();
            let pos = take() as u32 % sum;
            ends.iter().position(|&end| pos < end).unwrap()
        }
        LoadBalanceAlgorithm::ConsistentHash { hash_key } => {
            let key = match hash_key {
                HashKey::Ip => client_ip,
                _ => hash_value.unwrap_or(client_ip),
            };
            let h = xxh3_64_with_seed(key.as_bytes(), CONSISTENT_HASH_SEED);
            let ring = &g.consistent_ring;
            let start = ring.partition_point(|(vh, _)| *vh < h);
            return (0..ring.len())
                .map(|o| ring[(start + o) % ring.len()].1)
                .find(|i| candidates.contains(i));
        }
    };
    Some(candidates[at])
}

/// 全部の方式・サーバ数・状態で、選ばれるサーバが以前の選び方と同じ
#[test]
fn b1129_selection_matches_the_previous_code() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for algorithm in algorithms() {
        for n in [1usize, 2, 3, 7, 64, 65, 200] {
            let weights: Vec<u32> = (0..n).map(|_| rng.below(6) as u32).collect();
            let mut g = group(algorithm.clone(), &weights);
            let mut counter = 0;
            // 使えないサーバの割合（8 分のいくつか）。0 = 全部使える、8 = 全部使えない
            for bad in [0u64, 1, 4, 7, 8] {
                for s in &mut g.servers {
                    set_healthy(s, true);
                    set_ejected_until(s, 0);
                    s.circuit_breaker = match rng.below(3) {
                        0 => None,
                        // 待ちの過ぎた Open は許す
                        1 => Some(breaker(0, true)),
                        _ => Some(breaker(300, false)),
                    };
                    if rng.below(8) >= bad {
                        // 期限の過ぎた排除が残っていても使える
                        set_ejected_until(s, rng.below(2) * eject_clock_ms(Instant::now()));
                        continue;
                    }
                    match rng.below(3) {
                        0 => set_healthy(s, false),
                        1 => set_ejected_until(s, u64::MAX),
                        _ => s.circuit_breaker = Some(breaker(300, true)),
                    }
                }
                for turn in 0..1000 {
                    let ip = format!("10.0.{}.{}", rng.below(256), rng.below(256));
                    let user = (rng.below(4) != 0).then(|| format!("u{}", rng.below(1000)));
                    let want = reference(&g, &mut counter, &ip, user.as_deref());
                    let got = g.select_index(&ip, user.as_deref());
                    assert_eq!(got, want, "{algorithm:?} n={n} bad={bad} turn={turn}");
                    if let Some(i) = got {
                        g.servers[i].acquire();
                    }
                    let other = &g.servers[rng.below(n as u64) as usize];
                    if other.connections() > 0 {
                        other.release();
                    }
                }
            }
        }
    }
}

/// 排除は期限の前は外れ、過ぎたら（誰も書き戻さなくても）戻る。指定した時間より早くは戻らない
#[test]
fn b1129_ejection_ends_at_the_deadline() {
    assert!(before_ejection_end(100, &mut Some(99)));
    assert!(!before_ejection_end(100, &mut Some(100)));

    let g = equal(LoadBalanceAlgorithm::RoundRobin, 2);
    g.servers[0].eject_for(Duration::from_secs(3600));
    assert!(g.servers[0].is_ejected());
    for _ in 0..10 {
        assert_eq!(g.select_index("c", None), Some(1), "ejected server picked");
    }
    // 期限の過ぎた値が残っている
    set_ejected_until(&g.servers[0], eject_clock_ms(Instant::now()).max(1));
    wait_ejection_end(&g.servers[0]);
    let picks: Vec<_> = (0..4).map(|_| g.select_index("c", None).unwrap()).collect();
    assert!(picks.contains(&0), "not back after the deadline: {picks:?}");

    let started = Instant::now();
    g.servers[1].eject_for(Duration::from_millis(50));
    wait_ejection_end(&g.servers[1]);
    assert!(started.elapsed() >= Duration::from_millis(50));

    // 端の値: 0 は排除しない、長すぎる値は落ちずに排除したまま
    g.servers[1].eject_for(Duration::MAX);
    assert!(g.servers[1].is_ejected());
    g.servers[1].eject_for(Duration::ZERO);
    assert!(!g.servers[1].is_ejected());
}

/// 期限の過ぎた排除は 1 度だけ片付く（ゲージを 0 に戻す合図）
#[test]
fn b1129_expired_ejection_is_cleared_once() {
    let s = &equal(LoadBalanceAlgorithm::RoundRobin, 1).servers[0];
    assert!(!s.clear_expired_ejection());
    s.eject_for(Duration::from_secs(3600));
    assert!(!s.clear_expired_ejection());
    assert!(s.is_ejected());
    s.eject_for(Duration::from_millis(1));
    wait_ejection_end(s);
    assert!(s.clear_expired_ejection());
    assert!(!s.clear_expired_ejection());
}

/// 片付けは、読んだ後に書かれた新しい排除を消さない
#[test]
fn b1129_clearing_keeps_a_newer_ejection() {
    let s = &equal(LoadBalanceAlgorithm::RoundRobin, 1).servers[0];
    set_ejected_until(s, 1);
    // 期限の過ぎた値 1 を読んだ後に、ほかのワーカーが排除し直した
    s.eject_for(Duration::from_secs(3600));
    assert!(!s.clear_ejection_read_as(1), "cleared a newer ejection");
    assert!(s.is_ejected());
}

/// 同時に片付けても、片付けたと返るのは 1 つだけ
#[test]
fn b1129_concurrent_clearing_succeeds_once() {
    const THREADS: usize = 4;
    const ROUNDS: usize = 2000;
    let s = &equal(LoadBalanceAlgorithm::RoundRobin, 1).servers[0];
    // 期限の時計を 1 ms より先へ進めて、値 1 を期限切れにする
    s.eject_for(Duration::from_millis(1));
    wait_ejection_end(s);
    let start = std::sync::Barrier::new(THREADS);
    let go = std::sync::Barrier::new(THREADS);
    let cleared = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                for _ in 0..ROUNDS {
                    // 全員が前の回を終えてから、1 人が期限切れの値を置き直す
                    if start.wait().is_leader() {
                        set_ejected_until(s, 1);
                    }
                    go.wait();
                    if s.clear_expired_ejection() {
                        cleared.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    assert_eq!(cleared.load(Ordering::Relaxed), ROUNDS);
}

/// 写しに健全なサーバが 1 つも無ければ読み直す（読む間に健全の印が入れ替わると、写しだけが空になる）
#[test]
fn b1129_healthy_count_reads_again_when_the_snapshot_is_empty() {
    let g = equal(LoadBalanceAlgorithm::RoundRobin, 70);
    set_healthy(&g.servers[0], false);
    let mut snapshot = [0u64; 2];
    assert_eq!(g.healthy_count(&mut snapshot), 69);
    assert_eq!(snapshot, [u64::MAX - 1, (1 << 6) - 1]);
}

/// 使えるサーバが無ければ健全なサーバへ逃げ、健全なサーバも無ければ `None`
#[test]
fn b1129_falls_back_to_healthy_servers_then_none() {
    for algorithm in algorithms() {
        for n in [1usize, 3, 70] {
            let g = equal(algorithm.clone(), n);
            for (i, s) in g.servers.iter().enumerate() {
                set_ejected_until(s, u64::MAX);
                set_healthy(s, i == n - 1);
            }
            for _ in 0..5 {
                assert_eq!(
                    g.select_index("c", Some("u")),
                    Some(n - 1),
                    "{algorithm:?} n={n}"
                );
            }
            set_healthy(&g.servers[n - 1], false);
            assert_eq!(g.select_index("c", Some("u")), None, "{algorithm:?} n={n}");
            assert!(g.select("c").is_none());
        }
    }
}

/// 数えはグループごと（交互に使っても、それぞれが順に回る）。グループの写しは同じ数えを使う
#[test]
fn b1129_round_robin_counts_per_group() {
    let a = equal(LoadBalanceAlgorithm::RoundRobin, 2);
    let b = equal(LoadBalanceAlgorithm::RoundRobin, 2);
    let copy = a.with_h2c(true);
    for turn in 0..10 {
        let first = if turn % 2 == 0 { &a } else { &copy };
        assert_eq!(first.select_index("c", None), Some(turn % 2), "a {turn}");
        assert_eq!(b.select_index("c", None), Some(turn % 2), "b {turn}");
    }
}

/// 数えはスレッドごと。始める位置はずれる
#[test]
fn b1129_round_robin_counts_per_thread() {
    let g = equal(LoadBalanceAlgorithm::RoundRobin, 3);
    let pick = || g.select_index("c", None).unwrap();
    assert_eq!(pick(), 0);
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let other = scope.spawn(|| {
            (0..9)
                .map(|_| {
                    barrier.wait();
                    pick()
                })
                .collect::<Vec<_>>()
        });
        let here: Vec<_> = (0..9)
            .map(|_| {
                barrier.wait();
                pick()
            })
            .collect();
        assert_eq!(here, [1, 2, 0, 1, 2, 0, 1, 2, 0]);
        assert_eq!(other.join().unwrap(), [1, 2, 0, 1, 2, 0, 1, 2, 0]);
    });
    // 3 つ目のスレッドは 3 台目から
    std::thread::scope(|s| assert_eq!(s.spawn(pick).join().unwrap(), 2));

    // 重み付きは、同じサーバが続く長さに関わらず散る
    let w = group(LoadBalanceAlgorithm::Weighted, &[100, 100]);
    let mut firsts = [0; 2];
    for _ in 0..4 {
        std::thread::scope(|s| {
            let first = s.spawn(|| w.select_index("c", None).unwrap());
            firsts[first.join().unwrap()] += 1;
        });
    }
    assert_eq!(firsts, [2, 2]);
}

/// 枠の番号を使い回した新しいグループは、前のグループの数えを引き継がない
#[test]
fn b1129_reused_counter_slot_starts_over() {
    let mut reused = false;
    let mut last = None;
    for _ in 0..200 {
        let g = equal(LoadBalanceAlgorithm::RoundRobin, 5);
        let index = g.rr.as_ref().unwrap().index;
        reused |= last == Some(index);
        last = Some(index);
        assert_eq!(g.select_index("c", None), Some(0));
        assert_eq!(g.select_index("c", None), Some(1));
    }
    assert!(reused, "slot numbers are never reused");
}

/// 回さないグループは枠を持たない。後からサーバを足しても選べる
#[test]
fn b1129_counter_only_where_it_rotates() {
    assert!(equal(LoadBalanceAlgorithm::RoundRobin, 2).rr.is_some());
    assert!(equal(LoadBalanceAlgorithm::Weighted, 2).rr.is_some());
    assert!(equal(LoadBalanceAlgorithm::RoundRobin, 1).rr.is_none());
    assert!(equal(LoadBalanceAlgorithm::IpHash, 2).rr.is_none());
    let mut g = UpstreamGroup::single(ProxyTarget::parse("http://a.example:80").unwrap());
    assert!(g.rr.is_none());
    g.servers.push(UpstreamServer::new(
        ProxyTarget::parse("http://b.example:80").unwrap(),
    ));
    let mut picks = [g.select_index("c", None), g.select_index("c", None)];
    picks.sort();
    assert_eq!(picks, [Some(0), Some(1)]);
}

/// 接続の数は `LeastConnections` のグループだけが数え、グループの写しと共有する
#[test]
fn b1129_only_least_connections_counts() {
    for algorithm in algorithms() {
        let g = equal(algorithm.clone(), 3);
        g.servers[0].acquire();
        let copy = g.with_h2c(true);
        copy.servers[1].acquire();
        copy.servers[1].acquire();
        let counts: Vec<_> = g.servers.iter().map(|s| s.connections()).collect();
        if algorithm == LoadBalanceAlgorithm::LeastConnections {
            assert_eq!(counts, [1, 2, 0]);
            assert_eq!(g.select_index("c", None), Some(2));
            g.servers[2].acquire();
            // 同じ数なら番号の小さい方
            assert_eq!(copy.select_index("c", None), Some(0));
            g.servers[1].release();
            g.servers[1].release();
            assert_eq!(g.select_index("c", None), Some(1));
        } else {
            assert_eq!(counts, [0, 0, 0], "{algorithm:?}");
            g.servers[0].release();
            assert_eq!(g.servers[0].connections(), 0, "{algorithm:?}");
        }
    }
    let single = UpstreamGroup::single(ProxyTarget::parse("http://a.example:80").unwrap());
    single.servers[0].acquire();
    assert_eq!(single.servers[0].connections(), 0);
}

/// グループの写しは、健全・排除の状態を共有する
#[test]
fn b1129_copies_share_the_server_state() {
    let g = equal(LoadBalanceAlgorithm::RoundRobin, 2);
    let copy = g.with_h2c(true);
    g.servers[0].record_failure(1);
    assert!(!copy.servers[0].is_healthy());
    copy.servers[0].record_success(1);
    assert!(g.servers[0].is_healthy());
    copy.servers[1].eject_for(Duration::from_secs(3600));
    assert!(g.servers[1].is_ejected());
}

/// 選ぶ間に状態が変わり続けても、落ちない・使えるサーバが在る間は `None` を返さない・状態が落ち着いている間に選んだサーバは
/// 使えるサーバ
#[test]
fn b1129_selection_races_with_state_changes() {
    const ROUNDS: u64 = 3000;
    /// `round` 回目の状態で、`i` 番のサーバが使えるか（0 番はいつも使える）
    fn up(round: u64, i: usize) -> bool {
        i == 0 || (Rng((round + 1) * 0x9E37_79B9 + i as u64).below(1 << 20) & 1) == 0
    }
    for algorithm in algorithms() {
        for n in [5usize, 70] {
            let g = equal(algorithm.clone(), n);
            // 書き換えの間は奇数（seqlock）。落ち着いている間は 2 × 回
            let epoch = AtomicU64::new(1);
            let done = AtomicBool::new(false);
            let apply = |round: u64| {
                epoch.store(round * 2 + 1, Ordering::Relaxed);
                fence(Ordering::Release);
                for (i, s) in g.servers.iter().enumerate().skip(1) {
                    let up = up(round, i);
                    // 偶数番は健全の印、奇数番は排除
                    if i % 2 == 0 {
                        set_healthy(s, up);
                    } else {
                        set_ejected_until(s, if up { 0 } else { u64::MAX });
                    }
                }
                epoch.store(round * 2, Ordering::Release);
            };
            apply(0);
            std::thread::scope(|scope| {
                for t in 0..4 {
                    let (g, epoch, done, algorithm) = (&g, &epoch, &done, &algorithm);
                    scope.spawn(move || {
                        let keys: Vec<String> = (0..64).map(|k| format!("{t}.{k}")).collect();
                        let (mut checked, mut turn) = (0u64, 0usize);
                        let mut rest = 100;
                        while rest > 0 {
                            if done.load(Ordering::Acquire) {
                                rest -= 1;
                            }
                            turn += 1;
                            let key = &keys[turn % keys.len()];
                            let before = epoch.load(Ordering::Acquire);
                            let got = g.select_index(key, Some(key));
                            fence(Ordering::Acquire);
                            let after = epoch.load(Ordering::Relaxed);
                            let i = got.unwrap_or_else(|| {
                                panic!("{algorithm:?} n={n}: None while a server is usable")
                            });
                            assert!(i < n);
                            if before == after && before % 2 == 0 {
                                checked += 1;
                                assert!(up(before / 2, i), "{algorithm:?} n={n}: unusable {i}");
                            }
                        }
                        assert!(checked > 0);
                    });
                }
                for round in 1..=ROUNDS {
                    apply(round);
                    for _ in 0..round % 64 {
                        std::hint::spin_loop();
                    }
                }
                done.store(true, Ordering::Release);
            });
        }
    }
}

/// 選ぶ道と、何も記録しないグループの結果の記録は確保しない（どの方式・どのサーバ数でも。スレッドの表と印の置き場を作る
/// 最初の 1 回を除く）
#[cfg(feature = "alloc-stats")]
#[test]
fn b1129_selection_does_not_allocate() {
    for algorithm in algorithms() {
        for n in [1usize, 3, 64, 65, 200] {
            let g = equal(algorithm.clone(), n);
            g.servers[n / 2].eject_for(Duration::from_secs(3600));
            let started = Instant::now();
            let pick = || {
                let s = g.select_with_header_fn("192.0.2.1", |_| Some(&b"user-1"[..]));
                let s = s.unwrap();
                s.acquire();
                s.admit();
                s.release();
                g.record_request(s, started, true);
            };
            pick();
            let before = crate::alloc_stats::allocs_here();
            for _ in 0..100 {
                pick();
            }
            let allocs = crate::alloc_stats::allocs_here() - before;
            assert_eq!(allocs, 0, "{algorithm:?} n={n}");
        }
    }
}

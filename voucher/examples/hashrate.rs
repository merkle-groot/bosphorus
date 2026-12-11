//! The proof of work's hash rate on this machine with a 1,184-byte (ML-KEM-768) sealing key, the
//! mean solve time it predicts per difficulty, and measured solves at `SOLVE_DIFFICULTY` (default
//! 22) on 1 and 4 threads.

use std::sync::atomic::AtomicBool;

fn main() {
    let rate = bosphorus_voucher::hash_rate(1184, 50_000_000);
    println!("{:.2}M hashes/s on one thread", rate / 1e6);
    for d in 24..=28 {
        println!("difficulty {d}: {:.1} s on average", 2f64.powi(d) / rate);
    }
    let d: u32 = std::env::var("SOLVE_DIFFICULTY").ok().and_then(|v| v.parse().ok()).unwrap_or(22);
    let key = vec![3u8; 1184];
    for threads in [1, 4] {
        let started = std::time::Instant::now();
        let runs = 20;
        for i in 0..runs {
            let nonce = [i as u8; 16];
            let s = bosphorus_voucher::solve_on(&nonce, &key, d, threads, &AtomicBool::new(false)).unwrap();
            assert!(bosphorus_voucher::pow_ok(&nonce, &key, s, d));
        }
        let mean = started.elapsed().as_secs_f64() / f64::from(runs);
        println!("{threads} thread(s), difficulty {d}: {mean:.2} s per solve over {runs} ({:.1} s at {})", mean * 2f64.powi(bosphorus_voucher::DEFAULT_DIFFICULTY as i32 - d as i32), bosphorus_voucher::DEFAULT_DIFFICULTY);
    }
}

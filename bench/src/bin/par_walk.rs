//! 并行遍历原型。
//!
//! 目的：验证"并行能否摊薄 192µs/目录 的固有成本"。
//! 这是 M1 扫描内核的核心技术验证 —— 若并行没有明显收益，
//! 说明瓶颈可能是单线程无法绕过的内核锁，整个性能预期都要重估。
//!
//! 用法：
//! ```text
//! cargo run -p bench --release --bin par_walk -- --path C:/Windows --threads 1,4,8,16
//! ```

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn main() {
    let mut path = PathBuf::from("C:/Windows");
    let mut thread_sets = vec![1usize, 4, 8, 16];
    let mut rounds = 2u32;

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--path" => path = PathBuf::from(args.next().expect("--path 需要值")),
            "--threads" => {
                let v = args.next().expect("--threads 需要值");
                thread_sets = v
                    .split(',')
                    .filter_map(|s| s.trim().parse::<usize>().ok())
                    .collect();
            }
            "--rounds" => {
                rounds = args
                    .next()
                    .expect("--rounds 需要值")
                    .parse()
                    .expect("--rounds 需要数字");
            }
            "-h" | "--help" => {
                println!("用法: par_walk --path <目录> --threads 1,4,8,16 --rounds 2");
                return;
            }
            other => {
                eprintln!("未知参数: {other}");
                std::process::exit(2);
            }
        }
    }

    if !path.exists() {
        eprintln!("路径不存在: {}", path.display());
        std::process::exit(2);
    }
    if thread_sets.is_empty() {
        eprintln!("至少需要一个线程数");
        std::process::exit(2);
    }

    println!("并行遍历原型: {}", path.display());
    println!("测试线程数: {thread_sets:?}，每档 {rounds} 轮取最快\n");

    let mut results: Vec<(usize, Duration, u64, u64)> = Vec::new();

    for &n in &thread_sets {
        let mut best = Duration::MAX;
        let mut files = 0u64;
        let mut dirs = 0u64;

        for _ in 0..rounds {
            let t = Instant::now();
            let r = parallel_walk(&path, n);
            let el = t.elapsed();
            if el < best {
                best = el;
                files = r.0;
                dirs = r.1;
            }
        }

        println!(
            "  {n:>2} 线程  {:>8.3}s   {:>9} 文件 / {:>8} 目录",
            best.as_secs_f64(),
            files,
            dirs
        );
        results.push((n, best, files, dirs));
    }

    // 以单线程为基准算加速比
    let base = results
        .iter()
        .find(|r| r.0 == 1)
        .map(|r| r.1)
        .unwrap_or_else(|| results[0].1);

    println!("\n{:=<56}", "");
    println!("{:<10}{:>12}{:>12}", "线程数", "耗时", "加速比");
    for (n, d, _, _) in &results {
        println!(
            "{:<10}{:>11.3}s{:>11.2}x",
            n,
            d.as_secs_f64(),
            base.as_secs_f64() / d.as_secs_f64()
        );
    }
    println!("{:=<56}", "");

    // 判断并行是否有意义
    if let Some((_, best_d, _, _)) = results.iter().min_by_key(|r| r.1) {
        let best_speedup = base.as_secs_f64() / best_d.as_secs_f64();
        println!("\n最佳加速比: {best_speedup:.2}x");
        if best_speedup < 1.5 {
            println!("结论: 并行收益有限，瓶颈可能是单线程无法绕过的内核锁。");
        } else if best_speedup < 3.0 {
            println!("结论: 并行有效但不理想，需检查是否受磁盘 IO 或锁竞争限制。");
        } else {
            println!("结论: 并行收益显著，M1 应采用多线程遍历。");
        }
    }
}

/// 并行遍历：共享任务队列，多线程争抢目录。
///
/// 实现要点（M1 会沿用这个结构）：
/// - 队列用 `Mutex<Vec>` 保护。目录操作远慢于加锁，锁竞争可忽略
/// - 用"待处理目录数"判断是否结束，而非简单的队列空判断
///   （否则某线程短暂队列空时会误判整体完成）
/// - 不跟随符号链接，避免环路与重复计数
fn parallel_walk(root: &Path, threads: usize) -> (u64, u64) {
    let queue: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(vec![root.to_path_buf()]));
    let pending = Arc::new(AtomicUsize::new(1)); // 队列中尚未处理的目录数
    let files = Arc::new(AtomicU64::new(0));
    let dirs = Arc::new(AtomicU64::new(0));
    let cond = Arc::new(std::sync::Condvar::new());

    std::thread::scope(|scope| {
        for _ in 0..threads {
            let queue = Arc::clone(&queue);
            let pending = Arc::clone(&pending);
            let files = Arc::clone(&files);
            let dirs = Arc::clone(&dirs);
            let cond = Arc::clone(&cond);

            scope.spawn(move || {
                loop {
                    // 取任务：把 pending 与队列放在同一把锁下更新，
                    // 否则「队列暂空但其他线程即将 push」会被误判为完成。
                    let next = {
                        let mut q = queue.lock().unwrap();
                        loop {
                            if let Some(p) = q.pop() {
                                break Some(p);
                            }
                            // 队列空：若 pending 为 0 则真正完成
                            if pending.load(Ordering::Acquire) == 0 {
                                break None;
                            }
                            // 否则等待别的线程 push，由 Condvar 唤醒
                            let (guard, _) = cond.wait_timeout(q, Duration::from_millis(50)).unwrap();
                            q = guard;
                        }
                    };

                    let Some(dir) = next else { break };

                    let entries = match std::fs::read_dir(&dir) {
                        Ok(e) => e,
                        Err(_) => {
                            pending.fetch_sub(1, Ordering::AcqRel);
                            continue;
                        }
                    };

                    let mut local_files = 0u64;
                    let mut local_dirs: Vec<PathBuf> = Vec::new();

                    for entry in entries.flatten() {
                        let Ok(ft) = entry.file_type() else { continue };
                        if ft.is_dir() {
                            local_dirs.push(entry.path());
                        } else {
                            local_files += 1;
                            // 取大小，模拟真实扫描器需求
                            let _ = entry.metadata();
                        }
                    }

                    let new_count = local_dirs.len();
                    files.fetch_add(local_files, Ordering::Relaxed);
                    dirs.fetch_add(new_count as u64, Ordering::Relaxed);

                    if new_count > 0 {
                        pending.fetch_add(new_count, Ordering::AcqRel);
                        let mut q = queue.lock().unwrap();
                        q.extend(local_dirs);
                        cond.notify_all();
                    }

                    // 当前目录处理完毕
                    pending.fetch_sub(1, Ordering::AcqRel);
                }
            });
        }
    });

    (
        files.load(Ordering::Relaxed),
        dirs.load(Ordering::Relaxed),
    )
}

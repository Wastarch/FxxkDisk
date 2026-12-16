//! 扫描器性能验证工具。
//!
//! 用途：在真实目录上验证 M1 的性能目标与内存占用。
//! 这是验收工具，不是单元测试 —— 单元测试不能依赖真实系统目录。
//!
//! 用法：
//! ```text
//! cargo run --release --bin scan_verify -- --path C:/Windows
//! cargo run --release --bin scan_verify -- --path C:/Windows --threads 8 --repeat 3 --json
//! ```

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use fxxk_disk::core::scan::{self, ScanConfig, ScanOutcome};

struct Config {
    path: PathBuf,
    threads: usize,
    top_n: usize,
    repeat: usize,
    excludes: Vec<PathBuf>,
    as_json: bool,
    clear_cache: bool,
}

impl Config {
    fn parse() -> Result<Self, String> {
        let mut path = PathBuf::from("C:/Windows");
        let mut threads = 8usize;
        let mut top_n = 100usize;
        let mut repeat = 1usize;
        let mut as_json = false;
        let mut clear_cache = false;
        let mut excludes: Vec<PathBuf> = Vec::new();

        let mut args = std::env::args().skip(1);
        while let Some(a) = args.next() {
            match a.as_str() {
                "--path" => path = PathBuf::from(args.next().ok_or("--path 需要值")?),
                "--threads" => {
                    let v = args.next().ok_or("--threads 需要值")?;
                    threads = v.parse().map_err(|_| format!("无效的 --threads: {v}"))?;
                }
                "--top" => {
                    let v = args.next().ok_or("--top 需要值")?;
                    top_n = v.parse().map_err(|_| format!("无效的 --top: {v}"))?;
                }
                "--repeat" => {
                    let v = args.next().ok_or("--repeat 需要值")?;
                    repeat = v.parse().map_err(|_| format!("无效的 --repeat: {v}"))?;
                    if repeat == 0 {
                        return Err("--repeat 必须 >= 1".into());
                    }
                }
                "--exclude" => {
                    if let Some(v) = args.next() {
                        excludes.push(PathBuf::from(v));
                    }
                }
                "--json" => as_json = true,
                "--clear-cache" => clear_cache = true,
                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                other => return Err(format!("未知参数: {other}")),
            }
        }

        Ok(Self {
            path,
            threads,
            top_n,
            repeat,
            excludes,
            as_json,
            clear_cache,
        })
    }
}

fn print_help() {
    println!(
        "用法: scan_verify --path <目录> [--threads N] [--top N] [--repeat N] [--exclude <路径>] [--clear-cache] [--json]"
    );
}

/// 单轮扫描的完整记录。
///
/// 多轮测量时保留每轮结果，JSON 输出 best/median/worst 与 runs_ms，
/// 避免只保留最快值后无法判断测量波动。
struct RunReport {
    elapsed: Duration,
    outcome: ScanOutcome,
    peak_rss_bytes: u64,
    backend: scan::ScanBackend,
}

fn main() {
    let cfg = match Config::parse() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("参数错误: {e}");
            std::process::exit(2);
        }
    };

    if !cfg.path.exists() {
        eprintln!("路径不存在: {}", cfg.path.display());
        std::process::exit(2);
    }

    let scan_cfg = ScanConfig {
        roots: vec![cfg.path.clone()],
        threads: cfg.threads,
        top_n: cfg.top_n,
        excludes: cfg.excludes.clone(),
        ..Default::default()
    };

    if cfg.clear_cache {
        let removed = scan::invalidate_cache(&cfg.path);
        eprintln!("[cache] 已清除缓存: {removed}");
    }

    if cfg!(debug_assertions) {
        eprintln!("警告: debug 构建，性能数字不代表实际。建议 --release。\n");
    }

    let mut reports = Vec::with_capacity(cfg.repeat);
    for i in 0..cfg.repeat {
        if !cfg.as_json && cfg.repeat > 1 {
            println!("\n[第 {}/{} 轮] {}", i + 1, cfg.repeat, cfg.path.display());
        }
        match run_once(&scan_cfg, !cfg.as_json) {
            Ok(r) => reports.push(r),
            Err(e) => {
                eprintln!("启动扫描失败: {e}");
                std::process::exit(1);
            }
        }
    }

    if cfg.as_json {
        print_json(&cfg, &reports);
        return;
    }
    print_report(&cfg, &reports);
}

/// 执行一轮扫描并采样内存峰值。
fn run_once(cfg: &ScanConfig, show_progress: bool) -> Result<RunReport, String> {
    let started = Instant::now();
    let handle = scan::start(cfg.clone())?;
    let backend = handle.backend();

    // 记录内存峰值：起一个 50ms 采样线程
    let peak_mem = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let peak = Arc::clone(&peak_mem);
        let stop_flag = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                let cur = current_rss_bytes();
                peak.fetch_max(cur, Ordering::Relaxed);
                thread::sleep(Duration::from_millis(50));
            }
        })
    };

    // 扫描期间打印进度，便于观察是否卡住。
    // `wait()` 会消费 handle，因此这里用「轮询进度 + 检查完成」的方式。
    let mut last_files = 0u64;
    while !handle.is_finished() {
        let Some(p) = handle.recv_progress_timeout(Duration::from_millis(500)) else {
            continue;
        };
        if !show_progress {
            continue;
        }
        let df = p.files.saturating_sub(last_files);
        println!(
            "  {:.1}s  {:>9} 文件  {:>8} 目录  {:>7} 个/秒",
            p.elapsed.as_secs_f64(),
            p.files,
            p.dirs,
            df * 2, // 采样间隔 0.5s，乘 2 得每秒速率
        );
        last_files = p.files;
    }

    let outcome = handle.wait();
    let elapsed = started.elapsed();

    stop.store(true, Ordering::Relaxed);
    let _ = sampler.join();
    let peak_rss_bytes = peak_mem.load(Ordering::Relaxed);

    Ok(RunReport {
        elapsed,
        outcome,
        peak_rss_bytes,
        backend,
    })
}

fn print_json(cfg: &Config, reports: &[RunReport]) {
    let Some(best) = reports.iter().min_by_key(|r| r.elapsed) else {
        return;
    };
    let p = &best.outcome.progress;
    let runs_ms: Vec<u64> = reports.iter().map(|r| elapsed_ms(r.elapsed)).collect();
    let best_ms = elapsed_ms(best.elapsed);
    let worst_ms = runs_ms.iter().copied().max().unwrap_or(0);
    let median_ms = median_ms(&runs_ms);
    let peak_rss_bytes = reports.iter().map(|r| r.peak_rss_bytes).max().unwrap_or(0);
    let runs = runs_ms
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ");

    println!("{{");
    println!(
        "  \"path\": \"{}\",",
        cfg.path.display().to_string().replace('\\', "\\\\")
    );
    println!("  \"files\": {},", p.files);
    println!("  \"dirs\": {},", p.dirs);
    println!("  \"bytes\": {},", p.bytes);
    println!("  \"elapsed_ms\": {},", best_ms);
    println!("  \"best_ms\": {},", best_ms);
    println!("  \"median_ms\": {:.1},", median_ms);
    println!("  \"worst_ms\": {},", worst_ms);
    println!("  \"runs_ms\": [{}],", runs);
    println!("  \"repeat\": {},", cfg.repeat);
    println!("  \"threads\": {},", cfg.threads);
    println!("  \"backend\": \"{}\",", best.backend.label());
    let backends = reports
        .iter()
        .map(|r| format!("\"{}\"", r.backend.label()))
        .collect::<Vec<_>>()
        .join(", ");
    println!("  \"backends\": [{backends}],");
    let tree_bytes = best.outcome.tree.total_bytes();
    println!("  \"tree_bytes\": {},", tree_bytes);
    println!("  \"tree_conserved\": {},", tree_bytes == p.bytes);
    // 多轮结果一致性：缓存轮与全量轮的计数/字节必须完全相同
    let first = &reports[0].outcome.progress;
    let consistent = reports.iter().all(|r| {
        let q = &r.outcome.progress;
        q.files == first.files && q.dirs == first.dirs && q.bytes == first.bytes
    });
    println!("  \"results_consistent\": {},", consistent);
    println!("  \"denied\": {},", p.denied);
    println!("  \"io_errors\": {},", p.io_errors);
    println!("  \"issues_kept\": {},", best.outcome.issues.len());
    println!(
        "  \"peak_rss_mb\": {:.1},",
        peak_rss_bytes as f64 / (1024.0 * 1024.0)
    );
    println!("  \"cancelled\": {},", best.outcome.cancelled);
    println!("  \"degraded\": {},", best.outcome.degraded);
    println!("  \"debug_build\": {}", cfg!(debug_assertions));
    println!("}}");
}

fn print_report(cfg: &Config, reports: &[RunReport]) {
    let Some(best) = reports.iter().min_by_key(|r| r.elapsed) else {
        return;
    };
    let p = best.outcome.progress.clone();
    let peak_rss_bytes = reports.iter().map(|r| r.peak_rss_bytes).max().unwrap_or(0);

    println!("\n{:=<58}", "");
    println!("路径: {}", cfg.path.display());
    println!("{:=<58}", "");
    println!("  后端          {:>12}", best.backend.label());
    println!("  线程数        {:>12}", cfg.threads);
    println!("  文件数        {:>12}", p.files);
    println!("  目录数        {:>12}", p.dirs);
    println!("  总大小        {:>12}", human(p.bytes));
    println!("  耗时          {:>12.3} s", best.elapsed.as_secs_f64());
    println!("  文件吞吐      {:>12.0} 个/秒", p.files_per_sec());
    println!(
        "  内存峰值      {:>12.1} MiB",
        peak_rss_bytes as f64 / (1024.0 * 1024.0)
    );
    println!("  权限拒绝      {:>12}", p.denied);
    println!("  IO 错误       {:>12}", p.io_errors);
    println!("  取消          {:>12}", best.outcome.cancelled);
    println!("  降级          {:>12}", best.outcome.degraded);

    if reports.len() > 1 {
        println!("\n  各轮耗时:");
        for (i, r) in reports.iter().enumerate() {
            println!(
                "    #{:<3} {:>8.3} s  峰值 {:>7.1} MiB  ({} 文件)",
                i + 1,
                r.elapsed.as_secs_f64(),
                r.peak_rss_bytes as f64 / (1024.0 * 1024.0),
                r.outcome.progress.files
            );
        }
    }

    if !best.outcome.top_files.is_empty() {
        println!("\n  最大的文件:");
        for e in best.outcome.top_files.iter().take(5) {
            println!("    {:>10}  {}", human(e.size), e.path.display());
        }
    }

    if !best.outcome.top_dirs.is_empty() {
        println!("\n  最大的目录:");
        for e in best.outcome.top_dirs.iter().take(5) {
            println!(
                "    {:>10}  ({} 文件)  {}",
                human(e.size),
                e.file_count,
                e.path.display()
            );
        }
    }

    if !best.outcome.issues.is_empty() {
        println!(
            "\n  失败明细（前 5 条，共 {} 条）:",
            best.outcome.issues.len()
        );
        for i in best.outcome.issues.iter().take(5) {
            println!("    [{}] {}", i.kind.label(), i.path.display());
        }
    }

    let ext = best.outcome.by_extension_sorted();
    if !ext.is_empty() {
        println!("\n  按类型 top 5:");
        for (e, cnt, size) in ext.iter().take(5) {
            println!("    {:>10}  {:>8} 个  .{}", human(*size), cnt, e);
        }
    }

    println!("\n{:=<58}", "");
}

fn elapsed_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn median_ms(times: &[u64]) -> f64 {
    if times.is_empty() {
        return 0.0;
    }
    let mut sorted = times.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        (sorted[mid - 1] as f64 + sorted[mid] as f64) / 2.0
    } else {
        sorted[mid] as f64
    }
}

/// 取当前进程工作集大小（字节）。
#[cfg(windows)]
fn current_rss_bytes() -> u64 {
    use std::mem::size_of;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut pmc: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;

    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) };
    if ok != 0 {
        pmc.WorkingSetSize as u64
    } else {
        0
    }
}

#[cfg(not(windows))]
fn current_rss_bytes() -> u64 {
    0
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.2} {}", UNITS[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_handles_empty_and_single() {
        assert_eq!(median_ms(&[]), 0.0);
        assert_eq!(median_ms(&[42]), 42.0);
    }

    #[test]
    fn median_handles_odd_and_even_lengths() {
        assert_eq!(median_ms(&[30, 10, 20]), 20.0);
        assert_eq!(median_ms(&[40, 10, 30, 20]), 25.0);
    }

    #[test]
    fn elapsed_ms_converts_without_overflow() {
        assert_eq!(elapsed_ms(Duration::from_millis(1234)), 1234);
    }
}

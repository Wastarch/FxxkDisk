//! 扫描器性能验证工具。
//!
//! 用途：在真实目录上验证 M1 的性能目标与内存占用。
//! 这是验收工具，不是单元测试 —— 单元测试不能依赖真实系统目录。
//!
//! 用法：
//! ```text
//! cargo run --release --bin scan_verify -- --path C:/Windows
//! cargo run --release --bin scan_verify -- --path C:/Windows --threads 8 --json
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use fxxk_disk::core::scan::{self, ScanConfig};

fn main() {
    let mut path = PathBuf::from("C:/Windows");
    let mut threads = 8usize;
    let mut top_n = 100usize;
    let mut as_json = false;
    let mut excludes: Vec<PathBuf> = Vec::new();

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--path" => path = PathBuf::from(args.next().expect("--path 需要值")),
            "--threads" => {
                threads = args
                    .next()
                    .expect("--threads 需要值")
                    .parse()
                    .expect("--threads 需要数字")
            }
            "--top" => {
                top_n = args
                    .next()
                    .expect("--top 需要值")
                    .parse()
                    .expect("--top 需要数字")
            }
            "--exclude" => {
                if let Some(v) = args.next() {
                    excludes.push(PathBuf::from(v));
                }
            }
            "--json" => as_json = true,
            "-h" | "--help" => {
                println!(
                    "用法: scan_verify --path <目录> [--threads N] [--top N] [--exclude <路径>] [--json]"
                );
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

    let cfg = ScanConfig {
        roots: vec![path.clone()],
        threads,
        top_n,
        excludes,
        ..Default::default()
    };

    if cfg!(debug_assertions) {
        eprintln!("警告: debug 构建，性能数字不代表实际。建议 --release。\n");
    }

    // 记录内存峰值：起一个采样线程
    let peak_mem = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sampler = {
        let peak = std::sync::Arc::clone(&peak_mem);
        let stop_flag = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                let cur = current_rss_bytes();
                peak.fetch_max(cur, std::sync::atomic::Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };

    let started = Instant::now();
    let handle = match scan::start(cfg) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("启动扫描失败: {e}");
            std::process::exit(1);
        }
    };

    // 扫描期间打印进度，便于观察是否卡住。
    // `wait()` 会消费 handle，因此这里用「轮询进度 + 检查完成」的方式。
    let mut last_files = 0u64;
    while !handle.is_finished() {
        if let Some(p) = handle.recv_progress_timeout(Duration::from_millis(500))
            && !as_json
        {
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
    }

    let outcome = handle.wait();
    let elapsed = started.elapsed();

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = sampler.join();
    let peak = peak_mem.load(std::sync::atomic::Ordering::Relaxed);

    if as_json {
        println!("{{");
        println!(
            "  \"path\": \"{}\",",
            path.display().to_string().replace('\\', "\\\\")
        );
        println!("  \"files\": {},", outcome.progress.files);
        println!("  \"dirs\": {},", outcome.progress.dirs);
        println!("  \"bytes\": {},", outcome.progress.bytes);
        println!("  \"elapsed_ms\": {},", elapsed.as_millis());
        println!("  \"threads\": {},", threads);
        println!("  \"denied\": {},", outcome.progress.denied);
        println!("  \"io_errors\": {},", outcome.progress.io_errors);
        println!("  \"issues_kept\": {},", outcome.issues.len());
        println!("  \"peak_rss_mb\": {:.1},", peak as f64 / (1024.0 * 1024.0));
        println!("  \"cancelled\": {},", outcome.cancelled);
        println!("  \"degraded\": {},", outcome.degraded);
        println!("  \"debug_build\": {}", cfg!(debug_assertions));
        println!("}}");
        return;
    }

    println!("\n{:=<58}", "");
    println!("路径: {}", path.display());
    println!("{:=<58}", "");
    println!("  线程数        {:>12}", threads);
    println!("  文件数        {:>12}", outcome.progress.files);
    println!("  目录数        {:>12}", outcome.progress.dirs);
    println!("  总大小        {:>12}", human(outcome.progress.bytes));
    println!("  耗时          {:>12.3} s", elapsed.as_secs_f64());
    println!(
        "  文件吞吐      {:>12.0} 个/秒",
        outcome.progress.files_per_sec()
    );
    println!(
        "  内存峰值      {:>12.1} MiB",
        peak as f64 / (1024.0 * 1024.0)
    );
    println!("  权限拒绝      {:>12}", outcome.progress.denied);
    println!("  IO 错误       {:>12}", outcome.progress.io_errors);
    println!("  取消          {:>12}", outcome.cancelled);
    println!("  降级          {:>12}", outcome.degraded);

    if !outcome.top_files.is_empty() {
        println!("\n  最大的文件:");
        for e in outcome.top_files.iter().take(5) {
            println!("    {:>10}  {}", human(e.size), e.path.display());
        }
    }

    if !outcome.top_dirs.is_empty() {
        println!("\n  最大的目录:");
        for e in outcome.top_dirs.iter().take(5) {
            println!(
                "    {:>10}  ({} 文件)  {}",
                human(e.size),
                e.file_count,
                e.path.display()
            );
        }
    }

    if !outcome.issues.is_empty() {
        println!("\n  失败明细（前 5 条，共 {} 条）:", outcome.issues.len());
        for i in outcome.issues.iter().take(5) {
            println!("    [{}] {}", i.kind.label(), i.path.display());
        }
    }

    let ext = outcome.by_extension_sorted();
    if !ext.is_empty() {
        println!("\n  按类型 top 5:");
        for (e, cnt, size) in ext.iter().take(5) {
            println!("    {:>10}  {:>8} 个  .{}", human(*size), cnt, e);
        }
    }

    println!("\n{:=<58}", "");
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

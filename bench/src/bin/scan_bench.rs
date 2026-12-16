//! 遍历性能基准。
//!
//! 用途：给出**单线程顺序遍历基线**，作为并发扫描内核的参照系。
//!
//! 为什么需要这个：扫描器（多线程）快的时候，需要一个"不开并发"的对照，
//! 才能算出并发带来的实际加速比。本程序用单线程显式栈遍历、只读元数据。
//!
//! 注意：这不是物理下界。8 线程扫描内核正常应比本程序**快 4~6 倍**；
//! 若扫描器反而更慢，说明并发实现或回退路径有问题。
//! 不要用"扫描器 / 本程序 > 3 倍"作为退化判据 —— 那条规则的前提是
//! "本程序是下界"，而该前提不成立。
//!
//! 用法：
//! ```text
//! cargo run -p bench --release --bin scan_bench -- --path D:\bench\1m
//! cargo run -p bench --release --bin scan_bench -- --path D:\bench\1m --repeat 3 --json
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 单次遍历的统计结果。
#[derive(Debug, Default, Clone)]
struct ScanResult {
    files: u64,
    dirs: u64,
    bytes: u64,
    /// 因权限不足跳过的目录数
    denied: u64,
    /// 其他 IO 错误数（坏道、路径过长、设备断开等）
    io_errors: u64,
    elapsed: Duration,
}

impl ScanResult {
    fn files_per_sec(&self) -> f64 {
        let s = self.elapsed.as_secs_f64();
        if s <= 0.0 { 0.0 } else { self.files as f64 / s }
    }

    fn mb_per_sec(&self) -> f64 {
        let s = self.elapsed.as_secs_f64();
        if s <= 0.0 {
            0.0
        } else {
            (self.bytes as f64 / (1024.0 * 1024.0)) / s
        }
    }
}

struct Config {
    path: PathBuf,
    repeat: u32,
    as_json: bool,
    /// 是否跟随符号链接（默认不跟随，与扫描器行为一致）
    follow_links: bool,
}

impl Config {
    fn parse() -> Result<Self, String> {
        let mut path: Option<PathBuf> = None;
        let mut repeat = 1u32;
        let mut as_json = false;
        let mut follow_links = false;

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--path" => path = Some(PathBuf::from(args.next().ok_or("--path 缺少参数值")?)),
                "--repeat" => {
                    let v = args.next().ok_or("--repeat 缺少参数值")?;
                    repeat = v.parse().map_err(|_| format!("无效的 --repeat: {v}"))?;
                    if repeat == 0 {
                        return Err("--repeat 必须 >= 1".into());
                    }
                }
                "--json" => as_json = true,
                "--follow-links" => follow_links = true,
                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                other => return Err(format!("未知参数: {other}")),
            }
        }

        Ok(Self {
            path: path.ok_or("必须指定 --path")?,
            repeat,
            as_json,
            follow_links,
        })
    }
}

fn print_help() {
    println!(
        r#"scan_bench —— 文件系统遍历性能基准

用法:
  scan_bench --path <目录> [选项]

参数:
  --path <DIR>      要遍历的目录
  --repeat <N>      重复次数，取最小值作为基线（默认 1）
  --json            以 JSON 输出，便于写入基线文件
  --follow-links    跟随符号链接（默认不跟随）
  -h, --help        显示本帮助

说明:
  本程序用单线程顺序遍历，只读取元数据，不读取文件内容。
  它给出的是"不开并发时的遍历成本"，用于计算扫描内核的并发加速比。
  它不是物理下界：8 线程扫描器正常应比本程序快。
  建议用 --release 运行，否则测的是 debug 构建的慢速代码。"#
    );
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

    // debug 构建下数字没有参考价值，明确警告
    if cfg!(debug_assertions) {
        eprintln!("警告: 当前是 debug 构建，性能数字偏低。建议加 --release 运行。\n");
    }

    let mut results = Vec::with_capacity(cfg.repeat as usize);
    for i in 0..cfg.repeat {
        if !cfg.as_json {
            if cfg.repeat > 1 {
                print!("第 {}/{} 次遍历... ", i + 1, cfg.repeat);
            } else {
                print!("遍历中... ");
            }
            use std::io::Write;
            let _ = std::io::stdout().flush();
        }

        let r = walk(&cfg.path, cfg.follow_links);

        if !cfg.as_json {
            println!(
                "完成 ({} 文件, {} 目录, {:.2}s)",
                r.files,
                r.dirs,
                r.elapsed.as_secs_f64()
            );
        }
        results.push(r);
    }

    // 取最快一次作为基线：最接近"无干扰"的真实能力
    let best = results
        .iter()
        .min_by_key(|r| r.elapsed)
        .cloned()
        .unwrap_or_default();

    if cfg.as_json {
        print_json(&cfg.path, &best, cfg.repeat, &results);
    } else {
        print_report(&cfg.path, &best, &results);
    }
}

/// 递归遍历目录树，只统计元数据。
///
/// 手写递归而非使用 `walkdir`：需要精确控制每条错误路径的计数，
/// 并且要保证与扫描器未来的行为一致（不跟随链接）。
fn walk(root: &Path, follow_links: bool) -> ScanResult {
    let mut acc = ScanResult::default();
    let start = Instant::now();

    // 显式栈而非递归调用：极深的目录树（如生成的 long_path）用递归有栈溢出风险
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(err) => {
                // F1：权限不足单独计数，不中断整体遍历
                if err.kind() == std::io::ErrorKind::PermissionDenied {
                    acc.denied += 1;
                } else {
                    acc.io_errors += 1;
                }
                continue;
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => {
                    acc.io_errors += 1;
                    continue;
                }
            };

            // 用 file_type() 而非 metadata()：前者在多数平台无需额外系统调用
            let ft = match entry.file_type() {
                Ok(t) => t,
                Err(_) => {
                    acc.io_errors += 1;
                    continue;
                }
            };

            if ft.is_dir() {
                acc.dirs += 1;
                stack.push(entry.path());
            } else if ft.is_symlink() {
                if follow_links {
                    // 跟随链接时需额外判断目标类型，且要警惕环路
                    match fs::metadata(entry.path()) {
                        Ok(m) if m.is_dir() => {
                            acc.dirs += 1;
                            stack.push(entry.path());
                        }
                        Ok(m) => {
                            acc.files += 1;
                            acc.bytes += m.len();
                        }
                        Err(_) => acc.io_errors += 1,
                    }
                } else {
                    // 不跟随：链接本身按文件计入，不计其目标大小
                    acc.files += 1;
                }
            } else {
                acc.files += 1;
                // 仅在需要体积时查询 metadata；这里需要，用于计算吞吐
                match entry.metadata() {
                    Ok(m) => acc.bytes += m.len(),
                    Err(_) => acc.io_errors += 1,
                }
            }
        }
    }

    acc.elapsed = start.elapsed();
    acc
}

fn print_report(path: &Path, best: &ScanResult, all: &[ScanResult]) {
    println!("\n{:=<60}", "");
    println!("路径: {}", path.display());
    println!("{:=<60}", "");
    println!("  文件数        {:>12}", best.files);
    println!("  目录数        {:>12}", best.dirs);
    println!("  逻辑总大小    {:>12}", human(best.bytes));
    println!("  耗时          {:>12.3} s", best.elapsed.as_secs_f64());
    println!("  文件吞吐      {:>12.0} 个/秒", best.files_per_sec());
    println!("  数据吞吐      {:>12.1} MiB/秒", best.mb_per_sec());

    if best.denied > 0 {
        println!("  权限拒绝目录  {:>12}", best.denied);
    }
    if best.io_errors > 0 {
        println!("  IO 错误       {:>12}", best.io_errors);
    }

    if all.len() > 1 {
        println!("\n  各次耗时:");
        for (i, r) in all.iter().enumerate() {
            println!("    #{:<3} {:.3} s", i + 1, r.elapsed.as_secs_f64());
        }
    }

    println!("\n参考：这是单线程顺序遍历基线，不是物理下界。");
    println!("      8 线程扫描内核正常应比本程序快 4~6 倍；");
    println!("      若扫描器比本程序慢，说明并发实现或回退路径有问题。");
}

fn print_json(path: &Path, r: &ScanResult, repeat: u32, all: &[ScanResult]) {
    // 手写 JSON 避免引入 serde 依赖：结构固定，无需序列化框架
    let escaped = path.display().to_string().replace('\\', "\\\\");
    let runs_ms: Vec<u64> = all
        .iter()
        .map(|x| u64::try_from(x.elapsed.as_millis()).unwrap_or(u64::MAX))
        .collect();
    let best_ms = u64::try_from(r.elapsed.as_millis()).unwrap_or(u64::MAX);
    let worst_ms = runs_ms.iter().copied().max().unwrap_or(0);
    let median_ms = median_ms(&runs_ms);
    let runs = runs_ms
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    println!("{{");
    println!("  \"path\": \"{}\",", escaped);
    println!("  \"files\": {},", r.files);
    println!("  \"dirs\": {},", r.dirs);
    println!("  \"bytes\": {},", r.bytes);
    println!("  \"elapsed_ms\": {},", best_ms);
    println!("  \"best_ms\": {},", best_ms);
    println!("  \"median_ms\": {:.1},", median_ms);
    println!("  \"worst_ms\": {},", worst_ms);
    println!("  \"runs_ms\": [{}],", runs);
    println!("  \"files_per_sec\": {:.0},", r.files_per_sec());
    println!("  \"mb_per_sec\": {:.2},", r.mb_per_sec());
    println!("  \"denied_dirs\": {},", r.denied);
    println!("  \"io_errors\": {},", r.io_errors);
    println!("  \"repeat\": {},", repeat);
    println!("  \"debug_build\": {}", cfg!(debug_assertions));
    println!("}}");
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
    fn walk_counts_a_known_tree() {
        // 在临时目录构造确定结构，验证计数正确
        let root = std::env::temp_dir().join("fxxk_bench_walk_test");
        let _ = fs::remove_dir_all(&root);

        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir_all(root.join("c")).unwrap();
        fs::write(root.join("f1.txt"), b"hello").unwrap();
        fs::write(root.join("a/f2.txt"), b"1234567890").unwrap();
        fs::write(root.join("a/b/f3.txt"), b"x").unwrap();

        let r = walk(&root, false);

        assert_eq!(r.files, 3, "应找到 3 个文件");
        assert_eq!(r.dirs, 3, "应找到 a、a/b、c 三个子目录");
        assert_eq!(r.bytes, 5 + 10 + 1, "字节数应等于内容长度之和");
        assert_eq!(r.denied, 0);
        assert_eq!(r.io_errors, 0);

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn walk_handles_empty_dir() {
        let root = std::env::temp_dir().join("fxxk_bench_empty_test");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let r = walk(&root, false);
        assert_eq!(r.files, 0);
        assert_eq!(r.dirs, 0);

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn walk_on_missing_path_counts_error() {
        let missing = std::env::temp_dir().join("fxxk_bench_definitely_not_here_xyz");
        let _ = fs::remove_dir_all(&missing);
        let r = walk(&missing, false);
        // 根目录读取失败应记为 IO 错误而非 panic
        assert_eq!(r.files, 0);
        assert_eq!(r.io_errors, 1);
    }

    #[test]
    fn scan_result_rates_do_not_divide_by_zero() {
        let r = ScanResult::default(); // elapsed 为 0
        assert_eq!(r.files_per_sec(), 0.0);
        assert_eq!(r.mb_per_sec(), 0.0);
    }

    #[test]
    fn median_handles_odd_and_even_lengths() {
        assert_eq!(median_ms(&[]), 0.0);
        assert_eq!(median_ms(&[42]), 42.0);
        assert_eq!(median_ms(&[30, 10, 20]), 20.0);
        assert_eq!(median_ms(&[40, 10, 30, 20]), 25.0);
    }

    #[test]
    fn human_formats_units() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1024), "1.00 KiB");
        assert_eq!(human(1024 * 1024), "1.00 MiB");
    }
}

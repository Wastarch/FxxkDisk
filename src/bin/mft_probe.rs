//! MFT 直读可行性探针（Phase 2 spike）。
//!
//! 目的：在改扫描内核之前，先用最小代码验证三件事：
//!   1. ntfs-ng 能在当前工具链编译；
//!   2. 能以管理员权限打开 \\.\C: 并映射 $MFT；
//!   3. 扫描出的文件/目录数、总字节与 Walk 后端同量级（口径可对齐）。
//!
//! 这不是产品代码。它只打印统计，不产出 ScanOutcome，不接 UI。
//!
//! 用法（管理员）：
//!   cargo run --release --bin mft_probe -- --volume C
//!   cargo run --release --bin mft_probe -- --volume C --threads 8 --unbuffered

use std::time::Instant;

use ntfs_ng::index::PathPolicy;
use ntfs_ng::scan::Scan;
use ntfs_ng::source::{Device, DeviceOptions};
use ntfs_ng::usage::Usage;
use ntfs_ng::volume::Volume;

struct Args {
    volume: String,
    threads: usize,
    chunk_kb: usize,
    unbuffered: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut volume = "C".to_string();
    let mut threads = 8usize;
    let mut chunk_kb = 64usize;
    let mut unbuffered = false;

    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--volume" => volume = it.next().ok_or("--volume 缺值")?,
            "--threads" => {
                threads = it
                    .next()
                    .ok_or("--threads 缺值")?
                    .parse()
                    .map_err(|_| "无效的 --threads")?
            }
            "--chunk-kb" => {
                chunk_kb = it
                    .next()
                    .ok_or("--chunk-kb 缺值")?
                    .parse()
                    .map_err(|_| "无效的 --chunk-kb")?
            }
            "--unbuffered" => unbuffered = true,
            "-h" | "--help" => {
                println!("用法: mft_probe --volume C [--threads N] [--chunk-kb N] [--unbuffered]");
                std::process::exit(0);
            }
            other => return Err(format!("未知参数: {other}")),
        }
    }
    if threads == 0 {
        return Err("--threads 必须 > 0".into());
    }
    if chunk_kb == 0 {
        return Err("--chunk-kb 必须 > 0".into());
    }
    Ok(Args {
        volume,
        threads,
        chunk_kb,
        unbuffered,
    })
}

fn main() {
    if cfg!(debug_assertions) {
        eprintln!("警告: debug 构建，数字不可参考，请加 --release。\n");
    }
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("参数错误: {e}");
            std::process::exit(2);
        }
    };

    let device_path = if args.volume.starts_with("\\\\.\\") {
        args.volume.clone()
    } else {
        let v = args.volume.trim_end_matches(':').trim_end_matches('\\');
        format!(r"\\.\{v}:")
    };
    println!("[probe] device  = {device_path}");
    println!(
        "[probe] threads = {}, chunk = {} KiB, unbuffered = {}",
        args.threads, args.chunk_kb, args.unbuffered
    );

    let t0 = Instant::now();
    let options = DeviceOptions {
        unbuffered: args.unbuffered,
        ..DeviceOptions::default()
    };
    let device = match Device::open(&device_path, options) {
        Ok(d) => d,
        Err(e) => {
            eprintln!(
                "[probe] 打开设备失败: {e}\n\
                 提示: MFT 直读需要管理员权限；非 NTFS 卷也无法使用。\n\
                 请「以管理员身份」运行终端后重试。"
            );
            std::process::exit(1);
        }
    };
    println!(
        "[probe] device opened in {:.3}s",
        t0.elapsed().as_secs_f64()
    );

    let volume = match Volume::open(device) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[probe] Volume::open 失败: {e}（可能不是 NTFS，或 $MFT 无法映射）");
            std::process::exit(1);
        }
    };
    let boot = volume.boot();
    println!(
        "[probe] NTFS ok: serial={:#x} cluster={}B record={}B volume={:.2} GiB",
        boot.serial_number,
        boot.cluster_size,
        boot.record_size,
        boot.volume_size() as f64 / (1024.0 * 1024.0 * 1024.0),
    );
    let mft = volume.mft();
    println!(
        "[probe] $MFT: {} records, {} extents, {} problems",
        mft.records(),
        mft.map().extents().len(),
        mft.problems().len(),
    );
    for p in mft.problems().iter().take(5) {
        eprintln!("[probe][warn] {p}");
    }

    let t1 = Instant::now();
    let scan = Scan::new(mft)
        .threads(args.threads)
        .chunk_bytes(args.chunk_kb * 1024);
    let usage = match Usage::scan(&scan, mft.records(), PathPolicy::LIVE) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("[probe] Usage::scan 失败: {e}");
            std::process::exit(1);
        }
    };
    let scan_secs = t1.elapsed().as_secs_f64();

    let mut files = 0u64;
    let mut dirs = 0u64;
    let mut bytes = 0u64;
    for (_id, entry, _name) in usage.entries() {
        if entry.is_directory() {
            dirs += 1;
        } else {
            files += 1;
            bytes += entry.size;
        }
    }

    println!("[probe] scan   = {scan_secs:.3}s");
    println!("[probe] total  = {:.3}s", t0.elapsed().as_secs_f64());
    println!("[probe] files  = {files}");
    println!("[probe] dirs   = {dirs}");
    println!(
        "[probe] bytes  = {bytes} ({:.2} GiB)",
        bytes as f64 / (1024.0 * 1024.0 * 1024.0)
    );
    println!("[probe] usage entries = {}", usage.len());
    println!("[probe] index dirs    = {}", usage.index.len());
}

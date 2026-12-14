//! 目录枚举方式对比实验。
//!
//! 目的：验证「用 `FindFirstFileW` 批量枚举」相比 `std::fs::read_dir`
//! 到底能快多少。这直接决定 M1 扫描内核的技术选型。
//!
//! 背景：实测发现每目录约 192µs、每文件约 0.33µs，相差 580 倍，
//! 说明目录操作是唯一瓶颈。若换成原生 API 能显著降低单目录开销，
//! 那比并行遍历更值得先做（并行只能摊薄，不能降低单次成本）。
//!
//! 用法：
//! ```text
//! cargo run -p bench --release --bin enum_cmp -- --path C:/Windows --rounds 2
//! ```

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn main() {
    let mut path = PathBuf::from("C:/Windows");
    let mut rounds = 2u32;

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--path" => {
                path = PathBuf::from(args.next().expect("--path 需要值"));
            }
            "--rounds" => {
                rounds = args
                    .next()
                    .expect("--rounds 需要值")
                    .parse()
                    .expect("--rounds 需要数字");
            }
            "-h" | "--help" => {
                println!("用法: enum_cmp --path <目录> --rounds <N>");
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

    println!("对比目录枚举方式: {}", path.display());
    println!("每轮都完整遍历整棵树，取最快值\n");

    let mut read_dir_best = Duration::MAX;
    let mut native_best = Duration::MAX;
    let mut counters = (0u64, 0u64); // (files, dirs)

    for r in 1..=rounds {
        println!("--- 第 {r} 轮 ---");

        let t = Instant::now();
        let (f1, d1, e1) = walk_read_dir(&path);
        let el1 = t.elapsed();
        println!(
            "  read_dir      {:>8.3}s  ({} 文件 / {} 目录 / {} 错误)",
            el1.as_secs_f64(),
            f1,
            d1,
            e1
        );
        read_dir_best = read_dir_best.min(el1);
        counters = (f1, d1);

        let t = Instant::now();
        let (f2, d2, e2) = walk_native(&path);
        let el2 = t.elapsed();
        println!(
            "  FindFirstFile {:>8.3}s  ({} 文件 / {} 目录 / {} 错误)",
            el2.as_secs_f64(),
            f2,
            d2,
            e2
        );
        native_best = native_best.min(el2);

        if f1 != f2 || d1 != d2 {
            println!("  ⚠ 两种方式计数不一致！这会影响结果可信度");
        }
    }

    let speedup = read_dir_best.as_secs_f64() / native_best.as_secs_f64();
    println!("\n{:=<52}", "");
    println!("最快耗时:");
    println!("  read_dir        {:>8.3}s", read_dir_best.as_secs_f64());
    println!("  FindFirstFile   {:>8.3}s", native_best.as_secs_f64());
    println!("  加速比          {:>8.2}x", speedup);
    println!("  计数            {} 文件 / {} 目录", counters.0, counters.1);
    println!("{:=<52}", "");

    if speedup < 1.15 {
        println!("\n结论: 差异不显著（<1.15x），不值得为此引入 unsafe 原生调用。");
        println!("      瓶颈在 NTFS 本身，应转向并行遍历。");
    } else {
        println!("\n结论: 原生枚举有 {speedup:.2}x 提升，M1 应优先采用。");
    }
}

/// 基线：`std::fs::read_dir` + 单独的 `metadata()` 调用。
fn walk_read_dir(root: &Path) -> (u64, u64, u64) {
    let mut files = 0u64;
    let mut dirs = 0u64;
    let mut errors = 0u64;
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            errors += 1;
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                errors += 1;
                continue;
            };
            if ft.is_dir() {
                dirs += 1;
                stack.push(entry.path());
            } else {
                files += 1;
                // 这里刻意保留第二次调用，模拟"需要文件大小"的真实场景
                if entry.metadata().is_err() {
                    errors += 1;
                }
            }
        }
    }
    (files, dirs, errors)
}

/// 对比组：原生 `FindFirstFileW`，大小直接从返回结构体取，无需二次调用。
#[cfg(windows)]
fn walk_native(root: &Path) -> (u64, u64, u64) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindFirstFileW, FindNextFileW, WIN32_FIND_DATAW,
    };

    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

    let mut files = 0u64;
    let mut dirs = 0u64;
    let mut errors = 0u64;
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        // 构造 `<dir>\*` 的宽字符模式串
        let mut pattern: Vec<u16> = dir.as_os_str().encode_wide().collect();
        if !pattern.ends_with(&[b'\\' as u16]) {
            pattern.push(b'\\' as u16);
        }
        pattern.push(b'*' as u16);
        pattern.push(0);

        let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
        let handle = unsafe { FindFirstFileW(pattern.as_ptr(), &mut data) };

        if handle == INVALID_HANDLE_VALUE {
            // 空目录与权限拒绝都走这里，都算一次"读不到"
            errors += 1;
            continue;
        }

        loop {
            // 跳过 . 与 ..
            let is_dot = data.cFileName[0] == b'.' as u16
                && (data.cFileName[1] == 0
                    || (data.cFileName[1] == b'.' as u16 && data.cFileName[2] == 0));

            if !is_dot {
                let attrs = data.dwFileAttributes;
                let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
                let is_link = attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0;

                if is_dir && !is_link {
                    dirs += 1;
                    // 从 cFileName 还原名字，拼接子路径
                    let len = data
                        .cFileName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(data.cFileName.len());
                    let name = String::from_utf16_lossy(&data.cFileName[..len]);
                    stack.push(dir.join(name));
                } else {
                    // 大小直接取自结构体，零额外系统调用
                    let _size =
                        ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64;
                    files += 1;
                }
            }

            let ok = unsafe { FindNextFileW(handle, &mut data) };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                let code = err.raw_os_error().unwrap_or(0) as u32;
                if code != ERROR_NO_MORE_FILES
                    && code != ERROR_FILE_NOT_FOUND
                {
                    errors += 1;
                }
                break;
            }
        }

        unsafe { FindClose(handle) };
    }

    (files, dirs, errors)
}

#[cfg(not(windows))]
fn walk_native(root: &Path) -> (u64, u64, u64) {
    // 非 Windows 平台直接复用基线实现，保证程序可编译
    walk_read_dir(root)
}

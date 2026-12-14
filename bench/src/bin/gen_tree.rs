//! 基准测试目录树生成器。
//!
//! 目的：为扫描性能测试提供**可复现、结构可控**的输入。
//! 直接拿 C 盘测没有意义 —— 内容每天都在变，无法判断"变慢"是代码退化
//! 还是文件变多。
//!
//! 用法：
//! ```text
//! cargo run -p bench --bin gen_tree -- --files 100000 --out D:\bench\100k
//! cargo run -p bench --bin gen_tree -- --files 1000000 --out D:\bench\1m
//! ```
//!
//! 设计要点：
//! 1. **逻辑大小真实，物理占用极小**。用 `set_len` 只设置文件长度、不写内容，
//!    NTFS 不会分配实际簇，所以能造出"1 万个 200MB 大文件"而不吃掉 2TB 磁盘。
//!    扫描器只读元数据，基准结果不受影响。
//! 2. **确定性**。用固定种子的伪随机数，同一组参数每次生成的结构完全一致，
//!    这样性能数字才可比较。
//! 3. **埋入真实世界的坑**。深层长路径、空目录、零字节文件、重复文件组，
//!    以及可选的权限拒绝目录。

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// 确定性伪随机数（xorshift64*）。
///
/// 不用 `rand` crate：这里只需要可复现的整数序列，
/// 并且希望减少依赖、避免 `rand` 版本变更导致生成的树不一致。
struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        // 种子不能为 0，否则 xorshift 永远输出 0
        Self(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// 返回 `[low, high)` 区间内的值。区间非法时返回 `low`。
    fn range(&mut self, low: u64, high: u64) -> u64 {
        if high <= low {
            return low;
        }
        low + self.next_u64() % (high - low)
    }
}

/// 生成器配置。
struct Config {
    target_files: u64,
    out_dir: PathBuf,
    /// 一级目录数量
    top_dirs: u64,
    /// 是否创建权限拒绝目录（需手动清理，默认关闭）
    with_denied: bool,
}

impl Config {
    fn parse() -> Result<Self, String> {
        let mut target_files: Option<u64> = None;
        let mut out_dir: Option<PathBuf> = None;
        let mut top_dirs: u64 = 20;
        let mut with_denied = false;

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--files" => {
                    let v = args.next().ok_or("--files 缺少参数值")?;
                    target_files = Some(parse_count(&v)?);
                }
                "--out" => {
                    out_dir = Some(PathBuf::from(args.next().ok_or("--out 缺少参数值")?));
                }
                "--top-dirs" => {
                    let v = args.next().ok_or("--top-dirs 缺少参数值")?;
                    top_dirs = v.parse().map_err(|_| format!("无效的 --top-dirs: {v}"))?;
                }
                "--denied" => with_denied = true,
                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                other => return Err(format!("未知参数: {other}")),
            }
        }

        Ok(Self {
            target_files: target_files.ok_or("必须指定 --files")?,
            out_dir: out_dir.ok_or("必须指定 --out")?,
            top_dirs: top_dirs.max(1),
            with_denied,
        })
    }
}

fn print_help() {
    println!(
        r#"gen_tree —— 生成基准测试目录树

用法:
  gen_tree --files <数量> --out <目录> [选项]

参数:
  --files <N>       目标文件数，支持 100k / 1m / 2.5m 这类后缀
  --out <DIR>       输出目录，已存在且非空时会拒绝执行
  --top-dirs <N>    一级目录数量，默认 20
  --denied          额外创建权限拒绝目录（测试 F1 用；需手动恢复权限）
  -h, --help        显示本帮助

示例:
  gen_tree --files 100k --out D:\bench\100k
  gen_tree --files 1m   --out D:\bench\1m

说明:
  文件使用 set_len 设置逻辑大小而不写入内容，因此物理磁盘占用极小。
  这使得可以生成"大量大文件"的极端场景而不必准备 TB 级空间。"#
    );
}

/// 解析 `100000` / `100k` / `1m` / `1.5m` 这类数量表示。
fn parse_count(s: &str) -> Result<u64, String> {
    let t = s.trim().to_ascii_lowercase();
    let (num_part, mult) = if let Some(v) = t.strip_suffix('k') {
        (v, 1_000u64)
    } else if let Some(v) = t.strip_suffix('m') {
        (v, 1_000_000u64)
    } else if let Some(v) = t.strip_suffix('b') {
        (v, 1_000_000_000u64)
    } else {
        (t.as_str(), 1u64)
    };

    let n: f64 = num_part
        .parse()
        .map_err(|_| format!("无效的数量: {s}"))?;

    if n <= 0.0 {
        return Err(format!("数量必须为正数: {s}"));
    }

    Ok((n * mult as f64) as u64)
}

fn main() {
    let cfg = match Config::parse() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("参数错误: {e}");
            eprintln!("运行 gen_tree --help 查看用法");
            std::process::exit(2);
        }
    };

    if let Err(e) = run(&cfg) {
        eprintln!("\n生成失败: {e}");
        std::process::exit(1);
    }
}

fn run(cfg: &Config) -> Result<(), String> {
    // 输出目录必须为空，避免与已有数据混在一起影响基准
    if cfg.out_dir.exists() {
        let empty = fs::read_dir(&cfg.out_dir)
            .map_err(|e| format!("无法读取 {}: {e}", cfg.out_dir.display()))?
            .next()
            .is_none();
        if !empty {
            return Err(format!(
                "输出目录已存在且非空: {}\n请换一个目录，或先手动清空",
                cfg.out_dir.display()
            ));
        }
    }

    // 先做空间预检，避免生成到一半磁盘写满（第一版就踩过这个坑）
    ensure_free_space(&cfg.out_dir, cfg.target_files)?;

    let started = Instant::now();
    fs::create_dir_all(&cfg.out_dir).map_err(|e| format!("创建输出目录失败: {e}"))?;

    let mut stats = Stats::default();
    let mut rng = Rng::new(0xDEAD_BEEF);

    // 大文件数量上限：即使逻辑大小不占空间，过多的超大文件也会让
    // 读取内容的场景（如去重哈希）变得不切实际，故设上限。
    let large_count = (cfg.target_files / 100).clamp(0, 500);

    println!("生成目标: {} 个文件", cfg.target_files);
    println!("输出目录: {}", cfg.out_dir.display());
    println!("其中大文件（>1MB，逻辑大小）: {large_count} 个\n");

    // 计算普通文件需要分摊到多少个目录
    let regular = cfg.target_files.saturating_sub(large_count);
    let dirs_per_top = 12u64;
    let sub_dirs_total = cfg.top_dirs * dirs_per_top;
    let files_per_dir = (regular / sub_dirs_total.max(1)).max(1);

    let mut written: u64 = 0;
    let mut last_report = Instant::now();

    'outer: for t in 0..cfg.top_dirs {
        let top = cfg.out_dir.join(format!("dataset{:02}", t));
        fs::create_dir_all(&top).map_err(|e| format!("创建 {} 失败: {e}", top.display()))?;

        for s in 0..dirs_per_top {
            let dir = top.join(format!("group{:02}", s));
            fs::create_dir_all(&dir).map_err(|e| format!("创建 {} 失败: {e}", dir.display()))?;

            for f in 0..files_per_dir {
                if written >= regular {
                    break 'outer;
                }

                // 体积分布：88% 小文件、10% 中等、2% 较大。
                // 这比"全部同尺寸"更接近真实磁盘，也才能测出 Top N 堆的效果。
                let size = match rng.range(0, 100) {
                    0..=87 => rng.range(1_024, 64 * 1_024),
                    88..=97 => rng.range(64 * 1_024, 1_024 * 1_024),
                    _ => rng.range(1_024 * 1_024, 8 * 1_024 * 1_024),
                };

                let path = dir.join(format!("file{:03}_{:05}.dat", s, f));
                create_sparse(&path, size)?;

                written += 1;
                stats.files += 1;
                stats.bytes += size;
                record_ext(&mut stats, &path);

                if last_report.elapsed().as_secs() >= 2 {
                    let pct = written as f64 / regular.max(1) as f64 * 100.0;
                    print!("\r  已生成 {:>9} 个文件  ({:.1}%)", written, pct);
                    let _ = std::io::stdout().flush();
                    last_report = Instant::now();
                }
            }
        }
    }
    println!("\r  已生成 {:>9} 个普通文件            ", written);

    // ---------------------------------------------------------- 大文件
    if large_count > 0 {
        let big = cfg.out_dir.join("large_files");
        fs::create_dir_all(&big).map_err(|e| format!("创建 {} 失败: {e}", big.display()))?;

        for i in 0..large_count {
            // 1MB ~ 2GB，按幂律分布：越大的文件越少
            let size = match i % 10 {
                0 => rng.range(1_024 * 1_024 * 1_024, 2 * 1_024 * 1_024 * 1_024),
                1..=3 => rng.range(256 * 1_024 * 1_024, 1_024 * 1_024 * 1_024),
                _ => rng.range(1_024 * 1_024, 256 * 1_024 * 1_024),
            };
            let path = big.join(format!("big{:04}.bin", i));
            create_sparse(&path, size)?;
            stats.files += 1;
            stats.bytes += size;
            *stats.ext_iso.entry("bin".to_string()).or_insert(0) += 1;
        }
        println!("  已生成 {:>9} 个大文件", large_count);
    }

    // ------------------------------------------------------ 特殊场景目录
    let special = cfg.out_dir.join("_special");
    fs::create_dir_all(&special).map_err(|e| format!("创建 {} 失败: {e}", special.display()))?;

    // 空目录与零字节文件：验证 B6 的查找能力
    let empties = special.join("empty_dirs");
    for i in 0..20 {
        fs::create_dir_all(empties.join(format!("empty{:02}", i)))
            .map_err(|e| format!("创建空目录失败: {e}"))?;
        stats.dirs += 1;
    }
    let zero = special.join("zero_byte");
    fs::create_dir_all(&zero).map_err(|e| format!("创建零字节目录失败: {e}"))?;
    for i in 0..10 {
        File::create(zero.join(format!("zero{:02}.txt", i)))
            .map_err(|e| format!("创建零字节文件失败: {e}"))?;
        stats.files += 1;
    }
    println!("  已生成空目录 20 个、零字节文件 10 个");

    // 深层长路径：验证 \\?\ 前缀处理（F5）
    create_deep_path(&special, &mut stats)?;
    println!("  已生成深层长路径目录（>260 字符）");

    // 重复文件组：验证去重检测（B3/B4）
    create_duplicates(&special, &mut stats, &mut rng)?;
    println!("  已生成 200 组重复文件（每组 3 份）");

    // 权限拒绝目录：默认关闭，因为需要手动恢复 ACL
    if cfg.with_denied {
        create_denied(&special)?;
        println!("  已生成权限拒绝目录（见 CLEANUP.txt）");
    }

    // ---------------------------------------------------------- 清理说明
    write_cleanup_note(cfg, &special)?;
    // CLEANUP.txt 本身也会被遍历到，计入统计以免基准数字对不上
    stats.files += 1;

    let elapsed = started.elapsed();
    println!("\n完成，耗时 {:.1}s", elapsed.as_secs_f64());
    println!(
        "  文件 {} 个，目录 {} 个，逻辑总大小 {}",
        stats.files,
        stats.dirs,
        human(stats.bytes)
    );
    println!("  物理占用接近 0（set_len 只设长度，不分配簇）");
    println!("\n下一步:");
    println!(
        "  cargo run -p bench --bin scan_bench -- --path {}",
        cfg.out_dir.display()
    );

    Ok(())
}

/// 磁盘可用空间预检。
///
/// 防止再次写满磁盘：稀疏文件虽然不占空间，但目录项与元数据仍需几十 MB，
/// 且若稀疏标记失败（`set_len` 会真实分配），可能瞬间吃掉数十 GB。
/// 这里要求可用空间至少留出 `max(512MB, 预估元数据 * 3)`。
fn ensure_free_space(dir: &Path, expected_files: u64) -> Result<(), String> {
    let probe = nearest_existing(dir);
    let free = free_bytes(&probe).ok_or_else(|| {
        format!("无法读取 {} 的可用空间，拒绝在未知情况下继续", probe.display())
    })?;

    // 每个文件约 1KB 元数据（MFT 记录 + 目录项 + 对齐），留 3 倍余量
    let need: u64 = (expected_files * 1024 * 3).max(512 * 1024 * 1024);

    if free < need {
        return Err(format!(
            "可用空间不足：{} 仅剩 {}，本次需要约 {}。\n\
             稀疏文件本身不占空间，但元数据与安全余量仍需预留。\n\
             请清理磁盘或换一个输出位置。",
            probe.display(),
            human(free),
            human(need)
        ));
    }
    Ok(())
}

/// 向上找到第一个已存在的祖先目录，用于查询所在卷的可用空间。
fn nearest_existing(dir: &Path) -> PathBuf {
    let mut cur = dir.to_path_buf();
    loop {
        if cur.exists() {
            return cur;
        }
        if !cur.pop() {
            return PathBuf::from(".");
        }
    }
}

/// 查询指定路径所在卷的可用字节数。
#[cfg(windows)]
fn free_bytes(path: &Path) -> Option<u64> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut free_to_caller: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_to_caller,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free_to_caller)
}

#[cfg(not(windows))]
fn free_bytes(_path: &Path) -> Option<u64> {
    None
}

/// 统计信息。
#[derive(Default)]
struct Stats {
    files: u64,
    dirs: u64,
    bytes: u64,
    ext_iso: std::collections::HashMap<String, u64>,
}

fn record_ext(stats: &mut Stats, path: &Path) {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_else(|| "none".to_string());
    *stats.ext_iso.entry(ext).or_insert(0) += 1;
}

/// 创建指定逻辑大小的文件，**不实际占用磁盘空间**。
///
/// 关键点：`set_len` 本身在 NTFS 上会真正分配簇，等于把文件大小写满磁盘。
/// 必须先调用 `FSCTL_SET_SPARSE` 把文件标记为稀疏文件，
/// 之后再 `set_len` 才只更新文件长度、不分配物理空间。
///
/// 这是个实测踩过的坑 —— 第一版漏了稀疏标记，生成 10 万文件时直接写满了磁盘。
fn create_sparse(path: &Path, size: u64) -> Result<(), String> {
    let f = File::create(path).map_err(|e| format!("创建 {} 失败: {e}", path.display()))?;

    #[cfg(windows)]
    mark_sparse(&f).map_err(|e| format!("标记 {} 为稀疏文件失败: {e}", path.display()))?;

    f.set_len(size)
        .map_err(|e| format!("设置 {} 长度失败: {e}", path.display()))?;
    Ok(())
}

/// 通过 `FSCTL_SET_SPARSE` 把已打开的文件标记为稀疏文件。
#[cfg(windows)]
fn mark_sparse(file: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Ioctl::{FILE_SET_SPARSE_BUFFER, FSCTL_SET_SPARSE};
    use windows_sys::Win32::System::IO::DeviceIoControl;

    let handle = file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
    let input = FILE_SET_SPARSE_BUFFER { SetSparse: true };
    let mut returned: u32 = 0;

    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_SET_SPARSE,
            (&raw const input).cast(),
            std::mem::size_of::<FILE_SET_SPARSE_BUFFER>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };

    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// 创建总长超过 260 字符的嵌套目录，用于验证长路径处理。
fn create_deep_path(special: &Path, stats: &mut Stats) -> Result<(), String> {
    // 每级 48 字符，6 级约 300 字符，超过传统 MAX_PATH 限制
    let mut path = special.join("long_path");
    fs::create_dir_all(&path).map_err(|e| format!("创建长路径根失败: {e}"))?;

    for level in 0..6 {
        let name = format!("level{}_{}", level, "x".repeat(42));
        path = path.join(name);
        fs::create_dir_all(&path).map_err(|e| format!("创建深层目录失败: {e}"))?;
        stats.dirs += 1;
    }

    // 在最深一层放一个文件
    let file = path.join("deep_file.txt");
    create_sparse(&file, 4096)?;
    stats.files += 1;
    Ok(())
}

/// 创建内容完全相同的文件组，用于去重检测。
///
/// 每组 3 份，另加一个**大小相同但内容不同**的诱饵文件 ——
/// 这是检验三阶段哈希是否正确的关键：只看大小会误判。
fn create_duplicates(
    special: &Path,
    stats: &mut Stats,
    rng: &mut Rng,
) -> Result<(), String> {
    let dup_root = special.join("duplicates");
    fs::create_dir_all(&dup_root).map_err(|e| format!("创建重复文件目录失败: {e}"))?;

    for g in 0..200u64 {
        let dir = dup_root.join(format!("group{:03}", g));
        fs::create_dir_all(&dir).map_err(|e| format!("创建重复组失败: {e}"))?;
        stats.dirs += 1;

        // 每组内容随机但确定，大小 4KB~64KB
        let size = rng.range(4_096, 64 * 1_024) as usize;
        let mut content = vec![0u8; size];
        for b in content.iter_mut() {
            *b = rng.next_u64() as u8;
        }

        // 3 份完全相同
        for copy in 0..3 {
            let p = dir.join(format!("copy{}.dat", copy));
            fs::write(&p, &content).map_err(|e| format!("写重复文件失败: {e}"))?;
            stats.files += 1;
            stats.bytes += size as u64;
        }

        // 诱饵：同样大小，内容不同（改动最后一个字节）
        let mut decoy = content.clone();
        if let Some(last) = decoy.last_mut() {
            *last = last.wrapping_add(1);
        }
        let p = dir.join("decoy.dat");
        fs::write(&p, &decoy).map_err(|e| format!("写诱饵文件失败: {e}"))?;
        stats.files += 1;
        stats.bytes += size as u64;
    }
    Ok(())
}

/// 创建当前用户无读取权限的目录，用于验证 F1 的容错。
///
/// 生成后需要手动恢复权限才能删除，因此默认不启用。
#[cfg(windows)]
fn create_denied(special: &Path) -> Result<(), String> {
    let dir = special.join("denied");
    fs::create_dir_all(&dir).map_err(|e| format!("创建拒绝目录失败: {e}"))?;

    // 先放点内容，确保目录非空
    for i in 0..5 {
        create_sparse(&dir.join(format!("secret{}.dat", i)), 8192)?;
    }

    // 用 icacls 移除当前用户对该目录的继承读取权限。
    // 注意：这里刻意使用 exec 而非 winapi，保持依赖精简。
    let user = std::env::var("USERNAME").map_err(|_| "无法读取 USERNAME")?;
    let status = std::process::Command::new("icacls")
        .arg(&dir)
        .arg("/deny")
        .arg(format!("{user}:(OI)(CI)(RX)"))
        .status()
        .map_err(|e| format!("调用 icacls 失败: {e}"))?;

    if !status.success() {
        return Err("icacls 设置拒绝权限失败".to_string());
    }
    Ok(())
}

#[cfg(not(windows))]
fn create_denied(_special: &Path) -> Result<(), String> {
    Err("--denied 仅在 Windows 上受支持".to_string())
}

/// 写入清理说明，避免用户忘记特殊目录需要手工处理。
fn write_cleanup_note(cfg: &Config, special: &Path) -> Result<(), String> {
    let note = format!(
        r#"基准测试目录清理说明

本目录由 gen_tree 生成，可随时整体删除。

特殊目录说明：
  _special/long_path    深层长路径，删除时若报"路径过长"，
                        请用 \\?\ 前缀或 robocopy /MIR 空目录的方式清理
  _special/denied       权限拒绝目录（仅在 --denied 时生成）
                        需先恢复权限：
                          icacls "{}" /remove:d "%USERNAME%" /T
  _special/duplicates   重复文件测试数据
  _special/zero_byte    零字节文件

物理占用：
  文件使用 set_len 设置逻辑大小而不写入内容，NTFS 不分配簇，
  因此物理占用远小于逻辑大小（{}）。
"#,
        special.join("denied").display(),
        human(cfg.target_files * 32 * 1024)
    );

    fs::write(cfg.out_dir.join("CLEANUP.txt"), note)
        .map_err(|e| format!("写入 CLEANUP.txt 失败: {e}"))?;
    Ok(())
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
    fn parse_count_accepts_suffixes() {
        assert_eq!(parse_count("1000").unwrap(), 1000);
        assert_eq!(parse_count("100k").unwrap(), 100_000);
        assert_eq!(parse_count("1m").unwrap(), 1_000_000);
        assert_eq!(parse_count("1.5m").unwrap(), 1_500_000);
        assert_eq!(parse_count("100K").unwrap(), 100_000);
    }

    #[test]
    fn parse_count_rejects_invalid() {
        assert!(parse_count("abc").is_err());
        assert!(parse_count("0").is_err());
        assert!(parse_count("-5").is_err());
    }

    #[test]
    fn rng_is_deterministic_for_same_seed() {
        let mut a = Rng::new(42);
        let mut b = Rng::new(42);
        for _ in 0..100 {
            assert_eq!(a.next_u64(), b.next_u64(), "同种子应产生相同序列");
        }
    }

    #[test]
    fn rng_differs_for_different_seeds() {
        let mut a = Rng::new(1);
        let mut b = Rng::new(2);
        // 极小概率误判，但 64 位下可忽略
        assert_ne!(a.next_u64(), b.next_u64());
    }

    #[test]
    fn rng_range_stays_in_bounds() {
        let mut r = Rng::new(7);
        for _ in 0..1000 {
            let v = r.range(10, 20);
            assert!((10..20).contains(&v), "值 {v} 越界");
        }
    }

    #[test]
    fn rng_range_handles_degenerate_bounds() {
        let mut r = Rng::new(7);
        assert_eq!(r.range(5, 5), 5);
        assert_eq!(r.range(5, 3), 5);
    }

    #[test]
    fn rng_zero_seed_is_replaced() {
        // 种子为 0 时若不做处理，xorshift 会永远输出 0
        let mut r = Rng::new(0);
        assert_ne!(r.next_u64(), 0);
    }
}

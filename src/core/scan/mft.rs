//! MFT 直读后端（Phase 2 / 3）。
//!
//! 管理员 + NTFS + 卷根场景下，直接读取 `$MFT` 而不是逐个打开目录。
//! Walk 后端的实测瓶颈是「每目录 ~192µs 的打开成本」，目录密集场景下无解；
//! MFT 把整个卷的元数据一次性顺序读出再并行解析，绕开了这个成本。
//! 实测 `C:/` 全盘：Walk 9.34s，MFT 2.5s（见 docs/dev/BENCHMARK.md）。
//!
//! # 两条子路径
//!
//! - **全量**（`start` → `run_mft`）：扫一遍 `$MFT`，建紧凑索引并落盘（带 USN 游标）。
//! - **增量**（`start_usn` → `run_usn`）：加载上次索引，读 USN 变更，只重读变更过的
//!   单条 MFT 记录替换条目，再重建结果。任何异常都回退全量，保证正确性。
//!
//! # 设计约束
//!
//! 1. **路径延迟解析**：索引只存 32 字节条目 + 名字 arena，路径在重建结果时才拼。
//! 2. **体积守恒**：目录体积自底向上汇总，树根体积恒等于统计总字节。
//! 3. **口径差异（有意为之）**：MFT 读的是元数据，无「权限拒绝目录」概念；
//!    一个文件的多个硬链接名会被分别计入（与 Walk 遍历到多个路径一致）。
//! 4. **回退**：非卷根、非 NTFS、无权限打开设备、解析失败 → 回退 Walk。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use ntfs_ng::index::PathPolicy;
use ntfs_ng::scan::Scan;
use ntfs_ng::source::{Device, DeviceOptions};
use ntfs_ng::types;
use ntfs_ng::usage::Usage;
use ntfs_ng::value::{AttributeList, FileName};
use ntfs_ng::volume::Volume;

use super::index::{CompactIndex, IndexMeta, NewEntry};
use super::types::{ScanIssue, ScanOutcome, ScanProgress};
use super::{ScanBackend, ScanConfig, ScanHandle, spawn_handle};

/// 读取整型环境变量（参数调优用）。
fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name).ok()?.trim().parse::<usize>().ok()
}

/// 读取布尔环境变量（1/true/yes/on 为真）。
fn env_bool(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// 增量重放允许的最大 USN 记录数；超过则直接回退全量（更快也更稳）。
const MAX_USN_RECORDS: usize = 100_000;
/// 增量重放允许的最大去重变更 record 数。
const MAX_CHANGED_RECORDS: usize = 20_000;
/// 增量重放后，去重变更 record 数达到此值才重写索引文件。
/// 小增量跳过写盘可省掉每次 ~77MB 重写；索引停在旧游标，下次重放幂等。
const SAVE_ON_REPLAY_MIN_RECORDS: usize = 2_000;

/// 启动 MFT 后端（全量扫描）。配置校验与后端选择由门面 `scan::start` 完成。
pub(super) fn start(
    config: ScanConfig,
    cache_ctx: Option<super::CacheContext>,
) -> Result<ScanHandle, String> {
    spawn_handle(
        "fxxk-scan-mft",
        ScanBackend::Mft,
        move |cancel, pause, tx| run_mft(config, cache_ctx, cancel, pause, tx),
    )
}

/// 启动 USN 增量后端：加载索引 + 重放变更；失败在内部回退全量。
pub(super) fn start_usn(
    config: ScanConfig,
    cache_ctx: super::CacheContext,
) -> Result<ScanHandle, String> {
    spawn_handle(
        "fxxk-scan-usn",
        ScanBackend::Usn,
        move |cancel, pause, tx| run_usn(config, cache_ctx, cancel, pause, tx),
    )
}

/// 判断扫描根是否是 NTFS 卷根（`C:\` / `C:/` / `C:`）。
///
/// MFT 只能扫整个卷，无法只扫子树。非卷根必须回退 Walk，
/// 否则会把整个卷的结果错误地挂到用户请求的目录上。
pub(crate) fn is_volume_root(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let b = s.as_bytes();
    if b.len() < 2 || !b[0].is_ascii_alphabetic() || b[1] != b':' {
        return false;
    }
    // 只接受三种卷根写法：C: / C:\ / C:/。
    // 注意必须限制总长度 —— 仅看 b[2] 会让 `C:\Windows` 也返回 true，
    // 导致把整卷 MFT 结果错误挂到子目录下。
    match b.len() {
        2 => true,                          // C:
        3 => b[2] == b'\\' || b[2] == b'/', // C:\ / C:/
        _ => false,                         // C:\Windows 等子目录
    }
}

/// 由卷根取设备路径：`C:\` → `\\.\C:`。
fn device_path(root: &Path) -> String {
    let s = root.to_string_lossy();
    let letter = s.as_bytes()[0] as char;
    format!(r"\\.\{letter}:")
}

fn drive_char(root: &Path) -> Option<char> {
    let s = root.to_string_lossy();
    let b = s.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':').then(|| b[0] as char)
}

/// 全量扫描主流程，运行在协调线程中。
fn run_mft(
    cfg: ScanConfig,
    cache_ctx: Option<super::CacheContext>,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    tx: mpsc::Sender<ScanProgress>,
) -> ScanOutcome {
    let started = Instant::now();
    let root = cfg.roots[0].clone();
    let dev_path = device_path(&root);

    let trace = env_bool("FXXKDISK_CACHE_TRACE");
    let t_start = Instant::now();
    // Phase 4：介质感知默认参数（NVMe/SSD 大块高并发；HDD 降并发小块防寻道风暴）
    let media = drive_char(&root)
        .map(crate::platform::windows::media::detect_media)
        .unwrap_or(crate::platform::windows::media::MediaKind::Unknown);
    let chunk_bytes = env_usize("FXXKDISK_MFT_CHUNK_KB")
        .map(|kb| kb.saturating_mul(1024))
        .unwrap_or_else(|| media.mft_chunk_bytes())
        .max(4096);
    let mft_threads = env_usize("FXXKDISK_MFT_THREADS")
        .unwrap_or_else(|| media.mft_threads(cfg.threads))
        .max(1);
    let unbuffered = env_bool("FXXKDISK_MFT_UNBUFFERED");

    // 打开设备失败不是 panic 理由：返回 degraded 哨兵，由门面回退 Walk。
    let options = DeviceOptions {
        unbuffered,
        ..DeviceOptions::default()
    };
    let device = match Device::open(&dev_path, options) {
        Ok(d) => d,
        Err(e) => return backend_failed(&format!("打开 {dev_path} 失败: {e}")),
    };
    let volume = match Volume::open(device) {
        Ok(v) => v,
        Err(e) => return backend_failed(&format!("映射 $MFT 失败: {e}")),
    };
    let boot = volume.boot();
    if !boot.is_ntfs() {
        return backend_failed("卷不是 NTFS");
    }
    let mft = volume.mft();
    let total_records = mft.records();
    let t_open = t_start.elapsed();

    // 进度：chunk 回调只更新已处理记录数；独立线程按周期采样推给 UI。
    let processed = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let progress_handle = {
        let tx = tx.clone();
        let processed = Arc::clone(&processed);
        let done = Arc::clone(&done);
        let interval = cfg.progress_interval;
        thread::Builder::new()
            .name("fxxk-mft-progress".into())
            .spawn(move || {
                while !done.load(Ordering::Acquire) {
                    thread::sleep(interval);
                    let done_records = processed.load(Ordering::Relaxed);
                    let _ = tx.send(ScanProgress {
                        files: done_records,
                        elapsed: started.elapsed(),
                        ..Default::default()
                    });
                }
            })
            .ok()
    };

    // 扫描：observe 在每个 chunk 完成时于调用线程触发。
    let scan = Scan::new(mft).threads(mft_threads).chunk_bytes(chunk_bytes);
    let cancel_w = Arc::clone(&cancel);
    let pause_w = Arc::clone(&pause);
    let processed_w = Arc::clone(&processed);
    let usage = Usage::scan_observed(&scan, total_records, PathPolicy::LIVE, &mut |chunk| {
        if cancel_w.load(Ordering::Acquire) {
            return;
        }
        while pause_w.load(Ordering::Acquire) && !cancel_w.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(30));
        }
        processed_w.store(chunk.first + chunk.records as u64, Ordering::Relaxed);
    });

    done.store(true, Ordering::Release);
    if let Some(h) = progress_handle {
        let _ = h.join();
    }
    drop(tx);

    let usage = match usage {
        Ok(u) => u,
        Err(e) => return backend_failed(&format!("MFT 扫描失败: {e}")),
    };
    let t_scan = t_start.elapsed();

    // 由 Usage 生成紧凑索引（与后续增量共用同一份结构）。
    let meta = match cache_ctx {
        Some(ctx) => IndexMeta {
            volume_serial: ctx.serial,
            journal_id: ctx.journal.journal_id,
            next_usn: ctx.journal.next_usn,
            entry_count: 0,
            arena_len: 0,
        },
        None => IndexMeta::default(),
    };
    // 预统计条目数与名字字节数，精确预分配（避免 arena 倍增造成内存峰值）。
    let mut count = 0usize;
    let mut name_bytes = 0usize;
    for (_id, entry, name) in usage.entries() {
        if !entry.is_alias() {
            count += 1;
            name_bytes += name.len();
        }
    }
    let mut idx = CompactIndex::with_capacity(meta, count, name_bytes);
    for (_id, entry, name) in usage.entries() {
        if entry.is_alias() {
            continue;
        }
        idx.push(
            entry.record,
            entry.parent().record,
            entry.size,
            name,
            entry.is_directory(),
        );
    }
    // Usage（含条目与名字 arena）在索引里已完整复制一份；先释放再建结果，
    // 否则全量扫描峰值内存 = Usage + 索引 + 建树临时结构。
    drop(usage);

    let t_index = t_start.elapsed();
    let mut outcome = super::index::build_outcome(&idx, &cfg, mft.problems());
    outcome.progress.elapsed = started.elapsed();
    outcome.cancelled = cancel.load(Ordering::Acquire);
    let t_outcome = t_start.elapsed();

    // 落盘索引供下次增量。
    // 游标用「扫描开始前」的 next_usn：扫描期间的变更不在本次结果里，
    // 下次增量会重放它们（重放是「重读整条 record」，幂等，不会重复计数）。
    if let Some(ctx) = cache_ctx.filter(|_| !outcome.cancelled && !outcome.degraded)
        && ctx.journal.journal_id != 0
        && ctx.serial != 0
    {
        let path = super::index::index_path(ctx.serial);
        if let Err(e) = super::index::save(&path, &idx) {
            eprintln!("[mft] 索引落盘失败（不影响本次结果）: {e}");
        }
    }
    let t_save = t_start.elapsed();
    if trace {
        eprintln!(
            "[mft] 全量阶段: media={} chunk={}KB threads={} unbuffered={} | open={:?} scan={:?} index={:?} outcome={:?} save={:?}",
            media.label(),
            chunk_bytes / 1024,
            mft_threads,
            unbuffered,
            t_open,
            t_scan.saturating_sub(t_open),
            t_index.saturating_sub(t_scan),
            t_outcome.saturating_sub(t_index),
            t_save.saturating_sub(t_outcome)
        );
    }
    outcome
}

/// USN 增量主流程；任何异常回退全量 MFT。
fn run_usn(
    cfg: ScanConfig,
    ctx: super::CacheContext,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    tx: mpsc::Sender<ScanProgress>,
) -> ScanOutcome {
    match try_replay(&cfg, &ctx, &cancel) {
        Ok(outcome) => outcome,
        Err(e) => {
            eprintln!("[usn] 增量重放不可用，回退全量 MFT: {e}");
            run_mft(cfg, Some(ctx), cancel, pause, tx)
        }
    }
}

/// 加载索引 → 读 USN → 重读变更 record 替换条目 → 重建结果。
fn try_replay(
    cfg: &ScanConfig,
    ctx: &super::CacheContext,
    cancel: &Arc<AtomicBool>,
) -> Result<ScanOutcome, String> {
    let started = Instant::now();
    let trace = std::env::var_os("FXXKDISK_CACHE_TRACE").is_some();
    let t0 = Instant::now();
    let path = super::index::index_path(ctx.serial);
    let mut idx = super::index::load(&path)?;
    let t_load = t0.elapsed();
    if idx.meta.volume_serial != ctx.serial || idx.meta.journal_id != ctx.journal.journal_id {
        return Err("索引与当前卷/日志不匹配".into());
    }
    if idx.meta.next_usn < ctx.journal.first_usn {
        return Err("USN 日志已回绕，索引游标失效".into());
    }
    let drive = drive_char(&cfg.roots[0]).ok_or("无法解析卷盘符")?;
    let start_usn = idx.meta.next_usn;

    let (changes, last_usn) = if ctx.journal.next_usn > start_usn {
        crate::platform::windows::usn::read_changes(
            drive,
            idx.meta.journal_id,
            start_usn,
            MAX_USN_RECORDS,
        )?
    } else {
        (Vec::new(), start_usn)
    };

    if !changes.is_empty() {
        let dev_path = device_path(&cfg.roots[0]);
        let options = DeviceOptions {
            unbuffered: false,
            ..DeviceOptions::default()
        };
        let device =
            Device::open(&dev_path, options).map_err(|e| format!("打开 {dev_path} 失败: {e}"))?;
        let volume = Volume::open(device).map_err(|e| format!("映射 $MFT 失败: {e}"))?;
        if !volume.boot().is_ntfs() {
            return Err("卷不是 NTFS".into());
        }
        let mft = volume.mft();

        let mut changed: HashSet<u64> = HashSet::new();
        for c in &changes {
            // 16 以下是 NTFS 元文件，索引里本就不收
            if c.record >= 16 {
                changed.insert(c.record);
            }
        }
        if changed.len() > MAX_CHANGED_RECORDS {
            return Err(format!("变更 record 过多: {}", changed.len()));
        }

        let mut additions: Vec<NewEntry> = Vec::new();
        let mut buf: Vec<u8> = Vec::new();
        for &recno in &changed {
            if let Some(entries) = parse_record_entries(mft, recno, &mut buf)? {
                additions.extend(entries);
            }
        }
        idx.apply_replay(&changed, additions, last_usn);
        // 小增量不立即重写 77MB 索引：文件仍停在旧游标，下次从旧游标
        // 重放是幂等的（按 record 整体替换）；累积到阈值再落盘推进游标。
        if changed.len() >= SAVE_ON_REPLAY_MIN_RECORDS
            && let Err(e) = super::index::save(&path, &idx)
        {
            eprintln!("[usn] 新索引落盘失败（不影响本次结果）: {e}");
        }
    } else if last_usn != start_usn {
        idx.meta.next_usn = last_usn;
        let _ = super::index::save(&path, &idx);
    }

    let t_replay = started.elapsed() - t_load;
    let t1 = Instant::now();
    let mut outcome = super::index::build_outcome(&idx, cfg, &[]);
    if trace {
        eprintln!(
            "[usn] 阶段耗时: load={:?} replay={:?} build={:?}",
            t_load,
            t_replay,
            t1.elapsed()
        );
    }
    outcome.progress.elapsed = started.elapsed();
    outcome.cancelled = cancel.load(Ordering::Acquire);
    Ok(outcome)
}

/// 从单条 MFT 记录解析出它与 `Usage` 口径一致的条目（每个名字一条）。
///
/// - record 不在用 → `Ok(None)`（已删除，旧条目应移除）
/// - 带 `$ATTRIBUTE_LIST` 的：按列表读扩展记录，扩展里的未命名 `$DATA` 覆盖大小、
///   `$FILE_NAME` 补充名字（与 `Usage::fold/complete` 口径一致）
fn parse_record_entries<S: ntfs_ng::source::ReadAt>(
    mft: &ntfs_ng::mft::Mft<S>,
    record_number: u64,
    scratch: &mut Vec<u8>,
) -> Result<Option<Vec<NewEntry>>, String> {
    // ---- 基记录 ----
    let (is_dir, mut names, mut size, name_size, data_found, ext_records) = {
        let rec = mft
            .record(record_number, scratch)
            .map_err(|e| format!("读记录 {record_number} 失败: {e}"))?;
        if !rec.in_use() {
            return Ok(None);
        }
        if !rec.is_base() {
            return Err("遇到扩展记录".into());
        }
        let is_dir = rec.is_directory();
        let mut names: Vec<(u64, bool, String)> = Vec::new();
        let mut name_size = 0u64;
        let mut size = 0u64;
        let mut data_found = false;
        let mut ext_records: Vec<u64> = Vec::new();
        for attr in rec.attributes() {
            let Ok(attr) = attr else {
                break;
            };
            match attr.type_code() {
                types::FILE_NAME => {
                    if let Ok(value) = attr.value()
                        && let Ok(fname) = FileName::parse(value)
                    {
                        if name_size == 0 {
                            name_size = fname.data_size;
                        }
                        names.push((
                            fname.parent.record,
                            fname.namespace.is_dos_only(),
                            fname.name.to_string_lossy(),
                        ));
                    }
                }
                types::DATA if attr.is_unnamed() => {
                    if let Some(s) = unnamed_data_size(&attr) {
                        size = s;
                        data_found = true;
                    }
                }
                types::ATTRIBUTE_LIST => {
                    if let Ok(value) = attr.value() {
                        for entry in AttributeList::new(value) {
                            let Ok(en) = entry else {
                                break;
                            };
                            if en.segment.record != record_number {
                                ext_records.push(en.segment.record);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        (is_dir, names, size, name_size, data_found, ext_records)
    };
    // 与 Usage 一致：无未命名 $DATA 时退回 $FILE_NAME 记录的大小（目录为 0）
    if !data_found && !is_dir {
        size = name_size;
    }

    // ---- 扩展记录：读属性列表指向的记录 ----
    if !ext_records.is_empty() {
        let mut seen: HashSet<u64> = HashSet::new();
        let mut ext_data: Option<u64> = None;
        for ext_no in ext_records {
            if !seen.insert(ext_no) {
                continue;
            }
            let ext = mft
                .record(ext_no, scratch)
                .map_err(|e| format!("读扩展记录 {ext_no} 失败: {e}"))?;
            if !ext.in_use() {
                continue;
            }
            for attr in ext.attributes() {
                let Ok(attr) = attr else {
                    break;
                };
                match attr.type_code() {
                    types::FILE_NAME => {
                        if let Ok(value) = attr.value()
                            && let Ok(fname) = FileName::parse(value)
                        {
                            names.push((
                                fname.parent.record,
                                fname.namespace.is_dos_only(),
                                fname.name.to_string_lossy(),
                            ));
                        }
                    }
                    types::DATA if attr.is_unnamed() => {
                        if let Some(s) = unnamed_data_size(&attr) {
                            ext_data = Some(s);
                        }
                    }
                    _ => {}
                }
            }
        }
        // 扩展记录里的未命名 $DATA 覆盖基记录的大小
        if let Some(s) = ext_data {
            size = s;
        }
    }

    // DOS 短名若同父目录已有长名，则是别名不计数（与 Usage 的 ALIAS 口径一致）
    let mut out = Vec::with_capacity(names.len());
    for (parent, dos, name) in &names {
        if *dos && names.iter().any(|(p, d, _)| p == parent && !*d) {
            continue;
        }
        out.push(NewEntry {
            record: record_number,
            parent: *parent,
            size,
            name: name.clone(),
            is_dir,
        });
    }
    Ok(Some(out))
}

/// 未命名 `$DATA` 的数据大小：常驻值长度，或非常驻首个 extent 的 data_size。
fn unnamed_data_size(attr: &ntfs_ng::Attribute<'_>) -> Option<u64> {
    if attr.is_resident() {
        attr.data_size().ok()
    } else if let Ok(ext) = attr.non_resident()
        && ext.is_first()
    {
        Some(ext.data_size)
    } else {
        None
    }
}

/// 后端不可用时的哨兵结果。`degraded` 置位，由门面识别并回退 Walk。
fn backend_failed(reason: &str) -> ScanOutcome {
    ScanOutcome {
        degraded: true,
        issues: vec![ScanIssue {
            path: PathBuf::new(),
            kind: super::ScanErrorKind::Other,
            message: format!("MFT 后端不可用: {reason}"),
        }],
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：TreeBuilder 用 `cfg.roots[0]` 匹配根路径；trim 后的 `C:` 会失配。
    #[test]
    #[cfg(windows)]
    fn volume_root_insert_path_must_keep_root_dir_component() {
        let raw = Path::new("C:/");
        let trimmed = Path::new("C:");
        let child = Path::new("C:/Windows");

        assert!(
            !trimmed.starts_with(raw),
            "`C:` 不匹配 `C:/`（这正是 bug 根因，若此断言失败说明语义变了）"
        );
        assert!(raw.starts_with(raw), "原始卷根能匹配自身");
        assert!(child.starts_with(raw), "子目录能匹配卷根");
    }

    #[test]
    fn is_volume_root_recognizes_drive_roots_only() {
        assert!(is_volume_root(Path::new("C:")));
        assert!(is_volume_root(Path::new("C:\\")));
        assert!(is_volume_root(Path::new("C:/")));
        assert!(!is_volume_root(Path::new("C:\\Windows")));
        assert!(!is_volume_root(Path::new("D:\\data\\sub")));
        assert!(!is_volume_root(Path::new("relative\\path")));
    }

    #[test]
    fn drive_char_accepts_only_drive_roots() {
        assert_eq!(drive_char(Path::new("C:/")), Some('C'));
        assert_eq!(drive_char(Path::new("d:\\")), Some('d'));
        assert_eq!(drive_char(Path::new("/tmp")), None);
        assert_eq!(drive_char(Path::new("")), None);
    }
}

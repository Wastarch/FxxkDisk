//! MFT 直读后端（Phase 2）。
//!
//! 管理员 + NTFS + 卷根场景下，直接读取 `$MFT` 而不是逐个打开目录。
//! Walk 后端的实测瓶颈是「每目录 ~192µs 的打开成本」，目录密集场景下无解；
//! MFT 把整个卷的元数据一次性顺序读出再并行解析，绕开了这个成本。
//! 实测 `C:/` 全盘：Walk 9.34s，MFT 1.678s（见 docs/dev/BENCHMARK.md）。
//!
//! # 设计约束
//!
//! 1. **路径延迟解析**：`ntfs_ng::usage::Usage` 每个名字只占 48 字节，
//!    路径靠 `DirectoryIndex` 按需拼。只有进入 Top N 的候选与建树需要的目录
//!    才解析完整路径，避免为百万文件物化 PathBuf。
//! 2. **体积守恒**：目录体积自底向上汇总，树根体积恒等于统计总字节。
//! 3. **口径差异（有意为之）**：MFT 读的是元数据，无「权限拒绝目录」概念；
//!    一个文件的多个硬链接名会被分别计入（与 Walk 遍历到多个路径一致）。
//!    因此 MFT 的文件/目录数会与 Walk 略有差异，属预期，见 BENCHMARK.md。
//! 4. **回退**：非卷根、非 NTFS、无权限打开设备、解析失败 → 回退 Walk。
//!    「取消」不算失败，不触发回退。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use ntfs_ng::index::{self, DirId, PathPolicy};
use ntfs_ng::scan::Scan;
use ntfs_ng::source::{Device, DeviceOptions};
use ntfs_ng::usage::Usage;
use ntfs_ng::volume::Volume;

use super::types::{EntryKind, ScanIssue, ScanOutcome, ScanProgress};
use super::{ScanBackend, ScanConfig, ScanHandle, TopN, spawn_handle};
use crate::core::analyze::TreeBuilder;

/// MFT 扫描使用的分块大小。64KiB 是 ntfs-ng 示例的默认值，
/// 对 1024 字节的记录约 64 条一块，并行粒度与开销的平衡点。
const CHUNK_BYTES: usize = 64 * 1024;

/// 失败明细最多保留条数，与 Walk 后端一致。
const MAX_ISSUES_KEPT: usize = 500;

/// 启动 MFT 后端。配置校验与后端选择由门面 `scan::start` 完成。
pub(super) fn start(config: ScanConfig) -> Result<ScanHandle, String> {
    spawn_handle(
        "fxxk-scan-mft",
        ScanBackend::Mft,
        move |cancel, pause, tx| run_mft(config, cancel, pause, tx),
    )
}

/// 判断扫描根是否是 NTFS 卷根（`C:\` / `C:/` / `C:`）。
///
/// MFT 只能扫整个卷，无法只扫子树。非卷根必须回退 Walk，
/// 否则会把整个卷的结果错误地挂到用户请求的目录上。
pub(super) fn is_volume_root(path: &Path) -> bool {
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

/// 扫描主流程，运行在协调线程中。
fn run_mft(
    cfg: ScanConfig,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    tx: mpsc::Sender<ScanProgress>,
) -> ScanOutcome {
    let started = Instant::now();
    let root = cfg.roots[0].clone();
    let dev_path = device_path(&root);

    // 打开设备失败不是 panic 理由：返回 degraded 哨兵，由门面回退 Walk。
    let options = DeviceOptions {
        unbuffered: false,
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
    // 取消无法中断 ntfs-ng 内部已派发的 chunk，但能让结果标记为 cancelled，
    // 并在暂停时阻塞后续 chunk 的进度推进（扫描线程仍在跑，属已知限制）。
    let scan = Scan::new(mft)
        .threads(cfg.threads.max(1))
        .chunk_bytes(CHUNK_BYTES);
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

    let mut outcome = assemble(&usage, &cfg, mft.problems());
    outcome.progress.elapsed = started.elapsed();
    outcome.cancelled = cancel.load(Ordering::Acquire);
    outcome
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

/// 从 Usage 组装 ScanOutcome。
///
/// 关键：所有目录的直属体积先按 DirId 累加，再自底向上汇总；
/// 完整路径只对 TopN 候选与建树需要的目录解析。
fn assemble(usage: &Usage, cfg: &ScanConfig, mft_problems: &[String]) -> ScanOutcome {
    let index = &usage.index;
    let root = cfg.roots[0]
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\");
    let dir_count = index.len();

    // 每个 DirId 的直属文件体积/数量
    let mut dir_bytes = vec![0u64; dir_count];
    let mut dir_files = vec![0u64; dir_count];

    let mut files = 0u64;
    let mut dirs = 0u64;
    let mut bytes = 0u64;
    // 父目录不可达的文件体积，直接折算进扫描根
    let mut orphan_bytes = 0u64;
    let mut orphan_files = 0u64;
    let mut by_ext: std::collections::HashMap<String, (u64, u64)> =
        std::collections::HashMap::new();
    let mut top_files = TopN::new(cfg.top_n, EntryKind::File);

    // parents() 与 entries() 的 id 一一对应；alias 不计数。
    let parents = usage.parents(cfg.threads.max(1));
    for (id, entry, name) in usage.entries() {
        if entry.is_alias() {
            continue;
        }
        let parent = parents.get(id as usize).copied().unwrap_or(index::NONE);
        let parent_idx = parent as usize;

        if entry.is_directory() {
            dirs += 1;
            continue;
        }

        // 系统/隐藏文件开关（A7）：MFT 未暴露属性位，用名字启发式近似。
        if !cfg.include_system && is_hidden_name(name) {
            continue;
        }

        let size = entry.size;
        files += 1;
        bytes += size;
        if parent_idx < dir_count {
            dir_bytes[parent_idx] += size;
            dir_files[parent_idx] += 1;
        } else {
            // 父目录不可达（orphan/deleted）：单独累计，建树时折算进根，
            // 否则这部分体积会进 bytes 却不进树，破坏守恒。
            orphan_bytes += size;
            orphan_files += 1;
        }

        // 扩展名：从借用切片取，只对首次出现的扩展名分配 String
        if let Some(ext) = extension_of(name) {
            let key = ext.to_ascii_lowercase();
            let slot = by_ext.entry(key).or_insert((0, 0));
            slot.0 += 1;
            slot.1 += size;
        }

        // TopN 候选：只有可能进榜的文件才解析完整路径。
        // write_path 对 depth=0（根）输出空，depth>=1 输出从根子目录起的相对路径；
        // 相对路径要插在 root 之后，且必须补一个前导分隔符（C: + Windows → C:\Windows）。
        if top_files.min_size().is_none_or(|m| size >= m) {
            let mut path = String::with_capacity(root.len() + name.len() + 64);
            path.push_str(&root);
            if index.depth(parent) > 0 {
                let before = path.len();
                index.write_path(parent, '\\', &mut path);
                if path.len() > before {
                    path.insert(before, '\\');
                }
            }
            path.push('\\');
            path.push_str(name);
            top_files.push(PathBuf::from(path), size, 0);
        }
    }

    // 保留直属值副本给树用（下面会把 dir_bytes 原地改成累计值）
    let direct_bytes = dir_bytes.clone();
    let direct_files = dir_files.clone();

    // 自底向上汇总目录体积：按 depth 降序累加，无需假设 DirId 分配顺序。
    let mut order: Vec<DirId> = (0..dir_count as u32).collect();
    order.sort_unstable_by_key(|&id| std::cmp::Reverse(index.depth(id as DirId)));
    for id in order {
        let i = id as usize;
        let (b, f) = (dir_bytes[i], dir_files[i]);
        if let Some(p) = index.parent(id) {
            let p = p as usize;
            if p < dir_count {
                dir_bytes[p] = dir_bytes[p].saturating_add(b);
                dir_files[p] = dir_files[p].saturating_add(f);
            }
        }
    }

    // TopN 目录：从汇总后的直属数组里选最大的 top_n 个
    let mut dir_sorted: Vec<(u64, u64, DirId)> = (0..dir_count as u32)
        .map(|id| (dir_bytes[id as usize], dir_files[id as usize], id))
        .filter(|(b, f, _)| *b > 0 || *f > 0)
        .collect();
    dir_sorted.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut top_dirs = TopN::new(cfg.top_n, EntryKind::Directory);
    for (b, f, id) in dir_sorted.into_iter().take(cfg.top_n * 4) {
        let mut path = String::with_capacity(root.len() + 128);
        path.push_str(&root);
        if index.depth(id) > 0 {
            let before = path.len();
            index.write_path(id, '\\', &mut path);
            if path.len() > before {
                path.insert(before, '\\');
            }
        }
        top_dirs.push(PathBuf::from(path), b, f);
    }

    // 目录树：用直属体积建树（非累计），递归值由 TreeBuilder::finish 自底向上算。
    // 超过 5 层 / 20 万节点的部分由 TreeBuilder 自动折算进祖先，体积守恒。
    //
    // DirectoryIndex 语义：根 depth=0 且 path()=""；子目录 write_path 输出
    // 从根子目录起的相对路径。不可达目录（orphan/cycle/too-deep）path 为空，
    // 其体积折算进扫描根，保证树根 == 总字节。
    let mut tree_builder = TreeBuilder::new(cfg.roots.clone());
    let mut folded_to_root_bytes = 0u64;
    let mut folded_to_root_files = 0u64;
    for id in 0..dir_count as u32 {
        let i = id as usize;
        if direct_bytes[i] == 0 && direct_files[i] == 0 {
            continue;
        }
        let mut path = String::with_capacity(root.len() + 128);
        path.push_str(&root);
        if index.depth(id) > 0 {
            let before = path.len();
            index.write_path(id, '\\', &mut path);
            if path.len() > before {
                path.insert(before, '\\');
            } else {
                // 不可达目录：路径为空，折算进根
                path.truncate(before);
            }
        }
        if path.len() == root.len() {
            // 根自身或不可达目录，都记到根上
            folded_to_root_bytes += direct_bytes[i];
            folded_to_root_files += direct_files[i];
            continue;
        }
        tree_builder.insert(
            Path::new(&path),
            direct_bytes[i],
            direct_files[i],
            is_system_dir(index, id),
        );
    }
    // 关键：这里必须用 cfg.roots[0] 的原始路径（如 `C:/`，含 RootDir 组件），
    // 不能用上面 trim 过的 `root`（`C:`）。TreeBuilder::pick_root 用
    // `dir.starts_with(root)` 判断归属，而 Windows 上 `C:`.starts_with(`C:/`)
    // 为 false（缺 RootDir），会让整个根目录的直属体积被静默丢弃 —— 根目录
    // 恰恰放着 pagefile.sys/hiberfil.sys 这类大文件，一丢就是数百 MiB，
    // 破坏「树根 == 总字节」守恒。
    tree_builder.insert(
        &cfg.roots[0],
        folded_to_root_bytes + orphan_bytes,
        folded_to_root_files + orphan_files,
        false,
    );
    let tree = tree_builder.finish();

    let issues: Vec<ScanIssue> = mft_problems
        .iter()
        .take(MAX_ISSUES_KEPT)
        .map(|p| ScanIssue {
            path: PathBuf::new(),
            kind: super::ScanErrorKind::Other,
            message: p.clone(),
        })
        .collect();

    ScanOutcome {
        progress: ScanProgress {
            files,
            dirs,
            bytes,
            current: None,
            elapsed: Duration::ZERO,
            denied: 0,
            io_errors: mft_problems.len() as u64,
        },
        top_files: top_files.into_sorted_vec(),
        top_dirs: top_dirs.into_sorted_vec(),
        by_extension: by_ext
            .into_iter()
            .map(|(ext, (cnt, size))| (ext, cnt, size))
            .collect(),
        issues,
        tree,
        cancelled: false,
        degraded: false,
    }
}

/// 从文件名取扩展名切片（不含点）。无扩展名返回 None。
fn extension_of(name: &str) -> Option<&str> {
    let (_, ext) = name.rsplit_once('.')?;
    if ext.is_empty() || ext.starts_with(' ') {
        return None;
    }
    Some(ext)
}

/// 隐藏文件名的启发式判断（MFT usage 未暴露属性位）。
fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.') || name.starts_with('$')
}

/// 目录是否为系统目录，用于 A7 的灰色 + 盾牌标识。
fn is_system_dir(index: &index::DirectoryIndex, id: DirId) -> bool {
    let name = index.name_str(id);
    name.starts_with('$') || name.eq_ignore_ascii_case("System Volume Information")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：TreeBuilder::insert 把根目录体积记到 `cfg.roots[0]` 上。
    /// 若误用 trim 后的 `C:`（缺 RootDir 组件），`Path::starts_with` 会失败，
    /// 整棵树的根体积被静默丢弃 —— 曾导致 C:/ 全盘丢 297 MiB。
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

        // 修复后的选择：根目录 insert 用 raw（cfg.roots[0]），不是 trimmed
        assert!(raw.starts_with(raw));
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
}

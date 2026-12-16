//! 清理引擎（Phase 5）：基于索引定位候选 → 二次校验 → 删除。
//!
//! # 为什么"基于索引"
//!
//! 清理阶段**不重新遍历目录**：直接加载扫描落盘的紧凑索引
//! （[`crate::core::scan::index`]），用条目里的父链解析完整路径，
//! 按规则（已知可重建缓存目录 / 可选的大文件阈值）选出候选。
//!
//! # 安全边界
//!
//! 索引是**快照**，可能已经过期（文件被删、改、换名，甚至记录号被复用）。
//! 所以删除前必须二次校验，任一不符就跳过而不是删：
//!
//! 1. 路径必须在允许的卷根内（规范化 + 组件级包含，防 `..` 穿越）
//! 2. 保护名单（[`ProtectList`]）再次校验 —— 不信任候选阶段的结果
//! 3. 仍是普通文件（非目录、非符号链接/重解析点）
//! 4. 当前大小 == 索引记录的大小
//! 5. Windows：当前 File ID（FRN 低 48 位）== 索引记录的 record 号
//!    （确认路径仍指向扫描时的那个文件，而非被复用记录号的其他文件）
//! 6. 删除失败按系统错误码分类：共享冲突（32）/ 无权限（5）等记为跳过，
//!    不当作删除成功
//!
//! # 默认规则
//!
//! 默认只把「已知可重建缓存目录」内的文件列为候选（%TEMP%、Windows\Temp、
//! INetCache、缩略图缓存、DirectX/NVIDIA 着色器缓存、CrashDumps 等），
//! **大文件规则默认关闭**（[`CleanupRules::large_file_min_bytes`] 为 None），
//! 需要显式开启。用户不可重建的数据不在默认白名单内。
//!
//! 索引文件自身（位于 %TEMP% 的 `fxxk-index-*.idx`）永远不作为候选。
//!
//! # 删除方式（D7）
//!
//! 默认 [`DeleteMode::RecycleBin`]：逐条调用 Windows 回收站 API
//! （`SHFileOperationW` + `FOF_ALLOWUNDO`），仅本地可回收卷可用，
//! 失败按原因分类，不静默回退永久删除。
//!
//! [`DeleteMode::Permanent`] 是高风险独立选项，必须携带
//! [`PermanentDeleteConfirmation`] 才能构造。

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::core::guard::{PathGuard, ProtectList, ProtectionLevel};
use crate::platform::CleanupBlock;

#[cfg(windows)]
use crate::core::scan::index::{self, CompactIndex, FLAG_DIR};

/// NTFS 根目录的 MFT record 号（与 ntfs-ng / 索引重建一致）。
const ROOT_RECORD: u64 = 5;
/// 自己的索引文件前缀（默认缓存在 %TEMP%）。
const INDEX_ARTIFACT_PREFIX: &str = "fxxk-index-";
/// 父链深度上限（防成环/损坏索引）。
const MAX_PARENT_DEPTH: u32 = 1024;

/// 候选类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateCategory {
    /// 位于已知可重建缓存目录内
    CacheDir,
    /// 达到用户设定的大文件阈值
    LargeFile,
}

impl CandidateCategory {
    pub fn label(self) -> &'static str {
        match self {
            CandidateCategory::CacheDir => "可重建缓存",
            CandidateCategory::LargeFile => "大文件",
        }
    }
}

/// 永久删除确认短语（CLI / 文本确认共用）。
pub const PERMANENT_CONFIRM_PHRASE: &str = "我确认永久删除";

/// 永久删除确认凭据。
///
/// 字段私有：调用方只能通过显式确认构造，避免把 `Permanent` 当成普通布尔参数误传。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermanentDeleteConfirmation(());

impl PermanentDeleteConfirmation {
    /// UI 勾选「我了解不可恢复」时构造。
    pub fn acknowledge_unrecoverable() -> Self {
        Self(())
    }

    /// CLI / 文本输入确认短语时构造。
    pub fn from_phrase(input: &str) -> Result<Self, String> {
        if input.trim() == PERMANENT_CONFIRM_PHRASE {
            Ok(Self(()))
        } else {
            Err(format!(
                "确认短语不匹配，请输入「{PERMANENT_CONFIRM_PHRASE}」"
            ))
        }
    }
}

/// 删除方式（D7）。默认移入回收站。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeleteMode {
    #[default]
    RecycleBin,
    Permanent(PermanentDeleteConfirmation),
}

impl DeleteMode {
    /// 永久删除只能携带显式确认凭据构造。
    pub fn permanent(confirm: PermanentDeleteConfirmation) -> Self {
        Self::Permanent(confirm)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::RecycleBin => "移入回收站",
            Self::Permanent(_) => "永久删除",
        }
    }

    /// 机器可读标识（审计日志用）。
    pub fn slug(self) -> &'static str {
        match self {
            Self::RecycleBin => "recycle_bin",
            Self::Permanent(_) => "permanent",
        }
    }

    pub fn is_permanent(self) -> bool {
        matches!(self, Self::Permanent(_))
    }
}

/// 一个可清理候选。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupCandidate {
    /// 索引里的 MFT record 号（二次校验用）
    pub record: u64,
    pub path: PathBuf,
    pub size: u64,
    pub category: CandidateCategory,
}

impl CleanupCandidate {
    /// 当前保护级别。
    ///
    /// UI 层的置灰/不可勾选与引擎删除前拦截必须共用这一判定，
    /// 避免两层各自实现后出现"能勾选但删不掉"或"能删但界面没拦住"。
    pub fn protection_level(&self, protect: &ProtectList) -> ProtectionLevel {
        protect.check(&self.path)
    }

    /// 该候选是否允许在 UI 中勾选（系统保护与用户自定义保护都不可选）。
    pub fn is_selectable(&self, protect: &ProtectList) -> bool {
        !self.protection_level(protect).is_protected()
    }
}

/// 清理规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupRules {
    /// 可重建缓存目录（其下文件为 CacheDir 候选）。默认见 [`default_cache_dirs`]。
    pub cache_dirs: Vec<PathBuf>,
    /// 大文件阈值（字节）。默认 `None`（关闭）：仅显式开启后才按大小选候选。
    pub large_file_min_bytes: Option<u64>,
}

impl Default for CleanupRules {
    fn default() -> Self {
        Self {
            cache_dirs: default_cache_dirs(),
            large_file_min_bytes: None,
        }
    }
}

impl CleanupRules {
    /// 只使用给定缓存目录的规则（测试/自定义场景）。
    pub fn with_cache_dirs(dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            cache_dirs: dirs.into_iter().collect(),
            large_file_min_bytes: None,
        }
    }
}

/// 默认可重建缓存目录（只含明确可重建的缓存，不含用户文档/配置/社交数据）。
pub fn default_cache_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !dirs.iter().any(|d| PathGuard::same_path(d, &p)) {
            dirs.push(p);
        }
    };

    // %TEMP% / %TMP%
    push_unique(std::env::temp_dir());
    if let Ok(tmp) = std::env::var("TMP")
        && !tmp.is_empty()
    {
        push_unique(PathBuf::from(tmp));
    }
    if let Ok(system_root) = std::env::var("SystemRoot") {
        push_unique(PathBuf::from(format!(r"{system_root}\Temp")));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let l = PathBuf::from(&local);
        for rel in [
            r"Microsoft\Windows\INetCache",
            r"Microsoft\Windows\Explorer",
            r"D3DSCache",
            r"CrashDumps",
            r"NVIDIA\DXCache",
            r"NVIDIA\GLCache",
        ] {
            push_unique(l.join(rel));
        }
    }
    dirs
}

/// 候选选择结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub candidates: Vec<CleanupCandidate>,
    /// 候选文件体积之和
    pub total_bytes: u64,
    /// 命中规则但被保护名单拦下的数量
    pub skipped_protected: u64,
    /// 命中的索引文件自身数量（不清理）
    pub skipped_artifacts: u64,
}

impl Selection {
    /// 按体积降序（同体积按路径排）方便预览最大候选。
    pub fn sort_by_size(&mut self) {
        self.candidates
            .sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
    }
}

/// 删除时跳过的原因（均表示"未删除"）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// 命中保护名单
    Protected,
    /// 不在允许的卷根内（防越界）
    OutOfScope,
    /// 已不存在
    NotFound,
    /// 是目录或设备等非普通文件
    NotRegularFile,
    /// 符号链接 / 重解析点
    Symlink,
    /// 大小与索引快照不符（已被修改）
    SizeChanged,
    /// File ID 与索引 record 不符（路径已指向别的文件）
    FileIdMismatch,
    /// 无法读取当前文件身份，保守跳过
    VerifyFailed,
    /// 共享冲突（正在被其他进程占用）
    SharingViolation,
    /// 无权限删除
    AccessDenied,
    /// 当前卷不支持回收站（网络盘/光驱等），不会降级为永久删除
    RecycleUnavailable,
    /// 当前卷整体禁用清理（只读卷/网络盘/光驱等，F7），仅统计与浏览
    VolumeCleanupDisabled,
    /// 操作被取消或中止
    Aborted,
}

impl SkipReason {
    pub fn label(self) -> &'static str {
        match self {
            SkipReason::Protected => "受保护",
            SkipReason::OutOfScope => "超出范围",
            SkipReason::NotFound => "已不存在",
            SkipReason::NotRegularFile => "非普通文件",
            SkipReason::Symlink => "符号链接/重解析点",
            SkipReason::SizeChanged => "文件已变化",
            SkipReason::FileIdMismatch => "文件身份不符",
            SkipReason::VerifyFailed => "无法校验身份",
            SkipReason::SharingViolation => "文件被占用",
            SkipReason::AccessDenied => "无权限",
            SkipReason::RecycleUnavailable => "回收站不可用",
            SkipReason::VolumeCleanupDisabled => "卷已禁用清理",
            SkipReason::Aborted => "操作被中止",
        }
    }
}

/// 一条被跳过的候选。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteSkip {
    pub path: PathBuf,
    pub reason: SkipReason,
    pub detail: String,
}

/// 一条失败记录（非预期 IO 错误）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteFailure {
    pub path: PathBuf,
    pub message: String,
}

/// 删除报告。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeleteReport {
    /// true = 只做校验不真删（succeeded/freed_bytes 表示"通过校验、将会删除/释放"）
    pub dry_run: bool,
    /// 本次删除方式；默认移入回收站
    pub mode: DeleteMode,
    /// 所属卷被整体禁用清理时的原因（F7）；`None` 表示卷允许清理。
    /// 非 `None` 时所有候选都会以 [`SkipReason::VolumeCleanupDisabled`] 跳过。
    pub volume_block: Option<CleanupBlock>,
    /// 传入的候选总数
    pub targets: u64,
    /// 通过校验收到的候选数：实际删除数（或 dry_run 下的"将删除数"）
    pub succeeded: u64,
    /// 从原位置移除的字节数（回收站模式下需清空回收站后才真正释放空间）
    pub freed_bytes: u64,
    pub skipped: Vec<DeleteSkip>,
    pub failed: Vec<DeleteFailure>,
}

// ---- 索引内路径解析 ----

#[cfg(windows)]
struct DirNode {
    parent: u64,
    name_off: u32,
    name_len: u16,
}

#[cfg(windows)]
fn arena_name(arena: &[u8], off: u32, len: u16) -> &str {
    let start = off as usize;
    let end = start.saturating_add(len as usize);
    arena
        .get(start..end)
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("")
}

/// 沿父链解析目录的完整显示路径（`root` 形如 `C:`）。
#[cfg(windows)]
fn dir_path(
    record: u64,
    dirs: &HashMap<u64, DirNode>,
    arena: &[u8],
    root: &str,
    cache: &mut HashMap<u64, Option<String>>,
) -> Option<String> {
    if record == ROOT_RECORD {
        return Some(root.to_string());
    }
    if let Some(hit) = cache.get(&record) {
        return hit.clone();
    }
    let mut chain: Vec<u64> = Vec::new();
    let mut cur = record;
    let mut guard = 0u32;
    let base: Option<String> = loop {
        if cur == ROOT_RECORD {
            break Some(root.to_string());
        }
        if let Some(hit) = cache.get(&cur) {
            break hit.clone();
        }
        guard += 1;
        if guard > MAX_PARENT_DEPTH {
            break None;
        }
        let Some(node) = dirs.get(&cur) else {
            break None;
        };
        if chain.contains(&cur) {
            break None;
        }
        chain.push(cur);
        cur = node.parent;
    };
    let Some(mut cur_path) = base else {
        // 链断/成环：缓存失败，避免每个后代重复走
        for s in chain {
            cache.insert(s, None);
        }
        cache.insert(record, None);
        return None;
    };
    for &slot in chain.iter().rev() {
        let node = dirs.get(&slot)?;
        let name = arena_name(arena, node.name_off, node.name_len);
        if name.is_empty() {
            cache.insert(slot, None);
            cache.insert(record, None);
            return None;
        }
        cur_path.push('\\');
        cur_path.push_str(name);
        cache.insert(slot, Some(cur_path.clone()));
    }
    cache.get(&record).cloned().unwrap_or(Some(cur_path))
}

/// 从紧凑索引选出清理候选（纯内存，不访问磁盘，不重新遍历目录）。
#[cfg(windows)]
pub(crate) fn select_from_index(
    idx: &CompactIndex,
    root: &Path,
    rules: &CleanupRules,
    protect: &ProtectList,
) -> Selection {
    let root_str = root
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\");
    let arena = idx.arena.as_slice();

    // 目录表：record → 父 record / 名字
    let mut dirs: HashMap<u64, DirNode> = HashMap::new();
    for e in &idx.entries {
        if e.flags & FLAG_DIR == 0 || e.record == ROOT_RECORD {
            continue;
        }
        dirs.entry(e.record).or_insert(DirNode {
            parent: e.parent,
            name_off: e.name_off,
            name_len: e.name_len,
        });
    }

    // 缓存目录前缀（规范化小写，用于组件级前缀比较）
    let prefixes: Vec<String> = rules
        .cache_dirs
        .iter()
        .map(|d| {
            PathGuard::normalize(d)
                .path
                .to_string_lossy()
                .replace('/', "\\")
                .to_lowercase()
                .trim_end_matches('\\')
                .to_string()
        })
        .filter(|s: &String| !s.is_empty())
        .collect();
    let prefixes_with_sep: Vec<String> = prefixes.iter().map(|p| format!("{p}\\")).collect();

    let mut path_cache: HashMap<u64, Option<String>> = HashMap::new();
    // 每个目录是否位于缓存目录下（只对目录做一次路径解析/比较）
    let mut dir_in_cache: HashMap<u64, bool> = HashMap::new();
    let dir_records: Vec<u64> = dirs.keys().copied().collect();
    for rec in dir_records {
        let under = match dir_path(rec, &dirs, arena, &root_str, &mut path_cache) {
            Some(p) => {
                let lp = p.to_lowercase();
                prefixes_with_sep.iter().any(|pre| lp.starts_with(pre)) || prefixes.contains(&lp)
            }
            None => false,
        };
        dir_in_cache.insert(rec, under);
    }

    let large_threshold = rules.large_file_min_bytes.filter(|&n| n > 0);
    let mut sel = Selection::default();

    for e in &idx.entries {
        if e.flags & FLAG_DIR != 0 {
            continue;
        }
        let name = arena_name(arena, e.name_off, e.name_len);
        if name.is_empty() {
            continue;
        }
        // 默认 %TEMP% 里有我们自己的索引文件 —— 永不清理（先于规则判定，
        // 无论大文件阈值/缓存目录如何配置都不作为候选）
        if name.starts_with(INDEX_ARTIFACT_PREFIX) {
            sel.skipped_artifacts += 1;
            continue;
        }
        let under_cache = dir_in_cache.get(&e.parent).copied().unwrap_or(false);
        let is_large = large_threshold.is_some_and(|t| e.size >= t);
        if !under_cache && !is_large {
            continue;
        }
        let Some(dir) = dir_path(e.parent, &dirs, arena, &root_str, &mut path_cache) else {
            continue;
        };
        let mut full = dir;
        full.push('\\');
        full.push_str(name);
        let path = PathBuf::from(full);

        if protect.check(&path).is_protected() {
            sel.skipped_protected += 1;
            continue;
        }
        let category = if under_cache {
            CandidateCategory::CacheDir
        } else {
            CandidateCategory::LargeFile
        };
        sel.total_bytes = sel.total_bytes.saturating_add(e.size);
        sel.candidates.push(CleanupCandidate {
            record: e.record,
            path,
            size: e.size,
            category,
        });
    }
    sel
}

/// 加载当前卷已落盘的紧凑索引并选出清理候选（不重新扫描）。
///
/// 索引只反映上次扫描/增量持久化时的快照；删除阶段还会做二次校验，
/// 索引过期不会导致误删（只会让已变化/已删除的候选被跳过）。
#[cfg(windows)]
pub fn cleanup_candidates(
    root: &Path,
    rules: &CleanupRules,
    protect: &ProtectList,
) -> Result<Selection, String> {
    if !crate::core::scan::mft::is_volume_root(root) {
        return Err("清理候选仅支持卷根（如 C:/ 或 C:）".into());
    }
    // 0. 卷级入口禁用（F7）：只读介质 / 网络盘等直接拒绝，连候选都不选。
    //    `delete_candidates` 还有一层兜底，避免绕过入口直接调用删除。
    ensure_cleanup_allowed(root, &crate::platform::cleanup_block_for)?;
    let Some(drive) = root
        .to_string_lossy()
        .as_bytes()
        .first()
        .copied()
        .map(|b| b as char)
    else {
        return Err("无法解析卷盘符".into());
    };
    let serial = crate::platform::windows::usn::volume_serial(drive)?;
    let path = index::index_path(serial);
    let idx = index::load(&path)
        .map_err(|e| format!("加载索引失败（请先完成一次管理员扫描以建立索引）: {e}"))?;
    Ok(select_from_index(&idx, root, rules, protect))
}

/// 非 Windows：没有卷根索引。
#[cfg(not(windows))]
pub fn cleanup_candidates(
    _root: &Path,
    _rules: &CleanupRules,
    _protect: &ProtectList,
) -> Result<Selection, String> {
    Err("清理候选仅支持 Windows 卷根索引".into())
}

/// 清理入口的卷级门禁（F7）：只读介质、网络盘等整体禁用清理并返回原因文案。
///
/// 判定函数以参数注入，便于在没有任何特殊卷的机器上单测拒绝分支。
fn ensure_cleanup_allowed(
    root: &Path,
    block_for: &dyn Fn(&Path) -> Option<CleanupBlock>,
) -> Result<(), String> {
    match block_for(root) {
        Some(block) => Err(block.message().to_string()),
        None => Ok(()),
    }
}

/// 把系统错误映射为可预期跳过原因。
fn classify_delete_error(e: &std::io::Error) -> Option<SkipReason> {
    #[cfg(windows)]
    {
        match e.raw_os_error() {
            Some(32) => return Some(SkipReason::SharingViolation), // ERROR_SHARING_VIOLATION
            Some(5) => return Some(SkipReason::AccessDenied),      // ERROR_ACCESS_DENIED
            Some(2) | Some(3) => return Some(SkipReason::NotFound), // 找不到文件/路径
            _ => {}
        }
    }
    #[cfg(not(windows))]
    let _ = e;
    if e.kind() == ErrorKind::NotFound {
        Some(SkipReason::NotFound)
    } else {
        None
    }
}

/// 把回收站平台错误分类为跳过原因或失败明细；绝不吞错、也不回退永久删除。
fn record_platform_delete_error(
    report: &mut DeleteReport,
    path: PathBuf,
    err: crate::platform::PlatformError,
) {
    use crate::platform::PlatformError;

    let (reason, detail) = match err {
        PlatformError::NotFound => (Some(SkipReason::NotFound), "文件已不存在".to_string()),
        PlatformError::AccessDenied => (Some(SkipReason::AccessDenied), "无权限移入回收站".into()),
        PlatformError::Unsupported(message) => (Some(SkipReason::RecycleUnavailable), message),
        PlatformError::Os { code, message } => match code {
            2 | 3 => (Some(SkipReason::NotFound), message),
            5 | 0x78 => (Some(SkipReason::AccessDenied), message),
            32 => (Some(SkipReason::SharingViolation), message),
            0x75 => (Some(SkipReason::Aborted), message),
            _ => (None, message),
        },
    };

    match reason {
        Some(reason) => report.skipped.push(DeleteSkip {
            path,
            reason,
            detail,
        }),
        None => report.failed.push(DeleteFailure {
            path,
            message: detail,
        }),
    }
}

fn record_delete_success(report: &mut DeleteReport, size: u64) {
    report.succeeded += 1;
    report.freed_bytes = report.freed_bytes.saturating_add(size);
}

/// 二次校验并删除候选。`dry_run` 为 true 时只做全套校验、不真删，
/// 报告中 `succeeded` / `freed_bytes` 表示"通过校验、将会删除/释放"。
///
/// `scope_root` 是允许删除的边界（通常为卷根）；候选路径必须位于其下，
/// 因此候选与清理根天然同卷。`mode` 默认 [`DeleteMode::RecycleBin`]；
/// 永久删除必须携带 [`PermanentDeleteConfirmation`]。
///
/// 所属卷被整体禁用清理时（F7：只读卷 / 网络盘 / 光驱等），无论
/// `dry_run` 与否、无论删除方式为何，所有候选都以
/// [`SkipReason::VolumeCleanupDisabled`] 跳过，`report.volume_block`
/// 给出原因，绝不执行任何删除调用。
pub fn delete_candidates(
    candidates: &[CleanupCandidate],
    scope_root: &Path,
    protect: &ProtectList,
    mode: DeleteMode,
    dry_run: bool,
) -> DeleteReport {
    delete_candidates_inner(
        candidates,
        scope_root,
        protect,
        mode,
        dry_run,
        &crate::platform::cleanup_block_for,
    )
}

/// [`delete_candidates`] 的内部实现；卷级判定以函数注入，便于在
/// 没有真实网络盘/光驱的机器上单测整条跳过分支。
fn delete_candidates_inner(
    candidates: &[CleanupCandidate],
    scope_root: &Path,
    protect: &ProtectList,
    mode: DeleteMode,
    dry_run: bool,
    cleanup_block_for: &dyn Fn(&Path) -> Option<CleanupBlock>,
) -> DeleteReport {
    let mut report = DeleteReport {
        dry_run,
        mode,
        volume_block: None,
        targets: candidates.len() as u64,
        ..Default::default()
    };

    // 0. 卷级判定（F7）：只读介质 / 网络盘 / 光驱等整体禁用清理。
    //    放在所有逐条校验之前 —— 这些卷上的候选连 dry-run 都不应"通过"，
    //    否则预演会给出"将会删除"的错误承诺。
    //    判定对象是 `scope_root` 所在卷：候选必须位于其下（第 1 步），
    //    因此候选与清理根天然同卷，无需逐条探测候选路径。
    if !candidates.is_empty()
        && let Some(block) = cleanup_block_for(scope_root)
    {
        report.volume_block = Some(block);
        for c in candidates {
            let normalized = PathGuard::normalize(&c.path).path;
            report.skipped.push(DeleteSkip {
                path: normalized,
                reason: SkipReason::VolumeCleanupDisabled,
                detail: block.message().to_string(),
            });
        }
        return report;
    }

    for c in candidates {
        let normalized = PathGuard::normalize(&c.path).path;

        // 1. 范围：必须在允许根之下（且不能是根自身）
        if !PathGuard::is_under(&normalized, scope_root)
            || PathGuard::same_path(&normalized, scope_root)
        {
            report.skipped.push(DeleteSkip {
                path: normalized,
                reason: SkipReason::OutOfScope,
                detail: "路径不在允许清理的卷根内".into(),
            });
            continue;
        }

        // 2. 保护名单（执行前再次校验，不信任候选阶段）
        let level = protect.check(&normalized);
        if level.is_protected() {
            report.skipped.push(DeleteSkip {
                path: normalized,
                reason: SkipReason::Protected,
                detail: level.reason().to_string(),
            });
            continue;
        }

        // 3. 状态：存在、普通文件、非符号链接
        let md = match std::fs::symlink_metadata(&normalized) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                report.skipped.push(DeleteSkip {
                    path: normalized,
                    reason: SkipReason::NotFound,
                    detail: "索引中的文件已不存在".into(),
                });
                continue;
            }
            Err(e) => {
                report.failed.push(DeleteFailure {
                    path: normalized,
                    message: format!("读取元数据失败: {e}"),
                });
                continue;
            }
        };
        let ft = md.file_type();
        if ft.is_symlink() {
            report.skipped.push(DeleteSkip {
                path: normalized,
                reason: SkipReason::Symlink,
                detail: "不跟随/删除符号链接或重解析点".into(),
            });
            continue;
        }
        if ft.is_dir() || !ft.is_file() {
            report.skipped.push(DeleteSkip {
                path: normalized,
                reason: SkipReason::NotRegularFile,
                detail: "不是普通文件".into(),
            });
            continue;
        }

        // 4. 大小与索引快照一致
        if md.len() != c.size {
            report.skipped.push(DeleteSkip {
                path: normalized,
                reason: SkipReason::SizeChanged,
                detail: format!("索引记录 {} 字节，当前 {} 字节", c.size, md.len()),
            });
            continue;
        }

        // 5. 文件身份一致（路径仍指向索引里的那个 record）
        #[cfg(windows)]
        {
            let query_path = PathGuard::with_long_prefix(&normalized);
            match crate::platform::windows::fileid::file_record_id(&query_path) {
                Ok(id) if id == c.record => {}
                Ok(id) => {
                    report.skipped.push(DeleteSkip {
                        path: normalized,
                        reason: SkipReason::FileIdMismatch,
                        detail: format!("索引 record {:#x}，当前 File ID {:#x}", c.record, id),
                    });
                    continue;
                }
                Err(e) => {
                    report.skipped.push(DeleteSkip {
                        path: normalized,
                        reason: SkipReason::VerifyFailed,
                        detail: format!("无法读取文件身份，保守跳过: {e}"),
                    });
                    continue;
                }
            }
        }
        #[cfg(not(windows))]
        let _ = c.record;

        // 6. 通过校验
        if dry_run {
            record_delete_success(&mut report, c.size);
            continue;
        }

        match mode {
            DeleteMode::RecycleBin => match crate::platform::recycle_file(&normalized) {
                Ok(()) => record_delete_success(&mut report, c.size),
                Err(e) => record_platform_delete_error(&mut report, normalized, e),
            },
            DeleteMode::Permanent(_) => match std::fs::remove_file(&normalized) {
                Ok(()) => record_delete_success(&mut report, c.size),
                Err(e) => match classify_delete_error(&e) {
                    Some(reason) => report.skipped.push(DeleteSkip {
                        path: normalized,
                        reason,
                        detail: e.to_string(),
                    }),
                    None => report.failed.push(DeleteFailure {
                        path: normalized,
                        message: e.to_string(),
                    }),
                },
            },
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    use crate::core::scan::index::CompactIndex;

    #[cfg(windows)]
    fn demo_index() -> CompactIndex {
        let mut idx = CompactIndex::new(Default::default());
        // 根 C:\ 下：Temp(20) 和 Users(30)
        idx.push(20, ROOT_RECORD, 0, "Temp", true);
        idx.push(30, ROOT_RECORD, 0, "Users", true);
        idx.push(100, 20, 10, "a.tmp", false);
        idx.push(101, 20, 20, "fxxk-index-00000000.idx", false);
        idx.push(102, 30, 30, "important.docx", false);
        idx
    }

    #[cfg(windows)]
    fn protect() -> ProtectList {
        ProtectList::new()
    }

    #[cfg(windows)]
    fn permanent_mode() -> DeleteMode {
        DeleteMode::permanent(PermanentDeleteConfirmation::acknowledge_unrecoverable())
    }

    #[cfg(windows)]
    #[test]
    fn selects_under_cache_dir_without_rescan() {
        let idx = demo_index();
        let rules = CleanupRules::with_cache_dirs([PathBuf::from(r"C:\Temp")]);
        let sel = select_from_index(&idx, Path::new("C:/"), &rules, &protect());
        assert_eq!(sel.candidates.len(), 1, "只应选中 Temp 下的普通文件");
        assert_eq!(sel.candidates[0].path, PathBuf::from(r"C:\Temp\a.tmp"));
        assert_eq!(sel.candidates[0].size, 10);
        assert_eq!(sel.candidates[0].category, CandidateCategory::CacheDir);
        assert_eq!(sel.candidates[0].record, 100);
        assert_eq!(sel.skipped_artifacts, 1, "索引自身文件应被跳过");
        assert_eq!(sel.total_bytes, 10);
    }

    #[cfg(windows)]
    #[test]
    fn large_file_rule_is_opt_in_and_skips_artifacts() {
        let idx = demo_index();
        let mut rules = CleanupRules::with_cache_dirs(Vec::<PathBuf>::new());
        // 默认关闭：不选任何候选
        let none = select_from_index(&idx, Path::new("C:/"), &rules, &protect());
        assert!(none.candidates.is_empty());

        rules.large_file_min_bytes = Some(25);
        let sel = select_from_index(&idx, Path::new("C:/"), &rules, &protect());
        assert_eq!(sel.candidates.len(), 1);
        assert_eq!(
            sel.candidates[0].path,
            PathBuf::from(r"C:\Users\important.docx")
        );
        assert_eq!(sel.candidates[0].category, CandidateCategory::LargeFile);
        assert_eq!(sel.skipped_artifacts, 1, "索引自身文件也不能进候选");
    }

    #[cfg(windows)]
    #[test]
    fn protected_paths_are_skipped_in_selection() {
        let idx = demo_index();
        let mut p = ProtectList::new();
        // 保护 C:\Temp 整个目录 → 其下文件不应成为候选
        // 若 C:\Temp 不存在不影响 ProtectList（纯路径判定）
        p.add_user(Path::new(r"C:\Temp")).unwrap();
        let rules = CleanupRules::with_cache_dirs([PathBuf::from(r"C:\Temp")]);
        let sel = select_from_index(&idx, Path::new("C:/"), &rules, &p);
        assert!(sel.candidates.is_empty());
        assert_eq!(sel.skipped_protected, 1);
    }

    // ---- 删除校验（真实临时目录，记录号来自当前文件） ----

    fn work_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fxxk-cleanup-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(windows)]
    fn candidate_for(path: &Path, size: u64) -> CleanupCandidate {
        let record = crate::platform::windows::fileid::file_record_id(path).unwrap();
        CleanupCandidate {
            record,
            path: path.to_path_buf(),
            size,
            category: CandidateCategory::CacheDir,
        }
    }

    #[cfg(windows)]
    #[test]
    fn delete_verifies_and_removes_files() {
        let dir = work_dir("ok");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, b"abc").unwrap();
        std::fs::write(&b, b"hello").unwrap();

        let cands = vec![candidate_for(&a, 3), candidate_for(&b, 5)];
        let report = delete_candidates(&cands, &dir, &protect(), permanent_mode(), false);
        assert_eq!(report.succeeded, 2);
        assert_eq!(report.freed_bytes, 8);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert!(report.failed.is_empty());
        assert!(!a.exists() && !b.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn dry_run_verifies_but_keeps_files() {
        let dir = work_dir("dry");
        let a = dir.join("a.txt");
        std::fs::write(&a, b"12345").unwrap();
        let cands = vec![candidate_for(&a, 5)];
        let report = delete_candidates(&cands, &dir, &protect(), DeleteMode::RecycleBin, true);
        assert!(report.dry_run);
        assert_eq!(report.mode, DeleteMode::RecycleBin);
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.freed_bytes, 5);
        assert!(a.exists(), "dry_run 不能真的删除");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn stale_or_mismatched_candidates_are_skipped() {
        let dir = work_dir("skip");
        let size_changed = dir.join("size.txt");
        let id_mismatch = dir.join("id.txt");
        let missing = dir.join("gone.txt");
        std::fs::write(&size_changed, b"12345").unwrap();
        std::fs::write(&id_mismatch, b"abc").unwrap();

        // 大小变了
        let mut c_size = candidate_for(&size_changed, 5);
        c_size.size = 99;
        // 身份不符
        let mut c_id = candidate_for(&id_mismatch, 3);
        c_id.record ^= 0x5A5A;
        // 已删除
        let gone_rec = crate::platform::windows::fileid::file_record_id(&size_changed).unwrap();
        let c_missing = CleanupCandidate {
            record: gone_rec,
            path: missing.clone(),
            size: 1,
            category: CandidateCategory::CacheDir,
        };

        let report = delete_candidates(
            &[c_size, c_id, c_missing],
            &dir,
            &protect(),
            DeleteMode::RecycleBin,
            false,
        );
        assert_eq!(report.succeeded, 0);
        assert_eq!(report.skipped.len(), 3);
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.reason == SkipReason::SizeChanged)
        );
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.reason == SkipReason::FileIdMismatch)
        );
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.reason == SkipReason::NotFound)
        );
        assert!(
            size_changed.exists() && id_mismatch.exists(),
            "跳过的文件不能被删"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn protected_and_out_of_scope_are_skipped() {
        let dir = work_dir("guard");
        let a = dir.join("a.txt");
        std::fs::write(&a, b"data").unwrap();
        let c = candidate_for(&a, 4);

        // 保护该文件
        let mut p = ProtectList::new();
        p.add_user(&a).unwrap();
        let report = delete_candidates(
            std::slice::from_ref(&c),
            &dir,
            &p,
            DeleteMode::RecycleBin,
            false,
        );
        assert_eq!(report.succeeded, 0);
        assert_eq!(report.skipped[0].reason, SkipReason::Protected);
        assert!(a.exists());

        // 超出 scope_root
        let other = work_dir("guard-scope");
        let report2 = delete_candidates(
            std::slice::from_ref(&c),
            &other,
            &protect(),
            DeleteMode::RecycleBin,
            false,
        );
        assert_eq!(report2.succeeded, 0);
        assert_eq!(report2.skipped[0].reason, SkipReason::OutOfScope);
        assert!(a.exists());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[cfg(windows)]
    #[test]
    fn directories_are_not_deleted_by_file_cleanup() {
        let dir = work_dir("nodir");
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let record = crate::platform::windows::fileid::file_record_id(&sub).unwrap();
        let c = CleanupCandidate {
            record,
            path: sub.clone(),
            size: 0,
            category: CandidateCategory::CacheDir,
        };
        let report = delete_candidates(&[c], &dir, &protect(), DeleteMode::RecycleBin, false);
        assert_eq!(report.skipped[0].reason, SkipReason::NotRegularFile);
        assert!(sub.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn candidate_selectable_shares_protection_rule_with_engine() {
        let c = CleanupCandidate {
            record: 1,
            path: PathBuf::from(r"C:\CacheData\a.tmp"),
            size: 1,
            category: CandidateCategory::CacheDir,
        };

        let mut protect = ProtectList::new();
        assert!(c.is_selectable(&protect));
        assert_eq!(c.protection_level(&protect), ProtectionLevel::None);

        protect.add_user(Path::new(r"C:\CacheData")).unwrap();
        assert_eq!(
            c.protection_level(&protect),
            ProtectionLevel::UserDefined,
            "UI 置灰判定与引擎删除前校验必须返回同一级别"
        );
        assert!(!c.is_selectable(&protect));

        protect.remove_user(Path::new(r"C:\CacheData"));
        assert!(c.is_selectable(&protect));

        let sys = CleanupCandidate {
            path: PathBuf::from(r"C:\Windows\System32\drivers\a.sys"),
            ..c
        };
        assert_eq!(sys.protection_level(&protect), ProtectionLevel::System);
        assert!(!sys.is_selectable(&protect), "系统硬保护不可勾选");
    }

    #[test]
    fn delete_mode_defaults_to_recycle_bin_and_permanent_requires_confirmation() {
        assert_eq!(DeleteMode::default(), DeleteMode::RecycleBin);
        assert_eq!(DeleteMode::RecycleBin.label(), "移入回收站");
        assert!(!DeleteMode::RecycleBin.is_permanent());

        let err = PermanentDeleteConfirmation::from_phrase("随便").unwrap_err();
        assert!(err.contains(PERMANENT_CONFIRM_PHRASE), "{err}");

        let by_phrase = PermanentDeleteConfirmation::from_phrase(PERMANENT_CONFIRM_PHRASE).unwrap();
        let mode = DeleteMode::permanent(by_phrase);
        assert!(mode.is_permanent());
        assert_eq!(mode.label(), "永久删除");
        assert_eq!(
            DeleteMode::permanent(PermanentDeleteConfirmation::acknowledge_unrecoverable()),
            mode
        );
    }

    #[test]
    fn recycle_errors_are_classified_not_swallowed() {
        use crate::platform::PlatformError;

        let mut report = DeleteReport {
            mode: DeleteMode::RecycleBin,
            ..Default::default()
        };
        record_platform_delete_error(
            &mut report,
            PathBuf::from(r"C:\a"),
            PlatformError::Unsupported("网络盘不支持回收站".into()),
        );
        record_platform_delete_error(
            &mut report,
            PathBuf::from(r"C:\b"),
            PlatformError::Os {
                code: 0x78,
                message: "安全设置拒绝访问源文件".into(),
            },
        );
        record_platform_delete_error(
            &mut report,
            PathBuf::from(r"C:\c"),
            PlatformError::Os {
                code: 32,
                message: "文件正在被占用".into(),
            },
        );
        record_platform_delete_error(
            &mut report,
            PathBuf::from(r"C:\d"),
            PlatformError::Os {
                code: 0x402,
                message: "SHFileOperation 失败（错误码 0x402）".into(),
            },
        );

        assert_eq!(report.skipped.len(), 3);
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.reason == SkipReason::RecycleUnavailable)
        );
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.reason == SkipReason::AccessDenied)
        );
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.reason == SkipReason::SharingViolation)
        );
        assert_eq!(report.failed.len(), 1, "未知返回码必须进入失败明细");
        assert!(report.failed[0].message.contains("0x402"));
    }

    #[test]
    fn cleanup_entry_is_rejected_on_blocked_volumes() {
        let net = |_: &Path| Some(CleanupBlock::Network);
        let err = ensure_cleanup_allowed(Path::new("Z:/"), &net).unwrap_err();
        assert!(err.contains("网络盘"), "{err}");
        assert!(err.contains("仅支持统计与浏览"), "{err}");

        let ro = |_: &Path| Some(CleanupBlock::ReadOnly);
        let err = ensure_cleanup_allowed(Path::new("E:/"), &ro).unwrap_err();
        assert!(err.contains("只读"), "{err}");

        let ok = |_: &Path| None;
        assert!(ensure_cleanup_allowed(Path::new("C:/"), &ok).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn delete_candidates_skips_everything_on_blocked_volume() {
        let dir = work_dir("blocked");
        let a = dir.join("a.tmp");
        std::fs::write(&a, b"keep me").unwrap();
        let c = CleanupCandidate {
            record: 1,
            path: a.clone(),
            size: 7,
            category: CandidateCategory::CacheDir,
        };
        let blocked = |_: &Path| Some(CleanupBlock::Network);

        let perm = DeleteMode::permanent(PermanentDeleteConfirmation::acknowledge_unrecoverable());
        for (dry_run, mode) in [
            (true, DeleteMode::RecycleBin),
            (false, DeleteMode::RecycleBin),
            (false, perm),
        ] {
            let report = delete_candidates_inner(
                std::slice::from_ref(&c),
                &dir,
                &protect(),
                mode,
                dry_run,
                &blocked,
            );
            assert_eq!(report.volume_block, Some(CleanupBlock::Network));
            assert_eq!(report.succeeded, 0, "禁用卷上不能有成功项");
            assert_eq!(report.freed_bytes, 0);
            assert!(report.failed.is_empty());
            assert_eq!(report.skipped.len(), 1);
            assert_eq!(report.skipped[0].reason, SkipReason::VolumeCleanupDisabled);
            assert!(
                report.skipped[0].detail.contains("网络盘"),
                "跳过原因必须带可读文案: {}",
                report.skipped[0].detail
            );
            assert!(a.exists(), "禁用卷上绝不能删除文件（dry_run={dry_run}）");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_cache_dirs_are_nonempty_and_protected_aware() {
        let dirs = default_cache_dirs();
        assert!(!dirs.is_empty());
        // 默认规则不会包含用户文档目录
        let docs = std::env::var("USERPROFILE")
            .map(|p| PathBuf::from(p).join("Documents"))
            .unwrap_or_default();
        if !docs.as_os_str().is_empty() {
            assert!(
                !dirs.iter().any(|d| PathGuard::same_path(d, &docs)),
                "默认缓存目录不应包含 Documents"
            );
        }
    }
}

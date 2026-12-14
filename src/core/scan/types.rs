//! 扫描相关的数据结构定义。
//!
//! 设计原则：**不为每个文件构造对象**。百万文件场景下若每个文件存一个
//! `PathBuf + u64`，内存会直接爆掉（约 100 字节/文件 × 100 万 = 100MB 起）。
//!
//! 因此只保留两类数据：
//! - 聚合统计（总体积、总数、按扩展名聚合）
//! - Top N 堆（固定容量，只留最大的 N 个）

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

/// 扫描档位（对应功能点 E7）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScanMode {
    /// 快速：只统计体积与数量，不读文件内容
    #[default]
    Fast,
    /// 深度：额外计算哈希以支持去重（M2 实现）
    Deep,
}

impl ScanMode {
    pub fn label(self) -> &'static str {
        match self {
            ScanMode::Fast => "快速扫描",
            ScanMode::Deep => "深度扫描",
        }
    }

    /// 该档位是否需要在 M1 阶段计算哈希。
    /// M1 只做统计，深度模式的哈希能力留到 M2。
    pub fn needs_hash(self) -> bool {
        matches!(self, ScanMode::Deep)
    }
}

/// 扫描配置。
#[derive(Debug, Clone)]
pub struct ScanConfig {
    /// 扫描根目录（可多个）
    pub roots: Vec<PathBuf>,
    /// 档位
    pub mode: ScanMode,
    /// 工作线程数。8 为实测饱和点，见 docs/BENCHMARK.md
    pub threads: usize,
    /// Top N 榜单容量
    pub top_n: usize,
    /// 排除规则
    pub excludes: Vec<PathBuf>,
    /// 是否包含系统/隐藏文件（对应 A7）
    pub include_system: bool,
    /// 进度推送间隔
    pub progress_interval: Duration,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            mode: ScanMode::Fast,
            // 实测 8 线程饱和，16 线程无提升
            threads: 8,
            top_n: 100,
            excludes: Vec::new(),
            include_system: true,
            // 100ms 节流：既保证进度流畅，又不会压垮渲染
            progress_interval: Duration::from_millis(100),
        }
    }
}

impl ScanConfig {
    /// 为指定根目录创建配置。
    pub fn for_root(root: impl Into<PathBuf>) -> Self {
        Self {
            roots: vec![root.into()],
            ..Default::default()
        }
    }

    /// 校验配置合法性。
    pub fn validate(&self) -> Result<(), String> {
        if self.roots.is_empty() {
            return Err("至少需要一个扫描根目录".into());
        }
        if self.threads == 0 {
            return Err("线程数必须大于 0".into());
        }
        if self.top_n == 0 {
            return Err("Top N 必须大于 0".into());
        }
        for r in &self.roots {
            if !r.exists() {
                return Err(format!("扫描目录不存在: {}", r.display()));
            }
        }
        Ok(())
    }
}

/// 单个条目的排行记录（目录或文件）。
///
/// 刻意保持紧凑：`PathBuf` 是主要开销，因此只在 Top N 堆里保留少量。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryRank {
    pub path: PathBuf,
    pub size: u64,
    /// 若是目录，其下的文件数
    pub file_count: u64,
    pub kind: EntryKind,
}

impl EntryRank {
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Directory
    }
}

/// 条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntryKind {
    Directory,
    File,
}

/// 扫描进度快照。
///
/// 这个结构每 100ms 生成一次并推送给 UI，因此要足够小、可 Copy。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanProgress {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    /// 当前正在处理的路径（供界面显示，可能被截断）
    pub current: Option<PathBuf>,
    pub elapsed: Duration,
    /// 权限不足被跳过的目录数
    pub denied: u64,
    /// 其他 IO 错误数
    pub io_errors: u64,
}

impl ScanProgress {
    /// 文件处理速度（个/秒）。耗时过短时返回 0 避免除零。
    pub fn files_per_sec(&self) -> f64 {
        let s = self.elapsed.as_secs_f64();
        if s < 0.001 {
            0.0
        } else {
            self.files as f64 / s
        }
    }

    /// 数据吞吐（MiB/秒）。
    pub fn mib_per_sec(&self) -> f64 {
        let s = self.elapsed.as_secs_f64();
        if s < 0.001 {
            0.0
        } else {
            (self.bytes as f64 / (1024.0 * 1024.0)) / s
        }
    }

    /// 已扫描的条目总数。
    pub fn total_entries(&self) -> u64 {
        self.files + self.dirs
    }

    /// 是否存在异常（供界面显示警告）。
    pub fn has_issues(&self) -> bool {
        self.denied > 0 || self.io_errors > 0
    }
}

/// 扫描错误分类（对应功能点 F1、F6）。
///
/// 分级的目的是让 UI 能给出有意义的提示，而不是只显示"扫描失败"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanErrorKind {
    /// 权限不足：跳过即可，通常不影响主要结果
    AccessDenied,
    /// 路径过长：可由长路径前缀解决
    PathTooLong,
    /// 设备未就绪（移动盘拔出、光驱无介质）
    DeviceNotReady,
    /// 磁盘或文件系统损坏（坏道、CRC 错误）
    Corrupt,
    /// 超时
    Timeout,
    /// 其他 IO 错误
    Other,
}

impl ScanErrorKind {
    /// 从 `std::io::ErrorKind` 映射。
    pub fn from_io(kind: std::io::ErrorKind) -> Self {
        match kind {
            std::io::ErrorKind::PermissionDenied => ScanErrorKind::AccessDenied,
            std::io::ErrorKind::TimedOut => ScanErrorKind::Timeout,
            std::io::ErrorKind::NotFound => ScanErrorKind::Other,
            _ => ScanErrorKind::Other,
        }
    }

    /// 从 Windows 原始错误码映射，比 ErrorKind 更精确。
    pub fn from_os_code(code: u32) -> Self {
        match code {
            5 => ScanErrorKind::AccessDenied,    // ERROR_ACCESS_DENIED
            32 => ScanErrorKind::Other,          // ERROR_SHARING_VIOLATION（文件被占用）
            206 => ScanErrorKind::PathTooLong,   // ERROR_FILENAME_EXCED_RANGE
            1117 => ScanErrorKind::Corrupt,      // ERROR_IO_DEVICE
            23 => ScanErrorKind::Corrupt,        // ERROR_CRC
            21 => ScanErrorKind::DeviceNotReady, // ERROR_NOT_READY
            121 => ScanErrorKind::Timeout,       // ERROR_SEM_TIMEOUT
            _ => ScanErrorKind::Other,
        }
    }

    /// 是否属于"可安全跳过"的错误。
    pub fn is_skippable(self) -> bool {
        matches!(
            self,
            ScanErrorKind::AccessDenied
                | ScanErrorKind::PathTooLong
                | ScanErrorKind::DeviceNotReady
                | ScanErrorKind::Other
        )
    }

    /// 面向用户的说明。
    pub fn label(self) -> &'static str {
        match self {
            ScanErrorKind::AccessDenied => "权限不足",
            ScanErrorKind::PathTooLong => "路径过长",
            ScanErrorKind::DeviceNotReady => "设备未就绪",
            ScanErrorKind::Corrupt => "磁盘或文件系统损坏",
            ScanErrorKind::Timeout => "操作超时",
            ScanErrorKind::Other => "其他错误",
        }
    }

    /// 建议的处理方式。
    pub fn advice(self) -> &'static str {
        match self {
            ScanErrorKind::AccessDenied => "以管理员身份重新扫描可覆盖更多目录",
            ScanErrorKind::PathTooLong => "启用长路径支持或收缩目录层级",
            ScanErrorKind::DeviceNotReady => "检查设备是否已连接并插入介质",
            ScanErrorKind::Corrupt => "建议运行磁盘检查工具（chkdsk）",
            ScanErrorKind::Timeout => "磁盘响应缓慢，可适当降低并发或稍后重试",
            ScanErrorKind::Other => "已跳过，通常不影响整体结果",
        }
    }
}

impl fmt::Display for ScanErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// 扫描失败的记录。
#[derive(Debug, Clone)]
pub struct ScanIssue {
    pub path: PathBuf,
    pub kind: ScanErrorKind,
    /// 原始错误信息
    pub message: String,
}

/// 扫描结果汇总。
#[derive(Debug, Clone, Default)]
pub struct ScanOutcome {
    pub progress: ScanProgress,
    /// 最大的 N 个文件
    pub top_files: Vec<EntryRank>,
    /// 最大的 N 个目录
    pub top_dirs: Vec<EntryRank>,
    /// 按扩展名聚合：(扩展名, 数量, 总体积)
    pub by_extension: Vec<(String, u64, u64)>,
    /// 失败记录（可能被截断，只保留前若干条供展示）
    pub issues: Vec<ScanIssue>,
    /// 目录体积树（Treemap 数据底座，M1 1.9）。
    ///
    /// 有界：只保留前几层 + 节点数上限，超出部分折算进祖先，
    /// 但体积守恒 —— 树的根体积恒等于 `progress.bytes`。
    pub tree: crate::core::analyze::SpaceTree,
    /// 是否因取消而提前结束
    pub cancelled: bool,
    /// 是否因错误过多而降级
    pub degraded: bool,
}

impl ScanOutcome {
    /// 按扩展名排序后的列表（体积降序）。
    pub fn by_extension_sorted(&self) -> Vec<(String, u64, u64)> {
        let mut v = self.by_extension.clone();
        v.sort_by_key(|item| std::cmp::Reverse(item.2));
        v
    }

    /// 失败总数（含未保留明细的部分）。
    pub fn issue_count(&self) -> u64 {
        self.progress.denied + self.progress.io_errors
    }
}

/// 榜单视图类型（A4 的目录/文件双视图切换）。
///
/// 放在 core 而非 ui：这是"取哪份数据"的决策，与渲染无关，
/// 放在这里才能脱离 GPUI 单测。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RankTab {
    #[default]
    Files,
    Dirs,
}

impl RankTab {
    /// 切换到的另一个 Tab。
    pub fn toggled(self) -> Self {
        match self {
            RankTab::Files => RankTab::Dirs,
            RankTab::Dirs => RankTab::Files,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RankTab::Files => "最大文件",
            RankTab::Dirs => "最大目录",
        }
    }
}

/// 从扫描结果中取出指定榜单。
///
/// `outcome` 为 None（尚未扫描）时返回空切片，调用方无需判空。
pub fn pick_ranks(outcome: Option<&ScanOutcome>, tab: RankTab) -> &[EntryRank] {
    let Some(o) = outcome else {
        return &[];
    };
    match tab {
        RankTab::Files => &o.top_files,
        RankTab::Dirs => &o.top_dirs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_tab_toggles() {
        assert_eq!(RankTab::Files.toggled(), RankTab::Dirs);
        assert_eq!(RankTab::Dirs.toggled(), RankTab::Files);
    }

    #[test]
    fn rank_tab_default_is_files() {
        assert_eq!(RankTab::default(), RankTab::Files);
    }

    #[test]
    fn rank_tab_labels_nonempty() {
        assert!(!RankTab::Files.label().is_empty());
        assert!(!RankTab::Dirs.label().is_empty());
    }

    #[test]
    fn pick_ranks_returns_empty_without_outcome() {
        assert!(pick_ranks(None, RankTab::Files).is_empty());
        assert!(pick_ranks(None, RankTab::Dirs).is_empty());
    }

    #[test]
    fn pick_ranks_selects_correct_list() {
        let file = EntryRank {
            path: PathBuf::from(r"C://a.bin"),
            size: 100,
            file_count: 0,
            kind: EntryKind::File,
        };
        let dir = EntryRank {
            path: PathBuf::from(r"C://d"),
            size: 200,
            file_count: 5,
            kind: EntryKind::Directory,
        };
        let outcome = ScanOutcome {
            top_files: vec![file],
            top_dirs: vec![dir],
            ..Default::default()
        };

        let files = pick_ranks(Some(&outcome), RankTab::Files);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].size, 100, "Files tab should return top_files");

        let dirs = pick_ranks(Some(&outcome), RankTab::Dirs);
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].size, 200, "Dirs tab should return top_dirs");
    }

    #[test]
    fn config_defaults_are_sane() {
        let c = ScanConfig::default();
        assert_eq!(c.threads, 8, "默认应为实测饱和的 8 线程");
        assert_eq!(c.top_n, 100);
        assert_eq!(c.mode, ScanMode::Fast);
        assert_eq!(c.progress_interval, Duration::from_millis(100));
    }

    #[test]
    fn config_validate_rejects_empty_roots() {
        let c = ScanConfig::default();
        assert!(c.validate().is_err());
    }

    #[test]
    fn config_validate_rejects_zero_threads() {
        let mut c = ScanConfig::for_root(".");
        c.threads = 0;
        assert!(c.validate().is_err());
    }

    #[test]
    fn config_validate_rejects_zero_top_n() {
        let mut c = ScanConfig::for_root(".");
        c.top_n = 0;
        assert!(c.validate().is_err());
    }

    #[test]
    fn config_validate_rejects_missing_root() {
        let c = ScanConfig::for_root(r"C:\definitely_not_exist_xyz_123");
        assert!(c.validate().is_err());
    }

    #[test]
    fn config_validate_accepts_existing_root() {
        let c = ScanConfig::for_root(std::env::temp_dir());
        assert!(c.validate().is_ok());
    }

    #[test]
    fn progress_rates_handle_zero_elapsed() {
        let p = ScanProgress::default();
        assert_eq!(p.files_per_sec(), 0.0);
        assert_eq!(p.mib_per_sec(), 0.0);
    }

    #[test]
    fn progress_rates_compute_correctly() {
        let p = ScanProgress {
            files: 1000,
            bytes: 1024 * 1024,
            elapsed: Duration::from_secs(1),
            ..Default::default()
        };
        assert!((p.files_per_sec() - 1000.0).abs() < 0.01);
        assert!((p.mib_per_sec() - 1.0).abs() < 0.01);
    }

    #[test]
    fn progress_has_issues_flag() {
        let mut p = ScanProgress::default();
        assert!(!p.has_issues());

        p.denied = 1;
        assert!(p.has_issues());

        p.denied = 0;
        p.io_errors = 1;
        assert!(p.has_issues());
    }

    #[test]
    fn error_kind_from_os_code_maps_common_cases() {
        assert_eq!(ScanErrorKind::from_os_code(5), ScanErrorKind::AccessDenied);
        assert_eq!(ScanErrorKind::from_os_code(206), ScanErrorKind::PathTooLong);
        assert_eq!(
            ScanErrorKind::from_os_code(21),
            ScanErrorKind::DeviceNotReady
        );
        assert_eq!(ScanErrorKind::from_os_code(23), ScanErrorKind::Corrupt);
        assert_eq!(ScanErrorKind::from_os_code(9999), ScanErrorKind::Other);
    }

    #[test]
    fn error_kind_skippable_set() {
        assert!(ScanErrorKind::AccessDenied.is_skippable());
        assert!(ScanErrorKind::PathTooLong.is_skippable());
        // 损坏类错误原则上也该跳过继续，但需标记为严重
        assert!(!ScanErrorKind::Corrupt.is_skippable());
        assert!(!ScanErrorKind::Timeout.is_skippable());
    }

    #[test]
    fn error_kind_labels_are_nonempty() {
        for k in [
            ScanErrorKind::AccessDenied,
            ScanErrorKind::PathTooLong,
            ScanErrorKind::DeviceNotReady,
            ScanErrorKind::Corrupt,
            ScanErrorKind::Timeout,
            ScanErrorKind::Other,
        ] {
            assert!(!k.label().is_empty());
            assert!(!k.advice().is_empty(), "每种错误都应有处理建议: {k:?}");
        }
    }

    #[test]
    fn outcome_sorts_extension_by_size() {
        let o = ScanOutcome {
            by_extension: vec![
                ("txt".into(), 10, 100),
                ("mp4".into(), 2, 9000),
                ("jpg".into(), 50, 5000),
            ],
            ..Default::default()
        };
        let sorted = o.by_extension_sorted();
        assert_eq!(sorted[0].0, "mp4");
        assert_eq!(sorted[1].0, "jpg");
        assert_eq!(sorted[2].0, "txt");
    }

    #[test]
    fn outcome_issue_count_sums_errors() {
        let o = ScanOutcome {
            progress: ScanProgress {
                denied: 82,
                io_errors: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(o.issue_count(), 85);
    }

    #[test]
    fn scan_mode_deep_needs_hash() {
        assert!(!ScanMode::Fast.needs_hash());
        assert!(ScanMode::Deep.needs_hash());
    }

    #[test]
    fn entry_rank_is_dir() {
        let e = EntryRank {
            path: PathBuf::from(r"C:\a"),
            size: 100,
            file_count: 3,
            kind: EntryKind::Directory,
        };
        assert!(e.is_dir());
    }
}

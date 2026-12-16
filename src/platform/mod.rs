//! 平台适配层。
//!
//! 业务层只面向本模块暴露的 trait 编程，不出现 `cfg(windows)` 分支；
//! 具体实现按目标平台在子模块中提供。

#[cfg(windows)]
pub mod windows;

/// 卷（分区）信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    /// 挂载点，例如 `C:\`
    pub mount_point: String,
    /// 卷标，未设置时为空串
    pub label: String,
    /// 文件系统名，例如 `NTFS` / `exFAT`
    pub file_system: String,
    /// 总容量（字节）
    pub total_bytes: u64,
    /// 可用容量（字节）
    pub free_bytes: u64,
    /// 卷类型
    pub kind: VolumeKind,
    /// 是否只读
    pub read_only: bool,
}

impl VolumeInfo {
    /// 已用容量（字节）。`total` 小于 `free` 属于异常数据，按 0 处理。
    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.free_bytes)
    }

    /// 使用率百分比。
    pub fn usage_percent(&self) -> f64 {
        crate::core::units::usage_percent(self.used_bytes(), self.total_bytes)
    }

    /// 该卷是否被禁止清理（F7）；`None` 表示允许清理。
    ///
    /// 卷类型先判定（网络盘/光驱等直接给出对应文案），本地卷再叠加
    /// 「只读」判断：写保护 U 盘（可移动卷但 `read_only`）同样整体禁用。
    pub fn cleanup_block(&self) -> Option<CleanupBlock> {
        match self.kind.cleanup_block() {
            Some(block) => Some(block),
            None if self.read_only => Some(CleanupBlock::ReadOnly),
            None => None,
        }
    }

    /// 该卷是否允许执行清理操作（删除文件）。
    pub fn allows_cleanup(&self) -> bool {
        self.cleanup_block().is_none()
    }
}

/// 清理被整体禁用的原因（对应功能点 F7）。
///
/// 只读介质、网络映射盘等卷仅保留统计与浏览能力，清理入口必须
/// 使用同一份原因文案，避免引擎拒绝而界面没有说明。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupBlock {
    /// 只读卷（含写保护 U 盘）
    ReadOnly,
    /// 网络映射盘
    Network,
    /// 光驱
    Optical,
    /// 虚拟盘 / RAM 盘
    Virtual,
    /// 无法识别的卷类型
    Unknown,
}

impl CleanupBlock {
    /// 简短类型名（标签/徽标用）。
    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "只读卷",
            Self::Network => "网络盘",
            Self::Optical => "光驱",
            Self::Virtual => "虚拟盘",
            Self::Unknown => "未知卷",
        }
    }

    /// 面向用户的原因文案。
    pub fn message(self) -> &'static str {
        match self {
            Self::ReadOnly => "该卷为只读（含写保护介质），已禁用清理，仅支持统计与浏览",
            Self::Network => "网络盘已禁用清理，仅支持统计与浏览",
            Self::Optical => "光驱已禁用清理，仅支持统计与浏览",
            Self::Virtual => "虚拟盘已禁用清理，仅支持统计与浏览",
            Self::Unknown => "无法识别卷类型，已禁用清理，仅支持统计与浏览",
        }
    }
}

/// 卷类型。清理能力按此区分，可移动盘与网络盘需要特殊处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeKind {
    /// 本地固定磁盘
    Fixed,
    /// 可移动磁盘（U 盘、移动硬盘）
    Removable,
    /// 网络映射盘
    Network,
    /// 光驱
    Optical,
    /// 虚拟盘 / RAM 盘
    Virtual,
    /// 无法识别
    Unknown,
}

impl VolumeKind {
    /// 该卷类型是否允许清理；`None` 表示允许。
    pub fn cleanup_block(self) -> Option<CleanupBlock> {
        match self {
            VolumeKind::Fixed | VolumeKind::Removable => None,
            VolumeKind::Network => Some(CleanupBlock::Network),
            VolumeKind::Optical => Some(CleanupBlock::Optical),
            VolumeKind::Virtual => Some(CleanupBlock::Virtual),
            VolumeKind::Unknown => Some(CleanupBlock::Unknown),
        }
    }

    /// 该卷类型是否允许执行清理操作（删除文件）。
    ///
    /// 对应 F7：只读介质、网络盘仅统计不清理。
    pub fn allows_cleanup(self) -> bool {
        self.cleanup_block().is_none()
    }
}

/// 卷信息提供者。Windows 实现见 `platform::windows::volume`。
pub trait VolumeProvider {
    /// 枚举当前机器上所有可用卷。
    fn list_volumes(&self) -> Result<Vec<VolumeInfo>, PlatformError>;
}

/// 平台层错误。
#[derive(Debug)]
pub enum PlatformError {
    /// 权限不足
    AccessDenied,
    /// 路径不存在
    NotFound,
    /// 当前平台或卷不支持该操作
    Unsupported(String),
    /// 其他系统错误，附带原始错误码
    Os { code: u32, message: String },
}

/// 在文件管理器中打开目录。
///
/// 业务层只调这个函数，不出现 `cfg(windows)` 分支。
pub fn open_dir(path: &std::path::Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        windows::shell::open_dir(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("当前平台暂不支持打开目录".to_string())
    }
}

/// 在文件管理器中定位并选中文件或目录（对应功能点 E6）。
///
/// 业务层只调这个函数，不出现 `cfg(windows)` 分支。
pub fn reveal(path: &std::path::Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        windows::shell::reveal(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("当前平台暂不支持在文件管理器中定位路径".to_string())
    }
}

/// 判定路径所在卷是否禁止清理（F7）。
///
/// `None` 表示允许清理；`Some(block)` 给出整体禁用原因。
/// 卷无法识别时保守返回 [`CleanupBlock::Unknown`]。
pub fn cleanup_block_for(path: &std::path::Path) -> Option<CleanupBlock> {
    #[cfg(windows)]
    {
        windows::volume::cleanup_block_for_path(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

/// 把单个普通文件移入回收站（D7 默认删除方式）。
///
/// 只在本地固定/可移动卷上尝试；网络盘、光驱等由平台层直接拒绝，
/// 绝不回退为永久删除。调用方负责前置校验与最终失败分类。
pub fn recycle_file(path: &std::path::Path) -> Result<(), PlatformError> {
    #[cfg(windows)]
    {
        windows::recycle::recycle_file(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(PlatformError::Unsupported(
            "当前平台暂不支持回收站".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(kind: VolumeKind, read_only: bool) -> VolumeInfo {
        VolumeInfo {
            mount_point: "X:".into(),
            label: String::new(),
            file_system: "NTFS".into(),
            total_bytes: 100,
            free_bytes: 50,
            kind,
            read_only,
        }
    }

    #[test]
    fn local_volumes_allow_cleanup_unless_read_only() {
        let fixed = volume(VolumeKind::Fixed, false);
        assert_eq!(fixed.cleanup_block(), None);
        assert!(fixed.allows_cleanup());

        let removable = volume(VolumeKind::Removable, false);
        assert_eq!(removable.cleanup_block(), None);

        // 写保护 U 盘：类型允许，但卷只读 → 整体禁用
        let write_protected = volume(VolumeKind::Removable, true);
        assert_eq!(
            write_protected.cleanup_block(),
            Some(CleanupBlock::ReadOnly)
        );
        assert!(!write_protected.allows_cleanup());

        let ro_fixed = volume(VolumeKind::Fixed, true);
        assert_eq!(ro_fixed.cleanup_block(), Some(CleanupBlock::ReadOnly));
    }

    #[test]
    fn blocked_kinds_report_their_own_reason() {
        let cases = [
            (VolumeKind::Network, CleanupBlock::Network),
            (VolumeKind::Optical, CleanupBlock::Optical),
            (VolumeKind::Virtual, CleanupBlock::Virtual),
            (VolumeKind::Unknown, CleanupBlock::Unknown),
        ];
        for (kind, block) in cases {
            let v = volume(kind, false);
            assert_eq!(v.cleanup_block(), Some(block), "{kind:?}");
            assert!(!kind.allows_cleanup(), "{kind:?}");
            assert!(!block.message().is_empty());
            assert!(
                block.message().contains("仅支持统计与浏览"),
                "原因文案要说明保留的能力: {}",
                block.message()
            );
        }
    }

    #[test]
    fn block_reason_prefers_kind_over_read_only() {
        // 网络盘即使带只读标志，文案仍应是"网络盘"而不是泛泛的"只读"
        let v = volume(VolumeKind::Network, true);
        assert_eq!(v.cleanup_block(), Some(CleanupBlock::Network));
    }
}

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
    /// 该卷类型是否允许执行清理操作（删除文件）。
    ///
    /// 对应 F7：只读介质、网络盘仅统计不清理。
    pub fn allows_cleanup(self) -> bool {
        matches!(self, VolumeKind::Fixed | VolumeKind::Removable)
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

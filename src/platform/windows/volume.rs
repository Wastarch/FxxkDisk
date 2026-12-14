//! 卷枚举与容量查询（对应功能点 A1、A8）。
//!
//! 使用 `GetLogicalDriveStringsW` 枚举盘符，再逐个查询卷信息与容量。
//! 全部为只读查询，不会修改任何系统状态。

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;

use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDriveStringsW, GetVolumeInformationW,
};

use crate::platform::{PlatformError, VolumeInfo, VolumeKind, VolumeProvider};

/// 单个盘符路径缓冲区长度。`C:\` 加 nul 终止符，留出余量。
const MAX_PATH_W: usize = 261;

/// 基于 Win32 API 的卷信息提供者。
#[derive(Debug, Default, Clone, Copy)]
pub struct WinVolumeProvider;

impl WinVolumeProvider {
    /// 创建提供者实例。无需持有任何系统句柄。
    pub const fn new() -> Self {
        Self
    }
}

impl VolumeProvider for WinVolumeProvider {
    fn list_volumes(&self) -> Result<Vec<VolumeInfo>, PlatformError> {
        query_volumes()
    }
}

/// 枚举所有已挂载卷。单个卷查询失败时跳过，不影响整体结果。
///
/// 这是有意的容错设计（对应 F1/F6）：一个损坏或已拔出的盘符
/// 不应导致整个概览页面空白。
pub fn query_volumes() -> Result<Vec<VolumeInfo>, PlatformError> {
    let drive_strings = logical_drive_strings()?;

    let mut volumes = Vec::with_capacity(drive_strings.len());
    for mount_point in drive_strings {
        // 光驱无介质、刚拔出的移动盘等情况会在这里失败，跳过即可
        if let Some(volume) = query_single_volume(&mount_point) {
            volumes.push(volume);
        }
    }
    Ok(volumes)
}

/// 调用 `GetLogicalDriveStringsW` 取得形如 `C:\` 的挂载点列表。
fn logical_drive_strings() -> Result<Vec<String>, PlatformError> {
    // 先取所需长度（不含 nul 终止符）
    let needed = unsafe { GetLogicalDriveStringsW(0, std::ptr::null_mut()) };
    if needed == 0 {
        return Err(PlatformError::Os {
            code: last_error(),
            message: "GetLogicalDriveStringsW 获取缓冲区长度失败".into(),
        });
    }

    // API 返回的长度不含结尾的额外 nul，实际缓冲需要 +1
    let mut buf = vec![0u16; needed as usize + 1];
    let written = unsafe { GetLogicalDriveStringsW(needed, buf.as_mut_ptr()) };
    if written == 0 {
        return Err(PlatformError::Os {
            code: last_error(),
            message: "GetLogicalDriveStringsW 读取盘符列表失败".into(),
        });
    }

    // 结果是多重 nul 结尾的字符串序列：C:\0D:\0\0
    let mut out = Vec::new();
    let mut start = 0usize;
    for (idx, &ch) in buf.iter().enumerate().take(written as usize + 1) {
        if ch == 0 {
            if idx > start {
                let slice = &buf[start..idx];
                out.push(OsString::from_wide(slice).to_string_lossy().into_owned());
            }
            start = idx + 1;
        }
    }
    Ok(out)
}

/// 查询单个挂载点的完整信息。任一步失败返回 `None`。
fn query_single_volume(mount_point: &str) -> Option<VolumeInfo> {
    let wide = to_wide(mount_point);

    // 卷类型：决定后续是否允许清理
    let drive_type = unsafe { GetDriveTypeW(wide.as_ptr()) };
    let kind = map_drive_type(drive_type);

    // 容量：总容量与可用容量
    let mut free_to_caller: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_to_caller,
            &mut total,
            &mut total_free,
        )
    };
    // 光驱无介质时必然失败，此时丢弃该卷
    if ok == 0 || total == 0 {
        return None;
    }

    // 卷标与文件系统：允许失败，失败时用空串占位
    let mut label_buf = vec![0u16; MAX_PATH_W];
    let mut fs_buf = vec![0u16; MAX_PATH_W];
    let mut serial: u32 = 0;
    let mut max_component: u32 = 0;
    let mut flags: u32 = 0;
    let info_ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            label_buf.as_mut_ptr(),
            MAX_PATH_W as u32,
            &mut serial,
            &mut max_component,
            &mut flags,
            fs_buf.as_mut_ptr(),
            MAX_PATH_W as u32,
        )
    };

    let (label, file_system, read_only) = if info_ok != 0 {
        (
            from_wide_nul(&label_buf),
            from_wide_nul(&fs_buf),
            // FILE_READ_ONLY_VOLUME = 0x0008_0000
            flags & 0x0008_0000 != 0,
        )
    } else {
        (String::new(), String::new(), false)
    };

    Some(VolumeInfo {
        // 去掉盘符末尾的反斜杠，界面显示更干净：`C:` 而非 `C:\`
        mount_point: mount_point.trim_end_matches('\\').to_string(),
        label,
        file_system,
        total_bytes: total,
        free_bytes: free_to_caller,
        kind,
        read_only,
    })
}

/// 把 Win32 的 `DRIVE_*` 常量映射为内部枚举。
fn map_drive_type(drive_type: u32) -> VolumeKind {
    match drive_type {
        DRIVE_FIXED => VolumeKind::Fixed,
        DRIVE_REMOVABLE => VolumeKind::Removable,
        DRIVE_REMOTE => VolumeKind::Network,
        DRIVE_CDROM => VolumeKind::Optical,
        DRIVE_RAMDISK => VolumeKind::Virtual,
        _ => VolumeKind::Unknown,
    }
}

// `windows-sys` 的 DRIVE_* 为 u32 常量，集中在此以免散落魔法数字
const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const DRIVE_REMOTE: u32 = 4;
const DRIVE_CDROM: u32 = 5;
const DRIVE_RAMDISK: u32 = 6;

/// 转为 nul 结尾的宽字符序列。
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 从含 nul 的宽字符缓冲区取出 Rust 字符串。
fn from_wide_nul(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// 读取当前线程的 LastError。
fn last_error() -> u32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_type_mapping_covers_all_known_kinds() {
        assert_eq!(map_drive_type(DRIVE_FIXED), VolumeKind::Fixed);
        assert_eq!(map_drive_type(DRIVE_REMOVABLE), VolumeKind::Removable);
        assert_eq!(map_drive_type(DRIVE_REMOTE), VolumeKind::Network);
        assert_eq!(map_drive_type(DRIVE_CDROM), VolumeKind::Optical);
        assert_eq!(map_drive_type(DRIVE_RAMDISK), VolumeKind::Virtual);
        // DRIVE_NO_ROOT_DIR = 1 / DRIVE_UNKNOWN = 0
        assert_eq!(map_drive_type(1), VolumeKind::Unknown);
        assert_eq!(map_drive_type(0), VolumeKind::Unknown);
    }

    #[test]
    fn enumerates_at_least_one_volume_on_windows() {
        // 任何正常运行的 Windows 至少有一个 C 盘
        let volumes = query_volumes().expect("枚举卷不应失败");
        assert!(!volumes.is_empty(), "至少应枚举到一个卷");
        assert!(
            volumes.iter().all(|v| v.total_bytes > 0),
            "所有返回的卷都应具有非零总容量"
        );
    }

    #[test]
    fn mount_point_has_no_trailing_backslash() {
        let volumes = query_volumes().expect("枚举卷不应失败");
        for v in &volumes {
            assert!(
                !v.mount_point.ends_with('\\') || v.mount_point.is_empty(),
                "挂载点不应以反斜杠结尾: {}",
                v.mount_point
            );
        }
    }

    #[test]
    fn used_and_free_sum_to_total() {
        let volumes = query_volumes().expect("枚举卷不应失败");
        for v in &volumes {
            assert_eq!(
                v.used_bytes() + v.free_bytes,
                v.total_bytes,
                "卷 {} 的已用+可用应等于总容量",
                v.mount_point
            );
        }
    }
}

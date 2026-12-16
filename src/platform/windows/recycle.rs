//! 回收站删除（对应功能点 D7 默认删除方式）。
//!
//! 走 `SHFileOperationW` + `FOF_ALLOWUNDO`，一次只处理一个普通文件：
//! 这样每个候选都能独立拿到返回码，失败可以按条目分类而不是整批静默失败。
//!
//! # 安全边界
//!
//! - 只接受普通文件，目录/符号链接由调用方或本模块拒绝
//! - 只允许本地固定卷 / 可移动卷；网络盘、光驱、RAM 盘直接拒绝，
//!   **不把回收失败回退成永久删除**
//! - 所有交互式 UI 标志都关闭（`FOF_SILENT | FOF_NOCONFIRMATION | FOF_NOERRORUI`），
//!   调用方拿到的是错误码而不是系统弹窗
//! - `SHFileOperationW` 返回 0 后再检查源路径是否确实消失，避免把"返回成功"
//!   直接当成删除成功

use std::io::ErrorKind;
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, Prefix};

use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
use windows_sys::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_NORECURSION, FOF_SILENT,
    SHFILEOPSTRUCTW, SHFileOperationW,
};

use crate::platform::PlatformError;

const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;

/// 把单个普通文件移入回收站。
///
/// 失败时返回结构化 [`PlatformError`]；不会尝试永久删除作为兜底。
pub fn recycle_file(path: &Path) -> Result<(), PlatformError> {
    if !path.is_absolute() {
        return Err(PlatformError::Unsupported(
            "回收站仅接受绝对路径".to_string(),
        ));
    }

    match std::fs::symlink_metadata(path) {
        Ok(md) => {
            let ft = md.file_type();
            if !ft.is_file() || ft.is_symlink() {
                return Err(PlatformError::Unsupported(
                    "仅普通文件支持移入回收站".to_string(),
                ));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(PlatformError::NotFound),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            return Err(PlatformError::AccessDenied);
        }
        Err(e) => {
            return Err(PlatformError::Os {
                code: e.raw_os_error().unwrap_or(0) as u32,
                message: format!("读取文件元数据失败: {e}"),
            });
        }
    }

    ensure_recyclable_volume(path)?;

    // SHFileOperationW 要求 pFrom 是双 NUL 结尾的宽字符缓冲区。
    let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
    if from.contains(&0) {
        return Err(PlatformError::Os {
            code: 0,
            message: "路径包含非法 NUL 字符".to_string(),
        });
    }
    from.push(0);
    from.push(0);

    // fFlags 是 u16，windows-sys 的 FOF_* 常量是 u32，这里集中截断一次。
    let flags =
        (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_NORECURSION | FOF_SILENT) as u16;

    let mut op = SHFILEOPSTRUCTW {
        hwnd: std::ptr::null_mut(),
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        pTo: std::ptr::null(),
        fFlags: flags,
        fAnyOperationsAborted: 0,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };

    let rc = unsafe { SHFileOperationW(&mut op) };
    if op.fAnyOperationsAborted != 0 {
        return Err(PlatformError::Os {
            code: 0x75,
            message: "回收站操作被中止".to_string(),
        });
    }
    if rc != 0 {
        let code = rc as u32;
        return Err(PlatformError::Os {
            code,
            message: shell_error_message(code),
        });
    }

    // 返回成功但源路径仍在：保守报错，不能当已移走。
    if path.exists() {
        return Err(PlatformError::Os {
            code: 0,
            message: "SHFileOperation 返回成功但源文件仍存在".to_string(),
        });
    }

    Ok(())
}

/// 卷类型是否允许回收站：只接受本地固定盘与可移动盘。
fn is_recyclable_drive_type(kind: u32) -> bool {
    matches!(kind, DRIVE_FIXED | DRIVE_REMOVABLE)
}

/// 取路径所属卷根（`C:\` 或 `\\server\share\`），用于 `GetDriveTypeW`。
fn volume_root(path: &Path) -> Option<String> {
    let first = path.components().next()?;
    let Component::Prefix(prefix) = first else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Some(format!("{}:\\", drive as char)),
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => Some(format!(
            r"\\{}\{}\",
            server.to_string_lossy(),
            share.to_string_lossy()
        )),
        _ => None,
    }
}

fn ensure_recyclable_volume(path: &Path) -> Result<(), PlatformError> {
    let root = volume_root(path).ok_or_else(|| {
        PlatformError::Unsupported("无法识别路径所属卷，不能移入回收站".to_string())
    })?;
    let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
    let drive_type = unsafe { GetDriveTypeW(wide.as_ptr()) };
    if is_recyclable_drive_type(drive_type) {
        Ok(())
    } else {
        Err(PlatformError::Unsupported(format!(
            "仅本地固定卷/可移动卷支持回收站（卷类型 {drive_type}）"
        )))
    }
}

/// 把 `SHFileOperationW` 返回码转成可读说明。
///
/// 数值来自 shellapi.h 的 `DE_*` / Win32 错误码；未知码保留十六进制，
/// 让调用方在失败明细里能看到原始信息。
fn shell_error_message(code: u32) -> String {
    match code {
        2 | 3 => "源文件不存在".to_string(),
        5 | 0x78 => "安全设置拒绝访问源文件".to_string(),
        32 => "文件正在被占用".to_string(),
        0x75 => "回收站操作被取消或中止".to_string(),
        0x79 => "源路径超过 MAX_PATH 限制".to_string(),
        0x7C => "源路径无效".to_string(),
        _ => format!("SHFileOperation 失败（错误码 0x{code:X}）"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_fixed_and_removable_drives_support_recycle() {
        assert!(is_recyclable_drive_type(DRIVE_FIXED));
        assert!(is_recyclable_drive_type(DRIVE_REMOVABLE));
        assert!(!is_recyclable_drive_type(4)); // DRIVE_REMOTE
        assert!(!is_recyclable_drive_type(5)); // DRIVE_CDROM
        assert!(!is_recyclable_drive_type(6)); // DRIVE_RAMDISK
        assert!(!is_recyclable_drive_type(0)); // DRIVE_UNKNOWN
    }

    #[test]
    fn volume_root_extracts_drive_and_unc_roots() {
        assert_eq!(
            volume_root(Path::new(r"C:\Temp\a.txt")).as_deref(),
            Some(r"C:\")
        );
        assert_eq!(
            volume_root(Path::new(r"\\server\share\dir\a.txt")).as_deref(),
            Some(r"\\server\share\")
        );
        assert_eq!(volume_root(Path::new(r"relative\a.txt")), None);
    }

    #[test]
    fn shell_errors_keep_unknown_code_visible() {
        assert_eq!(shell_error_message(5), "安全设置拒绝访问源文件");
        let msg = shell_error_message(0x402);
        assert!(msg.contains("0x402"), "未知错误码不能丢: {msg}");
    }

    #[test]
    fn relative_path_is_rejected() {
        let err = recycle_file(Path::new(r"relative\a.txt")).unwrap_err();
        assert!(matches!(err, PlatformError::Unsupported(_)), "{err:?}");
    }

    #[test]
    #[ignore = "会实际把一个临时文件移入回收站，需手动运行"]
    fn recycle_moves_temp_file_to_recycle_bin() {
        let dir = std::env::temp_dir().join(format!(
            "fxxk-recycle-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("discard-me.txt");
        std::fs::write(&file, b"recycle test").unwrap();

        recycle_file(&file).expect("SHFileOperation 应把临时文件移入回收站");
        assert!(!file.exists(), "移入回收站后原路径应消失");

        let _ = std::fs::remove_dir(&dir);
    }
}

//! 文件身份（NTFS File ID）查询（Phase 5：删除前二次校验）。
//!
//! 索引里记录的 `record` 是 MFT 记录号（低 48 位）。删除前用
//! `GetFileInformationByHandleEx(FileIdInfo)` 取同一路径的当前 File ID，
//! 再与索引记录比对：一致才说明「路径仍指向扫描时看到的那一个文件」，
//! 避免索引过期（文件被替换/复用记录号）导致误删别的文件。

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo,
    GetFileInformationByHandleEx, OPEN_EXISTING,
};

/// 文件引用号低 48 位为 record 号（与 ntfs-ng `FileReference` 一致）。
const RECORD_MASK: u64 = 0x0000_ffff_ffff_ffff;

/// 查询路径当前对应的文件记录号（MFT record number，低 48 位）。
///
/// 失败返回 Err（不存在、无权限、非 NTFS 等）—— 调用方应保守跳过删除。
pub fn file_record_id(path: &Path) -> Result<u64, String> {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: wide 以 nul 结尾；其余指针为 null / 合法常量。
    let handle: HANDLE = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(format!("打开文件失败: {}", std::io::Error::last_os_error()));
    }
    struct Guard(HANDLE);
    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: 句柄由 CreateFileW 返回且只关闭一次。
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    let _guard = Guard(handle);

    let mut info = FILE_ID_INFO::default();
    // SAFETY: info 缓冲区大小与结构一致；FileIdInfo 是合法的信息类。
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            &mut info as *mut _ as *mut c_void,
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(format!(
            "GetFileInformationByHandleEx 失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    // FILE_ID_128 的前 8 字节（小端）即 FileReferenceNumber：
    // 低 48 位 record 号，高 16 位 sequence。
    let low = u64::from_le_bytes(info.FileId.Identifier[0..8].try_into().unwrap_or([0u8; 8]));
    Ok(low & RECORD_MASK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_file_yields_same_record_id() {
        let dir = std::env::temp_dir().join(format!("fxxk-fileid-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        std::fs::write(&a, b"hello").unwrap();

        let id1 = file_record_id(&a).expect("应能取到文件 ID");
        let id2 = file_record_id(&a).expect("重复查询应一致");
        assert_eq!(id1, id2);
        assert!(id1 > 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_path_returns_err() {
        let missing = std::env::temp_dir().join("fxxk-fileid-does-not-exist-xyz");
        assert!(file_record_id(&missing).is_err());
    }
}

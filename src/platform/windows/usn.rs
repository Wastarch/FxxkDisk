//! USN Journal 查询与读取封装（Phase 3B）。
//!
//! - `query_journal`：当前 JournalID / FirstUsn / NextUsn，判断索引游标是否仍有效。
//! - `volume_serial`：卷序列号，索引文件的身份标识。
//! - `read_changes`：从指定 USN 起读取变更记录（`FSCTL_READ_USN_JOURNAL`，V2 记录）。
//!
//! # 权限
//!
//! 这些 IOCTL 都需要管理员权限（与 MFT 直读一致）。失败时返回 Err，
//! 调用方回退全量 MFT 重扫，不影响功能正确性。

use std::ffi::c_void;

use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetVolumeInformationW, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

const FSCTL_QUERY_USN_JOURNAL: u32 = 590_068;
const FSCTL_READ_USN_JOURNAL: u32 = 590_011;

/// 文件引用号（FRN）中 record 号的掩码（低 48 位），与 `ntfs_ng::FileReference` 一致。
const FRN_RECORD_MASK: u64 = 0x0000_ffff_ffff_ffff;

/// `USN_JOURNAL_DATA`（字段顺序与 WDK 一致）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UsnJournalData {
    journal_id: u64,
    first_usn: i64,
    next_usn: i64,
    lowest_valid_usn: i64,
    max_usn: i64,
    maximum_size: u64,
    allocation_delta: u64,
    min_major: u16,
    max_major: u16,
}

/// `READ_USN_JOURNAL_DATA_V1`（min/max major version 控制返回记录版本）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ReadUsnJournalData {
    start_usn: i64,
    reason_mask: u32,
    return_only_on_close: u32,
    timeout: u64,
    bytes_to_wait_for: u64,
    journal_id: u64,
    min_major: u16,
    max_major: u16,
}

/// USN journal 的当前状态快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsnJournalState {
    /// 日志唯一标识。变化 ⇒ 日志被删除重建，索引必须失效。
    pub journal_id: u64,
    /// 当前最旧的 USN。若 > 保存的游标 ⇒ 日志回绕，索引失效。
    pub first_usn: i64,
    /// 下一个将被分配的 USN。与保存值相等 ⇒ 无变更。
    pub next_usn: i64,
}

/// 一条 USN 变更记录（V2，只保留重放需要的字段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsnChange {
    /// 文件的 MFT record 号（48 位）。
    pub record: u64,
    /// 父目录 record 号（48 位）。
    pub parent_record: u64,
    /// 变更原因位掩码（`USN_REASON_*`）。
    pub reason: u32,
}

fn open_volume(drive: char) -> Result<windows_sys::Win32::Foundation::HANDLE, String> {
    let path: Vec<u16> = format!(r"\\.\{drive}:")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: path 以 nul 结尾；其余指针参数为 null 合法。
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(format!(
            "打开卷设备失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(handle)
}

struct Guard(windows_sys::Win32::Foundation::HANDLE);
impl Drop for Guard {
    fn drop(&mut self) {
        // SAFETY: 句柄由 CreateFileW 返回且只关闭一次。
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// 取卷序列号，用作缓存文件的身份标识（换盘/格式化后必然不同）。
///
/// 失败返回 Err —— 调用方据此禁用缓存，退化为纯 MFT 扫描。
pub fn volume_serial(drive: char) -> Result<u64, String> {
    let path: Vec<u16> = format!("{drive}:\\")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut serial = 0u32;
    // SAFETY: 只关心 serial，其余 buffer 指针传 null、大小传 0 合法；
    // path 以 nul 结尾。
    let ok = unsafe {
        GetVolumeInformationW(
            path.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return Err(format!(
            "取卷序列号失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(u64::from(serial))
}

/// 查询指定卷的 USN journal 状态。
///
/// `drive` 为盘符（如 `C`）。失败原因包括：非管理员、卷非 NTFS、
/// journal 未启用 —— 调用方统一按「索引不可用，回退全量」处理。
pub fn query_journal(drive: char) -> Result<UsnJournalState, String> {
    let handle = open_volume(drive)?;
    let _guard = Guard(handle);

    let mut data = UsnJournalData::default();
    let mut bytes_returned = 0u32;
    // SAFETY: data 是合法的 UsnJournalData 缓冲区，大小与结构一致；
    // 无输入缓冲；bytes_returned 有效；不需要 overlapped。
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_QUERY_USN_JOURNAL,
            std::ptr::null(),
            0,
            &mut data as *mut _ as *mut c_void,
            std::mem::size_of::<UsnJournalData>() as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(format!(
            "FSCTL_QUERY_USN_JOURNAL 失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    // 不同 Windows 版本返回长度可能不同（老版无 min/max 字段），
    // 至少需覆盖 UsnJournalID/FirstUsn/NextUsn 这 24 字节。
    if (bytes_returned as usize) < 24 {
        return Err(format!("USN journal 数据长度异常: {bytes_returned}"));
    }

    Ok(UsnJournalState {
        journal_id: data.journal_id,
        first_usn: data.first_usn,
        next_usn: data.next_usn,
    })
}

/// 从 `start_usn` 起读取变更记录，最多返回 `limit` 条。
///
/// 返回 `(changes, last_usn)`：`last_usn` 是本次已读到的游标位置，
/// 下次应从它继续。只请求 V2 记录（min/max major = 2）。
pub fn read_changes(
    drive: char,
    journal_id: u64,
    start_usn: i64,
    limit: usize,
) -> Result<(Vec<UsnChange>, i64), String> {
    let handle = open_volume(drive)?;
    let _guard = Guard(handle);

    let mut buf = vec![0u8; 1 << 20]; // 1 MiB 输出缓冲
    let mut out: Vec<UsnChange> = Vec::new();
    let mut cursor = start_usn;

    // 一轮 IOCTL 可能装不下全部记录，循环推进游标；次数上限防御死循环。
    for _ in 0..4096 {
        let input = ReadUsnJournalData {
            start_usn: cursor,
            reason_mask: 0xFFFF_FFFF,
            return_only_on_close: 0,
            timeout: 0,
            bytes_to_wait_for: 0,
            journal_id,
            min_major: 2,
            max_major: 2,
        };
        let mut returned = 0u32;
        // SAFETY: input 尺寸与结构一致；buf 是大小正确的可写缓冲区。
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_READ_USN_JOURNAL,
                &input as *const _ as *const c_void,
                std::mem::size_of::<ReadUsnJournalData>() as u32,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(format!(
                "FSCTL_READ_USN_JOURNAL 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let returned = returned as usize;
        if returned < 8 {
            break;
        }
        // 输出缓冲前 8 字节是「下一条记录的 USN」
        let next_usn = i64::from_le_bytes(buf[0..8].try_into().unwrap());

        let mut off = 8usize;
        let mut parsed = 0usize;
        while off + 60 <= returned {
            let len = u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
            if len < 60 || off + len > returned {
                return Err("USN 记录长度异常".into());
            }
            let major = u16::from_le_bytes(buf[off + 4..off + 6].try_into().unwrap());
            if major != 2 {
                return Err(format!("不支持的 USN 记录版本: {major}"));
            }
            let frn = u64::from_le_bytes(buf[off + 8..off + 16].try_into().unwrap());
            let pfrn = u64::from_le_bytes(buf[off + 16..off + 24].try_into().unwrap());
            let reason = u32::from_le_bytes(buf[off + 40..off + 44].try_into().unwrap());
            out.push(UsnChange {
                record: frn & FRN_RECORD_MASK,
                parent_record: pfrn & FRN_RECORD_MASK,
                reason,
            });
            if out.len() > limit {
                return Err(format!("USN 变更记录超过上限 {limit}"));
            }
            parsed += 1;
            off += len;
        }

        if parsed == 0 && next_usn <= cursor {
            break;
        }
        cursor = next_usn;
        if parsed == 0 {
            break;
        }
    }

    Ok((out, cursor))
}

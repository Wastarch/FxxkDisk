//! 存储介质类型检测（Phase 4）。
//!
//! 为 MFT 并行扫描选择 I/O 参数：NVMe / SSD 可以高并发 + 大块读，
//! HDD 则要限制并发（并发读 = 随机寻道风暴，比串行更慢）。
//!
//! 使用 `IOCTL_STORAGE_QUERY_PROPERTY`：
//! - `StorageDeviceProperty` (0) → 结构第 28 字节起是 `BusType`（17 = NVMe）
//! - `StorageDeviceSeekPenaltyProperty` (7) → 第 8 字节 `IncursSeekPenalty`
//!   （HDD = true，SSD/NVMe = false）
//!
//! 任一查询失败返回 [`MediaKind::Unknown`]，调用方使用通用默认参数。

use std::ffi::c_void;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

/// `IOCTL_STORAGE_QUERY_PROPERTY`：CTL_CODE(0x2D, 0x0500, METHOD_BUFFERED, FILE_ANY_ACCESS)
const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
const STORAGE_DEVICE_PROPERTY: u32 = 0;
const STORAGE_DEVICE_SEEK_PENALTY_PROPERTY: u32 = 7;
/// `STORAGE_BUS_TYPE` 的 `BusTypeNvme`。
const BUS_TYPE_NVME: u32 = 17;
/// `STORAGE_DEVICE_DESCRIPTOR` 里 `BusType` 字段的偏移。
const BUS_TYPE_OFFSET: usize = 28;

/// 存储介质类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    /// NVMe SSD
    Nvme,
    /// SATA/SAS 等非 NVMe SSD
    Ssd,
    /// 机械硬盘：随机读有寻道代价
    Hdd,
    /// 无法判断
    Unknown,
}

impl MediaKind {
    pub fn label(self) -> &'static str {
        match self {
            MediaKind::Nvme => "NVMe",
            MediaKind::Ssd => "SSD",
            MediaKind::Hdd => "HDD",
            MediaKind::Unknown => "未知介质",
        }
    }

    /// 该介质下 MFT 扫描的默认并发线程数（env / 配置可覆盖）。
    pub fn mft_threads(self, configured: usize) -> usize {
        let c = configured.max(1);
        match self {
            // NVMe / SSD：并发读收益明显，沿用配置（实测 8 与 16 持平）
            MediaKind::Nvme => c,
            MediaKind::Ssd => c.min(8),
            // HDD：并发越高寻道越碎，压到 4 以内
            MediaKind::Hdd => c.min(4),
            MediaKind::Unknown => c,
        }
    }

    /// 该介质下 MFT 扫描的默认块大小。
    pub fn mft_chunk_bytes(self) -> usize {
        match self {
            MediaKind::Nvme => 4 * 1024 * 1024,
            MediaKind::Ssd => 4 * 1024 * 1024,
            // HDD：小块降低跨 extent 大读的寻道浪费
            MediaKind::Hdd => 1024 * 1024,
            MediaKind::Unknown => 4 * 1024 * 1024,
        }
    }
}

/// 查询一次 `IOCTL_STORAGE_QUERY_PROPERTY`，成功返回写入的字节数。
fn query(drive: char, property_id: u32, out: &mut [u8]) -> Option<usize> {
    let path: Vec<u16> = format!(r"\\.\{drive}:")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: path 以 nul 结尾；其余指针为 null 合法。
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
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

    // STORAGE_PROPERTY_QUERY：PropertyId u32 + QueryType u32(=PropertyStandardQuery 0) + 1 字节参数，补齐 12
    let mut input = [0u8; 12];
    input[0..4].copy_from_slice(&property_id.to_le_bytes());
    let mut returned = 0u32;
    // SAFETY: input 长度与结构对齐；out 是可写缓冲区。
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            input.as_ptr() as *const c_void,
            input.len() as u32,
            out.as_mut_ptr() as *mut c_void,
            out.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    (ok != 0 && returned > 0).then_some(returned as usize)
}

/// 探测卷所在物理介质的类型。纯只读查询；失败返回 [`MediaKind::Unknown`]。
pub fn detect_media(drive: char) -> MediaKind {
    // BusType（STORAGE_DEVICE_DESCRIPTOR）
    let mut dev_desc = [0u8; 512];
    let bus_type = query(drive, STORAGE_DEVICE_PROPERTY, &mut dev_desc)
        .filter(|&n| n >= BUS_TYPE_OFFSET + 4)
        .map(|_| {
            u32::from_le_bytes(
                dev_desc[BUS_TYPE_OFFSET..BUS_TYPE_OFFSET + 4]
                    .try_into()
                    .unwrap_or([0; 4]),
            )
        });

    if bus_type == Some(BUS_TYPE_NVME) {
        return MediaKind::Nvme;
    }

    // IncursSeekPenalty（DEVICE_SEEK_PENALTY_DESCRIPTOR：Version u32, Size u32, 标志 u8）
    let mut seek_desc = [0u8; 32];
    let seek_penalty = query(drive, STORAGE_DEVICE_SEEK_PENALTY_PROPERTY, &mut seek_desc)
        .filter(|&n| n >= 12)
        .map(|_| seek_desc[8] != 0);

    match (seek_penalty, bus_type) {
        (Some(true), _) => MediaKind::Hdd,
        (Some(false), _) => MediaKind::Ssd,
        (None, Some(_)) => MediaKind::Unknown,
        (None, None) => MediaKind::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_respect_media_capabilities() {
        assert_eq!(MediaKind::Nvme.mft_chunk_bytes(), 4 * 1024 * 1024);
        assert_eq!(MediaKind::Ssd.mft_chunk_bytes(), 4 * 1024 * 1024);
        assert_eq!(MediaKind::Hdd.mft_chunk_bytes(), 1024 * 1024);

        assert_eq!(MediaKind::Nvme.mft_threads(8), 8);
        assert_eq!(MediaKind::Ssd.mft_threads(16), 8);
        assert_eq!(
            MediaKind::Hdd.mft_threads(16),
            4,
            "HDD 必须限制并发防寻道风暴"
        );
        assert_eq!(MediaKind::Hdd.mft_threads(2), 2);
        assert_eq!(MediaKind::Unknown.mft_threads(8), 8);
    }

    #[test]
    fn labels_are_nonempty() {
        for k in [
            MediaKind::Nvme,
            MediaKind::Ssd,
            MediaKind::Hdd,
            MediaKind::Unknown,
        ] {
            assert!(!k.label().is_empty());
        }
    }
}

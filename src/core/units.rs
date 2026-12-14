//! 字节与容量单位换算、显示格式化。
//!
//! 统一整个项目的容量展示口径，避免各视图各写一套、出现 1024/1000 混用。

/// 单位进制：十进制（KB=1000）或二进制（KiB=1024）。
///
/// 磁盘厂商与 Windows 资源管理器口径不一致是这个工具常见的困惑来源，
/// 因此显式区分，由调用方决定使用哪一套。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base {
    /// 1000 进制，单位后缀 KB / MB / GB / TB
    Decimal,
    /// 1024 进制，单位后缀 KiB / MiB / GiB / TiB
    Binary,
}

impl Base {
    #[inline]
    fn step(self) -> f64 {
        match self {
            Base::Decimal => 1000.0,
            Base::Binary => 1024.0,
        }
    }

    const fn suffixes(self) -> [&'static str; 5] {
        match self {
            Base::Decimal => ["B", "KB", "MB", "GB", "TB"],
            Base::Binary => ["B", "KiB", "MiB", "GiB", "TiB"],
        }
    }
}

/// 把字节数格式化为带单位的可读字符串，保留两位小数并去掉多余的尾零。
///
/// 小于 1 KiB/KB 时直接显示整数字节，不做小数化处理。
///
/// # 示例
/// ```
/// use fxxk_disk::core::units::{format_size, Base};
///
/// assert_eq!(format_size(0, Base::Binary), "0 B");
/// assert_eq!(format_size(512, Base::Binary), "512 B");
/// assert_eq!(format_size(1536, Base::Binary), "1.5 KiB");
/// ```
pub fn format_size(bytes: u64, base: Base) -> String {
    let step = base.step();
    let suffixes = base.suffixes();

    if (bytes as f64) < step {
        return format!("{bytes} B");
    }

    let mut value = bytes as f64;
    let mut idx = 0usize;
    while value >= step && idx < suffixes.len() - 1 {
        value /= step;
        idx += 1;
    }

    // 先保留两位，再去掉尾零与孤立的小数点，保证 "1.50 GiB" 显示为 "1.5 GiB"
    let mut text = format!("{value:.2}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }

    format!("{text} {}", suffixes[idx])
}

/// 计算使用率百分比，范围 `0.0..=100.0`。
///
/// 总容量为 0 时返回 0.0，避免除零 panic。
pub fn usage_percent(used: u64, total: u64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    // 先转 f64 再除，防止 used * 100 在超大容量下溢出 u64
    (used as f64 / total as f64) * 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_and_bytes_below_unit() {
        assert_eq!(format_size(0, Base::Binary), "0 B");
        assert_eq!(format_size(1, Base::Binary), "1 B");
        assert_eq!(format_size(1023, Base::Binary), "1023 B");
        assert_eq!(format_size(999, Base::Decimal), "999 B");
    }

    #[test]
    fn exact_unit_boundaries() {
        assert_eq!(format_size(1024, Base::Binary), "1 KiB");
        assert_eq!(format_size(1024 * 1024, Base::Binary), "1 MiB");
        assert_eq!(format_size(1024 * 1024 * 1024, Base::Binary), "1 GiB");
        assert_eq!(format_size(1000, Base::Decimal), "1 KB");
    }

    #[test]
    fn fractional_values_trim_trailing_zeros() {
        assert_eq!(format_size(1536, Base::Binary), "1.5 KiB");
        // 1.25 GiB 应保留两位有效小数
        assert_eq!(
            format_size(1024 * 1024 * 1024 + 256 * 1024 * 1024, Base::Binary),
            "1.25 GiB"
        );
        // 恰好整值不应输出 "2.00"
        assert_eq!(format_size(2 * 1024 * 1024, Base::Binary), "2 MiB");
    }

    #[test]
    fn decimal_and_binary_differ_as_expected() {
        // 同一字节数在两种进制下应落在不同量级，这是磁盘容量"缩水"的来源
        let bytes = 500_000_000u64;
        assert_eq!(format_size(bytes, Base::Decimal), "500 MB");
        assert_eq!(format_size(bytes, Base::Binary), "476.84 MiB");
    }

    #[test]
    fn does_not_exceed_largest_suffix() {
        // 10 TiB 仍在范围内，不应越界索引
        let huge = 10u64 * 1024 * 1024 * 1024 * 1024;
        assert_eq!(format_size(huge, Base::Binary), "10 TiB");
    }

    #[test]
    fn usage_percent_handles_edge_cases() {
        assert_eq!(usage_percent(0, 0), 0.0);
        assert_eq!(usage_percent(50, 100), 50.0);
        assert_eq!(usage_percent(100, 100), 100.0);
        assert!((usage_percent(1, 3) - 33.333_333).abs() < 1e-5);
    }

    #[test]
    fn usage_percent_no_overflow_on_large_volumes() {
        // 20 TB 卷的场景，先乘后除在极端值下会溢出，这里验证实现安全
        let total = 20u64 * 1024 * 1024 * 1024 * 1024;
        let pct = usage_percent(total, total);
        assert!((pct - 100.0).abs() < f64::EPSILON);
    }
}

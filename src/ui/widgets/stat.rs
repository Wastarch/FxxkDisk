//! 指标块与数字格式化。
//!
//! 扫描页、结果页、排行榜都要展示「标签在上、数值在下」的等宽数字块，
//! 抽到一处避免三个视图各写一遍（数值一律等宽，tokens.md `font.mono` 约定）。

use gpui_kit::*;

use crate::core::units::{Base, format_size};

/// 小统计块：上面标签，下面数值（数值等宽字体）。
pub fn stat_block(label: &str, value: &str, mono_family: &str) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_0p5()
        .child(div().text_xs().opacity(0.6).child(label.to_string()))
        .child(
            div()
                .text_base()
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono_family.to_string())
                .child(value.to_string()),
        )
}

/// 容量数值块：内部直接走 `format_size`，省去调用方重复包一层。
pub fn size_block(label: &str, bytes: u64, mono_family: &str) -> Div {
    stat_block(label, &format_size(bytes, Base::Decimal), mono_family)
}

/// 千分位数字。
pub fn format_count(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*ch as char);
    }
    out
}

/// 计数块：`stat_block` + 千分位的快捷方式。
pub fn count_block(label: &str, n: u64, mono_family: &str) -> Div {
    stat_block(label, &format_count(n), mono_family)
}

#[cfg(test)]
mod tests {
    // 刻意只导入被测函数，不用 `use super::*` ——
    // 后者会把整个 UI 模块的宏与 GPUI 类型都带入 #[test] 展开，
    // 触发 `recursion limit reached while expanding #[test]`。
    use super::format_count;

    #[test]
    fn format_count_adds_separators() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1000), "1,000");
        assert_eq!(format_count(1000672), "1,000,672");
    }
}

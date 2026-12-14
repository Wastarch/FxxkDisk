//! 容量可视化部件（对应功能点 A2）。
//!
//! 两个部件：
//! - [`CapacityBar`]：单分区的已用/可用容量条
//! - [`UsageRing`]：全局使用率环形图（用 `PathBuilder` 画真实弧线）
//!
//! 配色全部取自语义化主题 token，不硬编码色值，保证明暗主题下都可读。

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;

use crate::core::units::{Base, format_size};
use crate::platform::VolumeKind;

/// 使用率警示阈值：90% 危险，80% 注意。
///
/// 这两个数字来自 Windows 上容量紧张的常见经验值 ——
/// 系统盘超过 90% 后更新与临时文件写入常出问题。
pub const USAGE_DANGER: f64 = 90.0;
pub const USAGE_WARN: f64 = 80.0;

/// 按使用率返回填充色（用于容量条、环形图）。
///
/// 正常区间应传 `theme.chart_2` 而不是 `theme.accent`：
/// gpui-component 的 `accent` 沿用 shadcn 语义，是「浅色高亮背景」
/// （Default Light 下为 neutral-100，接近白色），
/// 拿它当填充色在白底上几乎不可见 —— 这个坑实测踩过一次。
pub fn usage_color(percent: f64, normal: Hsla, warning: Hsla, danger: Hsla) -> Hsla {
    if percent >= USAGE_DANGER {
        danger
    } else if percent >= USAGE_WARN {
        warning
    } else {
        normal
    }
}

/// 按使用率返回**文字**用色。
///
/// 与填充色分开：浅色主题下 `accent` 作为文字对比度不足，
/// 实测 79.5% 那行几乎看不见。文字一律加深一档。
pub fn usage_text_color(percent: f64, warning: Hsla, danger: Hsla, foreground: Hsla) -> Hsla {
    if percent >= USAGE_DANGER {
        danger
    } else if percent >= USAGE_WARN {
        warning
    } else {
        // 正常区间用前景色：语义上不构成告警，也不必强调
        foreground
    }
}

/// 单分区容量条。
///
/// 需要 `derive(IntoElement)`：`RenderOnce` 本身不自动实现
/// `IntoElement`，这是 GPUI 组件库的固定写法。
#[derive(IntoElement)]
pub struct CapacityBar {
    used: u64,
    total: u64,
    height: f32,
}

impl CapacityBar {
    pub fn new(used: u64, total: u64) -> Self {
        Self {
            used,
            total,
            height: 6.0,
        }
    }

    pub fn height(mut self, h: f32) -> Self {
        self.height = h;
        self
    }

    /// 当前使用率（0~100）。总量为 0 时返回 0，避免除零。
    pub fn percent(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.used as f64 / self.total as f64 * 100.0).clamp(0.0, 100.0)
        }
    }
}

impl RenderOnce for CapacityBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let percent = self.percent();
        let fill = usage_color(percent, theme.chart_2, theme.warning, theme.danger);
        let track_color = theme.border;
        let h = self.height;

        // 用 flex_grow 做比例分配，而不是 canvas 或 relative 宽度。
        //
        // 踩过的两个坑：
        // 1. `relative(%)` 宽度需要父容器宽度已解析，在 flex 嵌套场景下实测为 0
        // 2. `canvas` 在 flex 子项里拿不到确定高度，`size_full()` 退化为 0，画不出来
        //
        // flex_grow 由布局引擎按剩余空间比例分配，不依赖预先知道像素宽，
        // 且外层容器只需固定高度即可稳定工作。
        let used_part = (percent as f32).max(0.0);
        let free_part = (100.0 - used_part).max(0.0);

        div()
            .w_full()
            .h(px(h))
            .flex()
            .rounded_full()
            .bg(track_color)
            .overflow_hidden()
            .child(
                div()
                    .h_full()
                    .bg(fill)
                    .flex_grow(used_part)
                    // 极低使用率时仍要看得见一点，纯 0 会让用户以为没占用
                    .min_w(px(if percent > 0.0 { 2.0 } else { 0.0 })),
            )
            .child(div().h_full().flex_grow(free_part))
    }
}

/// 使用率环形图。
///
/// 用 `PathBuilder` 画真实圆弧，而不是用 div 拼色块 ——
/// 圆环的比例与圆角精度要求高，色块拼接在任意百分比下都会有偏差。
#[derive(IntoElement)]
pub struct UsageRing {
    percent: f64,
    size: f32,
    thickness: f32,
}

impl UsageRing {
    pub fn new(percent: f64) -> Self {
        Self {
            percent: percent.clamp(0.0, 100.0),
            size: 110.0,
            thickness: 9.0,
        }
    }

    pub fn size(mut self, s: f32) -> Self {
        self.size = s;
        self
    }

    pub fn thickness(mut self, t: f32) -> Self {
        self.thickness = t;
        self
    }
}

impl RenderOnce for UsageRing {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        // 用 chart_2 而非 accent：accent 在浅色主题下接近白色，不可见
        let color = usage_color(self.percent, theme.chart_2, theme.warning, theme.danger);
        let track = theme.border;
        let text_color = theme.foreground;
        let percent = self.percent;
        let size_px = self.size;
        let thickness = self.thickness;

        div()
            .relative()
            .size(px(size_px))
            .flex()
            .items_center()
            .justify_center()
            // 两层 canvas：底层轨道环，上层进度弧
            .child(
                canvas(
                    move |_bounds, _window, _cx| {},
                    move |bounds, _state, window, _cx| {
                        let center = bounds.center();
                        let side = f32::from(bounds.size.width.min(bounds.size.height));
                        let radius = side / 2.0 - thickness / 2.0;
                        if radius <= 0.5 {
                            return;
                        }

                        // Pixels 是 newtype，几何运算一律先转 f32 再用 px() 包回，
                        // 直接与裸 f32 相加会类型不匹配。
                        let cx_f = f32::from(center.x);
                        let cy_f = f32::from(center.y);

                        // 完整圆环：两段半圆弧拼成
                        let mut builder = PathBuilder::stroke(px(thickness));
                        builder.move_to(point(px(cx_f + radius), px(cy_f)));
                        // 上半圆
                        builder.arc_to(
                            point(px(radius), px(radius)),
                            px(0.0),
                            false,
                            true,
                            point(px(cx_f - radius), px(cy_f)),
                        );
                        // 下半圆
                        builder.arc_to(
                            point(px(radius), px(radius)),
                            px(0.0),
                            false,
                            true,
                            point(px(cx_f + radius), px(cy_f)),
                        );

                        if let Ok(path) = builder.build() {
                            window.paint_path(path, track);
                        }
                    },
                )
                .size(px(size_px)),
            )
            .child(
                canvas(
                    move |_bounds, _window, _cx| {},
                    move |bounds, _state, window, _cx| {
                        if percent <= 0.05 {
                            return;
                        }
                        let center = bounds.center();
                        let side = f32::from(bounds.size.width.min(bounds.size.height));
                        let radius = side / 2.0 - thickness / 2.0;
                        if radius <= 0.5 {
                            return;
                        }

                        let cx_f = f32::from(center.x);
                        let cy_f = f32::from(center.y);

                        // 从 12 点方向顺时针扫过 percent% 的角度
                        let start_angle = -std::f32::consts::FRAC_PI_2;
                        let sweep = (percent as f32 / 100.0) * std::f32::consts::TAU;
                        let end_angle = start_angle + sweep;

                        let start = point(
                            px(cx_f + radius * start_angle.cos()),
                            px(cy_f + radius * start_angle.sin()),
                        );
                        let end = point(
                            px(cx_f + radius * end_angle.cos()),
                            px(cy_f + radius * end_angle.sin()),
                        );

                        let mut builder = PathBuilder::stroke(px(thickness));
                        builder.move_to(start);
                        // sweep 超过 180° 时必须置 large_arc，否则会画成劣弧
                        builder.arc_to(
                            point(px(radius), px(radius)),
                            px(0.0),
                            sweep > std::f32::consts::PI,
                            true,
                            end,
                        );

                        if let Ok(path) = builder.build() {
                            window.paint_path(path, color);
                        }
                    },
                )
                .size(px(size_px)),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_size(px(size_px * 0.2))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(text_color)
                            .child(format!("{percent:.0}%")),
                    ),
            )
    }
}

/// 卷类型的显示名。
pub fn volume_kind_label(kind: VolumeKind) -> &'static str {
    match kind {
        VolumeKind::Fixed => "本地磁盘",
        VolumeKind::Removable => "可移动磁盘",
        VolumeKind::Network => "网络驱动器",
        VolumeKind::Optical => "光盘驱动器",
        VolumeKind::Virtual => "虚拟磁盘",
        VolumeKind::Unknown => "未知类型",
    }
}

/// 容量摘要文本，如 "120.5 GB 已用 · 345.3 GB 可用"。
pub fn capacity_summary(used: u64, free: u64, total: u64) -> String {
    format!(
        "{} 已用 · {} 可用 / 共 {}",
        format_size(used, Base::Decimal),
        format_size(free, Base::Decimal),
        format_size(total, Base::Decimal)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_color_thresholds() {
        let accent = hsla(0.5, 1.0, 0.5, 1.0);
        let warning = hsla(0.1, 1.0, 0.5, 1.0);
        let danger = hsla(0.0, 1.0, 0.5, 1.0);

        assert_eq!(usage_color(50.0, accent, warning, danger), accent);
        assert_eq!(usage_color(85.0, accent, warning, danger), warning);
        assert_eq!(usage_color(95.0, accent, warning, danger), danger);
        // 边界
        assert_eq!(usage_color(80.0, accent, warning, danger), warning);
        assert_eq!(usage_color(90.0, accent, warning, danger), danger);
        assert_eq!(usage_color(79.9, accent, warning, danger), accent);
    }

    #[test]
    fn capacity_bar_percent_handles_edge_cases() {
        assert_eq!(CapacityBar::new(0, 0).percent(), 0.0, "总量 0 不应除零");
        assert_eq!(CapacityBar::new(50, 100).percent(), 50.0);
        assert_eq!(CapacityBar::new(200, 100).percent(), 100.0, "应钳制到 100");
    }

    #[test]
    fn volume_kind_labels_nonempty() {
        for k in [
            VolumeKind::Fixed,
            VolumeKind::Removable,
            VolumeKind::Network,
            VolumeKind::Optical,
            VolumeKind::Virtual,
            VolumeKind::Unknown,
        ] {
            assert!(!volume_kind_label(k).is_empty());
        }
    }

    #[test]
    fn capacity_summary_contains_all_parts() {
        let s = capacity_summary(
            100 * 1024 * 1024 * 1024,
            50 * 1024 * 1024 * 1024,
            150 * 1024 * 1024 * 1024,
        );
        assert!(s.contains("已用"));
        assert!(s.contains("可用"));
        assert!(s.contains("共"));
    }
}

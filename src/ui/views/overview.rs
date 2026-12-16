//! 总览页（T1）：分区卡片 + 全局环形图 + 扫描入口。
//!
//! R1 已确认：**单击分区卡片即开始扫描该盘**，没有「选中 → 按钮」两步。
//! 卡片因此身兼「信息展示」与「主行动」两职，视觉上用 hover 主色边框提示可点击。

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::*;

use crate::core::units::{Base, format_size};
use crate::platform::VolumeInfo;
use crate::platform::VolumeKind;
use crate::ui::app::AppShell;
use crate::ui::session::Session;
use crate::ui::widgets::{
    CapacityBar, ElementWhenExt as _, UsageRing, capacity_summary, usage_text_color,
    volume_kind_label,
};

/// 渲染总览页。
pub fn render(session: &Session, cx: &mut Context<AppShell>) -> AnyElement {
    let theme = cx.theme();
    let muted = theme.muted_foreground;

    if let Some(err) = &session.volume_error {
        return div()
            .p_6()
            .child(format!("无法读取分区信息：{err}"))
            .into_any_element();
    }

    // 汇总所有本地固定盘的使用率，用于顶部环形图（A2）
    let (total_used, total_size) = session
        .volumes
        .iter()
        .filter(|v| v.kind == VolumeKind::Fixed)
        .fold((0u64, 0u64), |(u, t), v| {
            (u + v.used_bytes(), t + v.total_bytes)
        });
    let overall = if total_size == 0 {
        0.0
    } else {
        total_used as f64 / total_size as f64 * 100.0
    };

    let cards: Vec<AnyElement> = session
        .volumes
        .iter()
        .enumerate()
        .map(|(i, v)| volume_card(i, v, cx).into_any_element())
        .collect();

    div()
        .flex()
        .flex_col()
        .size_full()
        .p_6()
        .gap_5()
        .child(
            // 本节操作条：扫描相关设置放这里，不占全局顶栏
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("分区总览"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("单击任一分区卡片即开始扫描该盘"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        // 隐藏/系统文件开关（A7）
                        .child(
                            Checkbox::new("include-system")
                                .label("显示系统文件")
                                .checked(session.include_system)
                                .on_change(cx.listener(|shell, v: &bool, _, cx| {
                                    shell.set_include_system(*v, cx);
                                })),
                        )
                        .child(
                            Button::new("refresh").label("刷新分区").on_click(
                                cx.listener(|shell, _, _, cx| shell.reload_volumes(cx)),
                            ),
                        ),
                ),
        )
        .child(
            // 顶部：总览环形图
            div()
                .flex()
                .items_center()
                .gap_6()
                .child(UsageRing::new(overall).size(120.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("整体使用情况"),
                        )
                        .child(div().text_sm().text_color(muted).child(format!(
                            "本地磁盘共 {} 已用，{} 可用",
                            format_size(total_used, Base::Decimal),
                            format_size(total_size.saturating_sub(total_used), Base::Decimal)
                        ))),
                ),
        )
        .child(
            // 先收集成 Vec 再传给 children：
            // `children` 要求迭代器可逃逸，而 card 借用了 cx，
            // 在 map 里直接借用会触发 "captured variable cannot escape FnMut"。
            div()
                .id("volume-list")
                .flex()
                .flex_col()
                .gap_3()
                .overflow_y_scroll()
                .children(cards),
        )
        .into_any_element()
}

fn volume_card(idx: usize, vol: &VolumeInfo, cx: &mut Context<AppShell>) -> impl IntoElement {
    let theme = cx.theme();
    let border = theme.border;
    let muted = theme.muted_foreground;

    let used = vol.used_bytes();
    let percent = vol.usage_percent();
    // 文字单独取色：浅色主题下 accent 直接作文字对比度不够
    let text_color = usage_text_color(percent, theme.warning, theme.danger, theme.foreground);

    let root = std::path::PathBuf::from(&vol.mount_point);
    // F7：只读卷 / 网络盘 / 光驱等清理被整体禁用，但统计与浏览（点击扫描）保留，
    // 因此徽标与原因文案只做提示，不拦截卡片的点击。
    let cleanup_block = vol.cleanup_block();
    // 只读卷已经有「只读」小标签，类型徽标仅对网络盘/光驱等展示，避免重复。
    let block_badge = cleanup_block.filter(|b| *b != crate::platform::CleanupBlock::ReadOnly);

    // 边框不能用 theme.accent：shadcn 语义下它是浅色高亮背景，
    // Default Light 为 neutral-100 近白色，边框几乎不可见（capacity.rs 有同样踩坑记录）。
    div()
        .id(("vol", idx))
        .p_4()
        .rounded_lg()
        .border_1()
        .border_color(border)
        .bg(theme.popover)
        .cursor_pointer()
        .hover(|d| d.border_color(theme.primary))
        .on_click(cx.listener(move |shell, _, _, cx| {
            shell.start_scan(root.clone(), cx);
        }))
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .mb_2()
                // 左侧信息区必须 flex_1 + min_w_0：
                // 否则内容宽度不受约束，会把右侧百分比挤出卡片外。
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(vol.mount_point.clone()),
                        )
                        // 卷标可能与类型同名（如都叫"本地磁盘"），此时只显示一次
                        .when(
                            !vol.label.is_empty() && vol.label != volume_kind_label(vol.kind),
                            |d| {
                                d.child(
                                    div()
                                        .text_sm()
                                        .text_color(muted)
                                        .child(vol.label.clone()),
                                )
                            },
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(volume_kind_label(vol.kind)),
                        )
                        .when(!vol.file_system.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(vol.file_system.clone()),
                            )
                        })
                        .when(vol.read_only, |d| {
                            d.child(div().text_xs().text_color(theme.warning).child("只读"))
                        })
                        // F7：仅统计与浏览的卷给出醒目徽标
                        .when(block_badge.is_some(), |d| {
                            d.child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .text_xs()
                                    .text_color(theme.warning)
                                    .bg(theme.warning.opacity(0.12))
                                    .child(match block_badge {
                                        Some(b) => b.label(),
                                        None => "",
                                    }),
                            )
                        }),
                )
                // 右侧百分比固定最小宽度，避免随左侧内容长度漂移
                .child(
                    div()
                        .flex_shrink_0()
                        .min_w(px(56.0))
                        .text_right()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(text_color)
                        .child(format!("{percent:.1}%")),
                ),
        )
        .child(CapacityBar::new(used, vol.total_bytes).height(8.0))
        .child(
            div()
                .mt_2()
                .text_xs()
                .text_color(muted)
                .child(capacity_summary(used, vol.free_bytes, vol.total_bytes)),
        )
        // F7：清理被整体禁用的卷保留统计/浏览，但必须写明原因文案
        .when(cleanup_block.is_some(), |d| {
            d.child(
                div()
                    .mt_1()
                    .text_xs()
                    .text_color(theme.warning)
                    .child(match cleanup_block {
                        Some(b) => b.message(),
                        None => "",
                    }),
            )
        })
}

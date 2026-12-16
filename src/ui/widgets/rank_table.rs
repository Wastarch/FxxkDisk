//! 榜单表格（A4 / B1）。
//!
//! 扫描结果页与排行榜页展示的是同一份 `EntryRank`，
//! 表格样式与列宽必须完全一致 —— 否则同一个数据在两个页面长得不一样，
//! 用户会怀疑结果不一致。故只此一份实现。
//!
//! 容量说明：Top N 最多 500 行且行高固定，用 `overflow_y_scroll` 即可，
//! 不必引入虚拟列表（10 万行才需要，而这里堆容量本身就是上限）。

use gpui_kit::assets::IconName;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::Theme;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::*;

use crate::core::scan::{EntryRank, RankTab};
use crate::core::units::{Base, format_size};
use crate::ui::widgets::ElementWhenExt as _;
use crate::ui::widgets::row_actions;
use crate::ui::widgets::stat::format_count;

/// 列宽常量：三处视图共用，改这里即全改。
pub const COL_INDEX: f32 = 56.0;
pub const COL_SIZE: f32 = 110.0;
pub const COL_COUNT: f32 = 90.0;
/// 行尾留白：两个 28px 图标按钮 + 间距，悬停时出现，不遮挡路径。
pub const COL_ACTIONS: f32 = 60.0;
const ACTION_SIZE: f32 = 28.0;

/// 渲染榜单表格（含表头）。
///
/// `id` 是表格命名空间：扫描结果页与排行页各自传不同前缀，
/// 避免右键菜单/行按钮的元素状态跨视图串用。
/// `mono` 为等宽字体族名（路径与数字必须等宽，`tokens.md` 约定）。
pub fn rank_table(
    id: &'static str,
    ranks: &[EntryRank],
    tab: RankTab,
    mono: &str,
    theme: &Theme,
) -> Div {
    let border = theme.border;
    let muted = theme.muted_foreground;
    let hover_bg = theme.muted.opacity(0.35);

    let header = div()
        .flex()
        .px_3()
        .py_2()
        .border_b_1()
        .border_color(border)
        .text_xs()
        .text_color(muted)
        .child(div().w(px(COL_INDEX)).child("#"))
        .child(div().w(px(COL_SIZE)).child("大小"))
        .when(tab == RankTab::Dirs, |d| {
            d.child(div().w(px(COL_COUNT)).child("文件数"))
        })
        .child(div().flex_1().child("路径"))
        .child(div().w(px(COL_ACTIONS)));

    // 滚动约束必须落在这两层上，缺一不可（实机 200 行复现）：
    // - 外层 `rows` 必须是 flex 列容器，否则它按普通块布局把唯一子元素撑成全部行高
    //   （`flex_1` 在块布局里不生效）；
    // - 滚动容器必须自己 `flex_1 + min_h_0` 才能被压到可视高度，否则
    //   `scroll_max = 内容高 + padding - bounds 高 = 0`，滚轮算不出可滚动距离，
    //   列表被外层 `overflow_hidden` 裁掉后完全滚不动。
    let rows = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .child(
            div()
                .id(format!("{id}-scroll"))
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .when(ranks.is_empty(), |d| {
                    d.child(
                        div()
                            .px_3()
                            .py_4()
                            .text_sm()
                            .text_color(muted)
                            .child("暂无条目"),
                    )
                })
                .children(ranks.iter().enumerate().map(|(i, e)| {
                    let size = format_size(e.size, Base::Decimal);
                    let count = e.file_count;
                    let path = e.path.display().to_string();
                    let path_for_menu = e.path.clone();
                    let path_for_open = e.path.clone();
                    let path_for_copy = path.clone();
                    let is_dir = e.is_dir();
                    let hover_group = format!("{id}-row-{i}");
                    let open_id = format!("{id}-row-{i}-open");
                    let copy_id = format!("{id}-row-{i}-copy");

                    div()
                        .id((id, i))
                        .flex()
                        .items_center()
                        .px_3()
                        .py_1p5()
                        .text_sm()
                        .font_family(mono.to_string())
                        .border_b_1()
                        .border_color(border.opacity(0.4))
                        .group(hover_group.clone())
                        .hover(move |d| d.bg(hover_bg))
                        .child(
                            div()
                                .w(px(COL_INDEX))
                                .text_color(muted)
                                .child(format!("{}", i + 1)),
                        )
                        .child(div().w(px(COL_SIZE)).child(size))
                        .when(tab == RankTab::Dirs, |d| {
                            d.child(
                                div()
                                    .w(px(COL_COUNT))
                                    .text_color(muted)
                                    .child(format_count(count)),
                            )
                        })
                        .child(div().flex_1().min_w_0().overflow_hidden().child(path))
                        .child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .justify_end()
                                .gap_0p5()
                                .w(px(COL_ACTIONS))
                                .invisible()
                                .group_hover(hover_group, |d| d.visible())
                                .child(
                                    Button::new(open_id)
                                        .icon(IconName::FolderOpen)
                                        .ghost()
                                        .with_size(px(ACTION_SIZE))
                                        .tooltip("打开所在位置")
                                        .accessibility_label("打开所在位置")
                                        .on_click(move |_, _, _| {
                                            row_actions::open_location(&path_for_open, is_dir)
                                        }),
                                )
                                .child(
                                    Button::new(copy_id)
                                        .icon(IconName::Copy)
                                        .ghost()
                                        .with_size(px(ACTION_SIZE))
                                        .tooltip("复制路径")
                                        .accessibility_label("复制路径")
                                        .on_click(move |_, _, cx| {
                                            row_actions::copy_path(&path_for_copy, cx)
                                        }),
                                ),
                        )
                        .context_menu(row_actions::context_menu(path_for_menu, is_dir))
                })),
        );

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .rounded_md()
        .border_1()
        .border_color(border)
        .bg(theme.popover)
        .child(header)
        .child(rows)
}

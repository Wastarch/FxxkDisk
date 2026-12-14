//! 榜单表格（A4 / B1）。
//!
//! 扫描结果页与排行榜页展示的是同一份 `EntryRank`，
//! 表格样式与列宽必须完全一致 —— 否则同一个数据在两个页面长得不一样，
//! 用户会怀疑结果不一致。故只此一份实现。
//!
//! 容量说明：Top N 最多 500 行且行高固定，用 `overflow_y_scroll` 即可，
//! 不必引入虚拟列表（10 万行才需要，而这里堆容量本身就是上限）。

use gpui_kit::component::Theme;
use gpui_kit::*;

use crate::core::scan::{EntryRank, RankTab};
use crate::core::units::{Base, format_size};
use crate::ui::widgets::ElementWhenExt as _;
use crate::ui::widgets::stat::format_count;

/// 列宽常量：三处视图共用，改这里即全改。
pub const COL_INDEX: f32 = 56.0;
pub const COL_SIZE: f32 = 110.0;
pub const COL_COUNT: f32 = 90.0;

/// 渲染榜单表格（含表头）。
///
/// `mono` 为等宽字体族名（路径与数字必须等宽，`tokens.md` 约定）。
pub fn rank_table(ranks: &[EntryRank], tab: RankTab, mono: &str, theme: &Theme) -> Div {
    let border = theme.border;
    let muted = theme.muted_foreground;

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
        .child(div().flex_1().child("路径"));

    let rows = div().flex_1().min_h_0().overflow_hidden().child(
        div()
            .id("rank-scroll")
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
                div()
                    .flex()
                    .px_3()
                    .py_1p5()
                    .text_sm()
                    .font_family(mono.to_string())
                    .border_b_1()
                    .border_color(border.opacity(0.4))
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
                    .child(div().flex_1().overflow_hidden().child(path))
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

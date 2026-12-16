//! 排行榜视图（T4/T3 变体，功能点 A4 / B1）。
//!
//! 与扫描结果页展示同一份 `EntryRank`，区别是这里只关注榜单本身：
//! 没有进度、没有重新扫描，给用户一个"专门看排行"的稳定落点。
//! M2 的检索与筛选（E5）也挂在这一页。

use gpui_kit::assets::IconName;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::Icon;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::empty::{
    Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::*;

use crate::core::scan::RankTab;
use crate::ui::app::{AppShell, ViewId};
use crate::ui::session::Session;
use crate::ui::widgets::ElementWhenExt as _;
use crate::ui::widgets::rank_table::rank_table;
use crate::ui::widgets::stat::{count_block, size_block, stat_block};

pub fn render(session: &Session, cx: &mut Context<AppShell>) -> AnyElement {
    let theme = cx.theme();
    let muted = theme.muted_foreground;

    let Some(o) = session.outcome.as_ref() else {
        return empty_hint(cx);
    };

    let mono_family = theme.mono_font_family.to_string();
    let p = o.progress.clone();
    let files_len = o.top_files.len();
    let dirs_len = o.top_dirs.len();
    let tab = session.tab;
    let ranks = session.ranks();
    let root_label = session.root_label("未知路径");

    div()
        .flex()
        .flex_col()
        .size_full()
        .p_6()
        .gap_4()
        .child(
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
                                .child("占用排行"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(format!("来源：{root_label}")),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("rank-tab-files")
                                .label(format!("最大文件 ({files_len})"))
                                .when(tab == RankTab::Files, |b| b.primary())
                                .on_click(
                                    cx.listener(|shell, _, _, cx| {
                                        shell.set_tab(RankTab::Files, cx)
                                    }),
                                ),
                        )
                        .child(
                            Button::new("rank-tab-dirs")
                                .label(format!("最大目录 ({dirs_len})"))
                                .when(tab == RankTab::Dirs, |b| b.primary())
                                .on_click(
                                    cx.listener(|shell, _, _, cx| shell.set_tab(RankTab::Dirs, cx)),
                                ),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .gap_6()
                .child(count_block("文件", p.files, &mono_family))
                .child(count_block("目录", p.dirs, &mono_family))
                .child(size_block("总大小", p.bytes, &mono_family))
                .child(stat_block(
                    "耗时",
                    &format!("{:.2}s", p.elapsed.as_secs_f64()),
                    &mono_family,
                )),
        )
        .child(rank_table(
            "ranking-ranks",
            ranks,
            tab,
            &mono_family,
            cx.theme(),
        ))
        .into_any_element()
}

fn empty_hint(cx: &mut Context<AppShell>) -> AnyElement {
    let muted = cx.theme().muted_foreground;

    div()
        .flex()
        .flex_col()
        .size_full()
        .p_6()
        .child(
            Empty::new()
                .header(
                    EmptyHeader::new()
                        .media(
                            EmptyMedia::new()
                                .with_variant(EmptyMediaVariant::Icon)
                                .child(Icon::new(IconName::SortDescending).text_color(muted)),
                        )
                        .title(EmptyTitle::new().child("还没有排行数据"))
                        .description(
                            EmptyDescription::new()
                                .child("排行来自最近一次扫描结果，先在总览页选择一个分区开始扫描"),
                        ),
                )
                .child(
                    Button::new("rank-goto-overview")
                        .primary()
                        .label("前往总览")
                        .on_click(cx.listener(|shell, _, _, cx| shell.goto(ViewId::Overview, cx))),
                ),
        )
        .into_any_element()
}

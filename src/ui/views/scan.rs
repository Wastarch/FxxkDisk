//! 扫描视图（T2 进行页 / T3 结果页）。
//!
//! 覆盖功能点：A4 Top N 榜单、E1 进度、E2 取消暂停、E6 结果操作。
//! 分区列表与环形图在总览页（`views::overview`），本视图只管扫描前后。
//!
//! # 状态管理要点
//!
//! 状态全部在 `ui::session::Session`，本模块只读 + 发意图；
//! 轮询与 `cx.notify()` 由外壳 `ui::app` 统一驱动。
//!
//! # 返回类型为何统一用 `AnyElement`
//!
//! `AnyElement` 要求 `'static`。本模块所有渲染函数都只把入参拷成自有数据
//! （`String` / `Hsla` / `u64`）后再建元素，因此可以安全地转成 `AnyElement`；
//! 反过来若返回 `impl IntoElement`，Rust 2024 会捕获入参生命周期，
//! 转 `AnyElement` 时直接编译失败。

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
use crate::ui::session::{Phase, Session};
use crate::ui::widgets::ElementWhenExt as _;
use crate::ui::widgets::rank_table::rank_table;
use crate::ui::widgets::stat::{count_block, size_block, stat_block};

/// 渲染扫描视图。
pub fn render(session: &Session, cx: &mut Context<AppShell>) -> AnyElement {
    match &session.phase {
        Phase::Idle => idle_hint(cx),
        Phase::Running => running(session, cx),
        Phase::Done => result(session, cx),
        Phase::Failed(e) => failed(e, cx),
    }
}

/// 未扫描时的空态：引导去总览选盘（避免「扫描」页打开即空白）。
fn idle_hint(cx: &mut Context<AppShell>) -> AnyElement {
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
                                .child(Icon::new(IconName::HardDrive).text_color(muted)),
                        )
                        .title(EmptyTitle::new().child("还没有扫描任务"))
                        .description(
                            EmptyDescription::new()
                                .child("先在总览页单击任一分区卡片，扫描结果会显示在这里"),
                        ),
                )
                .child(
                    Button::new("goto-overview")
                        .primary()
                        .label("前往总览")
                        .on_click(cx.listener(|shell, _, _, cx| shell.goto(ViewId::Overview, cx))),
                ),
        )
        .into_any_element()
}

/// 扫描进行中。
fn running(session: &Session, cx: &mut Context<AppShell>) -> AnyElement {
    let theme = cx.theme();
    let danger = theme.danger;
    let muted = theme.muted_foreground;
    let mono_family = theme.mono_font_family.to_string();

    let paused = session.is_paused();
    let root_label = session.root_label("未知路径");

    let body = match &session.progress {
        Some(p) => {
            let rate = p.files_per_sec();
            let has_issue = p.has_issues();
            let current = p
                .current
                .as_ref()
                .map(|c| c.display().to_string())
                .unwrap_or_default();

            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    // 不定长扫描无法计算百分比，用 loading 态进度条
                    gpui_kit::component::progress::Progress::new("scan-progress").loading(true),
                )
                .child(
                    div()
                        .grid()
                        .grid_cols(4)
                        .gap_4()
                        .child(count_block("已扫描文件", p.files, &mono_family))
                        // 目录在"发现并入队"时即计数，此时尚未处理，
                        // 因此标签用"已发现"而非"已扫描"，避免误导
                        .child(count_block("已发现目录", p.dirs, &mono_family))
                        .child(size_block("累计大小", p.bytes, &mono_family))
                        .child(stat_block(
                            "耗时",
                            &format!("{:.1}s", p.elapsed.as_secs_f64()),
                            &mono_family,
                        )),
                )
                .child(div().text_sm().child(format!("速度：{rate:.0} 文件/秒")))
                .when(has_issue, |d| {
                    d.child(div().text_sm().text_color(danger).child(format!(
                        "已跳过 {} 个无权限目录、{} 个 IO 错误",
                        p.denied, p.io_errors
                    )))
                })
                .child(div().text_xs().text_color(muted).overflow_hidden().child(
                    if current.is_empty() {
                        "准备中…".to_string()
                    } else {
                        current
                    },
                ))
                .into_any_element()
        }
        None => div()
            .text_sm()
            .text_color(muted)
            .child("正在枚举目录…")
            .into_any_element(),
    };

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
                        .child(div().text_base().font_weight(FontWeight::SEMIBOLD).child(
                            if paused {
                                "已暂停"
                            } else {
                                "正在扫描…"
                            },
                        ))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(format!("目标：{root_label}")),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("pause")
                                .label(if paused { "继续" } else { "暂停" })
                                .on_click(cx.listener(|shell, _, _, cx| shell.toggle_pause(cx))),
                        )
                        .child(
                            Button::new("cancel")
                                .label("取消")
                                .on_click(cx.listener(|shell, _, _, cx| shell.cancel_scan(cx))),
                        ),
                ),
        )
        .child(body)
        .into_any_element()
}

/// 扫描结果页（T3）。
fn result(session: &Session, cx: &mut Context<AppShell>) -> AnyElement {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let warning = theme.warning;
    let mono_family = theme.mono_font_family.to_string();

    let Some(o) = &session.outcome else {
        return div()
            .p_6()
            .text_color(muted)
            .child("无结果")
            .into_any_element();
    };

    // R1 空结果态：文件与目录榜单都为空时，不允许只渲染空表格，
    // 必须给出「点击扫描」明确指引（page-templates.md 第 4 节）。
    if o.top_files.is_empty() && o.top_dirs.is_empty() {
        return empty_result(session, cx);
    }

    let p = o.progress.clone();
    let cancelled = o.cancelled;
    let files_len = o.top_files.len();
    let dirs_len = o.top_dirs.len();
    let ranks = session.ranks();
    let tab = session.tab;
    let root_label = session.root_label("未知路径");
    // F7：只读卷 / 网络盘 / 光驱等可扫描统计与浏览，但清理入口整体禁用
    let cleanup_block = session.scan_cleanup_block();

    div()
        .flex()
        .flex_col()
        .p_6()
        .gap_4()
        .size_full()
        .child(
            // 标题行：扫描根路径 + 常驻操作（设计稿第 2 帧）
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
                                .child(format!("「{root_label}」的扫描结果")),
                        )
                        .when(cancelled, |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(warning)
                                    .child("本次扫描被取消，以下为部分结果"),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("goto-ranking")
                                .label("查看排行")
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.goto(ViewId::Ranking, cx)
                                })),
                        )
                        .child(
                            Button::new("rescan")
                                .primary()
                                .label("重新扫描")
                                .on_click(cx.listener(|shell, _, _, cx| shell.rescan(cx))),
                        )
                        .child(
                            Button::new("back")
                                .label("返回分区列表")
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.reset_scan(cx);
                                })),
                        ),
                ),
        )
        .child(
            // 统计块：文件 / 目录 / 总大小 / 耗时（等宽数字）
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
        .when(p.denied > 0 || p.io_errors > 0, |d| {
            d.child(
                div()
                    .p_2()
                    .rounded_md()
                    .bg(warning.opacity(0.12))
                    .text_sm()
                    .child(format!(
                        "{} 个目录因权限不足未扫描，{} 个出现 IO 错误。以管理员身份运行可覆盖更多目录。",
                        p.denied, p.io_errors
                    )),
            )
        })
        .when(cleanup_block.is_some(), |d| {
            d.child(
                div()
                    .p_2()
                    .rounded_md()
                    .bg(warning.opacity(0.12))
                    .text_sm()
                    .child(match cleanup_block {
                        Some(block) => format!("{}：{}", block.label(), block.message()),
                        None => String::new(),
                    }),
            )
        })
        .child(
            // 榜单切换
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    Button::new("tab-files")
                        .label(format!("最大文件 ({files_len})"))
                        .when(tab == RankTab::Files, |b| b.primary())
                        .on_click(
                            cx.listener(|shell, _, _, cx| shell.set_tab(RankTab::Files, cx)),
                        ),
                )
                .child(
                    Button::new("tab-dirs")
                        .label(format!("最大目录 ({dirs_len})"))
                        .when(tab == RankTab::Dirs, |b| b.primary())
                        .on_click(cx.listener(|shell, _, _, cx| shell.set_tab(RankTab::Dirs, cx))),
                ),
        )
        .child(rank_table(
            "scan-ranks",
            ranks,
            tab,
            &mono_family,
            cx.theme(),
        ))
        .into_any_element()
}

/// 空结果态（R1 已确认）：必须给出「点击扫描」明确指引。
fn empty_result(session: &Session, cx: &mut Context<AppShell>) -> AnyElement {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let root_label = session.root_label("该盘符");

    div()
        .flex()
        .flex_col()
        .p_6()
        .gap_4()
        .size_full()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("「{root_label}」的扫描结果")),
                )
                .child(
                    Button::new("empty-back")
                        .label("返回分区列表")
                        .on_click(cx.listener(|shell, _, _, cx| shell.reset_scan(cx))),
                ),
        )
        .child(
            Empty::new()
                .header(
                    EmptyHeader::new()
                        .media(
                            EmptyMedia::new()
                                .with_variant(EmptyMediaVariant::Icon)
                                .child(Icon::new(IconName::Search).text_color(muted)),
                        )
                        .title(EmptyTitle::new().child("未扫描到任何结果"))
                        .description(EmptyDescription::new().child(format!(
                            "「{root_label}」没有可展示的文件或目录条目（可能为空盘，或全部条目被排除规则过滤）"
                        ))),
                )
                // Empty 的直接子元素排在 header/content 之后：主操作 + 补充提示
                .child(
                    Button::new("empty-scan")
                        .primary()
                        .label("点击扫描")
                        .on_click(cx.listener(|shell, _, _, cx| shell.rescan(cx))),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(format!("点击后将重新扫描 {root_label} 并刷新结果")),
                ),
        )
        .into_any_element()
}

fn failed(msg: &str, cx: &mut Context<AppShell>) -> AnyElement {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let msg = msg.to_string();

    div()
        .flex()
        .flex_col()
        .p_6()
        .gap_3()
        .child(
            div()
                .text_base()
                .font_weight(FontWeight::SEMIBOLD)
                .child("扫描未能启动"),
        )
        .child(div().text_sm().text_color(muted).child(msg))
        .child(
            Button::new("retry")
                .label("返回分区列表")
                .on_click(cx.listener(|shell, _, _, cx| shell.reset_scan(cx))),
        )
        .into_any_element()
}

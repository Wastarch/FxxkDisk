//! 空间下钻视图（T4 模板，功能点 A3）。
//!
//! # 布局
//!
//! ```text
//! 标题行（当前路径 + 子项数 + 合计）        [上一级] [打开所在位置]
//! 面包屑：全部 › C:\ › Windows › System32
//! ┌──────────────────────────────┬──────────────┐
//! │ Treemap（面积 = 体积，满铺）  │ 信息卡（选中）│
//! └──────────────────────────────┴──────────────┘
//! ```
//!
//! # 为什么用嵌套 flex 而不是绝对定位
//!
//! 最初实现是「归一化坐标 + `.absolute().left(relative(x)).h(relative(h))`」，
//! 结果所有矩形都塌成 4px 高的横条。原因不在算法：GPUI/Taffy 解析百分比高度时
//! 要求容器有**样式层确定的**高度，而这里的容器高度来自 `flex_1` 拉伸，
//! 于是 `h: 37%` 解析成 0。给容器写死 `h(px(520))` 立刻正常，但窗口一缩放就露馅。
//!
//! 现在改成让 `core::analyze::treemap` 直接输出「条」结构，
//! 视图层用 `flex_grow` 按面积分配 —— flex 分配用的是布局阶段的真实尺寸，
//! 不依赖任何百分比基准，窗口怎么缩放都成立。
//!
//! # 只画一层
//!
//! 不递归绘制深层目录：十万级目录下必然掉帧，设计稿也写明「深层不递归渲染，
//! 只画可视层」。下钻靠点击换一层，不是靠一次画完。

use gpui_kit::assets::IconName;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::empty::{
    Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::*;

use crate::core::analyze::{Rect, SpaceTree, Strip, squarify_strips};
use crate::core::units::{Base, format_size};
use crate::ui::app::{AppShell, ViewId};
use crate::ui::session::Session;
use crate::ui::widgets::ElementWhenExt as _;
use crate::ui::widgets::stat::format_count;

/// 单层最多渲染的矩形数。超出的合并成「其余 N 项」。
///
/// 40 是「能一眼扫完」与「不丢体积」的折中：再多就没人逐块看了，
/// 少于 20 又容易把真正的大户挤进聚合块。
const MAX_TILES: usize = 40;

/// 标签分档阈值（归一化尺寸）。
///
/// 一档只写名称、一档名称 + 体积：窄条里硬塞两行会断成「platf/orm」这种碎词，
/// 不如只留名称。两档都不满足就只上色 —— 点一下信息卡里什么都有。
const LABEL_NAME_W: f32 = 0.100;
const LABEL_NAME_H: f32 = 0.055;
const LABEL_FULL_W: f32 = 0.130;
const LABEL_FULL_H: f32 = 0.090;

/// 一个待铺排的矩形：真实子目录，或聚合出来的「其余 N 项」。
enum Slot {
    Dir(u32),
    Rest { count: usize, bytes: u64 },
}

/// 矩形的渲染参数（先算好，避免在递归里反复读树）。
struct TileSpec {
    name: String,
    size_text: String,
    system: bool,
    /// 可下钻的节点索引；聚合块为 `None`
    node: Option<u32>,
    /// 是否为「其余 N 项」聚合块
    rest: bool,
    selected: bool,
}

pub fn render(session: &Session, cx: &mut Context<AppShell>) -> AnyElement {
    let Some(tree) = session.tree() else {
        return no_scan(cx);
    };

    let (muted, border, fg, surface, accent, palette, mono) = {
        let t = cx.theme();
        (
            t.muted_foreground,
            t.border,
            t.foreground,
            t.popover,
            t.primary,
            [t.chart_1, t.chart_2, t.chart_3, t.chart_4, t.chart_5],
            t.mono_font_family.clone(),
        )
    };

    let cur = session.treemap_current();
    let Some(cur_node) = tree.node(cur) else {
        return no_scan(cx);
    };
    let kids = tree.children(cur);
    let chain = tree.chain(cur);
    let path_label = {
        let p = tree.path_of(cur);
        if p.is_empty() {
            session.root_label("未知路径")
        } else {
            p
        }
    };

    // ---- 槽位 → 布局 ----
    let slots = build_slots(tree, kids);
    let values: Vec<u64> = slots.iter().map(|s| slot_bytes(tree, s)).collect();
    let strips = squarify_strips(&values);

    let specs: Vec<TileSpec> = slots
        .iter()
        .map(|slot| {
            let (name, size_text, system, node) = describe(tree, slot);
            TileSpec {
                name,
                size_text,
                system,
                node,
                rest: matches!(slot, Slot::Rest { .. }),
                selected: matches!(slot, Slot::Dir(idx) if session.treemap_selected == Some(*idx)),
            }
        })
        .collect();

    // 递归构建：条的朝向决定容器是 row 还是 col，子项按面积 grow。
    // 闭包在块内结束，之后 `cx` 可继续用于信息卡与页头。
    let body = {
        let mut make = |i: usize, rect: Rect, ratio: f32| -> AnyElement {
            let spec = &specs[i];
            // 聚合块与系统目录都用中性灰：前者不是真实目录，点击无下钻，
            // 跟普通目录用同一个色板会让人以为点得进去
            let base = if spec.system || spec.rest {
                muted
            } else {
                palette[i % palette.len()]
            };
            tile(i, rect, ratio, spec, base, fg, muted, accent, cx).into_any_element()
        };
        stack_strips(&strips, &mut make)
            .flex_1()
            .min_w_0()
            .min_h_0()
    };

    // ---- 信息卡 ----
    let info = info_card(tree, session, cur, &mono, fg, muted, border, surface, cx);

    // ---- 页头与面包屑 ----
    let total_text = format_size(cur_node.total_bytes, Base::Decimal);
    let subtitle = format!(
        "{path_label} · {} 个子目录 · 合计 {total_text}",
        format_count(kids.len() as u64)
    );
    let can_up = session.treemap_path.len() > 1;

    div()
        .flex()
        .flex_col()
        .size_full()
        .p_6()
        .gap_3()
        .child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("空间下钻"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .overflow_hidden()
                                .child(subtitle),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .flex_shrink_0()
                        .child(
                            Button::new("treemap-up")
                                .label("上一级")
                                .when(!can_up, |b| b.disabled(true))
                                .on_click(cx.listener(|shell, _, _, cx| shell.treemap_up(cx))),
                        )
                        .child(
                            Button::new("treemap-open")
                                .label("打开所在位置")
                                .when(cur == 0, |b| b.disabled(true))
                                .on_click(
                                    cx.listener(move |shell, _, _, cx| shell.treemap_open(cur, cx)),
                                ),
                        ),
                ),
        )
        .child(breadcrumb(tree, &chain, accent, fg, muted, cx))
        .child(
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .gap_4()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .rounded_lg()
                        .border_1()
                        .border_color(border)
                        .bg(surface)
                        .overflow_hidden()
                        .when(kids.is_empty(), |d| d.child(empty_children(cur, cx)))
                        .when(!kids.is_empty(), |d| d.child(body)),
                )
                .child(div().flex().flex_col().child(info)),
        )
        .into_any_element()
}

/// 递归把「条」还原成嵌套 flex。
///
/// 每一层只切一刀：第一条（竖条则横向切、横条则纵向切）拿走自己的面积，
/// 剩下的是一个更小的矩形，继续递归。这正是 squarified 的几何过程。
fn stack_strips<F>(strips: &[Strip], make: &mut F) -> Div
where
    F: FnMut(usize, Rect, f32) -> AnyElement,
{
    let Some(first) = strips.first() else {
        return div();
    };

    if strips.len() == 1 {
        return strip_element(first, make);
    }

    let first_area = first.area();
    let rest_area: f32 = strips[1..].iter().map(|s| s.area()).sum();
    let total = (first_area + rest_area).max(f32::EPSILON);

    // 竖条并排 → 横着切（row）；横条叠放 → 竖着切（col）
    let container = if first.is_vertical() {
        div().flex().flex_row()
    } else {
        div().flex().flex_col()
    };

    container
        .min_w_0()
        .min_h_0()
        .child(grow(strip_element(first, make), first_area / total))
        .child(grow(stack_strips(&strips[1..], make), rest_area / total))
}

/// 单个条：内部按子项面积沿条的长边分配。
fn strip_element<F>(strip: &Strip, make: &mut F) -> Div
where
    F: FnMut(usize, Rect, f32) -> AnyElement,
{
    let mut container = if strip.is_vertical() {
        // 竖条：子项自上而下
        div().flex().flex_col()
    } else {
        div().flex().flex_row()
    };
    let area = strip.area().max(f32::EPSILON);
    container = container.min_w_0().min_h_0();
    for (idx, rect) in &strip.items {
        container = container.child(make(*idx, *rect, rect.area() / area));
    }
    container
}

/// 按面积比例占位。
///
/// 必须显式 `flex_basis(0)`：默认基准是内容尺寸，矩形里的文字会把块撑大，
/// 面积就不再等于体积。
fn grow(el: Div, ratio: f32) -> Div {
    el.flex_grow(ratio.max(0.0001))
        .flex_shrink(1.0)
        .flex_basis(px(0.0))
        .min_w_0()
        .min_h_0()
}

/// 单个矩形：1px 内边距形成块间缝隙，里面是带色块与标签的视觉块。
#[allow(clippy::too_many_arguments)]
fn tile(
    i: usize,
    rect: Rect,
    ratio: f32,
    spec: &TileSpec,
    base: Hsla,
    fg: Hsla,
    muted: Hsla,
    accent: Hsla,
    cx: &mut Context<AppShell>,
) -> Stateful<Div> {
    let fill = if spec.selected {
        base.opacity(0.32)
    } else {
        base.opacity(0.20)
    };
    let stroke = if spec.selected {
        accent
    } else {
        base.opacity(0.75)
    };
    let show_name = rect.w >= LABEL_NAME_W && rect.h >= LABEL_NAME_H;
    let show_size = rect.w >= LABEL_FULL_W && rect.h >= LABEL_FULL_H;

    let mut wall = div()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .relative()
        .rounded(px(2.0))
        .bg(fill)
        .overflow_hidden()
        .when(spec.selected, |d| d.border_2().border_color(accent))
        .when(!spec.selected, |d| d.border_1().border_color(stroke));

    if show_name {
        wall = wall.child(label_block(
            &spec.name,
            show_size.then_some(spec.size_text.as_str()),
            spec.system,
            fg,
            muted,
        ));
    }

    let mut cell = div()
        .id(("treemap-tile", i))
        .flex()
        .flex_grow(ratio.max(0.0001))
        .flex_shrink(1.0)
        .flex_basis(px(0.0))
        .p(px(1.0))
        .min_w_0()
        .min_h_0()
        .child(wall);

    if let Some(node) = spec.node {
        cell = cell
            .cursor_pointer()
            .on_click(cx.listener(move |shell, _, _, cx| {
                shell.treemap_click(node, cx);
            }));
    }

    cell
}

/// 矩形内的文字块（左上角，两行：名称 + 体积）。
fn label_block(name: &str, size_text: Option<&str>, sys: bool, fg: Hsla, muted: Hsla) -> Div {
    div()
        .absolute()
        .left(px(6.0))
        .top(px(4.0))
        .right(px(6.0))
        .flex()
        .flex_col()
        .gap(px(1.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .min_w_0()
                .when(sys, |d| {
                    d.child(
                        Icon::new(IconName::Ban)
                            .text_color(muted)
                            .with_size(px(11.0)),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(name.to_string()),
                ),
        )
        .when(size_text.is_some(), |d| {
            d.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(size_text.unwrap_or_default().to_string()),
            )
        })
}

/// 生成槽位列表：子目录超过上限时，末尾最小的若干项聚合成一块。
fn build_slots(tree: &SpaceTree, kids: &[u32]) -> Vec<Slot> {
    if kids.len() <= MAX_TILES {
        return kids.iter().map(|i| Slot::Dir(*i)).collect();
    }
    let keep = MAX_TILES - 1;
    let mut slots: Vec<Slot> = kids[..keep].iter().map(|i| Slot::Dir(*i)).collect();
    let rest: u64 = kids[keep..]
        .iter()
        .filter_map(|i| tree.node(*i))
        .map(|n| n.total_bytes)
        .sum();
    slots.push(Slot::Rest {
        count: kids.len() - keep,
        bytes: rest,
    });
    slots
}

fn slot_bytes(tree: &SpaceTree, slot: &Slot) -> u64 {
    match slot {
        Slot::Dir(i) => tree.node(*i).map(|n| n.total_bytes).unwrap_or(0),
        Slot::Rest { bytes, .. } => *bytes,
    }
}

/// 节点显示名。
///
/// 扫描根节点存的是完整路径（面包屑要靠它还原），但标题、矩形标签里塞整条
/// 路径会挤成三行还断在反斜杠上。这里统一取末级名，完整路径交给信息卡的
/// 等宽路径行与面包屑。
fn short_name(tree: &SpaceTree, idx: u32) -> String {
    let Some(node) = tree.node(idx) else {
        return String::new();
    };
    if node.parent != Some(tree.root()) {
        return node.name.clone();
    }
    match std::path::Path::new(&node.name).file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        // `C:/` 这类没有末级名的根，原样显示
        None => node.name.clone(),
    }
}

/// 槽位对应的（显示名, 体积文案, 是否系统目录, 节点索引）。
fn describe(tree: &SpaceTree, slot: &Slot) -> (String, String, bool, Option<u32>) {
    match slot {
        Slot::Dir(i) => match tree.node(*i) {
            Some(n) => (
                short_name(tree, *i),
                format!(
                    "{} · {}",
                    format_size(n.total_bytes, Base::Decimal),
                    format_count(n.total_files)
                ),
                n.system,
                Some(*i),
            ),
            None => (String::new(), String::new(), false, None),
        },
        Slot::Rest { count, bytes } => (
            format!("其余 {count} 项"),
            format_size(*bytes, Base::Decimal),
            false,
            None,
        ),
    }
}

/// 面包屑。实现在本文件而非 `widgets/`：它需要 `cx.listener` 绑定视图意图，
/// 抽成通用部件要额外引入一层闭包工厂，收益不抵复杂度（M2 目录下钻若复用再提取）。
fn breadcrumb(
    tree: &SpaceTree,
    chain: &[u32],
    accent: Hsla,
    fg: Hsla,
    muted: Hsla,
    cx: &mut Context<AppShell>,
) -> Div {
    let mut row = div()
        .flex()
        .items_center()
        .gap_1()
        .flex_wrap()
        .text_xs()
        .min_h_0();

    for (i, idx) in chain.iter().enumerate() {
        let is_last = i + 1 == chain.len();
        let label = crumb_label(tree, *idx);
        let depth = i + 1;

        if i > 0 {
            row = row.child(
                Icon::new(IconName::ChevronRight)
                    .text_color(muted)
                    .with_size(px(12.0)),
            );
        }

        row = row.child(
            div()
                .id(("crumb", i))
                .px_1p5()
                .py_0p5()
                .rounded(px(4.0))
                .when(is_last, |d| {
                    d.text_color(fg).font_weight(FontWeight::MEDIUM)
                })
                .when(!is_last, |d| {
                    d.text_color(muted)
                        .cursor_pointer()
                        .hover(move |s| s.bg(accent.opacity(0.10)).text_color(accent))
                })
                .when(!is_last, |d| {
                    d.on_click(cx.listener(move |shell, _, _, cx| shell.treemap_up_to(depth, cx)))
                })
                .child(label),
        );
    }

    row
}

/// 面包屑文案：合成根显示「全部」，扫描根显示（省略中段的）完整路径。
fn crumb_label(tree: &SpaceTree, idx: u32) -> String {
    if idx == tree.root() {
        return "全部".to_string();
    }
    match tree.node(idx) {
        Some(n) if n.parent == Some(tree.root()) => elide_middle(&n.name, 36),
        Some(n) => n.name.clone(),
        None => String::new(),
    }
}

/// 中段省略：`E:\Project\…\FxxkDisk\src`。保留头尾比只留头部更容易辨认。
fn elide_middle(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    let head = max / 3;
    let tail = max.saturating_sub(head + 1);
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(chars[chars.len() - tail..].iter());
    out
}

/// 右侧信息卡：选中矩形详情，未选中时给当前目录概览。
#[allow(clippy::too_many_arguments)]
fn info_card(
    tree: &SpaceTree,
    session: &Session,
    cur: u32,
    mono: &str,
    fg: Hsla,
    muted: Hsla,
    border: Hsla,
    surface: Hsla,
    cx: &mut Context<AppShell>,
) -> AnyElement {
    let selected = session
        .treemap_selected
        .and_then(|i| tree.node(i).map(|n| (i, n)));
    let cur_path = {
        let p = tree.path_of(cur);
        if p.is_empty() {
            session.root_label("未知路径")
        } else {
            p
        }
    };
    let (title, path, bytes, files, kids, sys, sel_idx) = match selected {
        Some((idx, node)) => (
            short_name(tree, idx),
            tree.path_of(idx),
            node.total_bytes,
            node.total_files,
            node.children.len(),
            node.system,
            Some(idx),
        ),
        None => {
            let node = tree.node(cur);
            // 标题用末级名，不要放整条路径：14px 的粗体塞满路径会把卡片撑成三行
            let name = short_name(tree, cur);
            let _ = node;
            (
                if name.is_empty() {
                    "全部".to_string()
                } else {
                    name
                },
                cur_path.clone(),
                node.map(|n| n.total_bytes).unwrap_or(0),
                node.map(|n| n.total_files).unwrap_or(0),
                node.map(|n| n.children.len()).unwrap_or(0),
                node.map(|n| n.system).unwrap_or(false),
                None,
            )
        }
    };

    // 「占上一层」按真实父节点算：未选中时父级是当前目录的父级，
    // 选中时父级就是当前目录。写死 100% 会在下钻页撒谎。
    let parent_idx = match sel_idx {
        Some(_) => Some(cur),
        None => tree.node(cur).and_then(|n| n.parent),
    };
    let parent_bytes = parent_idx
        .and_then(|i| tree.node(i))
        .map(|n| n.total_bytes)
        .unwrap_or(0);
    let share = if parent_bytes > 0 {
        format!("{:.1}%", bytes as f64 / parent_bytes as f64 * 100.0)
    } else {
        "—".to_string()
    };
    let has_children = kids > 0;

    let mut card = div()
        .w(px(268.0))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap_3()
        .p_4()
        .rounded_lg()
        .border_1()
        .border_color(border)
        .bg(surface)
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .min_w_0()
                        .when(sys, |d| {
                            d.child(
                                Icon::new(IconName::Ban)
                                    .text_color(muted)
                                    .with_size(px(14.0)),
                            )
                        })
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(fg)
                                .overflow_hidden()
                                .child(if title.is_empty() {
                                    "扫描根".to_string()
                                } else {
                                    title
                                }),
                        ),
                )
                .child(
                    // 完整路径一行放不下，中段省略保两头（末尾的目录名最有用）
                    div()
                        .text_xs()
                        .font_family(mono.to_string())
                        .text_color(muted)
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(elide_middle(&path, 38)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(metric(
                    "体积",
                    &format_size(bytes, Base::Decimal),
                    mono,
                    fg,
                    muted,
                ))
                .child(metric("文件", &format_count(files), mono, fg, muted))
                .child(metric(
                    "子目录",
                    &format_count(kids as u64),
                    mono,
                    fg,
                    muted,
                ))
                .child(metric("占上一层", &share, mono, fg, muted)),
        );

    // 操作区：只有真选中了子目录才有「下钻」
    let mut actions = div().flex().flex_col().gap_2();
    if let Some(idx) = sel_idx {
        if has_children {
            actions = actions.child(
                Button::new("treemap-drill")
                    .primary()
                    .label("下钻这一层")
                    .on_click(cx.listener(move |shell, _, _, cx| shell.treemap_drill(idx, cx))),
            );
        }
        actions = actions.child(
            Button::new("treemap-reveal")
                .label("在资源管理器中打开")
                .on_click(cx.listener(move |shell, _, _, cx| shell.treemap_open(idx, cx))),
        );
    } else {
        actions = actions.child(
            div()
                .text_xs()
                .text_color(muted)
                .child("单击矩形查看详情，再次单击即下钻该目录"),
        );
    }

    card = card.child(actions);
    card = card.when(sys, |d| {
        d.child(
            div()
                .text_xs()
                .text_color(muted)
                .child("系统或隐藏目录，默认不纳入清理范围"),
        )
    });
    card.into_any_element()
}

/// 指标行：左标签右数值（数值等宽、右对齐，tokens.md 的排版约定）。
fn metric(label: &str, value: &str, mono: &str, fg: Hsla, muted: Hsla) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .child(div().text_xs().text_color(muted).child(label.to_string()))
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono.to_string())
                .text_color(fg)
                .child(value.to_string()),
        )
}

/// 当前层没有子目录（空目录 / 全无权限）。
///
/// components.md 第五节留了这个缺口（「treemap 空目录/全保护目录的空态未定义」），
/// 这里补上：说清「为什么空 + 现在能做什么」。
fn empty_children(cur: u32, cx: &mut Context<AppShell>) -> AnyElement {
    let muted = cx.theme().muted_foreground;

    div()
        .flex()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .child(
            Empty::new()
                .header(
                    EmptyHeader::new()
                        .media(
                            EmptyMedia::new()
                                .with_variant(EmptyMediaVariant::Icon)
                                .child(
                                    Icon::new(IconName::FolderClosed)
                                        .text_color(muted)
                                        .with_size(px(24.0)),
                                ),
                        )
                        .title(EmptyTitle::new().child("这一层没有可下钻的子目录"))
                        .description(
                            EmptyDescription::new()
                                .child("目录为空，或子目录因权限不足未能读取。体积已计入上一层"),
                        ),
                )
                .child(if cur == 0 {
                    div().into_any_element()
                } else {
                    Button::new("treemap-empty-up")
                        .label("返回上一层")
                        .on_click(cx.listener(|shell, _, _, cx| shell.treemap_up(cx)))
                        .into_any_element()
                }),
        )
        .into_any_element()
}

/// 还没有扫描结果。
fn no_scan(cx: &mut Context<AppShell>) -> AnyElement {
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
                                .child(
                                    Icon::new(IconName::PanelBottom)
                                        .text_color(muted)
                                        .with_size(px(24.0)),
                                ),
                        )
                        .title(EmptyTitle::new().child("还没有可下钻的空间数据"))
                        .description(
                            EmptyDescription::new().child(
                                "空间下钻基于最近一次扫描结果，先在总览页选一个分区开始扫描",
                            ),
                        ),
                )
                .child(
                    Button::new("treemap-goto-overview")
                        .primary()
                        .label("前往总览")
                        .on_click(cx.listener(|shell, _, _, cx| shell.goto(ViewId::Overview, cx))),
                ),
        )
        .into_any_element()
}

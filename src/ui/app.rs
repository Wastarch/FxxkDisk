//! 应用外壳：左侧导航 + 顶栏 + 视图路由。
//!
//! # 为什么需要这一层
//!
//! M1 阶段整个界面是**一个** `ScanView`，同时承担总览、进度、榜单三件事，
//! 单文件 900+ 行。M2 要加「重复」页、M3 要加「清理」页，
//! 若继续往同一个文件里塞，后面每加一个视图都是改同一个巨型结构体。
//!
//! 因此先把外壳立起来：外壳持有 `Session`（分区 + 扫描状态），
//! 视图只读状态、发意图（`goto` / `start_scan` / `rescan` …），
//! 新增视图 = 加一个 `ViewId` 分支 + 一个 `views/*.rs` 文件。
//!
//! # 状态归属
//!
//! - 扫描状态：`ui::session::Session`（唯一一份，跨视图共享）
//! - 导航状态：本模块 `view` 字段
//! - 轮询任务：本模块（GPUI 的 `Context` 不是 `Send`，
//!   扫描线程与 UI 之间只能走 channel + `cx.spawn` 轮询）

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::empty::{
    Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::*;

use crate::core::scan::RankTab;
use crate::ui::session::Session;
use crate::ui::views::{overview, ranking, scan, treemap};
use crate::ui::widgets::ElementWhenExt as _;

/// 视图标识。顺序即左侧导航顺序（与 PRD 第 5 节 IA 一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewId {
    Overview,
    Scan,
    Treemap,
    Ranking,
    Duplicate,
    Cleanup,
    Audit,
    Settings,
}

impl ViewId {
    pub const ALL: [ViewId; 8] = [
        ViewId::Overview,
        ViewId::Scan,
        ViewId::Treemap,
        ViewId::Ranking,
        ViewId::Duplicate,
        ViewId::Cleanup,
        ViewId::Audit,
        ViewId::Settings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ViewId::Overview => "总览",
            ViewId::Scan => "扫描",
            ViewId::Treemap => "空间下钻",
            ViewId::Ranking => "排行",
            ViewId::Duplicate => "重复文件",
            ViewId::Cleanup => "清理",
            ViewId::Audit => "审计日志",
            ViewId::Settings => "设置",
        }
    }

    /// 导航图标。
    ///
    /// **只能用 `gpui-kit-assets` 的默认图标包**（`default-icons.txt` 列的 106 个）。
    /// 该 crate 虽然为全部 Lucide 图标生成了 `IconName` 变体，
    /// 但 `Assets` 只内嵌默认包里的那部分：选到包外的图标不会报错，
    /// 只会渲染成**空白**（layout-grid / list-ordered / trash / clipboard-list
    /// 都踩过这个坑，肉眼表现为"这一行没有图标"）。改图标前先查清单。
    pub fn icon(self) -> IconName {
        match self {
            ViewId::Overview => IconName::LayoutDashboard,
            ViewId::Scan => IconName::HardDrive,
            ViewId::Treemap => IconName::PanelBottom,
            ViewId::Ranking => IconName::SortDescending,
            ViewId::Duplicate => IconName::Copy,
            ViewId::Cleanup => IconName::Delete,
            ViewId::Audit => IconName::FileText,
            ViewId::Settings => IconName::Settings,
        }
    }

    /// 从命令行参数取视图（`--view treemap`）。
    ///
    /// 仅供自动化验证与调试：图形界面里正常走导航即可。
    pub fn from_slug(s: &str) -> Option<ViewId> {
        ViewId::ALL
            .into_iter()
            .find(|v| v.slug().eq_ignore_ascii_case(s))
    }

    /// 命令行用短名，与中文标签解耦（标签会改，脚本不该跟着改）。
    pub fn slug(self) -> &'static str {
        match self {
            ViewId::Overview => "overview",
            ViewId::Scan => "scan",
            ViewId::Treemap => "treemap",
            ViewId::Ranking => "ranking",
            ViewId::Duplicate => "duplicate",
            ViewId::Cleanup => "cleanup",
            ViewId::Audit => "audit",
            ViewId::Settings => "settings",
        }
    }

    /// 尚未实现的视图返回其剩余里程碑，供导航上标注「待做」。
    ///
    /// 标注是有意为之：宁可让占位页诚实说明"排期在 M3"，
    /// 也不要放一个能点但毫无反馈的空壳。
    pub fn pending_stage(self) -> Option<&'static str> {
        match self {
            ViewId::Duplicate => Some("M2"),
            ViewId::Cleanup => Some("M3"),
            ViewId::Audit => Some("M3"),
            ViewId::Settings => Some("M5"),
            ViewId::Overview | ViewId::Scan | ViewId::Treemap | ViewId::Ranking => None,
        }
    }

    /// 占位页文案：(副标题, 计划要点)。仅在 `pending_stage` 为 Some 时使用。
    fn plan(self) -> (&'static str, &'static [&'static str]) {
        match self {
            ViewId::Duplicate => (
                "M2 任务 2.4 / 2.5 · 依赖 M1 的同一份遍历结果，不二次走盘",
                &[
                    "三阶段检测：大小分组 → 首尾 4KB 快哈希 → 全文件 BLAKE3",
                    "每阶段独立进度、可中途取消；空文件单独归组",
                    "重复组视图 + 可解释的「建议保留」规则（mtime 最新 > 路径最浅）",
                ],
            ),
            ViewId::Cleanup => (
                "M3 · 全项目风险最高的阶段，护栏与能力必须同步交付",
                &[
                    "12 类 CleanupRule：临时文件 / 系统缓存 / 回收站 / 日志与转储…",
                    "预演汇总 + 三态勾选 + 无默认焦点的二次确认弹窗",
                    "试运行模式零磁盘写入；保护名单在 UI 与引擎两层拦截",
                ],
            ),
            ViewId::Audit => (
                "M3 任务 3.15（功能点 D10）",
                &[
                    "记录每次清理：时间 / 条目数 / 释放体积 / 删除方式 / 成功失败数",
                    "本地 SQLite 或追加式 JSONL 存储，可查最近 100 次并按日期筛选",
                    "F9 中断恢复依赖它做检查点",
                ],
            ),
            ViewId::Settings => (
                "M5 任务 5.1 / 5.2（功能点 G1 / G2）",
                &[
                    "三份名单统一管理：扫描排除 / 清理保护 / 自定义清理规则",
                    "主题三档（浅 / 深 / 跟随系统）+ 中英双语",
                    "冲突校验（同一路径既排除又清理）实时阻断保存 + 导入导出",
                ],
            ),
            ViewId::Overview | ViewId::Scan | ViewId::Treemap | ViewId::Ranking => ("", &[]),
        }
    }
}

/// 应用外壳。
pub struct AppShell {
    view: ViewId,
    session: Session,
    poll_task: Option<Task<()>>,
}

impl AppShell {
    /// 创建外壳。`auto_scan` 为 Some 时启动后立即扫描该路径
    /// （`--scan` 参数，用于自动化验证与命令行场景，免去人工点击）。
    /// `start_view` 在扫描启动**之后**生效，因此 `--scan X --view treemap`
    /// 能直接落在已有数据的下钻页，便于自动化截图验收。
    pub fn new_with_auto_scan(
        window: &mut Window,
        cx: &mut Context<Self>,
        auto_scan: Option<PathBuf>,
        start_view: Option<ViewId>,
    ) -> Self {
        let mut shell = Self::new(window, cx);
        if let Some(path) = auto_scan {
            shell.start_scan(path, cx);
        }
        if let Some(view) = start_view {
            shell.view = view;
        }
        shell
    }

    pub fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        let mut session = Session::new();
        session.load_volumes();
        Self {
            // 分区异步加载来源，首屏即总览（PRD 页面流）
            view: ViewId::Overview,
            session,
            poll_task: None,
        }
    }

    // ---- 导航 ----

    pub fn goto(&mut self, view: ViewId, cx: &mut Context<Self>) {
        self.view = view;
        cx.notify();
    }

    // ---- 扫描生命周期（唯一能 spawn 任务的地方） ----

    /// 启动扫描并切到扫描视图（R1：单击盘符卡片即扫描）。
    pub fn start_scan(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        // 旧任务先收掉，避免两次扫描的进度互相覆盖
        if let Some(h) = &self.session.handle {
            h.cancel();
        }
        let _ = self.session.begin(root);
        self.view = ViewId::Scan;
        self.spawn_poll(cx);
        cx.notify();
    }

    /// 重扫当前根路径（结果页「重新扫描」/ 空态「点击扫描」）。
    pub fn rescan(&mut self, cx: &mut Context<Self>) {
        if let Some(root) = self.session.scan_root.clone() {
            self.start_scan(root, cx);
        }
    }

    pub fn cancel_scan(&mut self, cx: &mut Context<Self>) {
        self.session.cancel();
        cx.notify();
    }

    pub fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        self.session.toggle_pause();
        cx.notify();
    }

    /// 回到「未扫描」状态并把用户送回总览（结果页「返回分区列表」）。
    pub fn reset_scan(&mut self, cx: &mut Context<Self>) {
        self.session.reset();
        self.view = ViewId::Overview;
        cx.notify();
    }

    pub fn reload_volumes(&mut self, cx: &mut Context<Self>) {
        self.session.load_volumes();
        cx.notify();
    }

    // ---- 空间下钻（A3） ----

    /// 单击矩形：选中，已在选中态则下钻（T4 交互约定）。
    pub fn treemap_click(&mut self, idx: u32, cx: &mut Context<Self>) {
        self.session.treemap_click(idx);
        cx.notify();
    }

    pub fn treemap_drill(&mut self, idx: u32, cx: &mut Context<Self>) {
        self.session.treemap_drill(idx);
        cx.notify();
    }

    pub fn treemap_up(&mut self, cx: &mut Context<Self>) {
        self.session.treemap_up();
        cx.notify();
    }

    /// 面包屑回退到第 `depth` 层（1 = 扫描根）。
    pub fn treemap_up_to(&mut self, depth: usize, cx: &mut Context<Self>) {
        self.session.treemap_up_to(depth);
        cx.notify();
    }

    /// 在资源管理器中打开指定节点对应的目录。
    pub fn treemap_open(&mut self, idx: u32, cx: &mut Context<Self>) {
        let Some(path) = self
            .session
            .tree()
            .map(|t| t.path_of(idx))
            .filter(|p| !p.is_empty())
        else {
            return;
        };
        // 失败提示留给 M3 的 toast 组件；这里静默，不打断用户当前操作
        let _ = crate::platform::open_dir(std::path::Path::new(&path));
        cx.notify();
    }

    // ---- 视图偏好 ----

    pub fn set_tab(&mut self, tab: RankTab, cx: &mut Context<Self>) {
        self.session.tab = tab;
        cx.notify();
    }

    pub fn set_include_system(&mut self, include: bool, cx: &mut Context<Self>) {
        self.session.include_system = include;
        cx.notify();
    }

    /// 启动轮询任务：每 100ms 读一次进度，扫完后取结果。
    ///
    /// 必须用 `cx.spawn`（而非 `background_spawn`）：
    /// 更新 UI 需要 `Context`，它只能在主线程使用。
    fn spawn_poll(&mut self, cx: &mut Context<Self>) {
        self.poll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                // 等待一个进度间隔，避免空转占满 CPU
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;

                let done = this
                    .update(cx, |shell, cx| {
                        let done = shell.session.poll_once();
                        cx.notify();
                        done
                    })
                    .unwrap_or(true);

                if done {
                    break;
                }
            }
        }));
    }
}

impl Render for AppShell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let fg = theme.foreground;
        let border = theme.border;

        let content = match self.view {
            ViewId::Overview => overview::render(&self.session, cx),
            ViewId::Scan => scan::render(&self.session, cx),
            ViewId::Ranking => ranking::render(&self.session, cx),
            ViewId::Treemap => treemap::render(&self.session, cx),
            other => self.render_pending(other, cx),
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(bg)
            .text_color(fg)
            .child(self.render_header(cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .border_t_1()
                    .border_color(border)
                    .child(self.render_nav(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .overflow_hidden()
                            .child(content),
                    ),
            )
    }
}

impl AppShell {
    /// 顶栏：品牌 + 当前视图（面包屑位）。全局操作（试运行/主题/设置）留到 M3/M5。
    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;

        div()
            .h(px(52.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .px_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("FxxkDisk"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child("磁盘空间查看与清理"),
                    )
                    .child(div().text_sm().text_color(border).child("/"))
                    .child(div().text_sm().child(self.view.label())),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .when(self.session.is_running(), |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(format!("扫描中 · {}", self.session.root_label("未知路径"))),
                        )
                    })
                    .child(div().text_xs().text_color(muted).child("M1.5")),
            )
    }

    /// 左侧导航（PRD IA 八项）。
    fn render_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // 颜色先取成 Copy 值：`theme` 是对 cx 的不可变借用，
        // 若它活到下面 `cx.listener` 处就会与闭包冲突。
        let theme = cx.theme();
        let border = theme.border;
        let popover = theme.popover;
        let items: Vec<AnyElement> = ViewId::ALL
            .iter()
            .map(|v| self.render_nav_item(*v, cx))
            .collect();

        div()
            .w(px(184.0))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(border)
            .bg(popover)
            .child(
                div()
                    .id("nav-list")
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .p_2()
                    .children(items),
            )
    }

    fn render_nav_item(&self, view: ViewId, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let active = self.view == view;
        let accent = theme.primary;
        let muted = theme.muted_foreground;
        let hover_bg = theme.muted;

        div()
            .id(("nav", view as usize))
            .flex()
            .items_center()
            .gap_2p5()
            .px_2p5()
            .py_2()
            .rounded_md()
            .cursor_pointer()
            .when(active, |d| d.bg(accent.opacity(0.10)))
            .when(!active, |d| d.hover(move |d| d.bg(hover_bg)))
            .on_click(cx.listener(move |shell, _, _, cx| shell.goto(view, cx)))
            .child(
                Icon::new(view.icon())
                    .text_color(if active { accent } else { muted })
                    .with_size(px(16.0)),
            )
            .child(
                div()
                    .flex_1()
                    .text_sm()
                    .when(active, |d| {
                        d.font_weight(FontWeight::MEDIUM).text_color(accent)
                    })
                    .when(!active, |d| d.text_color(muted))
                    .child(view.label()),
            )
            .when(view.pending_stage().is_some(), |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(view.pending_stage().unwrap_or("")),
                )
            })
            .into_any_element()
    }

    /// 未实现视图的占位页：说明排期与计划要点，而不是留一个空白页。
    fn render_pending(&self, view: ViewId, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let (subtitle, bullets) = view.plan();
        let stage = view.pending_stage().unwrap_or("");

        let points: Vec<AnyElement> = bullets
            .iter()
            .map(|b| {
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .child(div().text_sm().text_color(muted).child("·"))
                    .child(div().text_sm().text_color(muted).child(*b))
                    .into_any_element()
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .size_full()
            .p_6()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(view.label()),
                    )
                    .child(div().text_xs().text_color(muted).child(subtitle)),
            )
            .child(
                Empty::new()
                    .header(
                        EmptyHeader::new()
                            .media(
                                EmptyMedia::new()
                                    .with_variant(EmptyMediaVariant::Icon)
                                    .child(
                                        Icon::new(view.icon())
                                            .text_color(muted)
                                            .with_size(px(24.0)),
                                    ),
                            )
                            .title(
                                EmptyTitle::new().child(format!("该页面排期在 {stage}，尚未交付")),
                            )
                            .description(
                                EmptyDescription::new()
                                    .child("该页面尚未开发完成，以下是计划提供的能力"),
                            ),
                    )
                    .child(div().flex().flex_col().gap_1().children(points))
                    .child(
                        Button::new("pending-goto-overview")
                            .label("返回总览")
                            .on_click(
                                cx.listener(|shell, _, _, cx| shell.goto(ViewId::Overview, cx)),
                            ),
                    ),
            )
            .into_any_element()
    }
}

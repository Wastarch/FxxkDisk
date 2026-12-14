//! 扫描视图（M1 主体界面）。
//!
//! 覆盖功能点：A1 分区概览、A2 容量可视化、A4 Top N 榜单、
//! A7 隐藏文件开关、E1 进度、E2 取消暂停、E6 结果操作。
//!
//! # 状态管理要点
//!
//! GPUI 的 `Context` 不是 `Send`，扫描在独立线程跑，UI 侧靠**轮询**取进度。
//! 因此需要：
//! 1. 一个 `cx.spawn` 循环，按 100ms 节奏读取 `ScanHandle::poll_progress`
//! 2. 扫描结束后取 `ScanOutcome`，切成可渲染的列表数据
//!
//! 轮询而非事件驱动是不得已的选择，但好处是简单 ——
//! 不需要在 UI 线程和扫描线程之间做复杂的同步。

use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::empty::{
    Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::Icon;
use gpui_kit::*;

use crate::core::scan::{
    self, EntryRank, RankTab, ScanConfig, ScanHandle, ScanOutcome, ScanProgress, pick_ranks,
};
use crate::core::units::{Base, format_size};
use crate::platform::windows::volume::WinVolumeProvider;
use crate::platform::{VolumeInfo, VolumeProvider};
use crate::ui::widgets::{
    CapacityBar, ElementWhenExt as _, UsageRing, capacity_summary, usage_text_color,
    volume_kind_label,
};

/// 扫描阶段。
#[derive(Debug, Clone, PartialEq)]
enum Phase {
    /// 未开始，展示分区列表
    Idle,
    /// 扫描中
    Running,
    /// 已完成
    Done,
    /// 启动失败
    Failed(String),
}

/// 主视图。
pub struct ScanView {
    /// 分区列表
    volumes: Vec<VolumeInfo>,
    /// 分区列表加载错误
    volume_error: Option<String>,

    phase: Phase,
    /// 当前扫描控制句柄
    handle: Option<ScanHandle>,
    /// 最新进度
    progress: Option<ScanProgress>,
    /// 扫描结果
    outcome: Option<ScanOutcome>,
    /// 本次扫描的根路径（结果页标题与「重新扫描」用，R1 已确认交互）
    scan_root: Option<std::path::PathBuf>,

    /// 榜单切换
    tab: RankTab,
    /// Top N 容量
    top_n: usize,
    /// 是否包含系统/隐藏文件（A7）
    include_system: bool,

    /// 轮询任务句柄
    _poll_task: Option<Task<()>>,
}

impl ScanView {
    /// 创建视图。`auto_scan` 为 Some 时，启动后立即扫描该路径
    /// （用于 CLI 快速启动与自动化验证，免去人工点击）。
    pub fn new_with_auto_scan(
        window: &mut Window,
        cx: &mut Context<Self>,
        auto_scan: Option<std::path::PathBuf>,
    ) -> Self {
        let mut view = Self::new(window, cx);
        if let Some(path) = auto_scan {
            view.start_scan_path(path, cx);
        }
        view
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            volumes: Vec::new(),
            volume_error: None,
            phase: Phase::Idle,
            handle: None,
            progress: None,
            outcome: None,
            scan_root: None,
            tab: RankTab::Files,
            top_n: 100,
            include_system: true,
            _poll_task: None,
        };

        view.load_volumes(cx);
        // 首次进入时聚焦，让键盘用户可以立刻用 Tab 导航
        let _ = window;
        view
    }

    /// 枚举分区。失败时记录错误但不崩溃 —— 概览页显示提示即可。
    fn load_volumes(&mut self, cx: &mut Context<Self>) {
        let provider = WinVolumeProvider::new();
        match provider.list_volumes() {
            Ok(vols) => {
                self.volumes = vols;
                self.volume_error = None;
            }
            Err(e) => {
                self.volume_error = Some(format!("{e:?}"));
                self.volumes = Vec::new();
            }
        }
        cx.notify();
    }

    /// 启动扫描指定路径（R1 已确认：单击盘符卡片即扫描，不再走「选中→按钮」两步）。
    fn start_scan_path(&mut self, root: std::path::PathBuf, cx: &mut Context<Self>) {
        let cfg = ScanConfig {
            roots: vec![root.clone()],
            threads: 8,
            top_n: self.top_n,
            include_system: self.include_system,
            ..Default::default()
        };

        match scan::start(cfg) {
            Ok(handle) => {
                self.handle = Some(handle);
                self.phase = Phase::Running;
                self.scan_root = Some(root);
                self.progress = None;
                self.outcome = None;
                self.spawn_poll(cx);
            }
            Err(e) => {
                self.phase = Phase::Failed(e);
            }
        }
        cx.notify();
    }

    /// 启动轮询任务：每 100ms 读一次进度，扫完后取结果。
    ///
    /// 这里必须用 `cx.spawn`（而非 `background_spawn`），
    /// 因为更新 UI 需要 `Context`，而它只能在主线程使用。
    fn spawn_poll(&mut self, cx: &mut Context<Self>) {
        self._poll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                // 等待一个进度间隔，避免空转占满 CPU
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;

                let done = this
                    .update(cx, |view, cx| {
                        let Some(handle) = &view.handle else {
                            return true;
                        };

                        if let Some(p) = handle.poll_progress() {
                            view.progress = Some(p);
                        }

                        if handle.is_finished() {
                            // 取走结果（handle 会被消费）
                            if let Some(h) = view.handle.take() {
                                let outcome = h.wait();
                                view.outcome = Some(outcome);
                                view.phase = Phase::Done;
                            }
                            cx.notify();
                            return true;
                        }

                        cx.notify();
                        false
                    })
                    .unwrap_or(true);

                if done {
                    break;
                }
            }
        }));
    }

    fn cancel_scan(&mut self, cx: &mut Context<Self>) {
        if let Some(h) = &self.handle {
            h.cancel();
        }
        cx.notify();
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        if let Some(h) = &self.handle {
            if h.is_paused() {
                h.resume();
            } else {
                h.pause();
            }
        }
        cx.notify();
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        if let Some(h) = &self.handle {
            h.cancel();
        }
        self.handle = None;
        self.phase = Phase::Idle;
        self.progress = None;
        self.outcome = None;
        cx.notify();
    }

    /// 当前应展示的榜单数据。
    fn current_ranks(&self) -> &[EntryRank] {
        pick_ranks(self.outcome.as_ref(), self.tab)
    }
}

impl Render for ScanView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let border = theme.border;

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(bg)
            .text_color(fg)
            .child(self.render_header(cx, border, muted))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(match &self.phase {
                        Phase::Idle => self.render_volumes(cx).into_any_element(),
                        Phase::Running => self.render_running(cx).into_any_element(),
                        Phase::Done => self.render_result(cx).into_any_element(),
                        Phase::Failed(e) => {
                            let msg = e.clone();
                            self.render_error(&msg, cx).into_any_element()
                        }
                    }),
            )
    }
}

impl ScanView {
    /// 顶部工具栏。
    fn render_header(&self, cx: &mut Context<Self>, border: Hsla, muted: Hsla) -> impl IntoElement {
        let is_running = self.phase == Phase::Running;

        div()
            .h(px(52.0))
            .flex()
            .items_center()
            .justify_between()
            .px_4()
            .border_b_1()
            .border_color(border)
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
                            .checked(self.include_system)
                            .on_change(cx.listener(|this, v: &bool, _, cx| {
                                this.include_system = *v;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("refresh")
                            .label("刷新分区")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.load_volumes(cx);
                            })),
                    )
                    .when(is_running, |d| {
                        d.child(
                            Button::new("pause")
                                .label(if self.handle.as_ref().is_some_and(|h| h.is_paused()) {
                                    "继续"
                                } else {
                                    "暂停"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_pause(cx);
                                })),
                        )
                        .child(
                            Button::new("cancel")
                                .label("取消")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_scan(cx);
                                })),
                        )
                    }),
                    // 顶栏不再放「开始扫描」：R1 确认后扫描入口统一为单击盘符卡片，
                    // 顶栏按钮在无选中目标时无从下手，属误导性控件。
            )
    }

    /// 分区概览页。
    fn render_volumes(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;

        if let Some(err) = &self.volume_error {
            return div()
                .p_6()
                .child(format!("无法读取分区信息：{err}"))
                .into_any_element();
        }

        // 汇总所有本地盘的使用率，用于顶部环形图
        let (total_used, total_size) = self
            .volumes
            .iter()
            .filter(|v| v.kind == crate::platform::VolumeKind::Fixed)
            .fold((0u64, 0u64), |(u, t), v| {
                (u + v.used_bytes(), t + v.total_bytes)
            });
        let overall = if total_size == 0 {
            0.0
        } else {
            total_used as f64 / total_size as f64 * 100.0
        };

        div()
            .flex()
            .flex_col()
            .p_6()
            .gap_5()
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
            .child({
                // 先收集成 Vec 再传给 children：
                // `children` 要求闭包可逃逸，而 render_volume_card 借用了 cx，
                // 若在 map 里直接借用会触发 "captured variable cannot escape FnMut"。
                let cards: Vec<_> = self
                    .volumes
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        self.render_volume_card(i, v, cx, border, muted)
                            .into_any_element()
                    })
                    .collect();
                div().flex().flex_col().gap_3().children(cards)
            })
            .into_any_element()
    }

    fn render_volume_card(
        &self,
        idx: usize,
        vol: &VolumeInfo,
        cx: &mut Context<Self>,
        border: Hsla,
        muted: Hsla,
    ) -> impl IntoElement {
        let used = vol.used_bytes();
        let percent = vol.usage_percent();
        let theme = cx.theme();
        // 文字单独取色：浅色主题下 accent 直接作文字对比度不够
        let text_color = usage_text_color(percent, theme.warning, theme.danger, theme.foreground);

        // R1 已确认：**单击卡片即开始扫描该盘**，无「选中→按钮」两步。
        // 视觉上用 hover 主色边框提示可点击（选中态随两步交互一并移除）。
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
            .on_click(cx.listener(move |this, _, _, cx| {
                let root = std::path::PathBuf::from(&this.volumes[idx].mount_point);
                this.start_scan_path(root, cx);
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
    }

    /// 扫描进行中。
    fn render_running(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // 主题色在使用前取出：闭包内不能再借用 cx
        let danger = cx.theme().danger;
        let muted = cx.theme().muted_foreground;
        let mono_family = cx.theme().mono_font_family.to_string();

        div()
            .flex()
            .flex_col()
            .p_6()
            .gap_4()
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("正在扫描…"),
            )
            .child(match &self.progress {
                Some(p) => {
                    let files = p.files;
                    let dirs = p.dirs;
                    let bytes = p.bytes;
                    let elapsed = p.elapsed.as_secs_f64();
                    let rate = p.files_per_sec();
                    let denied = p.denied;
                    let io_err = p.io_errors;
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
                            gpui_kit::component::progress::Progress::new("scan-progress")
                                .loading(true),
                        )
                        .child(
                            div()
                                .grid()
                                .grid_cols(4)
                                .gap_4()
                                .child(stat_block("已扫描文件", &format_count(files), &mono_family))
                                // 目录在"发现并入队"时即计数，此时尚未处理，
                    // 因此标签用"已发现"而非"已扫描"，避免误导
                    .child(stat_block("已发现目录", &format_count(dirs), &mono_family))
                                .child(stat_block("累计大小", &format_size(bytes, Base::Decimal), &mono_family))
                                .child(stat_block("耗时", &format!("{elapsed:.1}s"), &mono_family)),
                        )
                        .child(div().text_sm().child(format!("速度：{rate:.0} 文件/秒")))
                        .when(denied > 0 || io_err > 0, |d| {
                            d.child(div().text_sm().text_color(danger).child(format!(
                                "已跳过 {denied} 个无权限目录、{io_err} 个 IO 错误"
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
                None => div().text_sm().child("正在枚举目录…").into_any_element(),
            })
    }

    /// 扫描结果页。
    fn render_result(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;

        let Some(o) = &self.outcome else {
            return div().p_6().child("无结果").into_any_element();
        };

        let p = &o.progress;
        let ranks = self.current_ranks();
        let tab = self.tab;
        // 路径/数字一律等宽（tokens.md font.mono；mono 字体族来自主题，不硬编码）
        let mono_family = cx.theme().mono_font_family.to_string();

        // R1 空结果态：文件与目录榜单都为空时，不允许只渲染空表格，
        // 必须给出「点击扫描」明确指引（page-templates.md 第 4 节）。
        if o.top_files.is_empty() && o.top_dirs.is_empty() {
            return self.render_empty_result(cx).into_any_element();
        }

        let root_label = self
            .scan_root
            .as_ref()
            .map(|r| r.display().to_string())
            .unwrap_or_else(|| "未知路径".to_string());

        div()
            .flex().flex_col()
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
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(format!("「{root_label}」的扫描结果")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("rescan")
                                    .primary()
                                    .label("重新扫描")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(root) = this.scan_root.clone() {
                                            this.start_scan_path(root, cx);
                                        }
                                    })),
                            )
                            .child(
                                Button::new("back")
                                    .label("返回分区列表")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.reset(cx);
                                    })),
                            ),
                    ),
            )
            .child(
                // 统计块：文件 / 目录 / 总大小 / 耗时（等宽数字，设计稿第 2 帧）
                div()
                    .flex()
                    .gap_6()
                    .child(stat_block("文件", &format_count(p.files), &mono_family))
                    .child(stat_block("目录", &format_count(p.dirs), &mono_family))
                    .child(stat_block("总大小", &format_size(p.bytes, Base::Decimal), &mono_family))
                    .child(stat_block("耗时", &format!("{:.2}s", p.elapsed.as_secs_f64()), &mono_family)),
            )
            .when(p.denied > 0 || p.io_errors > 0, |d| {
                d.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .bg(theme.warning.opacity(0.12))
                        .text_sm()
                        .child(format!(
                            "{} 个目录因权限不足未扫描，{} 个出现 IO 错误。以管理员身份运行可覆盖更多目录。",
                            p.denied, p.io_errors
                        )),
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
                            .label(format!("最大文件 ({})", o.top_files.len()))
                            .when(tab == RankTab::Files, |b| b.primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.tab = RankTab::Files;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("tab-dirs")
                            .label(format!("最大目录 ({})", o.top_dirs.len()))
                            .when(tab == RankTab::Dirs, |b| b.primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.tab = RankTab::Dirs;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                // 榜单表体
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(theme.popover)
                    .child(
                        div()
                            .flex().flex_col()
                            .child(
                                // 表头
                                div()
                                    .flex()
                                    .px_3()
                                    .py_2()
                                    .border_b_1()
                                    .border_color(border)
                                    .text_xs()
                                    .text_color(muted)
                                    .child(div().w(px(56.0)).child("#"))
                                    .child(div().w(px(110.0)).child("大小"))
                                    .when(tab == RankTab::Dirs, |d| {
                                        d.child(div().w(px(90.0)).child("文件数"))
                                    })
                                    .child(div().flex_1().child("路径")),
                            )
                            .child(
                                // 榜单行。Top N 最多 500 行，且都带尺寸固定的行高，
                                // 用 overflow 滚动即可，不必引入虚拟列表。
                                div().id("rank-scroll").overflow_y_scroll().children(
                                    ranks.iter().enumerate().map(|(i, e)| {
                                        let size = format_size(e.size, Base::Decimal);
                                        let count = e.file_count;
                                        let path = e.path.display().to_string();
                                        div()
                                            .flex()
                                            .px_3()
                                            .py_1p5()
                                            .text_sm()
                                            .font_family(mono_family.clone())
                                            .border_b_1()
                                            .border_color(border.opacity(0.4))
                                            .child(div().w(px(56.0)).text_color(muted).child(format!("{}", i + 1)))
                                            .child(div().w(px(110.0)).child(size))
                                            .when(tab == RankTab::Dirs, |d| {
                                                d.child(div().w(px(90.0)).text_color(muted).child(format_count(count)))
                                            })
                                            .child(div().flex_1().overflow_hidden().child(path))
                                    }),
                                ),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// 空结果态（R1 已确认）：文件与目录榜单均为空时，
    /// 必须给出「点击扫描」明确指引，禁止只渲染空表格（设计稿第 3 帧）。
    fn render_empty_result(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let root_label = self
            .scan_root
            .as_ref()
            .map(|r| r.display().to_string())
            .unwrap_or_else(|| "该盘符".to_string());

        div()
            .flex()
            .flex_col()
            .p_6()
            .gap_4()
            .size_full()
            .child(
                // 空态下没有可重扫的数据差异，保留「返回分区列表」出口即可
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
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reset(cx);
                            })),
                    ),
            )
            .child(
                Empty::new()
                    .header(
                        EmptyHeader::new()
                            .media(
                                EmptyMedia::new()
                                    .with_variant(EmptyMediaVariant::Icon)
                                    .child(Icon::new(IconName::SearchX).text_color(muted)),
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
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(root) = this.scan_root.clone() {
                                    this.start_scan_path(root, cx);
                                }
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(format!("点击后将重新扫描 {root_label} 并刷新结果")),
                    ),
            )
    }

    fn render_error(&self, msg: &str, cx: &mut Context<Self>) -> impl IntoElement {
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
            .child(div().text_sm().child(msg.to_string()))
            .child(
                Button::new("retry")
                    .label("返回")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.reset(cx);
                    })),
            )
    }
}

/// 小统计块：上面标签，下面数值（数值等宽字体，tokens.md font.mono 约定）。
fn stat_block(label: &str, value: &str, mono_family: &str) -> impl IntoElement {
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

/// 千分位数字。
fn format_count(n: u64) -> String {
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

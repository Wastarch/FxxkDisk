//! 设计 Token → gpui 语义主题映射（M1.5 U2）。
//!
//! **整个 `ui/` 只有本文件允许出现具体色值**；视图代码一律引用
//! `cx.theme()` 的语义字段，禁止硬编码（tokens.md 第 8 节 / A2 验收条款）。
//!
//! # 语义映射表（docs/dev/design/tokens.md）
//!
//! | 设计 Token | 值 | gpui 语义字段 | 说明 |
//! |---|---|---|---|
//! | `color.bg` | `#F8FAFC` | `background` | 页面背景 |
//! | `color.surface` | `#FFFFFF` | `popover` | gpui 无 `card` 字段，卡片/表容器借用 popover |
//! | `color.border` | `#E2E8F0` | `border` | 1px 分层边框 |
//! | `color.track` | `#E9EEF5` | `muted` | 容量条/环形图轨道（capacity.rs 既有约定） |
//! | `color.text` | `#0F172A` | `foreground` | 主文本 |
//! | `color.muted` | `#64748B` | `muted_foreground` | 次要文本 |
//! | `color.primary` | `#2563EB` | `primary` / `link` / `ring` / `chart_2` | 主色；chart_2 是 capacity.rs 正常档填充 |
//! | `color.warn` | `#D97706` | `warning` | 80% 阈值、权限提示 |
//! | `color.danger` | `#DC2626` | `danger` | 90% 阈值、危险档 |
//! | `color.success` | `#16A34A` | `success` | 安全档（M3 风险标签用） |
//! | `radius.control` | 8 | `radius` | 控件圆角 |
//! | `radius.card` | 12 | `radius_lg` | 卡片/弹窗圆角 |
//!
//! 字体不在此覆写：Windows 下 `.SystemUIFont`（Segoe UI 栈）与默认等宽
//! （Consolas 栈）即满足 tokens.md 的 `font.ui` / `font.mono` 要求。
//! 密度档 U4（2026-12-16）已确认「紧凑偏标准」，具体尺度在 tokens.md 的
//! `density` 段维护；当前 UI 的 32px 控件 / 14px 正文基线保持不变。
//! 深色主题（M5/G2）在此文件追加一组 Token 覆写即可，阈值语义不变。

// gpui 类型一律经 gpui_kit 再导出使用（本项目无直接 gpui 依赖）
use gpui_kit::component::Theme;
use gpui_kit::{App, Hsla, px, rgb};

/// 把设计 Token 写入全局主题。
///
/// 必须在 `gpui_kit::init(cx)` 之后、打开窗口之前调用一次。
/// 用 `Theme::update` 而非 `global_mut`：后者不会同步 `tokens`/Base 投影，
/// 会出现"按钮文字用了新色、按钮背景还是旧色"的漂移（gpui 文档明确警告）。
pub fn apply(cx: &mut App) {
    Theme::update(cx, |theme| {
        // 中性灰阶
        theme.background = rgb(0xF8FAFC).into();
        theme.popover = rgb(0xFFFFFF).into();
        theme.border = rgb(0xE2E8F0).into();
        theme.muted = rgb(0xE9EEF5).into();
        theme.foreground = rgb(0x0F172A).into();
        theme.muted_foreground = rgb(0x64748B).into();

        // 主色 #2563EB（PRD 未决项 2：默认推导值，有品牌色时改此处即可）
        let primary: Hsla = rgb(0x2563EB).into();
        theme.primary = primary;
        theme.primary_hover = rgb(0x1D4ED8).into();
        theme.primary_active = rgb(0x1E40AF).into();
        theme.primary_foreground = rgb(0xFFFFFF).into();
        theme.link = primary;
        theme.ring = primary;
        // chart_2：capacity.rs 的容量条/环形图正常档填充
        // （不能用 accent：shadcn 语义下它是浅色高亮背景，白底不可见）
        theme.chart_2 = primary;

        // Treemap 分类色（tokens.md `chart_1..chart_7`）。
        //
        // 约束是「面积色低饱和」：视图层统一用 `opacity(0.22)` 作填充、本色作描边，
        // 因此这里给的是**本色**而非最终色。chart_2 不在此重复设置 ——
        // 它同时是容量条正常档的颜色，改了会让总览页的进度条变味。
        theme.chart_1 = rgb(0x6C8EC7).into(); // 蓝
        theme.chart_3 = rgb(0x5FA08C).into(); // 青绿
        theme.chart_4 = rgb(0x8B7EC8).into(); // 紫
        theme.chart_5 = rgb(0xC08A4A).into(); // 赭

        // 语义色
        theme.warning = rgb(0xD97706).into();
        theme.danger = rgb(0xDC2626).into();
        theme.success = rgb(0x16A34A).into();

        // 按钮 primary 变体有**独立**的一份令牌，不跟随 `primary` 回落。
        //
        // 实测：只改 `theme.primary` 时，`.primary()` 按钮与 `primary` 态 Tab
        // 仍是主题文件里的默认深色（近黑），与设计稿的 #2563EB 不一致。
        // 原因是 Button 取色走 `tokens.button_primary`（可为渐变），
        // 而默认主题显式给了它值，回落链不会生效。
        // 这四个字段必须一起写，`Theme::update` 会把它们同步回 tokens。
        theme.button_primary = primary;
        theme.button_primary_hover = rgb(0x1D4ED8).into();
        theme.button_primary_active = rgb(0x1E40AF).into();
        theme.button_primary_foreground = rgb(0xFFFFFF).into();

        // 圆角：控件 8 / 卡片弹窗 12
        theme.radius = px(8.0);
        theme.radius_lg = px(12.0);
    });
}

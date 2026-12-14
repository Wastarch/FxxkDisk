//! FxxkDisk —— 硬盘空间查看与清理工具
//!
//! M0 阶段：验证工具链、窗口、主题 token 与组件库。

use gpui_kit::component::label::Label;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;

struct AppView;

impl Render for AppView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(Label::new("FxxkDisk"))
            .child(Label::new("M0 · 环境验证通过"))
    }
}

fn main() {
    application()
        .with_assets(assets::Assets)
        .run(|cx| {
            init(cx);

            open_window(WindowOptions::default(), cx, |window, cx| {
                window.set_window_title("FxxkDisk");
                cx.new(|_| AppView)
            })
            .detach_and_log_err(cx);
        });
}

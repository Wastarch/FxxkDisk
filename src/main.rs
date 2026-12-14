//! FxxkDisk —— 硬盘空间查看与清理工具
//!
//! 入口只负责：启动应用、初始化组件层、打开主窗口。
//! 业务逻辑在 `core`，界面在 `ui`。

use std::path::PathBuf;

use fxxk_disk::ui::theme as design_tokens;
use fxxk_disk::ui::views::scan::ScanView;
use gpui_kit::*;

fn main() {
    // 支持 `--scan <路径>`：启动后立即扫描该路径。
    // 这一是为了自动化验证省去人工点击，二是 G4 命令行能力的第一步。
    let auto_scan: Option<PathBuf> = {
        let args: Vec<String> = std::env::args().skip(1).collect();
        args.windows(2)
            .find(|w| w[0] == "--scan")
            .map(|w| PathBuf::from(&w[1]))
    };

    application().with_assets(assets::Assets).run(move |cx| {
        init(cx);
        // M1.5 U2：设计 Token 覆写（唯一允许出现具体色值的地方在 ui/theme.rs）
        design_tokens::apply(cx);

        open_window(WindowOptions::default(), cx, move |window, cx| {
            window.set_window_title("FxxkDisk · 磁盘空间管理");
            window.resize(size(px(1000.0), px(700.0)));
            cx.new(|cx| ScanView::new_with_auto_scan(window, cx, auto_scan.clone()))
        })
        .detach_and_log_err(cx);
    });
}

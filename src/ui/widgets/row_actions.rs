//! 结果行操作（E6）：打开所在位置、复制路径。
//!
//! 行内悬停按钮与右键菜单共用这里的动作实现；后续重复组等结果视图
//! 直接复用，不在各视图重复写 Explorer / 剪贴板逻辑。

use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::*;

/// 在资源管理器中打开路径：目录打开目录本身，文件定位并选中。
pub fn open_location(path: &Path, is_dir: bool) {
    let result = if is_dir {
        crate::platform::open_dir(path)
    } else {
        crate::platform::reveal(path)
    };
    // 失败提示留给 M3 的 toast；这里保持静默，避免打断当前操作。
    let _ = result;
}

/// 把完整路径写入剪贴板。
pub fn copy_path(path: &str, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(path.to_owned()));
}

/// 生成结果行的右键菜单。
///
/// builder 是 `Fn`，可能被多次调用，因此路径在每次打开菜单时再克隆。
pub fn context_menu(
    path: PathBuf,
    is_dir: bool,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    let path_text = path.display().to_string();
    move |menu, _, _| {
        let open_path = path.clone();
        let copy_text = path_text.clone();
        menu.item(
            PopupMenuItem::new("打开所在位置")
                .icon(IconName::FolderOpen)
                .on_click(move |_, _, _| open_location(&open_path, is_dir)),
        )
        .item(
            PopupMenuItem::new("复制路径")
                .icon(IconName::Copy)
                .on_click(move |_, _, cx| copy_path(&copy_text, cx)),
        )
    }
}

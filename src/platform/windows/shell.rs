//! 资源管理器交互（对应功能点 E6：打开位置）。
//!
//! # 为什么用 spawn 而不是 status
//!
//! `explorer.exe` 即使成功打开窗口，退出码也常是 1（历史遗留行为），
//! 用 `status()` 会得到"打开失败"的假错误。因此只负责拉起进程，不看退出码。
//!
//! 调用是**非阻塞**的（`spawn` 立即返回），可以安全地在 UI 线程里调用。

use std::path::Path;
use std::process::Command;

/// 在资源管理器中打开目录。
pub fn open_dir(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("目录不存在：{}", path.display()));
    }
    Command::new("explorer.exe")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法打开资源管理器：{e}"))
}

/// 在资源管理器中打开目录并选中指定条目。
pub fn reveal(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("路径不存在：{}", path.display()));
    }
    // /select 要求参数紧跟逗号且整段作为**一个**参数传入
    let arg = format!("/select,{}", path.display());
    Command::new("explorer.exe")
        .arg(arg)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法打开资源管理器：{e}"))
}

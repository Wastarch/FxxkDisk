//! 路径安全与保护名单（M1 任务 1.3，覆盖功能点 F5、D5）。
//!
//! 两个子模块：
//! - [`path`]：路径规范化、长路径、大小写不敏感比较、符号链接判定
//! - [`protect`]：保护名单，决定"哪些路径绝对不可删"

pub mod path;
pub mod protect;

pub use path::{MAX_PATH_LEGACY, NormalizedPath, PathGuard};
pub use protect::{ProtectList, ProtectionLevel};

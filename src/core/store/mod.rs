//! 本地持久化。
//!
//! - [`config`]：应用配置读写（M1 任务 1.7 的持久化部分）
//! - [`audit`]：清理审计日志（阶段 1 序号 5 / D10）
//!
//! M4 增加扫描快照与增量缓存。

pub mod audit;
pub mod config;

pub use audit::AuditRecord;
pub use config::{
    AppConfig, add_protect_path, load_protect_list, remove_protect_path, save_protect_list,
};

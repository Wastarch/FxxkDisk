//! 本地持久化。
//!
//! - [`config`]：应用配置读写（M1 任务 1.7 的持久化部分）
//!
//! M3 会在此增加审计日志，M4 增加扫描快照与增量缓存。

pub mod config;

pub use config::AppConfig;

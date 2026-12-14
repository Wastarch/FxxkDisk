//! 视图（一一对应 PRD 第 5 节的信息架构）。
//!
//! 每个视图只做两件事：读 `Session`、发意图给 `AppShell`。
//! 不持有扫描状态，不 spawn 任务 —— 那些是外壳的职责。

pub mod overview;
pub mod ranking;
pub mod scan;
pub mod treemap;

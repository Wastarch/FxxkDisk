//! 与 UI 无关的纯逻辑层。
//!
//! 约束：本模块**不得**依赖 `gpui`，以保证核心算法可在无窗口环境下测试。

pub mod analyze;
pub mod cleanup;
pub mod guard;
pub mod scan;
pub mod store;
pub mod units;

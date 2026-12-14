//! FxxkDisk 核心库。
//!
//! 分层约束：`ui` → `core` → `platform`，单向依赖。
//! 本 crate 保证 `core` 不依赖 `gpui`，核心算法可脱离窗口做单元测试。

pub mod core;
pub mod platform;

pub use core::units;

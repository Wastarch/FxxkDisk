//! FxxkDisk 核心库。
//!
//! 分层约束：`ui` → `core` → `platform`，单向依赖。
//! `core` 不依赖 `gpui`，核心算法可脱离窗口做单元测试。

pub mod core;
pub mod platform;

// UI 层依赖 GPUI 的深层宏（div() 链式构建 + derive(IntoElement)），
// 在 `cargo test` 的 --test 构建下会让 rustc 栈溢出。
// 因此测试构建排除 UI —— UI 中的纯逻辑已抽成独立函数并有单测，
// 这部分由 capacity.rs / element_ext.rs 的测试覆盖（它们不依赖 GPUI 宏展开路径）。
#[cfg(not(test))]
pub mod ui;

pub use core::units;

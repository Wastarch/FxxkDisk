//! Windows 平台实现。
//!
//! 所有 `unsafe` 与 Win32 调用集中在此，业务层不感知。

pub mod fileid;
pub mod media;
pub mod recycle;
pub mod shell;
pub mod usn;
pub mod volume;

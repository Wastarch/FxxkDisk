//! UI 层。
//!
//! 依赖方向：`ui` → `core` → `platform`。UI 不直接调系统 API。
//!
//! - [`app`]：应用外壳（左侧导航 + 视图路由），持有唯一的会话状态
//! - [`session`]：跨视图共享的扫描状态，纯状态变换不碰 UI
//! - [`views`]：各视图渲染，只读状态 + 发意图
//! - [`widgets`]：组件库没有的自绘部件

pub mod app;
pub mod i18n;
pub mod session;
pub mod theme;
pub mod views;
pub mod widgets;

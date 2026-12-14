//! 空间分析与去重。
//!
//! - `tree`：目录体积树，扫描时顺带攒出，是 Treemap 的数据底座（M1 1.9）
//! - `treemap`：squarified 布局算法，纯几何、纯函数（M1 1.9）
//!
//! M2 将在此追加：文件类型分类（2.1）、扩展名聚合（2.2）、三阶段重复检测（2.4）。

pub mod tree;
pub mod treemap;

pub use tree::{DEFAULT_MAX_DEPTH, DEFAULT_MAX_NODES, SpaceNode, SpaceTree, TreeBuilder};
pub use treemap::{Rect, Strip, squarify, squarify_strips};

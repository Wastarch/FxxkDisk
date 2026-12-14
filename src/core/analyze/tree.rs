//! 目录体积树：Treemap 的数据底座（M1 任务 1.9）。
//!
//! # 为什么不能只靠 Top N
//!
//! 扫描内核为省内存只保留聚合值与 Top N 堆（见 `core::scan::types` 的模块注释），
//! 但 Treemap 要回答的是「这个目录下**每个**子目录各占多少」，Top N 答不了 ——
//! 第 101 大的子目录不该凭空消失，否则矩形面积之和小于父目录，图就撒了谎。
//!
//! 因此这里在扫描过程中顺带攒一棵**有界**的目录树：
//!
//! - 只保留前 [`DEFAULT_MAX_DEPTH`] 层（含扫描根），更深的目录折算进最近的祖先；
//! - 节点数上限 [`DEFAULT_MAX_NODES`]，撞上限后同样折算，保证内存可预期；
//! - 每个节点只存**末级名**，完整路径靠父链拼出来 —— 存 `PathBuf` 会让
//!   十万级目录直接吃掉几十 MB。
//!
//! # 记账口径（面积必须守恒）
//!
//! ```text
//! total_bytes(node) = direct_bytes + folded_bytes + Σ total_bytes(child)
//! ```
//!
//! - `direct_bytes`：本目录**直属文件**的体积（不含子目录）
//! - `folded_bytes`：因超深/超节点上限而被折算进来的体积
//!
//! 三者相加恒等于扫描内核统计到的总体积，因此 Treemap 的面积总和
//! 与结果页的「总大小」永远对得上 —— 这是这类工具最容易翻车的地方。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 默认可保留层级（含扫描根节点本身）。
///
/// 5 层意味着「根 → 子 → 孙 → 曾孙 → 玄孙」，对空间定位足够；
/// 再深的层级用户真正需要的不是矩形而是搜索。
pub const DEFAULT_MAX_DEPTH: u32 = 5;

/// 节点数上限。撞上限后新目录折算进最近的已存在祖先。
///
/// 单节点约占 `String(24) + Vec(24) + 6×u64(48) + u32 + bool` ≈ 110 字节，
/// 20 万节点约 22 MB，仍在性能预算（400 MB）内。
pub const DEFAULT_MAX_NODES: usize = 200_000;

/// 树节点。索引即 `u32` 下标，避免 `Rc`/`Box` 递归结构带来的析构开销。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpaceNode {
    /// 末级名（扫描根节点存完整路径）
    pub name: String,
    /// 父节点索引；仅合成根为 `None`
    pub parent: Option<u32>,
    /// 子节点索引，`finish()` 后按体积降序
    pub children: Vec<u32>,
    /// 本目录直属文件的体积
    pub direct_bytes: u64,
    /// 本目录直属文件数
    pub direct_files: u64,
    /// 折算进来的体积（超出层级或节点上限的部分）
    pub folded_bytes: u64,
    /// 折算进来的文件数
    pub folded_files: u64,
    /// 递归总体积，`finish()` 后有效
    pub total_bytes: u64,
    /// 递归总文件数，`finish()` 后有效
    pub total_files: u64,
    /// 隐藏或系统目录（A7：灰色 + 盾牌标识）
    pub system: bool,
}

impl SpaceNode {
    /// 是否有可下钻的子层。
    pub fn has_children(&self) -> bool {
        !self.children.is_empty()
    }
}

/// 目录体积树。节点 0 是合成根（不对应任何真实路径）。
#[derive(Debug, Clone)]
pub struct SpaceTree {
    nodes: Vec<SpaceNode>,
}

impl SpaceTree {
    /// 只有合成根、没有任何目录的空树。
    pub fn empty() -> Self {
        Self {
            nodes: vec![SpaceNode {
                name: String::new(),
                ..Default::default()
            }],
        }
    }

    /// 合成根索引（恒为 0）。
    pub fn root(&self) -> u32 {
        0
    }

    pub fn node(&self, idx: u32) -> Option<&SpaceNode> {
        self.nodes.get(idx as usize)
    }

    /// 子节点索引切片；越界返回空切片（调用方无需判空）。
    pub fn children(&self, idx: u32) -> &[u32] {
        self.nodes
            .get(idx as usize)
            .map(|n| n.children.as_slice())
            .unwrap_or(&[])
    }

    /// 节点总数（含合成根）。
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// 是否没有任何真实目录。
    pub fn is_empty(&self) -> bool {
        self.nodes.len() <= 1
    }

    /// 根节点的总体积。
    pub fn total_bytes(&self) -> u64 {
        self.nodes.first().map(|n| n.total_bytes).unwrap_or(0)
    }

    /// 从合成根到该节点的索引链（含两端）。
    ///
    /// 用于面包屑与「路径还原」。节点索引非法时返回空链。
    pub fn chain(&self, idx: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut cur = Some(idx);
        // 防御异常数据：父链最多走 `len()` 步，避免脏数据成环导致死循环
        let mut guard = self.nodes.len();
        while let Some(i) = cur {
            let Some(node) = self.nodes.get(i as usize) else {
                break;
            };
            out.push(i);
            cur = node.parent;
            guard -= 1;
            if guard == 0 {
                break;
            }
        }
        out.reverse();
        out
    }

    /// 节点深度（合成根为 0）。
    pub fn depth_of(&self, idx: u32) -> usize {
        self.chain(idx).len().saturating_sub(1)
    }

    /// 还原为可读路径。合成根返回空串。
    pub fn path_of(&self, idx: u32) -> String {
        let chain = self.chain(idx);
        let mut out = String::new();
        for i in chain {
            let Some(node) = self.nodes.get(i as usize) else {
                continue;
            };
            if node.name.is_empty() {
                continue;
            }
            out = join_label(&out, &node.name);
        }
        out
    }
}

impl Default for SpaceTree {
    fn default() -> Self {
        Self::empty()
    }
}

/// 拼接路径片段。父串已以分隔符结尾时不再补，避免出现 `C:\\Windows`。
fn join_label(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else if parent.ends_with('\\') || parent.ends_with('/') {
        format!("{parent}{name}")
    } else {
        format!("{parent}\\{name}")
    }
}

/// 边扫边建的目录树。
///
/// 线程安全性由调用方保证（扫描内核用一把 `Mutex` 包住，每处理完一个目录
/// 插入一次）。插入是 `O(层数)` 次哈希查找，相对目录枚举的 IO 开销可忽略。
pub struct TreeBuilder {
    tree: SpaceTree,
    /// 已建节点路径 → 索引。只含深度范围内的节点，因此大小有界。
    index: HashMap<PathBuf, u32>,
    roots: Vec<PathBuf>,
    max_depth: u32,
    max_nodes: usize,
}

impl TreeBuilder {
    pub fn new(roots: Vec<PathBuf>) -> Self {
        Self::with_limits(roots, DEFAULT_MAX_DEPTH, DEFAULT_MAX_NODES)
    }

    pub fn with_limits(roots: Vec<PathBuf>, max_depth: u32, max_nodes: usize) -> Self {
        Self {
            tree: SpaceTree::empty(),
            index: HashMap::new(),
            roots,
            max_depth: max_depth.max(1),
            max_nodes: max_nodes.max(2),
        }
    }

    /// 记录一个已处理目录的**直属**统计量。
    ///
    /// `bytes` / `files` 只能是该目录直属文件的值，不能是递归值 ——
    /// 递归值由 [`finish`](Self::finish) 自底向上累加得出，重复计入会让面积翻倍。
    pub fn insert(&mut self, dir: &Path, bytes: u64, files: u64, system: bool) {
        // 先克隆根路径：`pick_root` 借用 `self.roots`，与后面的可变借用冲突
        let Some(root) = self.pick_root(dir).cloned() else {
            return;
        };

        // 第 1 层：扫描根自身。名字存完整路径，面包屑才有起点可显示。
        // 分隔符统一成正斜杠以外的 `\`：命令行传进来的根可能是 `E:/x`，
        // 而子节点用 `\` 拼，不归一化就会显示成 `E:/x\y` 这种半拉子路径。
        let root_label = root.display().to_string().replace('/', "\\");
        let mut cur = self.ensure_child(0, &root_label, &root).unwrap_or(0);
        let mut acc = root.to_path_buf();
        let mut level = 1u32;
        let mut exact = true;

        let comps: Vec<_> = dir
            .strip_prefix(root)
            .map(|p| p.components().collect())
            .unwrap_or_default();

        for comp in comps {
            if level >= self.max_depth {
                // 已到保留深度上限，余下层级折算进当前节点
                exact = false;
                break;
            }
            let name = comp.as_os_str().to_string_lossy().into_owned();
            acc.push(comp);
            match self.ensure_child(cur, &name, &acc) {
                Some(i) => {
                    cur = i;
                    level += 1;
                }
                None => {
                    // 撞节点上限：折算进最近的已存在祖先
                    exact = false;
                    break;
                }
            }
        }

        let node = &mut self.tree.nodes[cur as usize];
        if exact {
            node.direct_bytes += bytes;
            node.direct_files += files;
            // 祖先节点可能是「先建壳后填值」，系统属性此时才拿到
            node.system |= system;
        } else {
            node.folded_bytes += bytes;
            node.folded_files += files;
        }
    }

    /// 找出该目录归属的扫描根（长前缀优先，兼容根之间互相嵌套）。
    fn pick_root(&self, dir: &Path) -> Option<&PathBuf> {
        self.roots
            .iter()
            .filter(|r| dir.starts_with(r))
            .max_by_key(|r| r.components().count())
    }
    /// 取（必要时创建）指定父节点下名为 `name` 的子节点。
    ///
    /// 返回 `None` 表示节点数已到上限，调用方应把体积折算进祖先。
    fn ensure_child(&mut self, parent: u32, name: &str, full: &Path) -> Option<u32> {
        if let Some(&i) = self.index.get(full) {
            return Some(i);
        }
        if self.tree.nodes.len() >= self.max_nodes {
            return None;
        }
        let i = self.tree.nodes.len() as u32;
        self.tree.nodes.push(SpaceNode {
            name: name.to_string(),
            parent: Some(parent),
            ..Default::default()
        });
        self.tree.nodes[parent as usize].children.push(i);
        self.index.insert(full.to_path_buf(), i);
        Some(i)
    }

    /// 收尾：自底向上累加总体积、按体积降序排子节点。
    ///
    /// 依赖「父节点索引必然小于子节点索引」这一不变量 —— `ensure_child`
    /// 先建父再建子，因此逆序单趟累加即可，无需递归。
    pub fn finish(mut self) -> SpaceTree {
        let n = self.tree.nodes.len();

        for i in (1..n).rev() {
            let node = &mut self.tree.nodes[i];
            node.total_bytes += node.direct_bytes + node.folded_bytes;
            node.total_files += node.direct_files + node.folded_files;
            let (bytes, files, parent) = (node.total_bytes, node.total_files, node.parent);
            if let Some(p) = parent {
                let p = &mut self.tree.nodes[p as usize];
                p.total_bytes += bytes;
                p.total_files += files;
            }
        }

        let root = &mut self.tree.nodes[0];
        root.total_bytes += root.direct_bytes + root.folded_bytes;
        root.total_files += root.direct_files + root.folded_files;

        // 同级按体积降序；体积相同按名字排，保证渲染顺序稳定（截图可复现）
        for i in 0..n {
            let mut kids = std::mem::take(&mut self.tree.nodes[i].children);
            kids.sort_by(|a, b| {
                let (a, b) = (&self.tree.nodes[*a as usize], &self.tree.nodes[*b as usize]);
                b.total_bytes
                    .cmp(&a.total_bytes)
                    .then_with(|| a.name.cmp(&b.name))
            });
            self.tree.nodes[i].children = kids;
        }

        self.tree
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(records: &[(&str, u64, u64)], max_depth: u32, max_nodes: usize) -> SpaceTree {
        let root = Path::new(r"C:\data");
        let mut b = TreeBuilder::with_limits(vec![root.to_path_buf()], max_depth, max_nodes);
        for (path, bytes, files) in records {
            b.insert(Path::new(path), *bytes, *files, false);
        }
        b.finish()
    }

    fn find(tree: &SpaceTree, path: &str) -> Option<u32> {
        (0..tree.len() as u32).find(|i| tree.path_of(*i) == path)
    }

    #[test]
    fn empty_tree_has_only_synthetic_root() {
        let tree = SpaceTree::empty();
        assert!(tree.is_empty());
        assert_eq!(tree.len(), 1);
        assert_eq!(tree.root(), 0);
        assert_eq!(tree.total_bytes(), 0);
        assert!(tree.children(0).is_empty());
    }

    #[test]
    fn totals_sum_up_the_tree() {
        let tree = build(
            &[
                (r"C:\data", 100, 1),
                (r"C:\data\a", 200, 2),
                (r"C:\data\b", 300, 3),
                (r"C:\data\a\c", 400, 4),
            ],
            5,
            1000,
        );
        // a = 200 + 400(子) = 600，b = 300，根 = 100 + 600 + 300 = 1000
        assert_eq!(
            tree.total_bytes(),
            1000,
            "根必须等于全部直属+折算+子节点之和"
        );
        let a = find(&tree, r"C:\data\a").expect("应有 a 节点");
        assert_eq!(tree.node(a).unwrap().total_bytes, 600);
        assert_eq!(tree.node(a).unwrap().total_files, 6);
    }

    #[test]
    fn children_sorted_by_size_desc() {
        let tree = build(
            &[
                (r"C:\data", 1, 1),
                (r"C:\data\small", 10, 1),
                (r"C:\data\big", 900, 1),
                (r"C:\data\mid", 90, 1),
            ],
            5,
            1000,
        );
        let names: Vec<&str> = tree
            .children(find(&tree, r"C:\data").unwrap())
            .iter()
            .map(|i| tree.node(*i).unwrap().name.as_str())
            .collect();
        assert_eq!(names, vec!["big", "mid", "small"]);
    }

    #[test]
    fn depth_limit_folds_into_ancestor_without_losing_bytes() {
        // max_depth = 3 → 只保留 根 / 一级 / 二级，第三级起折算
        let tree = build(
            &[
                (r"C:\data", 10, 1),
                (r"C:\data\a", 20, 1),
                (r"C:\data\a\b", 30, 1),
                (r"C:\data\a\b\c", 40, 1),
                (r"C:\data\a\b\c\d", 50, 1),
            ],
            3,
            1000,
        );
        assert_eq!(tree.total_bytes(), 150, "深层体积不能因截断而丢失");
        let b = find(&tree, r"C:\data\a\b").expect("第二级应存在");
        assert_eq!(
            tree.node(b).unwrap().total_bytes,
            120,
            "b 的直属 30 + 截断折入的 40 + 50"
        );
        assert!(
            find(&tree, r"C:\data\a\b\c").is_none(),
            "超深目录不应建节点"
        );
    }

    #[test]
    fn node_cap_folds_into_existing_ancestor() {
        let tree = build(
            &[
                (r"C:\data", 0, 0),
                (r"C:\data\a", 5, 1),
                (r"C:\data\b", 7, 1),
                (r"C:\data\c", 11, 1),
            ],
            5,
            4, // 合成根 + 根 + a + b 已满，c 只能折算
        );
        assert_eq!(tree.total_bytes(), 23, "撞上限也不能丢体积");
        assert_eq!(tree.len(), 4);
    }

    #[test]
    fn path_restores_without_double_separator() {
        let tree = build(&[(r"C:\data", 0, 0), (r"C:\data\a", 1, 1)], 5, 100);
        let a = find(&tree, r"C:\data\a").unwrap();
        assert_eq!(tree.path_of(a), r"C:\data\a");
        assert_eq!(tree.path_of(0), "", "合成根不应参与路径拼接");
    }

    #[test]
    fn chain_runs_from_root_to_node() {
        let tree = build(&[(r"C:\data", 0, 0), (r"C:\data\a", 1, 1)], 5, 100);
        let a = find(&tree, r"C:\data\a").unwrap();
        let chain = tree.chain(a);
        assert_eq!(chain.first(), Some(&0));
        assert_eq!(chain.last(), Some(&a));
        assert_eq!(tree.depth_of(a), 2);
        assert_eq!(tree.depth_of(0), 0);
    }

    #[test]
    fn system_flag_is_recorded() {
        let root = Path::new(r"C:\data");
        let mut b = TreeBuilder::new(vec![root.to_path_buf()]);
        b.insert(root, 0, 0, false);
        b.insert(Path::new(r"C:\data\Windows"), 5, 1, true);
        let tree = b.finish();
        let w = find(&tree, r"C:\data\Windows").unwrap();
        assert!(tree.node(w).unwrap().system);
    }

    #[test]
    fn foreign_path_is_ignored() {
        let root = Path::new(r"C:\data");
        let mut b = TreeBuilder::new(vec![root.to_path_buf()]);
        b.insert(Path::new(r"D:\elsewhere"), 100, 1, false);
        let tree = b.finish();
        assert!(tree.is_empty(), "不在扫描根下的路径不应建节点");
    }

    #[test]
    fn duplicate_insert_accumulates_on_same_node() {
        // 同一目录被插入两次（理论上不会，但要保证幂等语义是累加而非覆盖）
        let root = Path::new(r"C:\data");
        let mut b = TreeBuilder::new(vec![root.to_path_buf()]);
        b.insert(root, 10, 1, false);
        b.insert(root, 5, 2, false);
        let tree = b.finish();
        assert_eq!(tree.total_bytes(), 15);
    }
}

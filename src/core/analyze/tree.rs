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

/// 缓存序列化支持（Phase 3A）。
///
/// 若干节点字段（`folded_bytes` 等）无法用 `TreeBuilder::insert` 精确还原，
/// 因此需要逐字段的二进制读写，供 USN 缓存原样保存/恢复。
///
/// 格式（全部小端）：
/// ```text
/// u32 节点数 N
/// 重复 N 次：
///   u32  + name 字节          （末级名 / 根的完整路径）
///   u8   parent 存在标记      （0=合成根，1=有父）
///   u32  parent 索引          （标记=0 时为 0，占位）
///   u32  children 数量 M
///   u32 × M  children 索引
///   u64 × 6  direct/folded/total 的 bytes 与 files
///   u8   system 标记
/// ```
impl SpaceTree {
    /// 序列化为紧凑字节流。
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(64 + self.nodes.len() * 96);
        buf.extend_from_slice(&(self.nodes.len() as u32).to_le_bytes());
        for n in &self.nodes {
            buf.extend_from_slice(&(n.name.len() as u32).to_le_bytes());
            buf.extend_from_slice(n.name.as_bytes());
            buf.push(u8::from(n.parent.is_some()));
            buf.extend_from_slice(&n.parent.unwrap_or(0).to_le_bytes());
            buf.extend_from_slice(&(n.children.len() as u32).to_le_bytes());
            for &c in &n.children {
                buf.extend_from_slice(&c.to_le_bytes());
            }
            for v in [
                n.direct_bytes,
                n.direct_files,
                n.folded_bytes,
                n.folded_files,
                n.total_bytes,
                n.total_files,
            ] {
                buf.extend_from_slice(&v.to_le_bytes());
            }
            buf.push(u8::from(n.system));
        }
        buf
    }

    /// 从 [`encode`](Self::encode) 的字节流恢复。
    ///
    /// 损坏/截断的数据返回 Err，调用方据此让缓存失效并回退全量扫描。
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        struct Cur<'a> {
            b: &'a [u8],
            p: usize,
        }
        impl<'a> Cur<'a> {
            fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
                let end = self.p.checked_add(n).ok_or("缓存长度溢出")?;
                let s = self.b.get(self.p..end).ok_or("缓存数据被截断")?;
                self.p = end;
                Ok(s)
            }
            fn u32(&mut self) -> Result<u32, String> {
                let a: [u8; 4] = self.take(4)?.try_into().unwrap();
                Ok(u32::from_le_bytes(a))
            }
            fn u64(&mut self) -> Result<u64, String> {
                let a: [u8; 8] = self.take(8)?.try_into().unwrap();
                Ok(u64::from_le_bytes(a))
            }
            fn u8(&mut self) -> Result<u8, String> {
                Ok(self.take(1)?[0])
            }
            fn str(&mut self) -> Result<String, String> {
                let len = self.u32()? as usize;
                let raw = self.take(len)?;
                String::from_utf8(raw.to_vec()).map_err(|_| "缓存含非法 UTF-8 名称".to_string())
            }
        }

        let mut c = Cur { b: bytes, p: 0 };
        let count = c.u32()? as usize;
        // 防御：单节点上限，避免损坏的 count 导致海量分配
        if count == 0 || count > crate::core::analyze::DEFAULT_MAX_NODES * 2 {
            return Err(format!("缓存节点数异常: {count}"));
        }
        let mut nodes = Vec::with_capacity(count);
        for _ in 0..count {
            let name = c.str()?;
            let has_parent = c.u8()? != 0;
            let parent_val = c.u32()?;
            let parent = has_parent.then_some(parent_val);
            let kids = c.u32()? as usize;
            if kids > count {
                return Err("缓存子节点数异常".into());
            }
            let mut children = Vec::with_capacity(kids);
            for _ in 0..kids {
                children.push(c.u32()?);
            }
            let direct_bytes = c.u64()?;
            let direct_files = c.u64()?;
            let folded_bytes = c.u64()?;
            let folded_files = c.u64()?;
            let total_bytes = c.u64()?;
            let total_files = c.u64()?;
            let system = c.u8()? != 0;
            nodes.push(SpaceNode {
                name,
                parent,
                children,
                direct_bytes,
                direct_files,
                folded_bytes,
                folded_files,
                total_bytes,
                total_files,
                system,
            });
        }
        Ok(Self { nodes })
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
/// hash(parent, name) → 子节点 id。用轻量哈希表替代整路径 `HashMap<PathBuf>`，
/// 查找/插入都无需构造名字字符串（碰撞时校验节点并回退到子节点扫描）。
#[inline]
fn child_hash(parent: u32, name: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ u64::from(parent).wrapping_mul(0x100_0000_01b3);
    for &b in name.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h.rotate_left(23).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

pub struct TreeBuilder {
    tree: SpaceTree,
    roots: Vec<PathBuf>,
    /// 预转换的根显示名（分隔符统一为 `\`）
    root_labels: Vec<String>,
    /// `insert_relative` 惰性创建的 roots[0] 节点（第 1 层）
    root_node: Option<u32>,
    /// (parent,name) 哈希 → 节点 id；极低概率碰撞时用 `child_collisions` 兜底
    child_index: HashMap<u64, u32>,
    child_collisions: HashMap<u64, Vec<u32>>,
    max_depth: u32,
    max_nodes: usize,
}

impl TreeBuilder {
    pub fn new(roots: Vec<PathBuf>) -> Self {
        Self::with_limits(roots, DEFAULT_MAX_DEPTH, DEFAULT_MAX_NODES)
    }

    pub fn with_limits(roots: Vec<PathBuf>, max_depth: u32, max_nodes: usize) -> Self {
        let root_labels = roots
            .iter()
            .map(|r| r.display().to_string().replace('/', "\\"))
            .collect();
        Self {
            tree: SpaceTree::empty(),
            roots,
            root_labels,
            root_node: None,
            child_index: HashMap::new(),
            child_collisions: HashMap::new(),
            max_depth: max_depth.max(1),
            max_nodes: max_nodes.max(2),
        }
    }

    /// 记录一个已处理目录的**直属**统计量。
    ///
    /// `bytes` / `files` 只能是该目录直属文件的值，不能是递归值 ——
    /// 递归值由 [`finish`](Self::finish) 自底向上累加得出，重复计入会让面积翻倍。
    pub fn insert(&mut self, dir: &Path, bytes: u64, files: u64, system: bool) {
        let Some(ri) = self.pick_root_index(dir) else {
            return;
        };
        let root = self.roots[ri].clone();
        let root_label = self.root_labels[ri].clone();
        let mut cur = self.ensure_child(0, &root_label).unwrap_or(0);
        let mut level = 1u32;
        let mut exact = true;

        let rest = dir.strip_prefix(&root).ok();
        if let Some(rest) = rest {
            for comp in rest.components() {
                if level >= self.max_depth {
                    // 已到保留深度上限，余下层级折算进当前节点
                    exact = false;
                    break;
                }
                let name = comp.as_os_str().to_string_lossy();
                match self.ensure_child(cur, &name) {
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
        }
        self.add_to_node(cur, bytes, files, system, exact);
    }

    /// 快速插入：`parts` 是相对 `roots[0]` 的目录名组件（不含根）。
    ///
    /// 与 [`insert`](Self::insert) 的建树/折算规则完全相同，但跳过路径解析、
    /// 整路径 `HashMap<PathBuf>` 哈希与每层字符串分配 —— 供 MFT 索引重建路径使用
    /// （重建时已有父链，直接给名字切片）。
    pub fn insert_relative(&mut self, parts: &[&str], bytes: u64, files: u64, system: bool) {
        let start = match self.root_node {
            Some(i) => i,
            None => {
                let label = self.root_labels.first().cloned().unwrap_or_default();
                let i = self.ensure_child(0, &label).unwrap_or(0);
                self.root_node = Some(i);
                i
            }
        };
        let mut cur = start;
        let mut level = 1u32;
        let mut exact = true;
        for &part in parts {
            if level >= self.max_depth {
                exact = false;
                break;
            }
            match self.ensure_child(cur, part) {
                Some(i) => {
                    cur = i;
                    level += 1;
                }
                None => {
                    exact = false;
                    break;
                }
            }
        }
        self.add_to_node(cur, bytes, files, system, exact);
    }

    fn add_to_node(&mut self, cur: u32, bytes: u64, files: u64, system: bool, exact: bool) {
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
    fn pick_root_index(&self, dir: &Path) -> Option<usize> {
        self.roots
            .iter()
            .enumerate()
            .filter(|(_, r)| dir.starts_with(r))
            .max_by_key(|(_, r)| r.components().count())
            .map(|(i, _)| i)
    }

    /// 取（必要时创建）指定父节点下名为 `name` 的子节点。
    ///
    /// 通过 `hash(parent, name)` 索引定位（与名字长度/路径长度无关），
    /// 碰撞或索引缺项时回退遍历该父节点的 children 校验；返回 `None`
    /// 表示节点数已到上限，调用方应把体积折算进祖先。
    fn ensure_child(&mut self, parent: u32, name: &str) -> Option<u32> {
        let h = child_hash(parent, name);
        let matches = |nodes: &[SpaceNode], i: u32| -> bool {
            nodes
                .get(i as usize)
                .is_some_and(|n| n.parent == Some(parent) && n.name == name)
        };
        if let Some(&i) = self.child_index.get(&h)
            && matches(&self.tree.nodes, i)
        {
            return Some(i);
        }
        if let Some(list) = self.child_collisions.get(&h) {
            for &c in list {
                if matches(&self.tree.nodes, c) {
                    return Some(c);
                }
            }
        }
        // 注意：不存在「索引缺项」——每个建出的节点都会进 child_index 或
        // child_collisions（见下方创建分支），所以走到这里说明该子节点确实不存在。
        // 不能在这里再线性扫 children：新节点必走这里，高分支目录下会退化成 O(n²)。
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
        match self.child_index.entry(h) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(i);
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                self.child_collisions.entry(h).or_default().push(i);
            }
        }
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
    fn encode_decode_roundtrip_preserves_every_field() {
        let tree = build(
            &[
                (r"C:\data", 100, 1),
                (r"C:\data\a", 200, 2),
                (r"C:\data\a\b", 300, 3),
            ],
            3,
            100,
        );
        let bytes = tree.encode();
        let back = SpaceTree::decode(&bytes).expect("应能解码自己编码的字节流");
        assert_eq!(back.len(), tree.len());
        assert_eq!(back.total_bytes(), tree.total_bytes());
        for i in 0..tree.len() as u32 {
            assert_eq!(back.node(i), tree.node(i), "节点 {i} 应逐字段一致");
        }
    }

    #[test]
    fn decode_rejects_truncated_data() {
        assert!(SpaceTree::decode(&[]).is_err());
        let tree = build(&[(r"C:\data", 1, 1)], 5, 100);
        let bytes = tree.encode();
        assert!(SpaceTree::decode(&bytes[..bytes.len() - 3]).is_err());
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

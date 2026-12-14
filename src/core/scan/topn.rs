//! 固定容量 Top N 收集器。
//!
//! 这是内存控制的**核心机制**。百万文件场景下不能把所有条目都存下来，
//! 只保留最大的 N 个即可 —— 用户关心的是"哪些最占空间"，不是全部清单。
//!
//! 实现用**最小堆**：堆顶是当前 N 个里最小的那个。
//! 新元素只要比堆顶大就替换堆顶，因此只需 O(log N) 而非 O(N)。
//!
//! 用最小堆而不是最大堆的原因：要快速淘汰"最小的那个"。
//! 若用最大堆，淘汰时需要遍历全部 N 个元素。

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::path::PathBuf;

use super::types::{EntryKind, EntryRank};

/// 堆内元素。包装 `EntryRank` 并实现反向比较（最小堆语义）。
///
/// `BinaryHeap` 是最大堆，要让堆顶为最小元素，需反转 `Ord`。
#[derive(Debug, Clone)]
struct HeapItem(EntryRank);

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.0.size == other.0.size
    }
}

impl Eq for HeapItem {}

impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // 反转：让"更小"的元素排在堆顶
        other.0.size.cmp(&self.0.size)
    }
}

/// 固定容量的 Top N 收集器。
///
/// 线程安全由调用方保证（每个线程一个实例，最后合并），
/// 或包裹在 `Mutex` 中共享。这里刻意不加锁 —— 锁在热路径上是灾难。
#[derive(Debug, Clone)]
pub struct TopN {
    capacity: usize,
    heap: BinaryHeap<HeapItem>,
    kind: EntryKind,
    /// 累计放入的元素总数（用于统计，不等于堆大小）
    seen: u64,
}

impl TopN {
    /// 创建容量为 `capacity` 的收集器。
    ///
    /// 容量为 0 时退化为「不收集」，但不会 panic。
    pub fn new(capacity: usize, kind: EntryKind) -> Self {
        Self {
            capacity,
            heap: BinaryHeap::with_capacity(capacity.min(1024)),
            kind,
            seen: 0,
        }
    }

    /// 尝试放入一个条目。
    ///
    /// 返回是否被接受（进入 Top N）。未接受意味着它比当前最小的还小。
    pub fn push(&mut self, path: PathBuf, size: u64, file_count: u64) -> bool {
        self.seen += 1;

        if self.capacity == 0 {
            return false;
        }

        let item = EntryRank {
            path,
            size,
            file_count,
            kind: self.kind,
        };

        if self.heap.len() < self.capacity {
            self.heap.push(HeapItem(item));
            return true;
        }

        // 堆已满：与堆顶（当前最小）比较。
        // u64 不存在 NaN，无需担心比较异常。
        if let Some(top) = self.heap.peek()
            && size > top.0.size
        {
            self.heap.pop();
            self.heap.push(HeapItem(item));
            return true;
        }
        false
    }

    /// 导出为按体积降序排列的 Vec。
    pub fn into_sorted_vec(self) -> Vec<EntryRank> {
        let mut v: Vec<EntryRank> = self.heap.into_iter().map(|h| h.0).collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.size));
        v
    }

    /// 当前堆内元素数量。
    pub fn len(&self) -> usize {
        self.heap.len()
    }

    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    /// 累计处理过的条目数。
    pub fn seen(&self) -> u64 {
        self.seen
    }

    /// 当前堆内最小元素的体积（用于判断新元素是否值得插入）。
    pub fn min_size(&self) -> Option<u64> {
        self.heap.peek().map(|h| h.0.size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranks(t: TopN) -> Vec<u64> {
        t.into_sorted_vec().iter().map(|e| e.size).collect()
    }

    #[test]
    fn keeps_top_n_descending() {
        let mut t = TopN::new(3, EntryKind::File);
        for (i, size) in [10u64, 50, 20, 100, 5].iter().enumerate() {
            t.push(PathBuf::from(format!(r"C:\f{i}")), *size, 0);
        }
        assert_eq!(ranks(t), vec![100, 50, 20], "应保留最大的 3 个");
    }

    #[test]
    fn ignores_smaller_when_full() {
        let mut t = TopN::new(2, EntryKind::File);
        t.push(PathBuf::from(r"C:\a"), 100, 0);
        t.push(PathBuf::from(r"C:\b"), 200, 0);

        // 比当前最小的（100）还小，应被拒绝
        assert!(!t.push(PathBuf::from(r"C:\c"), 50, 0));
        assert_eq!(t.len(), 2);
    }

    #[test]
    fn accepts_equal_size_when_full_does_not_grow() {
        let mut t = TopN::new(2, EntryKind::File);
        t.push(PathBuf::from(r"C:\a"), 100, 0);
        t.push(PathBuf::from(r"C:\b"), 200, 0);

        // 相等时不替换（保持稳定，避免无意义的抖动）
        assert!(!t.push(PathBuf::from(r"C:\c"), 100, 0));
        assert_eq!(t.len(), 2);
    }

    #[test]
    fn zero_capacity_never_accepts() {
        let mut t = TopN::new(0, EntryKind::File);
        assert!(!t.push(PathBuf::from(r"C:\a"), 999, 0));
        assert_eq!(t.len(), 0);
        assert_eq!(t.seen(), 1, "仍应统计已见数量");
    }

    #[test]
    fn tracks_seen_count_independently_of_size() {
        let mut t = TopN::new(1, EntryKind::File);
        for i in 0..100 {
            t.push(PathBuf::from(format!(r"C:\f{i}")), i as u64, 0);
        }
        assert_eq!(t.seen(), 100);
        assert_eq!(t.len(), 1);
        assert_eq!(t.min_size(), Some(99));
    }

    #[test]
    fn min_size_reports_threshold() {
        let mut t = TopN::new(3, EntryKind::File);
        assert_eq!(t.min_size(), None, "空堆应无最小值");

        t.push(PathBuf::from(r"C:\a"), 10, 0);
        assert_eq!(t.min_size(), Some(10));

        t.push(PathBuf::from(r"C:\b"), 30, 0);
        assert_eq!(t.min_size(), Some(10), "堆未满时最小值不变");

        t.push(PathBuf::from(r"C:\c"), 20, 0);
        assert_eq!(t.min_size(), Some(10));
    }

    #[test]
    fn handles_many_elements_efficiently() {
        // 10 万个元素、只留 100 个，验证不会爆内存也不会太慢
        let mut t = TopN::new(100, EntryKind::File);
        for i in 0..100_000u64 {
            t.push(PathBuf::from(format!(r"C:\f{i}")), i, 0);
        }
        assert_eq!(t.len(), 100);
        let sorted = t.into_sorted_vec();
        assert_eq!(sorted[0].size, 99_999, "最大的应是最后一个");
        assert_eq!(sorted[99].size, 99_900);
    }

    #[test]
    fn sorted_vec_is_descending() {
        let mut t = TopN::new(5, EntryKind::Directory);
        for size in [3u64, 1, 4, 1, 5, 9, 2, 6] {
            t.push(PathBuf::from(r"C:\x"), size, 0);
        }
        let v = ranks(t);
        assert_eq!(v, vec![9, 6, 5, 4, 3]);
        // 验证确实降序
        assert!(v.windows(2).all(|w| w[0] >= w[1]));
    }

    #[test]
    fn preserves_kind() {
        let mut t = TopN::new(1, EntryKind::Directory);
        t.push(PathBuf::from(r"C:\x"), 10, 42);
        let v = t.into_sorted_vec();
        assert_eq!(v[0].kind, EntryKind::Directory);
        assert_eq!(v[0].file_count, 42, "目录应保留其下文件数");
    }

    #[test]
    fn empty_top_n_yields_empty_vec() {
        let t = TopN::new(10, EntryKind::File);
        assert!(t.is_empty());
        assert!(t.into_sorted_vec().is_empty());
    }
}

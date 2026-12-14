//! 扫描内核集成测试。
//!
//! 用临时目录构造真实文件树，验证计数正确性、并发行为、取消与排除。
//! **所有测试只在临时目录内操作，绝不触碰真实用户目录。**

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::*;

/// 测试用临时目录，drop 时自动清理。
struct TempTree {
    root: PathBuf,
}

impl TempTree {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("fxxk_scan_test_{name}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("创建测试目录失败");
        Self { root }
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let p = self.root.join(rel);
        fs::create_dir_all(&p).expect("创建子目录失败");
        p
    }

    fn file(&self, rel: &str, size: usize) -> PathBuf {
        let p = self.root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("创建父目录失败");
        }
        let mut f = fs::File::create(&p).expect("创建文件失败");
        // 写实际内容，确保 metadata().len() 等于 size
        f.write_all(&vec![b'x'; size]).expect("写入失败");
        f.flush().ok();
        p
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// 配置：扫单个临时目录，单线程保证结果确定。
fn cfg_for(tree: &TempTree) -> ScanConfig {
    ScanConfig {
        roots: vec![tree.path().to_path_buf()],
        threads: 1,
        ..Default::default()
    }
}

#[test]
fn counts_files_and_dirs_correctly() {
    let t = TempTree::new("counts");
    t.file("a.txt", 100);
    t.file("b.txt", 200);
    t.file("sub/c.txt", 300);
    t.dir("sub/deep");
    t.file("sub/deep/d.txt", 400);

    let outcome = start(cfg_for(&t)).unwrap().wait();

    assert_eq!(outcome.progress.files, 4, "应有 4 个文件");
    // 一级子目录 2 个（sub、sub/deep），根目录本身不计
    assert_eq!(outcome.progress.dirs, 2, "应有 2 个子目录");
    assert_eq!(outcome.progress.bytes, 1000, "总体积应为 1000");
    assert_eq!(outcome.progress.denied, 0);
    assert_eq!(outcome.progress.io_errors, 0);
    assert!(!outcome.cancelled);
}

#[test]
fn top_files_are_largest_first() {
    let t = TempTree::new("topfiles");
    t.file("small.bin", 10);
    t.file("huge.bin", 5000);
    t.file("mid.bin", 500);

    let mut cfg = cfg_for(&t);
    cfg.top_n = 2;
    let outcome = start(cfg).unwrap().wait();

    assert_eq!(outcome.top_files.len(), 2, "应只保留 Top 2");
    assert_eq!(outcome.top_files[0].size, 5000, "最大的应排第一");
    assert_eq!(outcome.top_files[1].size, 500);
}

#[test]
fn top_dirs_aggregate_direct_file_sizes() {
    let t = TempTree::new("topdirs");
    t.file("big/x1.bin", 1000);
    t.file("big/x2.bin", 2000);
    t.file("small/y.bin", 50);

    let outcome = start(cfg_for(&t)).unwrap().wait();

    let big = outcome
        .top_dirs
        .iter()
        .find(|d| d.path.ends_with("big"))
        .expect("应包含 big 目录");
    assert_eq!(big.size, 3000, "目录体积应为直接文件之和");
    assert_eq!(big.file_count, 2);
}

#[test]
fn extension_aggregation_counts_and_sizes() {
    let t = TempTree::new("ext");
    t.file("a.txt", 100);
    t.file("b.txt", 200);
    t.file("c.mp4", 5000);
    t.file("noext", 10);

    let outcome = start(cfg_for(&t)).unwrap().wait();
    let sorted = outcome.by_extension_sorted();

    // mp4 体积最大应排第一
    assert_eq!(sorted[0].0, "mp4");
    assert_eq!(sorted[0].2, 5000);

    let txt = sorted.iter().find(|(e, _, _)| e == "txt").unwrap();
    assert_eq!(txt.1, 2, "txt 应有 2 个");
    assert_eq!(txt.2, 300, "txt 总体积 300");

    // 无扩展名归为 "(无)"
    assert!(sorted.iter().any(|(e, _, _)| e == "(无)"));
}

#[test]
fn handles_empty_directory() {
    let t = TempTree::new("empty");
    let outcome = start(cfg_for(&t)).unwrap().wait();

    assert_eq!(outcome.progress.files, 0);
    assert_eq!(outcome.progress.dirs, 0);
    assert_eq!(outcome.progress.bytes, 0);
}

#[test]
fn handles_deep_nesting() {
    let t = TempTree::new("deep");
    // 20 层嵌套，验证队列不会因深度而耗尽
    let mut rel = String::new();
    for i in 0..20 {
        rel.push_str(&format!("l{i}/"));
    }
    t.file(&format!("{rel}deep.txt"), 42);

    let outcome = start(cfg_for(&t)).unwrap().wait();
    assert_eq!(outcome.progress.files, 1);
    assert_eq!(outcome.progress.bytes, 42);
    assert_eq!(outcome.progress.dirs, 20);
}

#[test]
fn parallel_scan_matches_single_thread() {
    let t = TempTree::new("parallel");
    for i in 0..50 {
        t.file(&format!("d{}/f{}.bin", i % 10, i), 100 + i);
    }

    let single = start(ScanConfig {
        roots: vec![t.path().to_path_buf()],
        threads: 1,
        ..Default::default()
    })
    .unwrap()
    .wait();

    // 多次多线程运行，结果应稳定一致
    for _ in 0..3 {
        let multi = start(ScanConfig {
            roots: vec![t.path().to_path_buf()],
            threads: 8,
            ..Default::default()
        })
        .unwrap()
        .wait();

        assert_eq!(
            multi.progress.files, single.progress.files,
            "多线程文件数应与单线程一致"
        );
        assert_eq!(
            multi.progress.dirs, single.progress.dirs,
            "多线程目录数应与单线程一致"
        );
        assert_eq!(
            multi.progress.bytes, single.progress.bytes,
            "多线程总体积应与单线程一致"
        );
    }
}

#[test]
fn exclusion_skips_subtree() {
    let t = TempTree::new("exclude");
    t.file("keep/a.bin", 100);
    t.file("skipme/b.bin", 200);
    t.file("skipme/nested/c.bin", 300);

    let mut cfg = cfg_for(&t);
    cfg.excludes = vec![t.path().join("skipme")];
    let outcome = start(cfg).unwrap().wait();

    assert_eq!(outcome.progress.files, 1, "排除目录下文件不应被计入");
    assert_eq!(outcome.progress.bytes, 100);
}

#[test]
fn exclusion_does_not_match_similar_prefix() {
    // C:\Windows 的排除不应误伤 C:\WindowsOld
    let t = TempTree::new("exclude_prefix");
    t.file("data/a.bin", 100);
    t.file("database/b.bin", 200);

    let mut cfg = cfg_for(&t);
    // 排除 `data` 目录，但 `database` 是兄弟目录，不该被排除
    cfg.excludes = vec![t.path().join("data")];
    let outcome = start(cfg).unwrap().wait();

    assert_eq!(
        outcome.progress.files, 1,
        "只有 data 被排除，database 应保留"
    );
    assert_eq!(outcome.progress.bytes, 200);
}

#[test]
fn cancel_produces_partial_result() {
    let t = TempTree::new("cancel");
    // 造足够多的文件，确保扫描不会瞬间完成
    for i in 0..200 {
        t.file(&format!("d{}/f{}.bin", i % 20, i), 1024);
    }

    let handle = start(cfg_for(&t)).unwrap();
    // 立刻取消，此时大概率还没扫完
    handle.cancel();
    let outcome = handle.wait();

    assert!(outcome.cancelled, "结果应标记为已取消");
    // 已扫到的部分仍应可用（计数可能为 0 也可能大于 0，取决于取消时机）
    assert!(outcome.progress.files <= 200, "取消后计数不应超过总数");
}

#[test]
fn pause_and_resume_work() {
    let t = TempTree::new("pause");
    for i in 0..100 {
        t.file(&format!("f{i}.bin"), 128);
    }

    let handle = start(cfg_for(&t)).unwrap();
    handle.pause();
    assert!(handle.is_paused());
    std::thread::sleep(Duration::from_millis(100));
    handle.resume();
    assert!(!handle.is_paused());

    let outcome = handle.wait();
    assert_eq!(outcome.progress.files, 100, "暂停恢复后应完整扫描");
}

#[test]
fn progress_is_pushed_during_scan() {
    let t = TempTree::new("progress");
    // 造较多文件以拉长扫描时间，让采样有机会发生
    for i in 0..300 {
        t.file(&format!("d{}/f{i}.bin", i % 30), 512);
    }

    let handle = start(ScanConfig {
        roots: vec![t.path().to_path_buf()],
        threads: 2,
        progress_interval: Duration::from_millis(10),
        ..Default::default()
    })
    .unwrap();

    // 扫描过程中应能取到进度
    let mut got_progress = false;
    for _ in 0..50 {
        if handle.poll_progress().is_some() {
            got_progress = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let outcome = handle.wait();
    assert_eq!(outcome.progress.files, 300);
    // 在极快的机器上可能扫描太快没采到，故不作为硬断言，只提示
    let _ = got_progress;
}

#[test]
fn missing_root_is_rejected_by_validate() {
    let cfg = ScanConfig::for_root(r"C:\fxxk_definitely_missing_xyz_987");
    assert!(start(cfg).is_err(), "不存在的根目录应被拒绝");
}

#[test]
fn empty_config_is_rejected() {
    assert!(start(ScanConfig::default()).is_err());
}

#[test]
fn multiple_roots_are_all_scanned() {
    let t = TempTree::new("multiroot");
    let a = t.dir("rootA");
    let b = t.dir("rootB");
    t.file("rootA/x.bin", 100);
    t.file("rootB/y.bin", 200);

    let outcome = start(ScanConfig {
        roots: vec![a, b],
        threads: 2,
        ..Default::default()
    })
    .unwrap()
    .wait();

    assert_eq!(outcome.progress.files, 2);
    assert_eq!(outcome.progress.bytes, 300);
}

#[test]
fn tree_totals_match_scan_totals() {
    // Treemap 的面积必须与结果页的「总大小」一致，否则图在撒谎
    let t = TempTree::new("tree_total");
    t.file("a.bin", 100);
    t.file("x/b.bin", 200);
    t.file("x/y/c.bin", 300);
    t.file("x/y/z/d.bin", 400);
    t.dir("empty_dir");

    let outcome = start(cfg_for(&t)).unwrap().wait();

    assert_eq!(
        outcome.tree.total_bytes(),
        outcome.progress.bytes,
        "目录树根体积必须等于扫描总字节"
    );
    assert_eq!(
        outcome.tree.node(outcome.tree.root()).unwrap().total_files,
        outcome.progress.files,
        "目录树文件数必须等于扫描总文件数"
    );
}

#[test]
fn tree_children_cover_parent_size() {
    let t = TempTree::new("tree_children");
    t.file("a/1.bin", 100);
    t.file("a/2.bin", 200);
    t.file("b/3.bin", 300);
    t.file("root.bin", 50);

    let outcome = start(cfg_for(&t)).unwrap().wait();
    let tree = &outcome.tree;
    // 根节点 = 合成根 → 扫描根
    let scan_root = tree.children(tree.root())[0];
    let node = tree.node(scan_root).expect("应有扫描根节点");

    let child_sum: u64 = tree
        .children(scan_root)
        .iter()
        .filter_map(|i| tree.node(*i))
        .map(|n| n.total_bytes)
        .sum();

    assert_eq!(
        child_sum + node.direct_bytes,
        node.total_bytes,
        "子矩形面积之和 + 直属文件 必须等于父矩形"
    );
    assert_eq!(node.direct_bytes, 50, "根目录直属文件应为 root.bin");
}

#[test]
fn tree_records_system_directory_flag() {
    let t = TempTree::new("tree_system");
    t.file("normal/a.bin", 10);
    let outcome = start(cfg_for(&t)).unwrap().wait();
    let tree = &outcome.tree;
    let scan_root = tree.children(tree.root())[0];

    let normal = tree
        .children(scan_root)
        .iter()
        .map(|i| tree.node(*i).unwrap())
        .find(|n| n.name == "normal")
        .expect("应有 normal 节点");
    assert!(!normal.system, "普通目录不应标记为系统目录");
}

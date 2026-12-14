//! 扫描内核（M1 任务 1.4 / 1.5 / 1.6）。
//!
//! 覆盖功能点：E1 实时进度、E2 取消暂停、E3 流式出结果、E4 阶段可视、
//! F1 权限容错、F6 IO 异常容错。
//!
//! # 架构
//!
//! ```text
//!   调用方 ──start()──► 协调线程（本文件 run_scan）
//!                          │
//!                          ├─ 派生 8 个 worker（共享队列 + Condvar）
//!                          │     每个 worker 有本地聚合，结束回传
//!                          │
//!                          └─ 每 100ms 采样 SharedCounters
//!                                 └─► mpsc channel ──► UI 轮询
//! ```
//!
//! # 关键设计决策
//!
//! 1. **不用 rayon / crossbeam**：实测目录操作约 192µs，远慢于锁开销。
//!    `Mutex<Vec>` 共享队列足够，少一个依赖。
//! 2. **双层计数**：worker 用本地 `u64` 累加（无竞争），同时把累计值
//!    以 `Relaxed` 写入 `SharedCounters` 供进度采样。这是唯一能兼顾
//!    性能与实时进度的做法 —— 若每个文件都争抢原子变量，并行收益会被吃掉。
//! 3. **进度用独立线程采样**：worker 主动上报会在扫描卡住时停止更新，
//!    独立采样能反映"还在等 IO"的真实状态。

pub mod exclude;
pub mod topn;
pub mod types;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub use exclude::{ExcludeList, ExcludePattern, ExcludeRule, RuleSource};
pub use topn::TopN;
pub use types::{
    EntryKind, EntryRank, RankTab, ScanConfig, ScanErrorKind, ScanIssue, ScanMode, ScanOutcome,
    ScanProgress, pick_ranks,
};

use crate::core::analyze::{SpaceTree, TreeBuilder};
use crate::core::guard::PathGuard;

/// 连续错误达到此阈值后跳过该子树并标记降级。
///
/// 坏道区域会让一个目录下几十个条目全部读取失败，
/// 继续尝试只是浪费时间。
const CONSECUTIVE_ERROR_LIMIT: u32 = 100;

/// 失败明细最多保留条数，防止坏盘时内存被错误列表撑爆。
const MAX_ISSUES_KEPT: usize = 500;

/// 待处理目录。
///
/// 除路径外还要带「是否隐藏/系统目录」标志：该属性只能在**父目录枚举时**
/// 从 `DirEntry` 拿到（Windows 下是枚举结果的缓存，不额外产生系统调用），
/// 真正处理该目录时已经拿不到父条目了。Treemap 靠它给系统区域加灰色 + 盾牌 [A7]。
#[derive(Debug, Clone)]
struct QueueItem {
    path: PathBuf,
    system: bool,
}

/// 扫描控制句柄。
///
/// 持有它即可取消/暂停。drop 时不取消扫描（会跑完），
/// 但进度接收端断开后工作线程会在下次推送时感知。
pub struct ScanHandle {
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    progress_rx: mpsc::Receiver<ScanProgress>,
    join: Option<thread::JoinHandle<ScanOutcome>>,
}

impl ScanHandle {
    /// 请求取消。已得结果保留，标记 `cancelled`。
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
        // 取消时必须同时解除暂停，否则暂停中的 worker 不检查取消标志
        self.pause.store(false, Ordering::Release);
    }

    pub fn pause(&self) {
        self.pause.store(true, Ordering::Release);
    }

    pub fn resume(&self) {
        self.pause.store(false, Ordering::Release);
    }

    pub fn is_paused(&self) -> bool {
        self.pause.load(Ordering::Acquire)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    /// 非阻塞取走所有待处理进度，返回最新一个。
    ///
    /// UI 每帧调一次即可；中间态直接丢弃，避免积压。
    pub fn poll_progress(&self) -> Option<ScanProgress> {
        let mut latest = None;
        while let Ok(p) = self.progress_rx.try_recv() {
            latest = Some(p);
        }
        latest
    }

    /// 带超时地等待一条进度。超时返回 None。
    ///
    /// 与 `poll_progress` 的区别：后者立即返回最新值（可能为 None），
    /// 本方法会阻塞到超时。命令行工具据此按固定节奏打印进度。
    pub fn recv_progress_timeout(&self, timeout: Duration) -> Option<ScanProgress> {
        self.progress_rx.recv_timeout(timeout).ok()
    }

    /// 扫描是否已结束（工作线程已退出）。
    ///
    /// 注意这只是"可以取结果了"的提示，仍需调用 `wait` 拿到数据。
    pub fn is_finished(&self) -> bool {
        self.join.as_ref().is_none_or(|h| h.is_finished())
    }

    /// 阻塞等待完成，返回最终结果。
    pub fn wait(mut self) -> ScanOutcome {
        let Some(h) = self.join.take() else {
            return ScanOutcome::default();
        };

        match h.join() {
            Ok(o) => o,
            Err(_) => {
                // worker panic：返回带标记的结果，不让调用方崩
                ScanOutcome {
                    degraded: true,
                    issues: vec![ScanIssue {
                        path: PathBuf::new(),
                        kind: ScanErrorKind::Other,
                        message: "扫描线程异常终止，结果可能不完整".into(),
                    }],
                    ..Default::default()
                }
            }
        }
    }
}

/// 启动扫描，立即返回控制句柄。
pub fn start(config: ScanConfig) -> Result<ScanHandle, String> {
    config.validate()?;

    let cancel = Arc::new(AtomicBool::new(false));
    let pause = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<ScanProgress>();

    let cancel_w = Arc::clone(&cancel);
    let pause_w = Arc::clone(&pause);

    let join = thread::Builder::new()
        .name("fxxk-scan".into())
        .spawn(move || run_scan(config, cancel_w, pause_w, tx))
        .map_err(|e| format!("无法启动扫描线程: {e}"))?;

    Ok(ScanHandle {
        cancel,
        pause,
        progress_rx: rx,
        join: Some(join),
    })
}

/// 进度采样用的共享计数器。
///
/// worker 以 `Relaxed` 写入（无同步开销），采样线程读取即可。
/// 精度要求不高 —— 进度条差几个文件无所谓，但不能拖慢扫描。
#[derive(Debug, Default)]
struct SharedCounters {
    files: AtomicU64,
    dirs: AtomicU64,
    bytes: AtomicU64,
    denied: AtomicU64,
    io_errors: AtomicU64,
    current: Mutex<Option<PathBuf>>,
}

impl SharedCounters {
    fn snapshot(&self, elapsed: Duration) -> ScanProgress {
        let current = self.current.lock().map(|g| g.clone()).unwrap_or(None);
        ScanProgress {
            files: self.files.load(Ordering::Relaxed),
            dirs: self.dirs.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            current,
            elapsed,
            denied: self.denied.load(Ordering::Relaxed),
            io_errors: self.io_errors.load(Ordering::Relaxed),
        }
    }
}

/// worker 本地聚合器。线程内独占，用普通值避免原子开销。
struct LocalStats {
    files: u64,
    dirs: u64,
    bytes: u64,
    denied: u64,
    io_errors: u64,
    by_ext: HashMap<String, (u64, u64)>,
    top_files: TopN,
    top_dirs: TopN,
    issues: Vec<ScanIssue>,
    consecutive_errors: u32,
    degraded: bool,
}

impl LocalStats {
    fn new(top_n: usize) -> Self {
        Self {
            files: 0,
            dirs: 0,
            bytes: 0,
            denied: 0,
            io_errors: 0,
            by_ext: HashMap::new(),
            top_files: TopN::new(top_n, EntryKind::File),
            top_dirs: TopN::new(top_n, EntryKind::Directory),
            issues: Vec::new(),
            consecutive_errors: 0,
            degraded: false,
        }
    }

    fn record_error(&mut self, path: &Path, kind: ScanErrorKind, msg: String) {
        match kind {
            ScanErrorKind::AccessDenied => self.denied += 1,
            _ => self.io_errors += 1,
        }
        self.consecutive_errors = self.consecutive_errors.saturating_add(1);

        if self.issues.len() < MAX_ISSUES_KEPT {
            self.issues.push(ScanIssue {
                path: path.to_path_buf(),
                kind,
                message: msg,
            });
        }
    }

    /// 连续错误过多时标记降级，返回是否应放弃当前子树。
    fn check_degrade(&mut self) -> bool {
        if self.consecutive_errors >= CONSECUTIVE_ERROR_LIMIT {
            self.degraded = true;
            self.consecutive_errors = 0;
            true
        } else {
            false
        }
    }
}

/// 把 IO 错误转成分类。Windows 优先用错误码，更精确。
fn classify_io_error(err: &std::io::Error) -> ScanErrorKind {
    if let Some(code) = err.raw_os_error() {
        let k = ScanErrorKind::from_os_code(code as u32);
        if k != ScanErrorKind::Other {
            return k;
        }
    }
    ScanErrorKind::from_io(err.kind())
}

/// 锁定 Mutex，中毒时取回内部数据继续用。
///
/// 锁中毒意味着某个持锁线程 panic 了，但队列数据本身仍然有效。
/// 让整个扫描因一次 panic 而失败是过度反应。
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    }
}

/// 扫描主流程，运行在协调线程中。
fn run_scan(
    cfg: ScanConfig,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    tx: mpsc::Sender<ScanProgress>,
) -> ScanOutcome {
    let started = Instant::now();

    let queue: Arc<Mutex<Vec<QueueItem>>> = Arc::new(Mutex::new(
        cfg.roots
            .iter()
            .map(|p| QueueItem {
                path: p.clone(),
                system: false,
            })
            .collect(),
    ));
    let pending = Arc::new(AtomicUsize::new(cfg.roots.len()));
    let cond = Arc::new(Condvar::new());
    let counters = Arc::new(SharedCounters::default());
    // 目录树：8 个 worker 共享，每处理完一个目录插一次（目录数约为文件数的 1%，
    // 相对于队列锁的两次加解锁，这一把锁可以忽略）
    let tree = Arc::new(Mutex::new(TreeBuilder::new(cfg.roots.clone())));

    let (agg_tx, agg_rx) = mpsc::channel::<LocalStats>();

    // ---- 派生 worker ----
    let threads = cfg.threads.max(1);
    let mut workers = Vec::with_capacity(threads);

    for _ in 0..threads {
        let q = Arc::clone(&queue);
        let p = Arc::clone(&pending);
        let c = Arc::clone(&cond);
        let cn = Arc::clone(&counters);
        let ca = Arc::clone(&cancel);
        let pa = Arc::clone(&pause);
        let tr = Arc::clone(&tree);
        let out = agg_tx.clone();
        let cfg_w = cfg.clone();

        match thread::Builder::new()
            .name("fxxk-scan-worker".into())
            .spawn(move || {
                let stats = worker_loop(&q, &p, &c, &cn, &ca, &pa, &tr, &cfg_w);
                let _ = out.send(stats);
            }) {
            Ok(h) => workers.push(h),
            // 线程创建失败：用已创建的继续，不整体失败
            Err(_) => break,
        }
    }
    drop(agg_tx);

    // ---- 进度采样线程 ----
    //
    // 退出条件用独立的 done 标志，**不能**依赖 channel send 失败：
    // mpsc 的 send 只在所有接收端 drop 后才失败，而接收端在 ScanHandle 里，
    // 要等 wait() 返回才 drop —— 那又需要协调线程 join 本线程，形成循环等待。
    // （这个死锁在本模块首次实现时真实发生过，测试卡死 5 分钟才定位到。）
    let done = Arc::new(AtomicBool::new(false));
    let progress_handle = {
        let tx = tx.clone();
        let cn = Arc::clone(&counters);
        let done_flag = Arc::clone(&done);
        let interval = cfg.progress_interval;
        thread::Builder::new()
            .name("fxxk-scan-progress".into())
            .spawn(move || {
                while !done_flag.load(Ordering::Acquire) {
                    thread::sleep(interval);
                    let snapshot = cn.snapshot(started.elapsed());
                    // 发送失败说明 UI 侧已丢弃句柄，静默退出即可
                    if tx.send(snapshot.clone()).is_err() {
                        return;
                    }
                    if done_flag.load(Ordering::Acquire) {
                        // 收尾：推一次最终快照后退出
                        let final_snap = cn.snapshot(started.elapsed());
                        let _ = tx.send(final_snap);
                        return;
                    }
                }
            })
            .ok()
    };

    // ---- 收集 worker 结果 ----
    let mut merged = LocalStats::new(cfg.top_n);
    let mut received = 0usize;
    while received < workers.len() {
        match agg_rx.recv() {
            Ok(local) => {
                merge_stats(&mut merged, local);
                received += 1;
            }
            Err(_) => break,
        }
    }

    for w in workers {
        let _ = w.join();
    }

    // 通知采样线程退出（用标志而非 drop(tx)，原因见上方注释）
    done.store(true, Ordering::Release);
    if let Some(h) = progress_handle {
        let _ = h.join();
    }
    drop(tx);

    // worker 已 join，Arc 只剩本地这一份，可以取回 TreeBuilder 收尾
    let tree = Arc::try_unwrap(tree)
        .ok()
        .map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner()).finish())
        .unwrap_or_else(SpaceTree::empty);

    ScanOutcome {
        progress: ScanProgress {
            files: merged.files,
            dirs: merged.dirs,
            bytes: merged.bytes,
            current: None,
            elapsed: started.elapsed(),
            denied: merged.denied,
            io_errors: merged.io_errors,
        },
        top_files: merged.top_files.into_sorted_vec(),
        top_dirs: merged.top_dirs.into_sorted_vec(),
        by_extension: merged
            .by_ext
            .into_iter()
            .map(|(ext, (cnt, size))| (ext, cnt, size))
            .collect(),
        issues: merged.issues,
        tree,
        cancelled: cancel.load(Ordering::Acquire),
        degraded: merged.degraded,
    }
}

/// worker 主循环：从队列取目录，处理，把子目录入队。
#[allow(clippy::too_many_arguments)]
fn worker_loop(
    queue: &Arc<Mutex<Vec<QueueItem>>>,
    pending: &Arc<AtomicUsize>,
    cond: &Arc<Condvar>,
    counters: &Arc<SharedCounters>,
    cancel: &Arc<AtomicBool>,
    pause: &Arc<AtomicBool>,
    tree: &Arc<Mutex<TreeBuilder>>,
    cfg: &ScanConfig,
) -> LocalStats {
    let mut stats = LocalStats::new(cfg.top_n);

    loop {
        if cancel.load(Ordering::Acquire) {
            break;
        }

        // 暂停：挂起等待，期间仍响应取消
        while pause.load(Ordering::Acquire) && !cancel.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(30));
        }
        if cancel.load(Ordering::Acquire) {
            break;
        }

        // 取任务：pending 与队列在同一把锁下判断。
        // 若只用「队列空」判断会误判完成 —— 其他线程可能正要 push。
        let next = {
            let mut q = lock(queue);
            loop {
                if let Some(p) = q.pop() {
                    break Some(p);
                }
                if pending.load(Ordering::Acquire) == 0 {
                    break None;
                }
                let (guard, _) = match cond.wait_timeout(q, Duration::from_millis(50)) {
                    Ok(r) => r,
                    Err(e) => e.into_inner(),
                };
                q = guard;
                if cancel.load(Ordering::Acquire) {
                    break None;
                }
            }
        };

        let Some(item) = next else { break };
        let dir = item.path;

        process_dir(
            &dir,
            item.system,
            &mut stats,
            cfg,
            queue,
            pending,
            cond,
            cancel,
            tree,
        );

        // 当前目录处理完毕
        pending.fetch_sub(1, Ordering::AcqRel);

        // 同步进度到共享计数器（Relaxed，不阻塞）
        counters.files.store(stats.files, Ordering::Relaxed);
        counters.dirs.store(stats.dirs, Ordering::Relaxed);
        counters.bytes.store(stats.bytes, Ordering::Relaxed);
        counters.denied.store(stats.denied, Ordering::Relaxed);
        counters.io_errors.store(stats.io_errors, Ordering::Relaxed);
        // 每个目录更新一次当前路径即可。若放在 process_dir 的逐文件循环里，
        // 会与进度采样的 snapshot() 争抢同一把锁，在热路径上造成竞争。
        if let Ok(mut c) = counters.current.lock() {
            *c = Some(dir);
        }
    }

    stats
}

/// 处理单个目录：枚举条目，文件计入统计，子目录入队。
#[allow(clippy::too_many_arguments)]
fn process_dir(
    dir: &Path,
    system: bool,
    stats: &mut LocalStats,
    cfg: &ScanConfig,
    queue: &Arc<Mutex<Vec<QueueItem>>>,
    pending: &Arc<AtomicUsize>,
    cond: &Arc<Condvar>,
    cancel: &Arc<AtomicBool>,
    tree: &Arc<Mutex<TreeBuilder>>,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => {
            let kind = classify_io_error(&err);
            stats.record_error(dir, kind, err.to_string());
            // 连续错误过多则标记降级（当前目录已失败，无需额外动作）
            stats.check_degrade();
            // 读不到的目录也要在树里留个空节点，否则父目录的矩形会缺一块，
            // 用户看到的是「这个文件夹凭空消失」，比显示 0 更糟
            lock(tree).insert(dir, 0, 0, system);
            return;
        }
    };

    let mut sub_dirs: Vec<QueueItem> = Vec::new();
    let mut dir_bytes: u64 = 0;
    let mut dir_files: u64 = 0;

    for entry in entries {
        if cancel.load(Ordering::Acquire) {
            break;
        }

        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                let kind = classify_io_error(&err);
                stats.record_error(dir, kind, err.to_string());
                continue;
            }
        };

        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(err) => {
                let kind = classify_io_error(&err);
                stats.record_error(&entry.path(), kind, err.to_string());
                continue;
            }
        };

        let path = entry.path();

        if ft.is_dir() {
            // 不跟随符号链接 / junction：会重复计数甚至成环
            if PathGuard::should_skip_link(&ft) {
                continue;
            }
            if is_excluded(&path, &cfg.excludes) {
                continue;
            }
            stats.dirs += 1;
            sub_dirs.push(QueueItem {
                path,
                system: is_hidden_or_system(&entry),
            });
        } else {
            // 隐藏/系统文件开关：关闭时跳过（A7）
            if !cfg.include_system && is_hidden_or_system(&entry) {
                continue;
            }

            let size = match entry.metadata() {
                Ok(m) => m.len(),
                Err(err) => {
                    // 扫描期间文件被删是常态，不当错误上报
                    if err.kind() != std::io::ErrorKind::NotFound {
                        let kind = classify_io_error(&err);
                        stats.record_error(&path, kind, err.to_string());
                    }
                    continue;
                }
            };

            stats.files += 1;
            stats.bytes += size;
            dir_bytes += size;
            dir_files += 1;

            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_else(|| "(无)".to_string());
            let slot = stats.by_ext.entry(ext).or_insert((0, 0));
            slot.0 += 1;
            slot.1 += size;

            stats.top_files.push(path, size, 0);
        }
    }

    if dir_files > 0 {
        stats.top_dirs.push(dir.to_path_buf(), dir_bytes, dir_files);
    }

    // 目录树：只记**直属**体积，递归值由 TreeBuilder::finish 自底向上汇总
    lock(tree).insert(dir, dir_bytes, dir_files, system);

    // 子目录入队：先加 pending 再 push，避免被误判为完成
    if !sub_dirs.is_empty() {
        let n = sub_dirs.len();
        pending.fetch_add(n, Ordering::AcqRel);
        {
            let mut q = lock(queue);
            q.extend(sub_dirs);
        }
        cond.notify_all();
    }
}

/// 路径是否命中排除规则。
///
/// 用组件级前缀匹配而非字符串 `starts_with`，
/// 否则 `C:\WindowsOld` 会被 `C:\Windows` 误排除。
fn is_excluded(path: &Path, excludes: &[PathBuf]) -> bool {
    excludes.iter().any(|ex| PathGuard::is_under(path, ex))
}

/// 判断条目是否为隐藏或系统文件。
#[cfg(windows)]
fn is_hidden_or_system(entry: &std::fs::DirEntry) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;

    match entry.metadata() {
        Ok(m) => {
            let attrs = m.file_attributes();
            attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0
        }
        Err(_) => false,
    }
}

#[cfg(not(windows))]
fn is_hidden_or_system(entry: &std::fs::DirEntry) -> bool {
    // 非 Windows 用文件名首字符判断隐藏
    entry.file_name().to_string_lossy().starts_with('.')
}

/// 合并线程本地统计到全局。
fn merge_stats(global: &mut LocalStats, local: LocalStats) {
    global.files += local.files;
    global.dirs += local.dirs;
    global.bytes += local.bytes;
    global.denied += local.denied;
    global.io_errors += local.io_errors;
    global.degraded |= local.degraded;

    for (ext, (cnt, size)) in local.by_ext {
        let slot = global.by_ext.entry(ext).or_insert((0, 0));
        slot.0 += cnt;
        slot.1 += size;
    }

    for e in local.top_files.into_sorted_vec() {
        global.top_files.push(e.path, e.size, e.file_count);
    }
    for e in local.top_dirs.into_sorted_vec() {
        global.top_dirs.push(e.path, e.size, e.file_count);
    }

    for issue in local.issues {
        if global.issues.len() < MAX_ISSUES_KEPT {
            global.issues.push(issue);
        }
    }
}

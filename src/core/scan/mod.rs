//! 扫描内核门面（M1 任务 1.4 / 1.5 / 1.6）。
//!
//! 覆盖功能点：E1 实时进度、E2 取消暂停、E3 流式出结果、E4 阶段可视、
//! F1 权限容错、F6 IO 异常容错。
//!
//! # 架构
//!
//! ```text
//!   调用方 ──start()──► 配置校验 ──► 后端选择（当前为 Walk）
//!                                      │
//!                                      ▼
//!                            walk::start() 派生协调线程
//!                                      ├─ 8 个 worker
//!                                      └─ 100ms 进度采样线程
//!                                              └─► mpsc ──► UI 轮询
//! ```
//!
//! 当前 Walk 后端实现在 [`walk`]；后续 MFT / USN 后端在 `start` 处按配置接入，
//! `ScanHandle`、进度与结果类型保持统一，UI 不需要感知后端差异。

pub mod exclude;
#[cfg(windows)]
pub(crate) mod mft;
pub mod topn;
pub mod types;
pub(crate) mod walk;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

pub use exclude::{ExcludeList, ExcludePattern, ExcludeRule, RuleSource};
pub use topn::TopN;
pub use types::{
    EntryKind, EntryRank, RankTab, ScanConfig, ScanErrorKind, ScanIssue, ScanMode, ScanOutcome,
    ScanProgress, pick_ranks,
};

/// 后端类型。UI 可据此显示当前用的引擎（便于用户理解口径差异）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanBackend {
    /// 并行目录遍历，兼容所有卷与权限
    Walk,
    /// NTFS $MFT 直读，仅管理员 + NTFS 卷根可用
    Mft,
}

impl ScanBackend {
    pub fn label(self) -> &'static str {
        match self {
            ScanBackend::Walk => "目录遍历",
            ScanBackend::Mft => "MFT 直读",
        }
    }
}

/// 扫描控制句柄。
///
/// 持有它即可取消/暂停。drop 时不取消扫描（会跑完），
/// 但进度接收端断开后工作线程会在下次推送时感知。
pub struct ScanHandle {
    backend: ScanBackend,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    progress_rx: mpsc::Receiver<ScanProgress>,
    join: Option<thread::JoinHandle<ScanOutcome>>,
}

impl ScanHandle {
    /// 本次扫描使用的后端。
    pub fn backend(&self) -> ScanBackend {
        self.backend
    }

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

/// 启动 `run` 协调线程并构造统一句柄。
///
/// 所有后端共用同一套取消/暂停标志与进度通道，避免各后端重复实现句柄管理。
pub(crate) fn spawn_handle<F>(
    thread_name: &str,
    backend: ScanBackend,
    run: F,
) -> Result<ScanHandle, String>
where
    F: FnOnce(Arc<AtomicBool>, Arc<AtomicBool>, mpsc::Sender<ScanProgress>) -> ScanOutcome
        + Send
        + 'static,
{
    let cancel = Arc::new(AtomicBool::new(false));
    let pause = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<ScanProgress>();

    let cancel_w = Arc::clone(&cancel);
    let pause_w = Arc::clone(&pause);

    let join = thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || run(cancel_w, pause_w, tx))
        .map_err(|e| format!("无法启动扫描线程: {e}"))?;

    Ok(ScanHandle {
        backend,
        cancel,
        pause,
        progress_rx: rx,
        join: Some(join),
    })
}

/// 启动扫描，立即返回控制句柄。
///
/// 后端自动选择（Auto）：
/// - Windows + 单卷根 + NTFS + 能打开原始设备 → MFT 直读（快 ~5x）
/// - 其他情况（含非 Windows、子目录、非 NTFS、无权限）→ Walk 遍历
///
/// MFT 预检在调用线程同步完成（打开设备是 O(1)，实测 <1ms），
/// 只有预检通过才派生 MFT 线程，避免"启动后再回退"导致的重复扫描。
#[cfg(windows)]
pub fn start(config: ScanConfig) -> Result<ScanHandle, String> {
    config.validate()?;

    let eligible = config.roots.len() == 1
        && config.roots[0]
            .to_str()
            .is_some_and(|p| mft::is_volume_root(Path::new(p)))
        && mft_precheck(&config.roots[0]);

    if eligible {
        return mft::start(config);
    }
    walk::start(config)
}

/// 启动扫描（非 Windows：只有 Walk 后端）。
#[cfg(not(windows))]
pub fn start(config: ScanConfig) -> Result<ScanHandle, String> {
    config.validate()?;
    walk::start(config)
}

/// MFT 预检：能否打开卷设备并确认是 NTFS。
/// 纯探测，不读 $MFT、不扫描，因此开销可忽略。
#[cfg(windows)]
fn mft_precheck(root: &Path) -> bool {
    use ntfs_ng::source::{Device, DeviceOptions};
    use ntfs_ng::volume::Volume;

    let s = root.to_string_lossy();
    let Some(letter) = s.as_bytes().first().copied().map(|b| b as char) else {
        return false;
    };
    let dev = format!(r"\\.\{letter}:");
    let Ok(device) = Device::open(
        &dev,
        DeviceOptions {
            unbuffered: false,
            ..DeviceOptions::default()
        },
    ) else {
        return false;
    };
    // Volume::open 会读引导扇区并映射 $MFT，这里只为确认 NTFS 与映射可行
    matches!(Volume::open(device), Ok(v) if v.boot().is_ntfs())
}

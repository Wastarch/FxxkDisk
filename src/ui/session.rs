//! 跨视图共享的会话状态：分区列表 + 扫描生命周期。
//!
//! # 为什么单独抽出来
//!
//! 总览（选盘）、扫描（进度）、排行（榜单）三个视图消费的是**同一份**扫描结果。
//! 若每个视图各持一份状态，切视图就会丢结果、或触发二次遍历。
//! 因此状态集中在这里，视图只负责「读状态 + 发意图」，不持有数据。
//!
//! 本模块**只做状态变换，不碰 UI**：不调用 `cx.notify()`、不 spawn 任务，
//! 那些是外壳（`ui::app`）的职责。好处是这里的逻辑将来可脱离 GPUI 单测。

use std::path::PathBuf;

use crate::core::scan::{
    self, EntryRank, RankTab, ScanConfig, ScanHandle, ScanOutcome, ScanProgress, pick_ranks,
};
use crate::platform::windows::volume::WinVolumeProvider;
use crate::platform::{VolumeInfo, VolumeProvider};

/// 扫描阶段。
#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    /// 未开始或已重置
    Idle,
    /// 扫描中
    Running,
    /// 已完成
    Done,
    /// 启动失败（携带原因）
    Failed(String),
}

/// 会话状态。
pub struct Session {
    // ---- 分区（A1/A2） ----
    pub volumes: Vec<VolumeInfo>,
    pub volume_error: Option<String>,

    // ---- 扫描生命周期 ----
    pub phase: Phase,
    pub handle: Option<ScanHandle>,
    pub progress: Option<ScanProgress>,
    pub outcome: Option<ScanOutcome>,
    /// 本次扫描根路径（结果页标题与「重新扫描」用，R1 已确认交互）
    pub scan_root: Option<PathBuf>,

    // ---- 榜单偏好（A4） ----
    pub tab: RankTab,
    pub top_n: usize,
    /// 是否包含系统/隐藏文件（A7，与删除权限解耦）
    pub include_system: bool,
}

impl Session {
    pub fn new() -> Self {
        Self {
            volumes: Vec::new(),
            volume_error: None,
            phase: Phase::Idle,
            handle: None,
            progress: None,
            outcome: None,
            scan_root: None,
            tab: RankTab::Files,
            top_n: 100,
            include_system: true,
        }
    }

    /// 枚举分区。失败时记录错误但不崩溃 —— 概览页显示提示即可。
    pub fn load_volumes(&mut self) {
        match WinVolumeProvider::new().list_volumes() {
            Ok(vols) => {
                self.volumes = vols;
                self.volume_error = None;
            }
            Err(e) => {
                self.volume_error = Some(format!("{e:?}"));
                self.volumes = Vec::new();
            }
        }
    }

    /// 启动扫描。失败原因原样返回，由外壳决定怎么展示。
    pub fn begin(&mut self, root: PathBuf) -> Result<(), String> {
        let cfg = ScanConfig {
            roots: vec![root.clone()],
            threads: 8,
            top_n: self.top_n,
            include_system: self.include_system,
            ..Default::default()
        };

        match scan::start(cfg) {
            Ok(handle) => {
                self.handle = Some(handle);
                self.phase = Phase::Running;
                self.scan_root = Some(root);
                self.progress = None;
                self.outcome = None;
                Ok(())
            }
            Err(e) => {
                self.scan_root = Some(root);
                self.phase = Phase::Failed(e.clone());
                Err(e)
            }
        }
    }

    /// 轮询一次。返回 `true` 表示扫描已结束（或本就没有扫描在跑），
    /// 外壳据此终止轮询任务。
    pub fn poll_once(&mut self) -> bool {
        let Some(handle) = self.handle.as_ref() else {
            return true;
        };

        if let Some(p) = handle.poll_progress() {
            self.progress = Some(p);
        }

        if !handle.is_finished() {
            return false;
        }

        // `wait` 会消费 handle，必须在 `is_finished` 之后才取走
        let Some(handle) = self.handle.take() else {
            return true;
        };
        self.outcome = Some(handle.wait());
        self.phase = Phase::Done;
        true
    }

    pub fn cancel(&mut self) {
        if let Some(h) = &self.handle {
            h.cancel();
        }
    }

    pub fn toggle_pause(&mut self) {
        if let Some(h) = &self.handle {
            if h.is_paused() {
                h.resume();
            } else {
                h.pause();
            }
        }
    }

    /// 回到「未扫描」状态（结果页的「返回分区列表」）。
    pub fn reset(&mut self) {
        if let Some(h) = &self.handle {
            h.cancel();
        }
        self.handle = None;
        self.phase = Phase::Idle;
        self.progress = None;
        self.outcome = None;
    }

    pub fn is_running(&self) -> bool {
        self.phase == Phase::Running
    }

    pub fn is_paused(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| h.is_paused())
    }

    /// 是否有可展示的扫描结果。
    pub fn has_result(&self) -> bool {
        self.outcome.is_some()
    }

    /// 当前应展示的榜单数据。
    pub fn ranks(&self) -> &[EntryRank] {
        pick_ranks(self.outcome.as_ref(), self.tab)
    }

    /// 扫描根目录的可读名（结果页标题、提示文案用）。
    pub fn root_label(&self, fallback: &str) -> String {
        self.scan_root
            .as_ref()
            .map(|r| r.display().to_string())
            .unwrap_or_else(|| fallback.to_string())
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    // 不 `use super::*`：会把 GPUI 相关导出带进 #[test] 宏展开路径。
    use super::Phase;

    #[test]
    fn phase_equality_is_value_based() {
        assert_eq!(Phase::Idle, Phase::Idle);
        assert_ne!(Phase::Idle, Phase::Running);
        assert_eq!(Phase::Failed("x".into()), Phase::Failed("x".into()));
    }
}

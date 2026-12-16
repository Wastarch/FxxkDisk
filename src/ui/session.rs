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

use crate::core::analyze::SpaceTree;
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

    // ---- 空间下钻（1.9） ----
    /// 下钻路径：从合成根（恒为 0）到当前目录的节点索引链。
    ///
    /// 存索引链而非路径，是因为树本身在 `outcome` 里，索引是稳定的；
    /// 存 `PathBuf` 就要在每次点击时重新在树里查找，还得处理路径大小写差异。
    pub treemap_path: Vec<u32>,
    /// 当前选中的矩形（信息卡内容来源）
    pub treemap_selected: Option<u32>,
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
            treemap_path: vec![0],
            treemap_selected: None,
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
                // 新扫描的树是另一棵，旧索引链没有意义
                self.treemap_path = vec![0];
                self.treemap_selected = None;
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

        // 扫描完成即下钻进扫描根。
        //
        // 停在合成根（节点 0）只会看到一个"自己"的矩形 —— 合成根下面是扫描根，
        // 而扫描根下面是真实子目录，用户想看的是后者。多根扫描时合成根才有意义，
        // 那种场景靠「上一级」退回。
        let first_root = self
            .outcome
            .as_ref()
            .and_then(|o| o.tree.children(0).first().copied());
        self.treemap_path = match first_root {
            Some(i) => vec![0, i],
            None => vec![0],
        };
        self.treemap_selected = None;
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

    // ---- 空间下钻（A3） ----

    /// 可用的目录树；未扫描或树为空时返回 `None`。
    pub fn tree(&self) -> Option<&SpaceTree> {
        self.outcome
            .as_ref()
            .map(|o| &o.tree)
            .filter(|t| !t.is_empty())
    }

    /// 当前下钻到的节点。索引失效（换了扫描结果）时逐级回退到根。
    pub fn treemap_current(&self) -> u32 {
        let Some(tree) = self.tree() else {
            return 0;
        };
        self.treemap_path
            .iter()
            .rev()
            .copied()
            .find(|i| tree.node(*i).is_some())
            .unwrap_or(tree.root())
    }

    /// 单击矩形：未选中则选中；已选中则下钻一层（T4 交互约定）。
    pub fn treemap_click(&mut self, idx: u32) {
        if self.treemap_selected == Some(idx) {
            self.treemap_drill(idx);
        } else {
            self.treemap_selected = Some(idx);
        }
    }

    /// 下钻到指定节点。已经在该层时不重复入栈。
    pub fn treemap_drill(&mut self, idx: u32) {
        if self.treemap_current() == idx {
            return;
        }
        // 只接受当前节点的子节点，避免索引漂移后进入不相关的分支
        let Some(tree) = self.tree() else { return };
        if !tree.children(self.treemap_current()).contains(&idx) {
            return;
        }
        self.treemap_path.push(idx);
        self.treemap_selected = None;
    }

    /// 面包屑回退：保留前 `depth` 层（至少保留根）。
    pub fn treemap_up_to(&mut self, depth: usize) {
        let len = depth.max(1);
        if len < self.treemap_path.len() {
            self.treemap_path.truncate(len);
        }
        self.treemap_selected = None;
    }

    /// 返回上一级（Esc / 「上一级」按钮）。
    pub fn treemap_up(&mut self) {
        if self.treemap_path.len() > 1 {
            self.treemap_path.pop();
        }
        self.treemap_selected = None;
    }

    /// 扫描根目录的可读名（结果页标题、提示文案用）。
    pub fn root_label(&self, fallback: &str) -> String {
        self.scan_root
            .as_ref()
            .map(|r| r.display().to_string())
            .unwrap_or_else(|| fallback.to_string())
    }

    /// 当前扫描根所在卷被禁用清理的原因（F7）；`None` 表示可清理或尚无扫描根。
    ///
    /// 只读卷 / 网络盘 / 光驱等仍可扫描统计与浏览，但清理入口整体禁用，
    /// 界面据此在结果页给出原因文案。
    pub fn scan_cleanup_block(&self) -> Option<crate::platform::CleanupBlock> {
        self.scan_root
            .as_deref()
            .and_then(crate::platform::cleanup_block_for)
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

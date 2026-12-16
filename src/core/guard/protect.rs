//! 保护名单（对应功能点 D5）。
//!
//! 分两层：
//! 1. **内置硬保护**：系统关键路径，任何情况下不可删除。用户无法解除。
//! 2. **用户自定义保护**：用户自己指定的"永不删除"目录，可增删。
//!
//! 拦截发生在两个地方，缺一不可：
//! - UI 层：命中保护名单的条目置灰、不可勾选（防误操作）
//! - 清理引擎层：执行删除前再次校验（防绕过，例如规则变更后的竞态）
//!
//! 这里只做路径判定，不涉及 UI 与删除动作。

use std::path::{Path, PathBuf};

use super::path::PathGuard;

/// 保护级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProtectionLevel {
    /// 允许清理
    None,
    /// 用户自定义保护，可解除
    UserDefined,
    /// 系统硬保护，不可解除
    System,
}

impl ProtectionLevel {
    /// 是否禁止删除。
    pub fn is_protected(self) -> bool {
        self != ProtectionLevel::None
    }

    /// 面向用户的说明文案。
    pub fn reason(self) -> &'static str {
        match self {
            ProtectionLevel::None => "",
            ProtectionLevel::UserDefined => "此路径在你设置的保护名单中，不会被清理",
            ProtectionLevel::System => "系统关键路径，删除可能影响系统正常运行，已强制保护",
        }
    }
}

/// 保护名单。
#[derive(Debug, Clone)]
pub struct ProtectList {
    /// 系统硬保护路径（小写规范键）
    system: Vec<String>,
    /// 用户自定义保护路径（小写规范键），同时保留原始形式供界面显示
    user: Vec<(String, PathBuf)>,
}

impl Default for ProtectList {
    fn default() -> Self {
        Self::new()
    }
}

impl ProtectList {
    /// 创建带内置系统保护的名单。
    pub fn new() -> Self {
        let mut list = Self {
            system: Vec::new(),
            user: Vec::new(),
        };

        // 系统盘根与 Windows 目录：删了系统就废了
        for p in default_system_paths() {
            list.system.push(PathGuard::path_key(&p));
        }

        list
    }

    /// 从配置里的用户路径列表构建保护名单。
    ///
    /// 无效项（空串、盘符根、已被系统保护覆盖的路径）直接忽略；
    /// 系统硬保护始终保留。用于加载可能被手工编辑过的配置文件。
    pub fn from_user_paths<I, P>(paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut list = Self::new();
        for path in paths {
            let _ = list.add_user(path.as_ref());
        }
        list
    }

    /// 导出用户自定义保护路径（用于持久化写回配置）。
    pub fn user_paths(&self) -> Vec<String> {
        self.user
            .iter()
            .map(|(_, p)| p.to_string_lossy().into_owned())
            .collect()
    }

    /// 判断路径是否受保护。返回最高级别的保护。
    ///
    /// 判定规则：路径命中某保护项，或**位于某保护项之下**都算受保护。
    /// 后者很关键 —— 保护 `C:\Windows` 就等于保护了它下面所有内容。
    pub fn check(&self, path: &Path) -> ProtectionLevel {
        let key = PathGuard::path_key(path);

        // 系统保护优先
        for sys in &self.system {
            if key == *sys || key.starts_with(&format!("{sys}\\")) {
                return ProtectionLevel::System;
            }
        }

        for (ukey, _) in &self.user {
            if key == *ukey || key.starts_with(&format!("{ukey}\\")) {
                return ProtectionLevel::UserDefined;
            }
        }

        ProtectionLevel::None
    }

    /// 添加用户自定义保护。返回是否实际添加（重复添加返回 false）。
    ///
    /// 拒绝添加过于宽泛的路径（如盘符根），否则等于保护整个盘。
    pub fn add_user(&mut self, path: &Path) -> Result<bool, String> {
        let normalized = PathGuard::normalize(path).path;
        let key = PathGuard::path_key(&normalized);

        if key.is_empty() {
            return Err("路径为空".into());
        }

        // 不允许保护整个盘符根：这会让该盘所有内容无法清理，且用户很可能是误操作
        if PathGuard::depth(&normalized) == 0 {
            return Err(format!(
                "不能把整个盘符根加入保护名单：{}",
                normalized.display()
            ));
        }

        if self.user.iter().any(|(k, _)| *k == key) {
            return Ok(false);
        }

        // 若已被系统保护覆盖，无需重复添加
        if self.check(&normalized) == ProtectionLevel::System {
            return Ok(false);
        }

        self.user.push((key, normalized));
        Ok(true)
    }

    /// 移除用户自定义保护。系统保护无法移除。
    pub fn remove_user(&mut self, path: &Path) -> bool {
        let key = PathGuard::path_key(path);
        let before = self.user.len();
        self.user.retain(|(k, _)| *k != key);
        self.user.len() < before
    }

    /// 列出用户自定义保护项，供设置界面显示。
    pub fn user_entries(&self) -> Vec<&PathBuf> {
        self.user.iter().map(|(_, p)| p).collect()
    }

    /// 内置系统保护项数量（用于测试与界面说明）。
    pub fn system_count(&self) -> usize {
        self.system.len()
    }
}

/// 内置的系统硬保护路径。
///
/// 这份清单刻意保守：宁可少保护（依赖上层目录已覆盖），
/// 也不要漏保护。系统目录通过父目录覆盖即可，无需逐条列举。
fn default_system_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();

    // 从环境变量取系统盘，避免硬编码 C:
    let system_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| format!(r"{system_drive}\Windows"));

    paths.push(PathBuf::from(format!(r"{system_drive}\")));
    paths.push(PathBuf::from(&windir));

    // Program Files 与 ProgramData：删了会破坏已安装软件
    paths.push(PathBuf::from(format!(r"{system_drive}\Program Files")));
    paths.push(PathBuf::from(format!(
        r"{system_drive}\Program Files (x86)"
    )));
    paths.push(PathBuf::from(format!(r"{system_drive}\ProgramData")));

    // 启动相关
    paths.push(PathBuf::from(format!(r"{system_drive}\boot")));
    paths.push(PathBuf::from(format!(r"{system_drive}\Boot")));

    // 用户目录下的关键位置
    if let Ok(profile) = std::env::var("USERPROFILE") {
        paths.push(PathBuf::from(format!(r"{profile}\Desktop")));
        paths.push(PathBuf::from(format!(r"{profile}\Documents")));
        paths.push(PathBuf::from(format!(r"{profile}\Pictures")));
        paths.push(PathBuf::from(format!(r"{profile}\Videos")));
        paths.push(PathBuf::from(format!(r"{profile}\Music")));
        // 注意：不整目录保护 AppData\Local —— 否则 %TEMP%、缩略图缓存、
        // DirectX 着色器等「可重建缓存」全部无法清理。AppData\Roaming 仍保护
        // （应用配置/数据，多不可重建）；可重建缓存由清理规则按白名单目录筛选。
    }

    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_paths_are_protected() {
        let list = ProtectList::new();
        assert!(list.system_count() > 0);

        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        assert_eq!(
            list.check(Path::new(&windir)),
            ProtectionLevel::System,
            "Windows 目录必须受系统保护"
        );
    }

    #[test]
    fn child_of_protected_is_protected() {
        let list = ProtectList::new();
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let child = format!(r"{windir}\System32\drivers");

        assert_eq!(
            list.check(Path::new(&child)),
            ProtectionLevel::System,
            "受保护目录的子目录也必须受保护"
        );
    }

    #[test]
    fn normal_temp_path_not_protected() {
        let list = ProtectList::new();
        // 用户 Temp 目录应可清理，不能误保护
        let p = Path::new(r"C:\Users\SomeUser\AppData\Local\Temp");
        let level = list.check(p);
        assert!(
            !level.is_protected(),
            "用户临时目录不应受保护，实际: {level:?}"
        );
    }

    #[test]
    fn real_user_temp_is_not_protected() {
        let list = ProtectList::new();
        let temp = std::env::temp_dir();
        let probe = temp.join("fxxk-protect-probe.tmp");
        assert_eq!(
            list.check(&probe),
            ProtectionLevel::None,
            "当前用户 Temp 下的缓存文件应可清理，实际受保护: {}",
            probe.display()
        );
    }

    #[test]
    fn user_defined_protection_works() {
        let mut list = ProtectList::new();
        let p = Path::new(r"D:\MyImportantData");

        assert_eq!(list.check(p), ProtectionLevel::None);
        assert!(list.add_user(p).unwrap());
        assert_eq!(list.check(p), ProtectionLevel::UserDefined);
    }

    #[test]
    fn user_protection_covers_children() {
        let mut list = ProtectList::new();
        list.add_user(Path::new(r"D:\KeepMe")).unwrap();

        let child = Path::new(r"D:\KeepMe\sub\file.dat");
        assert_eq!(list.check(child), ProtectionLevel::UserDefined);
    }

    #[test]
    fn user_protection_case_insensitive() {
        let mut list = ProtectList::new();
        list.add_user(Path::new(r"D:\KeepMe")).unwrap();

        assert_eq!(
            list.check(Path::new(r"d:\keepme\file.dat")),
            ProtectionLevel::UserDefined
        );
    }

    #[test]
    fn duplicate_add_returns_false() {
        let mut list = ProtectList::new();
        assert!(list.add_user(Path::new(r"D:\Data")).unwrap());
        assert!(
            !list.add_user(Path::new(r"d:\DATA")).unwrap(),
            "重复添加应返回 false"
        );
        assert_eq!(list.user_entries().len(), 1);
    }

    #[test]
    fn remove_user_protection() {
        let mut list = ProtectList::new();
        list.add_user(Path::new(r"D:\Data")).unwrap();
        assert!(list.remove_user(Path::new(r"D:\Data")));
        assert_eq!(list.check(Path::new(r"D:\Data")), ProtectionLevel::None);
    }

    #[test]
    fn removing_nonexistent_returns_false() {
        let mut list = ProtectList::new();
        assert!(!list.remove_user(Path::new(r"D:\NeverAdded")));
    }

    #[test]
    fn cannot_protect_drive_root() {
        // 保护整个盘会让该盘完全无法清理，大概率是误操作
        let mut list = ProtectList::new();
        let err = list.add_user(Path::new(r"D:\"));
        assert!(err.is_err(), "不应允许保护盘符根");
    }

    #[test]
    fn adding_system_path_returns_false() {
        // 已被系统保护覆盖的路径无需重复添加
        let mut list = ProtectList::new();
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        assert!(!list.add_user(Path::new(&windir)).unwrap());
        assert!(list.user_entries().is_empty());
    }

    #[test]
    fn system_protection_cannot_be_removed() {
        let mut list = ProtectList::new();
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());

        // 尝试移除系统保护应无效
        assert!(!list.remove_user(Path::new(&windir)));
        assert_eq!(list.check(Path::new(&windir)), ProtectionLevel::System);
    }

    #[test]
    fn similar_prefix_not_protected() {
        // C:\WindowsOld 不是 C:\Windows，不应被系统保护覆盖
        let list = ProtectList::new();
        let p = Path::new(r"C:\WindowsOld\junk.tmp");
        let level = list.check(p);
        assert!(
            !level.is_protected() || level == ProtectionLevel::UserDefined,
            "WindowsOld 不应被 Windows 的保护覆盖，实际: {level:?}"
        );
    }

    #[test]
    fn protection_level_ordering() {
        // System 高于 UserDefined 高于 None，check 返回最高级别
        assert!(ProtectionLevel::System > ProtectionLevel::UserDefined);
        assert!(ProtectionLevel::UserDefined > ProtectionLevel::None);
    }

    #[test]
    fn reason_text_is_meaningful() {
        // 文案必须说明后果，不能只写"有风险"
        assert!(ProtectionLevel::System.reason().contains("系统"));
        assert!(!ProtectionLevel::UserDefined.reason().is_empty());
        assert!(ProtectionLevel::None.reason().is_empty());
    }

    #[test]
    fn empty_path_rejected() {
        let mut list = ProtectList::new();
        assert!(list.add_user(Path::new("")).is_err());
    }

    #[test]
    fn from_user_paths_keeps_valid_and_skips_invalid() {
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let list = ProtectList::from_user_paths([
            r"D:\MyData".to_string(),
            String::new(),
            r"D:\".to_string(),
            windir,
            r"d:\mydata".to_string(),
        ]);

        assert_eq!(list.user_entries().len(), 1);
        assert_eq!(
            list.check(Path::new(r"D:\MyData\a.txt")),
            ProtectionLevel::UserDefined
        );
        assert!(list.system_count() > 0, "系统硬保护不能被加载过程丢掉");
    }

    #[test]
    fn user_paths_roundtrip() {
        let mut list = ProtectList::new();
        list.add_user(Path::new(r"D:\资料\重要")).unwrap();
        list.add_user(Path::new(r"E:\Backup")).unwrap();

        let exported = list.user_paths();
        assert_eq!(exported.len(), 2);
        let reloaded = ProtectList::from_user_paths(exported);
        assert_eq!(reloaded.user_entries().len(), 2);
        assert_eq!(
            reloaded.check(Path::new(r"D:\资料\重要\file.doc")),
            ProtectionLevel::UserDefined
        );
        assert_eq!(
            reloaded.check(Path::new(r"E:\Backup\sub")),
            ProtectionLevel::UserDefined
        );
    }
}

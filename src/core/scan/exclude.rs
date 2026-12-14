//! 排除规则引擎（对应功能点 B8、E6"加入排除列表"）。
//!
//! 三个来源的规则合并生效：
//! 1. **内置默认规则**：系统目录、回收站、WinSxS 等 —— 用户无法删除
//! 2. **用户自定义规则**：用户手动添加的排除路径，可增删
//! 3. **规则持久化**：用户规则存到本地配置文件，重启后仍在
//!
//! 三项设计要点：
//!
//! - **组件级匹配**：用 `PathGuard::is_under` 判断，不用字符串前缀。
//!   否则 `C:\WindowsOld` 会被 `C:\Windows` 的规则误伤。
//! - **规则要可解释**：每条规则带说明，用户看到列表能理解为什么被排除。
//! - **通配符支持**：允许 `*.tmp` 这类模式，但仅限文件名匹配，
//!   作用范围限制在单层目录，避免 `**` 带来的匹配爆炸。

use std::path::{Path, PathBuf};

use crate::core::guard::PathGuard;

/// 规则来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleSource {
    /// 内置，不可删除
    Builtin,
    /// 用户添加，可删除
    User,
}

/// 一条排除规则。
#[derive(Debug, Clone)]
pub struct ExcludeRule {
    /// 匹配模式。路径规则是绝对路径，文件名规则是通配符
    pub pattern: ExcludePattern,
    /// 面向用户的说明
    pub reason: String,
    pub source: RuleSource,
}

/// 匹配模式。
#[derive(Debug, Clone)]
pub enum ExcludePattern {
    /// 路径前缀：命中该目录及其所有子项
    Path(PathBuf),
    /// 文件名通配符（如 `*.tmp`）。**只在目录内匹配文件名，不跨越目录**
    FileGlob(String),
}

impl ExcludeRule {
    fn path(p: impl Into<PathBuf>, reason: &str, source: RuleSource) -> Self {
        Self {
            pattern: ExcludePattern::Path(p.into()),
            reason: reason.to_string(),
            source,
        }
    }

    fn glob(g: &str, reason: &str, source: RuleSource) -> Self {
        Self {
            pattern: ExcludePattern::FileGlob(g.to_string()),
            reason: reason.to_string(),
            source,
        }
    }

    /// 判断某个路径是否命中本规则。
    pub fn matches(&self, path: &Path) -> bool {
        match &self.pattern {
            ExcludePattern::Path(root) => PathGuard::is_under(path, root),
            ExcludePattern::FileGlob(pattern) => {
                // 只取文件名部分匹配，不关心目录层级
                let Some(name) = path.file_name().map(|n| n.to_string_lossy()) else {
                    return false;
                };
                glob_match(pattern, &name)
            }
        }
    }

    /// 规则的展示文本。
    pub fn display(&self) -> String {
        match &self.pattern {
            ExcludePattern::Path(p) => p.display().to_string(),
            ExcludePattern::FileGlob(g) => g.clone(),
        }
    }
}

/// 简易通配符匹配，只支持 `*` 与 `?`。
///
/// 不引入 `glob` crate：需求极简（文件名匹配），自实现 20 行足够，
/// 且能精确控制语义 —— 特别是**不支持 `**`**，避免用户误以为能跨目录匹配。
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();

    // 经典双指针 + 回溯算法，O(n*m) 最坏但实际很快
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (usize::MAX, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            // 记录星号位置，尝试匹配空串
            star_pi = pi;
            star_ti = ti;
            pi += 1;
        } else if star_pi != usize::MAX {
            // 回溯：让星号多匹配一个字符
            pi = star_pi + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    // 剩余的 pattern 必须全是星号
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// 排除规则集合。
#[derive(Debug, Clone, Default)]
pub struct ExcludeList {
    rules: Vec<ExcludeRule>,
}

impl ExcludeList {
    /// 创建带内置默认规则的集合。
    pub fn with_builtins() -> Self {
        let mut list = Self::default();
        list.rules.extend(builtin_rules());
        list
    }

    /// 创建空集合（测试用）。
    pub fn empty() -> Self {
        Self::default()
    }

    /// 判断路径是否被排除。返回命中的规则，便于向用户解释原因。
    pub fn check(&self, path: &Path) -> Option<&ExcludeRule> {
        self.rules.iter().find(|r| r.matches(path))
    }

    /// 简化接口：只关心是否排除。
    pub fn is_excluded(&self, path: &Path) -> bool {
        self.check(path).is_some()
    }

    /// 添加用户规则。返回是否实际添加。
    ///
    /// 拒绝添加盘符根：排除整个盘等于不扫描，几乎肯定是误操作。
    pub fn add_user_path(&mut self, path: &Path, reason: &str) -> Result<bool, String> {
        if !path.is_absolute() {
            return Err("排除规则需要绝对路径".into());
        }
        let normalized = PathGuard::normalize(path).path;
        if PathGuard::depth(&normalized) == 0 {
            return Err("不能排除整个盘符根".into());
        }

        // 已有同路径规则则不重复添加
        if self.rules.iter().any(|r| {
            r.source == RuleSource::User
                && matches!(&r.pattern, ExcludePattern::Path(p) if PathGuard::same_path(p, &normalized))
        }) {
            return Ok(false);
        }

        self.rules
            .push(ExcludeRule::path(normalized, reason, RuleSource::User));
        Ok(true)
    }

    /// 添加用户通配符规则（如 `*.tmp`）。
    pub fn add_user_glob(&mut self, pattern: &str, reason: &str) -> Result<bool, String> {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return Err("通配符不能为空".into());
        }
        if trimmed.contains("**") {
            return Err("不支持 ** 递归匹配，请用单个 * 匹配单层文件名".into());
        }
        if trimmed.contains(['/', '\\']) {
            return Err("通配符只匹配文件名，不能包含路径分隔符".into());
        }

        if self.rules.iter().any(|r| {
            r.source == RuleSource::User
                && matches!(&r.pattern, ExcludePattern::FileGlob(g) if g.eq_ignore_ascii_case(trimmed))
        }) {
            return Ok(false);
        }

        self.rules
            .push(ExcludeRule::glob(trimmed, reason, RuleSource::User));
        Ok(true)
    }

    /// 移除用户规则。内置规则无法移除。
    pub fn remove_user(&mut self, display: &str) -> bool {
        let before = self.rules.len();
        self.rules.retain(|r| {
            !(r.source == RuleSource::User && r.display().eq_ignore_ascii_case(display))
        });
        self.rules.len() < before
    }

    /// 所有用户规则，供设置界面展示。
    pub fn user_rules(&self) -> Vec<&ExcludeRule> {
        self.rules
            .iter()
            .filter(|r| r.source == RuleSource::User)
            .collect()
    }

    /// 所有内置规则。
    pub fn builtin_rules(&self) -> Vec<&ExcludeRule> {
        self.rules
            .iter()
            .filter(|r| r.source == RuleSource::Builtin)
            .collect()
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 导出为扫描配置需要的路径列表（只含 Path 类规则）。
    ///
    /// 通配符规则无法用路径列表表达，需由扫描内核单独支持。
    pub fn as_path_list(&self) -> Vec<PathBuf> {
        self.rules
            .iter()
            .filter_map(|r| match &r.pattern {
                ExcludePattern::Path(p) => Some(p.clone()),
                ExcludePattern::FileGlob(_) => None,
            })
            .collect()
    }
}

/// 内置默认排除规则。
///
/// 这些目录要么是系统核心（扫了也没用、还可能破坏），
/// 要么遍历代价极高（如 WinSxS 有几十万硬链接）。
fn builtin_rules() -> Vec<ExcludeRule> {
    let system_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| format!(r"{system_drive}\Windows"));
    let src = RuleSource::Builtin;

    vec![
        // WinSxS 有数十万硬链接，跟随会重复计数且耗时极长
        ExcludeRule::path(
            format!(r"{windir}\WinSxS"),
            "组件存储区，含大量硬链接，遍历会重复计数",
            src,
        ),
        ExcludeRule::path(
            format!(r"{windir}\Installer"),
            "安装程序缓存，删除会导致程序无法修复或卸载",
            src,
        ),
        ExcludeRule::path(
            format!(r"{system_drive}\System Volume Information"),
            "系统还原点与卷影副本，由系统管理",
            src,
        ),
        ExcludeRule::path(
            format!(r"{system_drive}\$Recycle.Bin"),
            "回收站，走独立接口处理，不在遍历中统计",
            src,
        ),
        // 页面文件与休眠文件是单个超大文件，无法遍历也无意义
        ExcludeRule::path(
            format!(r"{system_drive}\pagefile.sys"),
            "虚拟内存页面文件，由系统独占管理",
            src,
        ),
        ExcludeRule::path(
            format!(r"{system_drive}\hiberfil.sys"),
            "休眠文件，由系统独占管理",
            src,
        ),
        ExcludeRule::path(
            format!(r"{system_drive}\swapfile.sys"),
            "系统交换文件，由系统独占管理",
            src,
        ),
        // 用户目录下的系统链接，跟随会成环
        ExcludeRule::path(
            r"C:\Users\All Users",
            "指向 ProgramData 的联接，跟随会重复计数",
            src,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matches_exact() {
        assert!(glob_match("*.tmp", "a.tmp"));
        assert!(glob_match("*.tmp", "a.TMP"), "应大小写不敏感");
        assert!(!glob_match("*.tmp", "a.txt"));
    }

    #[test]
    fn glob_question_mark_matches_single_char() {
        assert!(glob_match("file?.dat", "file1.dat"));
        assert!(!glob_match("file?.dat", "file10.dat"));
    }

    #[test]
    fn glob_star_matches_empty() {
        assert!(glob_match("*.txt", ".txt"), "星号可匹配空串");
        assert!(glob_match("a*", "a"));
    }

    #[test]
    fn glob_multiple_stars() {
        assert!(glob_match("*a*b*", "xxaxxbxx"));
        assert!(glob_match("*.tar.*", "archive.tar.gz"));
    }

    #[test]
    fn glob_rejects_non_matching() {
        assert!(!glob_match("*.tmp", "tmp"));
        assert!(!glob_match("abc", "abcd"));
    }

    #[test]
    fn path_rule_matches_subtree() {
        let r = ExcludeRule::path(r"C:\Skip", "test", RuleSource::User);
        assert!(r.matches(Path::new(r"C:\Skip")));
        assert!(r.matches(Path::new(r"C:\Skip\sub\file.dat")));
    }

    #[test]
    fn path_rule_does_not_match_similar_prefix() {
        // 关键测试：C:\SkipOld 不应被 C:\Skip 的规则命中
        let r = ExcludeRule::path(r"C:\Skip", "test", RuleSource::User);
        assert!(!r.matches(Path::new(r"C:\SkipOld\file.dat")));
    }

    #[test]
    fn file_glob_rule_matches_by_name_only() {
        let r = ExcludeRule::glob("*.tmp", "test", RuleSource::User);
        assert!(r.matches(Path::new(r"C:\any\where\file.tmp")));
        assert!(!r.matches(Path::new(r"C:\any\where\file.txt")));
    }

    #[test]
    fn builtin_list_has_rules() {
        let list = ExcludeList::with_builtins();
        assert!(!list.is_empty());
        assert!(!list.builtin_rules().is_empty());
        assert!(list.user_rules().is_empty(), "初始应无用户规则");
    }

    #[test]
    fn builtin_excludes_winsxs() {
        let list = ExcludeList::with_builtins();
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let p = PathBuf::from(format!(r"{windir}\WinSxS"));

        let hit = list.check(&p).expect("WinSxS 应被内置规则排除");
        assert_eq!(hit.source, RuleSource::Builtin);
        assert!(!hit.reason.is_empty(), "规则必须带可解释原因");
    }

    #[test]
    fn builtin_excludes_recycle_bin() {
        let list = ExcludeList::with_builtins();
        let p = Path::new(r"C:\$Recycle.Bin");
        assert!(list.is_excluded(p));
    }

    #[test]
    fn normal_user_dir_not_excluded() {
        let list = ExcludeList::with_builtins();
        // 用户文档目录不应被排除
        assert!(!list.is_excluded(Path::new(r"C:\Users\Someone\Documents")));
    }

    #[test]
    fn add_user_path_works() {
        let mut list = ExcludeList::empty();
        assert!(
            list.add_user_path(Path::new(r"D:\SkipThis"), "不需要统计")
                .unwrap()
        );
        assert!(list.is_excluded(Path::new(r"D:\SkipThis\a")));
        assert_eq!(list.user_rules().len(), 1);
    }

    #[test]
    fn add_user_path_rejects_relative() {
        let mut list = ExcludeList::empty();
        assert!(
            list.add_user_path(Path::new(r"relative\path"), "x")
                .is_err()
        );
    }

    #[test]
    fn add_user_path_rejects_drive_root() {
        let mut list = ExcludeList::empty();
        assert!(
            list.add_user_path(Path::new(r"D:\"), "x").is_err(),
            "排除整个盘等于不扫描，应拒绝"
        );
    }

    #[test]
    fn duplicate_user_path_returns_false() {
        let mut list = ExcludeList::empty();
        assert!(list.add_user_path(Path::new(r"D:\A"), "x").unwrap());
        assert!(!list.add_user_path(Path::new(r"d:\a"), "dup").unwrap());
        assert_eq!(list.user_rules().len(), 1);
    }

    #[test]
    fn add_user_glob_works() {
        let mut list = ExcludeList::empty();
        assert!(list.add_user_glob("*.tmp", "临时文件").unwrap());
        assert!(list.is_excluded(Path::new(r"C:\a\b.tmp")));
    }

    #[test]
    fn glob_rejects_double_star() {
        let mut list = ExcludeList::empty();
        assert!(
            list.add_user_glob("**/*.tmp", "x").is_err(),
            "不支持 ** 递归匹配"
        );
    }

    #[test]
    fn glob_rejects_path_separator() {
        let mut list = ExcludeList::empty();
        assert!(list.add_user_glob(r"dir\*.tmp", "x").is_err());
        assert!(list.add_user_glob("dir/*.tmp", "x").is_err());
    }

    #[test]
    fn glob_rejects_empty() {
        let mut list = ExcludeList::empty();
        assert!(list.add_user_glob("", "x").is_err());
        assert!(list.add_user_glob("   ", "x").is_err());
    }

    #[test]
    fn remove_user_rule() {
        let mut list = ExcludeList::empty();
        list.add_user_path(Path::new(r"D:\X"), "reason").unwrap();
        assert!(list.remove_user(r"D:\X"));
        assert!(!list.is_excluded(Path::new(r"D:\X")));
    }

    #[test]
    fn cannot_remove_builtin_rule() {
        let mut list = ExcludeList::with_builtins();
        let builtin_count = list.builtin_rules().len();
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let target = format!(r"{windir}\WinSxS");

        assert!(!list.remove_user(&target), "内置规则不应可删");
        assert_eq!(list.builtin_rules().len(), builtin_count);
    }

    #[test]
    fn as_path_list_extracts_only_path_rules() {
        let mut list = ExcludeList::empty();
        list.add_user_path(Path::new(r"D:\A"), "x").unwrap();
        list.add_user_glob("*.tmp", "y").unwrap();

        let paths = list.as_path_list();
        assert_eq!(paths.len(), 1, "只应提取路径规则");
        assert_eq!(paths[0], PathBuf::from(r"D:\A"));
    }

    #[test]
    fn user_and_builtin_coexist() {
        let mut list = ExcludeList::with_builtins();
        let before = list.len();
        list.add_user_path(Path::new(r"D:\Mine"), "x").unwrap();

        assert_eq!(list.len(), before + 1);
        assert!(!list.user_rules().is_empty());
        assert!(!list.builtin_rules().is_empty());
    }
}

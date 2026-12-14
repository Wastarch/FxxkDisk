//! 路径安全与规范化（对应功能点 F5、D5）。
//!
//! 这个模块的每一条规则都对应一次真实的误删风险或扫描错误：
//!
//! - **长路径**：Windows 传统上限 260 字符，超过必须加 `\\?\` 前缀
//! - **符号链接 / junction**：跟随会导致重复计数，甚至无限循环
//! - **大小写不敏感比较**：NTFS 默认不区分大小写，`C:\Windows` 与 `c:\windows` 是同一目录
//! - **`..` 折叠**：未折叠的路径可能绕过保护名单检查
//! - **保护名单**：系统关键路径无论用户如何操作都不可删除
//!
//! 设计约束：本模块不依赖 `gpui`，可在无窗口环境下测试。

use std::path::{Component, Path, PathBuf};

/// Windows 长路径前缀。
///
/// `\\?\` 告诉 Win32 API 跳过路径的规范化与 MAX_PATH 检查，
/// 是访问超长路径的唯一可靠方式。
#[cfg(windows)]
pub const LONG_PATH_PREFIX: &str = r"\\?\";
#[cfg(not(windows))]
pub const LONG_PATH_PREFIX: &str = "";

/// 传统路径长度上限（不含 nul 终止符）。
pub const MAX_PATH_LEGACY: usize = 260;

/// 路径规范化的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedPath {
    /// 规范化后的路径（已折叠 `..`、去除冗余分隔符）
    pub path: PathBuf,
    /// 是否因长度超过 260 而需要 `\\?\` 前缀
    pub needs_long_prefix: bool,
}

/// 路径规范化与安全校验。
///
/// 无状态，所有方法均为关联函数，避免调用方持有全局单例。
#[derive(Debug, Clone, Copy, Default)]
pub struct PathGuard;

impl PathGuard {
    /// 规范化路径：折叠 `.` 与 `..`、去除重复分隔符、统一分隔符方向。
    ///
    /// **不访问文件系统**，纯字符串处理，因此可以对不存在的路径调用。
    ///
    /// 注意 `..` 在根目录的处理：`C:\..\Windows` 折叠为 `C:\Windows`，
    /// 而不是回退到 `C:` 之外（Windows 的 `..` 不会越过盘符根）。
    pub fn normalize(path: &Path) -> NormalizedPath {
        let raw = strip_long_prefix(path);
        let mut out: Vec<Component> = Vec::new();

        for comp in raw.components() {
            match comp {
                Component::Prefix(_) | Component::RootDir => {
                    // 盘符或 UNC 前缀，直接保留
                    out.push(comp);
                }
                Component::CurDir => {
                    // `.` 无意义，丢弃
                }
                Component::ParentDir => {
                    // 只有前一个组件是普通目录名时才可回退；
                    // 若前面是根或已是根，则丢弃（不越过根）
                    match out.last() {
                        Some(Component::Normal(_)) => {
                            out.pop();
                        }
                        _ => {
                            // 在根上再 `..` 无效，直接忽略
                        }
                    }
                }
                Component::Normal(_) => out.push(comp),
            }
        }

        let joined: PathBuf = out.iter().collect();
        let needs_long_prefix = joined.as_os_str().len() >= MAX_PATH_LEGACY;

        NormalizedPath {
            path: joined,
            needs_long_prefix,
        }
    }

    /// 为需要长路径的路径加上 `\\?\` 前缀。
    ///
    /// 已带前缀的路径原样返回，避免 `\\?\\\?\` 双重前缀。
    /// 相对路径不加前缀（`\\?\` 只接受绝对路径）。
    pub fn with_long_prefix(path: &Path) -> PathBuf {
        #[cfg(not(windows))]
        {
            return path.to_path_buf();
        }

        #[cfg(windows)]
        {
            if path
                .as_os_str()
                .to_string_lossy()
                .starts_with(LONG_PATH_PREFIX)
            {
                return path.to_path_buf();
            }
            if !path.is_absolute() {
                return path.to_path_buf();
            }
            let mut s = String::from(LONG_PATH_PREFIX);
            s.push_str(&path.to_string_lossy());
            PathBuf::from(s)
        }
    }

    /// 比较两个路径是否指向同一位置（大小写不敏感）。
    ///
    /// 两侧都会先规范化，因此 `C:\a\..\b` 与 `c:\B` 判定为相等。
    pub fn same_path(a: &Path, b: &Path) -> bool {
        let na = Self::normalize(a).path;
        let nb = Self::normalize(b).path;
        path_eq_ignore_case(&na, &nb)
    }

    /// 判断 `child` 是否位于 `parent` 之下（包含 parent 自身）。
    ///
    /// 用组件逐个比较而非字符串前缀匹配 —— 后者会把
    /// `C:\WindowsOld` 误判为在 `C:\Windows` 之下。
    pub fn is_under(child: &Path, parent: &Path) -> bool {
        let c = Self::normalize(child).path;
        let p = Self::normalize(parent).path;

        let c_comps: Vec<_> = c.components().collect();
        let p_comps: Vec<_> = p.components().collect();

        if p_comps.len() > c_comps.len() {
            return false;
        }

        p_comps.iter().zip(c_comps.iter()).all(|(a, b)| {
            let a = a.as_os_str().to_string_lossy().to_lowercase();
            let b = b.as_os_str().to_string_lossy().to_lowercase();
            a == b
        })
    }

    /// 判断该目录项是否应被跳过（不跟随）。
    ///
    /// 符号链接与目录联接（junction）默认都不跟随：
    /// 跟随会导致重复计数，且可能形成环路。
    pub fn should_skip_link(file_type: &std::fs::FileType) -> bool {
        // is_symlink 覆盖符号链接；Windows 的 junction 在 std 中也报告为 symlink
        file_type.is_symlink()
    }

    /// 把路径转成用于比较的规范键：小写 + 正斜杠。
    ///
    /// 用于 HashSet 判重（如已访问目录集合）。
    pub fn path_key(path: &Path) -> String {
        let n = Self::normalize(path).path;
        n.to_string_lossy().to_lowercase().replace('/', "\\")
    }

    /// 计算路径深度（用于排序：深的先删，保证空目录能被正确清理）。
    pub fn depth(path: &Path) -> usize {
        Self::normalize(path)
            .path
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count()
    }
}

/// 去掉已有的 `\\?\` 前缀，便于后续处理。
fn strip_long_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        // `\\?\UNC\server\share` 需要还原为 `\\server\share`
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        return PathBuf::from(rest);
    }
    PathBuf::from(path)
}

/// 大小写不敏感地比较两个路径。
fn path_eq_ignore_case(a: &Path, b: &Path) -> bool {
    let a = a.to_string_lossy().to_lowercase();
    let b = b.to_string_lossy().to_lowercase();
    a == b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_removes_cur_dir() {
        let n = PathGuard::normalize(Path::new(r"C:\Windows\.\System32"));
        assert_eq!(n.path, PathBuf::from(r"C:\Windows\System32"));
    }

    #[test]
    fn normalize_folds_parent_dir() {
        let n = PathGuard::normalize(Path::new(r"C:\Windows\System32\..\Temp"));
        assert_eq!(n.path, PathBuf::from(r"C:\Windows\Temp"));
    }

    #[test]
    fn normalize_does_not_escape_root() {
        // `..` 在根上不应越界，这是防路径穿越的关键
        let n = PathGuard::normalize(Path::new(r"C:\..\..\Windows"));
        assert_eq!(n.path, PathBuf::from(r"C:\Windows"));
    }

    #[test]
    fn normalize_handles_multiple_parent_dirs() {
        let n = PathGuard::normalize(Path::new(r"C:\a\b\c\..\..\d"));
        assert_eq!(n.path, PathBuf::from(r"C:\a\d"));
    }

    #[test]
    fn normalize_preserves_root_only() {
        let n = PathGuard::normalize(Path::new(r"C:\"));
        assert_eq!(n.path, PathBuf::from(r"C:\"));
    }

    #[test]
    fn normalize_empty_path() {
        let n = PathGuard::normalize(Path::new(""));
        assert_eq!(n.path, PathBuf::new());
        assert!(!n.needs_long_prefix);
    }

    #[test]
    fn normalize_strips_existing_long_prefix() {
        let n = PathGuard::normalize(Path::new(r"\\?\C:\Windows\Temp"));
        assert_eq!(n.path, PathBuf::from(r"C:\Windows\Temp"));
    }

    #[test]
    fn normalize_restores_unc_from_long_prefix() {
        let n = PathGuard::normalize(Path::new(r"\\?\UNC\server\share\dir"));
        assert_eq!(n.path, PathBuf::from(r"\\server\share\dir"));
    }

    #[test]
    fn long_prefix_added_when_exceeding_max_path() {
        // 构造超过 260 字符的路径
        let deep = format!(r"C:\{}", "x".repeat(280));
        let n = PathGuard::normalize(Path::new(&deep));
        assert!(n.needs_long_prefix, "超长路径应标记需要前缀");

        let with_prefix = PathGuard::with_long_prefix(&n.path);
        assert!(
            with_prefix.to_string_lossy().starts_with(LONG_PATH_PREFIX),
            "应加上 \\\\?\\ 前缀"
        );
    }

    #[test]
    fn long_prefix_not_added_for_short_path() {
        let n = PathGuard::normalize(Path::new(r"C:\Windows"));
        assert!(!n.needs_long_prefix);
    }

    #[test]
    fn long_prefix_not_duplicated() {
        // 已带前缀的路径不应再加一次
        let already = PathBuf::from(r"\\?\C:\Windows");
        let result = PathGuard::with_long_prefix(&already);
        let s = result.to_string_lossy();
        assert_eq!(
            s.matches(r"\\?\").count(),
            1,
            "不应出现双重 \\\\?\\ 前缀: {s}"
        );
    }

    #[test]
    fn long_prefix_not_applied_to_relative_path() {
        // \\?\ 只接受绝对路径，相对路径加了反而出错
        let rel = PathBuf::from(r"some\relative\path");
        let result = PathGuard::with_long_prefix(&rel);
        assert_eq!(result, rel, "相对路径不应加前缀");
    }

    #[test]
    fn same_path_is_case_insensitive() {
        assert!(PathGuard::same_path(
            Path::new(r"C:\Windows\System32"),
            Path::new(r"c:\windows\system32")
        ));
    }

    #[test]
    fn same_path_normalizes_before_compare() {
        assert!(PathGuard::same_path(
            Path::new(r"C:\a\..\Windows"),
            Path::new(r"C:\WINDOWS")
        ));
    }

    #[test]
    fn same_path_rejects_different_paths() {
        assert!(!PathGuard::same_path(
            Path::new(r"C:\Windows"),
            Path::new(r"C:\WindowsOld")
        ));
    }

    #[test]
    fn is_under_detects_child() {
        assert!(PathGuard::is_under(
            Path::new(r"C:\Windows\System32"),
            Path::new(r"C:\Windows")
        ));
    }

    #[test]
    fn is_under_includes_self() {
        assert!(PathGuard::is_under(
            Path::new(r"C:\Windows"),
            Path::new(r"C:\Windows")
        ));
    }

    #[test]
    fn is_under_rejects_sibling_with_common_prefix() {
        // 这是字符串前缀匹配最容易出的 bug：WindowsOld 不是 Windows 的子目录
        assert!(!PathGuard::is_under(
            Path::new(r"C:\WindowsOld\System32"),
            Path::new(r"C:\Windows")
        ));
    }

    #[test]
    fn is_under_handles_trailing_separator() {
        assert!(PathGuard::is_under(
            Path::new(r"C:\Windows\System32"),
            Path::new(r"C:\Windows\")
        ));
    }

    #[test]
    fn is_under_rejects_parent_of() {
        assert!(!PathGuard::is_under(
            Path::new(r"C:\"),
            Path::new(r"C:\Windows")
        ));
    }

    #[test]
    fn is_under_case_insensitive() {
        assert!(PathGuard::is_under(
            Path::new(r"c:\WINDOWS\system32"),
            Path::new(r"C:\windows")
        ));
    }

    #[test]
    fn path_key_normalizes_for_hashing() {
        let k1 = PathGuard::path_key(Path::new(r"C:\Windows\System32"));
        let k2 = PathGuard::path_key(Path::new(r"c:\windows\SYSTEM32\"));
        assert_eq!(k1, k2, "同一路径的键应相同");
    }

    #[test]
    fn path_key_distinguishes_different_paths() {
        let k1 = PathGuard::path_key(Path::new(r"C:\Windows"));
        let k2 = PathGuard::path_key(Path::new(r"C:\WindowsOld"));
        assert_ne!(k1, k2);
    }

    #[test]
    fn depth_counts_only_normal_components() {
        assert_eq!(PathGuard::depth(Path::new(r"C:\")), 0);
        assert_eq!(PathGuard::depth(Path::new(r"C:\Windows")), 1);
        assert_eq!(PathGuard::depth(Path::new(r"C:\Windows\System32")), 2);
        // `..` 折叠后不计入深度
        assert_eq!(PathGuard::depth(Path::new(r"C:\a\..\b")), 1);
    }

    #[test]
    fn depth_orders_deep_paths_before_shallow() {
        // 删除空目录时必须深的先删，否则父目录删不掉
        let deep = PathGuard::depth(Path::new(r"C:\a\b\c\d"));
        let shallow = PathGuard::depth(Path::new(r"C:\a"));
        assert!(deep > shallow);
    }

    #[test]
    #[cfg(windows)]
    fn should_skip_detects_symlink() {
        // 用真实的临时链接验证；创建失败则跳过（CI 环境可能无权限）
        let base = std::env::temp_dir().join("fxxk_guard_link_test");
        let _ = std::fs::remove_dir_all(&base);
        if std::fs::create_dir_all(&base).is_err() {
            return;
        }
        let target = base.join("target");
        let link = base.join("link");
        if std::fs::create_dir_all(&target).is_err() {
            let _ = std::fs::remove_dir_all(&base);
            return;
        }

        let created = std::os::windows::fs::symlink_dir(&target, &link).is_ok();
        if created {
            let md = std::fs::symlink_metadata(&link);
            if let Ok(md) = md {
                assert!(
                    PathGuard::should_skip_link(&md.file_type()),
                    "符号链接应被跳过"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}

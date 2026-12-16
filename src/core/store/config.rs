//! 本地配置持久化（对应功能点 G1、B8 的规则保存）。
//!
//! 刻意用**手写 JSON** 而非引入 serde：
//! 配置结构很小且固定，为它拉进来一个序列化框架不值得。
//! 代价是需要自己处理转义，但这里只有字符串和数组，可控。
//!
//! 存储位置：`%LOCALAPPDATA%\FxxkDisk\config.json`
//!
//! 健壮性要求（这几点比"存得住"更重要）：
//! - **文件损坏不能让程序起不来**：解析失败时回退到默认配置，而不是 panic
//! - **写入要原子**：先写 `.tmp` 再 rename，避免断电留下半截文件
//! - **缺失字段用默认值**：将来加字段不会让老配置失效

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::core::guard::ProtectList;

/// 应用配置。
#[derive(Debug, Clone, PartialEq)]
pub struct AppConfig {
    /// 用户自定义排除路径
    pub exclude_paths: Vec<String>,
    /// 用户自定义排除通配符
    pub exclude_globs: Vec<String>,
    /// 用户保护名单（永不删除）
    pub protect_paths: Vec<String>,
    /// 扫描线程数
    pub threads: usize,
    /// Top N 容量
    pub top_n: usize,
    /// 是否包含系统/隐藏文件
    pub include_system: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            exclude_paths: Vec::new(),
            exclude_globs: Vec::new(),
            protect_paths: Vec::new(),
            // 与实测饱和点一致，见 docs/BENCHMARK.md
            threads: 8,
            top_n: 100,
            include_system: true,
        }
    }
}

impl AppConfig {
    /// 配置文件的默认位置。
    pub fn default_path() -> PathBuf {
        let base = std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        base.join("FxxkDisk").join("config.json")
    }

    /// 从指定路径加载。文件不存在或损坏时返回默认配置。
    ///
    /// 注意返回值不是 `Result`：配置读不出来不应该阻止程序启动，
    /// 这是刻意的容错设计。
    pub fn load_or_default(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    /// 保存到指定路径。写入采用「临时文件 + rename」保证原子性。
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建配置目录失败 {}: {e}", parent.display()))?;
        }

        let json = self.to_json();
        let tmp = path.with_extension("json.tmp");

        // 先写临时文件并落盘，再 rename —— 避免断电留下半个文件
        {
            let mut f = fs::File::create(&tmp).map_err(|e| format!("创建临时配置文件失败: {e}"))?;
            f.write_all(json.as_bytes())
                .map_err(|e| format!("写入配置失败: {e}"))?;
            f.sync_all().map_err(|e| format!("同步配置失败: {e}"))?;
        }

        // Windows 上 rename 到已存在的文件会失败，先删除目标
        if path.exists() {
            let _ = fs::remove_file(path);
        }

        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("替换配置文件失败: {e}")
        })
    }

    /// 序列化为 JSON。
    pub fn to_json(&self) -> String {
        let mut s = String::new();
        s.push_str("{\n");
        s.push_str("  \"version\": 1,\n");
        s.push_str(&format!("  \"threads\": {},\n", self.threads));
        s.push_str(&format!("  \"top_n\": {},\n", self.top_n));
        s.push_str(&format!("  \"include_system\": {},\n", self.include_system));
        s.push_str(&format!(
            "  \"exclude_paths\": {},\n",
            json_str_array(&self.exclude_paths)
        ));
        s.push_str(&format!(
            "  \"exclude_globs\": {},\n",
            json_str_array(&self.exclude_globs)
        ));
        s.push_str(&format!(
            "  \"protect_paths\": {}\n",
            json_str_array(&self.protect_paths)
        ));
        s.push('}');
        s
    }

    /// 解析 JSON。缺字段用默认值，未知字段忽略。
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut cfg = Self::default();

        // 0 线程 / 0 容量无意义，此时保留默认值
        if let Some(v) = find_number(text, "threads")
            && v > 0
        {
            cfg.threads = v as usize;
        }
        if let Some(v) = find_number(text, "top_n")
            && v > 0
        {
            cfg.top_n = v as usize;
        }
        if let Some(v) = find_bool(text, "include_system") {
            cfg.include_system = v;
        }
        cfg.exclude_paths = find_string_array(text, "exclude_paths").unwrap_or_default();
        cfg.exclude_globs = find_string_array(text, "exclude_globs").unwrap_or_default();
        cfg.protect_paths = find_string_array(text, "protect_paths").unwrap_or_default();

        Ok(cfg)
    }

    /// 用配置里的 `protect_paths` 构建保护名单（系统硬保护 + 用户项）。
    ///
    /// 配置可能被手工编辑：无效路径被忽略，但不影响系统硬保护和其余有效项。
    pub fn protect_list(&self) -> ProtectList {
        ProtectList::from_user_paths(self.protect_paths.iter().map(PathBuf::from))
    }

    /// 用保护名单的用户项覆盖 `protect_paths`（不落盘，需再调用 [`Self::save`]）。
    pub fn set_protect_list(&mut self, list: &ProtectList) {
        self.protect_paths = list.user_paths();
    }
}

/// 从配置文件加载保护名单；配置不存在或损坏时回退默认配置（仍保留系统硬保护）。
pub fn load_protect_list(config_path: &Path) -> ProtectList {
    AppConfig::load_or_default(config_path).protect_list()
}

/// 把保护名单的用户项保存进配置文件，保留其他配置字段。
pub fn save_protect_list(config_path: &Path, list: &ProtectList) -> Result<(), String> {
    let mut cfg = AppConfig::load_or_default(config_path);
    cfg.set_protect_list(list);
    cfg.save(config_path)
}

/// 添加一条用户保护路径并落盘。返回是否实际新增（重复/系统已覆盖返回 `false`）。
pub fn add_protect_path(config_path: &Path, target: &Path) -> Result<bool, String> {
    let mut cfg = AppConfig::load_or_default(config_path);
    let mut list = cfg.protect_list();
    let added = list.add_user(target)?;
    if added {
        cfg.set_protect_list(&list);
        cfg.save(config_path)?;
    }
    Ok(added)
}

/// 移除一条用户保护路径并落盘。返回是否实际移除。
pub fn remove_protect_path(config_path: &Path, target: &Path) -> Result<bool, String> {
    let mut cfg = AppConfig::load_or_default(config_path);
    let mut list = cfg.protect_list();
    let removed = list.remove_user(target);
    if removed {
        cfg.set_protect_list(&list);
        cfg.save(config_path)?;
    }
    Ok(removed)
}

/// 把字符串数组序列化为 JSON 数组，正确转义反斜杠与引号。
fn json_str_array(items: &[String]) -> String {
    if items.is_empty() {
        return "[]".to_string();
    }
    let escaped: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", escape_json(s)))
        .collect();
    format!("[{}]", escaped.join(", "))
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn unescape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                if let Ok(code) = u32::from_str_radix(&hex, 16)
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                }
            }
            Some(other) => out.push(other),
            None => break,
        }
    }
    out
}

/// 从 JSON 文本里找出某个键的十进制数值。
///
/// 这是"够用就好"的解析：不处理嵌套对象、不处理同名键。
/// 对本项目的扁平配置结构足够，且比引入完整解析器省几百 KB 依赖。
fn find_number(text: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\"");
    let idx = text.find(&needle)?;
    let after = &text[idx + needle.len()..];
    // 跳过空白与冒号
    let after = after.trim_start();
    let after = after.strip_prefix(':')?;
    let after = after.trim_start();
    // 取连续数字
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn find_bool(text: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\"");
    let idx = text.find(&needle)?;
    let after = &text[idx + needle.len()..];
    let after = after.trim_start().strip_prefix(':')?.trim_start();
    if after.starts_with("true") {
        Some(true)
    } else if after.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

/// 从 JSON 文本里取出字符串数组。
fn find_string_array(text: &str, key: &str) -> Option<Vec<String>> {
    let needle = format!("\"{key}\"");
    let idx = text.find(&needle)?;
    let after = &text[idx + needle.len()..];
    let after = after.trim_start().strip_prefix(':')?.trim_start();
    let after = after.strip_prefix('[')?;
    let end = after.find(']')?;
    let body = &after[..end];

    let mut items = Vec::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '"' {
            continue;
        }
        // 读一个字符串，处理转义
        let mut raw = String::new();
        let mut escaped = false;
        for c in chars.by_ref() {
            if escaped {
                raw.push('\\');
                raw.push(c);
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                break;
            } else {
                raw.push(c);
            }
        }
        items.push(unescape_json(&raw));
    }
    Some(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("fxxk_cfg_{name}.json"))
    }

    #[test]
    fn default_config_is_sane() {
        let c = AppConfig::default();
        assert_eq!(c.threads, 8);
        assert_eq!(c.top_n, 100);
        assert!(c.include_system);
        assert!(c.exclude_paths.is_empty());
    }

    #[test]
    fn roundtrip_preserves_all_fields() {
        let cfg = AppConfig {
            exclude_paths: vec![r"D:\Skip".into(), r"E:\Also Skip".into()],
            exclude_globs: vec!["*.tmp".into()],
            protect_paths: vec![r"D:\Keep".into()],
            threads: 4,
            top_n: 50,
            include_system: false,
        };

        let json = cfg.to_json();
        let parsed = AppConfig::parse(&json).expect("应能解析自己生成的 JSON");
        assert_eq!(parsed, cfg, "往返后应完全一致");
    }

    #[test]
    fn windows_backslashes_are_escaped_correctly() {
        let cfg = AppConfig {
            exclude_paths: vec![r"C:\Windows\Temp".into()],
            ..Default::default()
        };
        let json = cfg.to_json();
        // 反斜杠必须转义，否则 JSON 非法
        assert!(json.contains(r"C:\\Windows\\Temp"));

        let parsed = AppConfig::parse(&json).unwrap();
        assert_eq!(parsed.exclude_paths[0], r"C:\Windows\Temp");
    }

    #[test]
    fn quotes_in_strings_are_escaped() {
        let cfg = AppConfig {
            exclude_paths: vec![r#"D:\has"quote"#.into()],
            ..Default::default()
        };
        let json = cfg.to_json();
        let parsed = AppConfig::parse(&json).unwrap();
        assert_eq!(parsed.exclude_paths[0], r#"D:\has"quote"#);
    }

    #[test]
    fn missing_fields_use_defaults() {
        // 模拟老版本配置，缺少新增字段
        let text = r#"{ "threads": 4 }"#;
        let cfg = AppConfig::parse(text).unwrap();

        assert_eq!(cfg.threads, 4);
        assert_eq!(cfg.top_n, 100, "缺失字段应用默认值");
        assert!(cfg.include_system);
    }

    #[test]
    fn zero_threads_falls_back_to_default() {
        let text = r#"{ "threads": 0 }"#;
        let cfg = AppConfig::parse(text).unwrap();
        assert_eq!(cfg.threads, 8, "0 线程无意义，应回退默认");
    }

    #[test]
    fn garbage_input_does_not_panic() {
        // 各种畸形输入都不应 panic
        for bad in [
            "",
            "{",
            "not json at all",
            r#"{ "threads": }"#,
            r#"{ "exclude_paths": [ }"#,
            r#"{ "exclude_paths": ["unclosed }"#,
        ] {
            let _ = AppConfig::parse(bad);
        }
    }

    #[test]
    fn load_missing_file_returns_default() {
        let p = temp_path("missing");
        let _ = fs::remove_file(&p);
        let cfg = AppConfig::load_or_default(&p);
        assert_eq!(cfg, AppConfig::default());
    }

    #[test]
    fn save_then_load_roundtrip() {
        let p = temp_path("roundtrip");
        let _ = fs::remove_file(&p);

        let cfg = AppConfig {
            exclude_paths: vec![r"D:\Test Path".into()],
            threads: 6,
            ..Default::default()
        };

        cfg.save(&p).expect("保存应成功");
        let loaded = AppConfig::load_or_default(&p);
        assert_eq!(loaded, cfg);

        let _ = fs::remove_file(&p);
    }

    #[test]
    fn save_overwrites_existing() {
        let p = temp_path("overwrite");
        let _ = fs::remove_file(&p);

        AppConfig {
            threads: 2,
            ..Default::default()
        }
        .save(&p)
        .unwrap();
        AppConfig {
            threads: 12,
            ..Default::default()
        }
        .save(&p)
        .unwrap();

        assert_eq!(AppConfig::load_or_default(&p).threads, 12);
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn no_tmp_file_left_behind() {
        let p = temp_path("notmp");
        let _ = fs::remove_file(&p);

        AppConfig::default().save(&p).unwrap();
        let tmp = p.with_extension("json.tmp");
        assert!(!tmp.exists(), "临时文件应已被 rename，不应残留");

        let _ = fs::remove_file(&p);
    }

    #[test]
    fn corrupted_file_falls_back_to_default() {
        let p = temp_path("corrupt");
        fs::write(&p, "this is not json {{{").unwrap();

        let cfg = AppConfig::load_or_default(&p);
        // 解析失败时返回默认值，而不是崩溃或报错
        assert_eq!(cfg.threads, 8);

        let _ = fs::remove_file(&p);
    }

    #[test]
    fn empty_array_parses() {
        let text = r#"{ "exclude_paths": [] }"#;
        let cfg = AppConfig::parse(text).unwrap();
        assert!(cfg.exclude_paths.is_empty());
    }

    #[test]
    fn multiple_items_in_array() {
        let text = r#"{ "exclude_paths": ["D:\\A", "D:\\B"] }"#;
        let cfg = AppConfig::parse(text).unwrap();
        assert_eq!(cfg.exclude_paths, vec![r"D:\A", r"D:\B"]);
    }

    #[test]
    fn unicode_paths_roundtrip() {
        let cfg = AppConfig {
            exclude_paths: vec![r"D:\我的文件\临时".into()],
            ..Default::default()
        };
        let json = cfg.to_json();
        let parsed = AppConfig::parse(&json).unwrap();
        assert_eq!(parsed.exclude_paths[0], r"D:\我的文件\临时");
    }

    #[test]
    fn protect_list_roundtrip_through_config_preserves_other_fields() {
        let p = temp_path("protect_roundtrip");
        let _ = fs::remove_file(&p);

        AppConfig {
            threads: 4,
            top_n: 50,
            ..Default::default()
        }
        .save(&p)
        .unwrap();

        let mut list = ProtectList::new();
        assert!(list.add_user(Path::new(r"D:\Keep")).unwrap());
        save_protect_list(&p, &list).unwrap();

        let cfg = AppConfig::load_or_default(&p);
        assert_eq!(cfg.threads, 4, "保存保护名单不能改掉其他配置");
        assert_eq!(cfg.top_n, 50);
        assert_eq!(cfg.protect_paths, vec![r"D:\Keep"]);

        let loaded = load_protect_list(&p);
        assert_eq!(
            loaded.check(Path::new(r"D:\Keep\sub\a.txt")),
            crate::core::guard::ProtectionLevel::UserDefined
        );
        assert!(loaded.system_count() > 0, "系统硬保护始终存在");

        let _ = fs::remove_file(&p);
    }

    #[test]
    fn add_and_remove_protect_path_persist() {
        let p = temp_path("protect_mutate");
        let _ = fs::remove_file(&p);

        assert!(add_protect_path(&p, Path::new(r"D:\Keep")).unwrap());
        assert!(
            !add_protect_path(&p, Path::new(r"d:\keep")).unwrap(),
            "重复路径不应重复写入"
        );
        assert_eq!(load_protect_list(&p).user_entries().len(), 1);

        assert!(remove_protect_path(&p, Path::new(r"D:\Keep")).unwrap());
        assert!(!remove_protect_path(&p, Path::new(r"D:\Keep")).unwrap());
        assert!(load_protect_list(&p).user_entries().is_empty());

        let _ = fs::remove_file(&p);
    }

    #[test]
    fn invalid_protect_entries_in_config_are_ignored() {
        let p = temp_path("protect_invalid");
        let _ = fs::remove_file(&p);
        fs::write(
            &p,
            r#"{ "protect_paths": ["D:\\", "", "D:\\Good", "D:\\Good"] }"#,
        )
        .unwrap();

        let list = load_protect_list(&p);
        assert_eq!(list.user_entries().len(), 1);
        assert_eq!(
            list.check(Path::new(r"D:\Good\x")),
            crate::core::guard::ProtectionLevel::UserDefined
        );
        assert!(list.system_count() > 0);

        let _ = fs::remove_file(&p);
    }

    #[test]
    fn add_protect_path_rejects_drive_root_without_writing() {
        let p = temp_path("protect_root");
        let _ = fs::remove_file(&p);

        let err = add_protect_path(&p, Path::new(r"D:\")).unwrap_err();
        assert!(err.contains("盘符根"), "{err}");
        assert!(!p.exists(), "校验失败时不应创建/改写配置");

        let _ = fs::remove_file(&p);
    }
}

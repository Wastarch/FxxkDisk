//! 清理审计日志（D10）：追加式 JSONL。
//!
//! 存储位置：`%LOCALAPPDATA%\FxxkDisk\audit.jsonl`。
//!
//! # 设计要点
//!
//! - **追加写**：每批清理写一行 JSON，写完立即 `sync_all`（fsync），
//!   断电最多丢最后一行，不会改写历史记录。
//! - **自描述**：每行带 `version`，后续扩展字段时老记录仍可按版本解析。
//! - **不静默**：写入失败返回 `Err`，由调用方决定是否把清理标为异常；
//!   读取时坏行报具体行号，不悄悄跳过。
//! - **检查点基础**：每条记录包含批次时间、清理方式、条目数/成功/跳过/失败数，
//!   后续 F9 可在同一 JSONL 上追加条目级检查点。

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::core::cleanup::DeleteReport;

/// 当前审计记录格式版本。
pub const AUDIT_VERSION: u32 = 1;
/// 失败/跳过摘要最多保留的原因种数。
const MAX_SUMMARY_REASONS: usize = 5;

/// 一条清理批次审计记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    pub version: u32,
    /// UTC RFC3339，例如 `2026-12-16T08:30:00Z`
    pub time: String,
    /// Unix 毫秒，便于按时间排序/筛选
    pub time_unix_ms: u64,
    pub dry_run: bool,
    /// `recycle_bin` / `permanent`
    pub mode: String,
    /// 本次清理的允许根（通常为卷根）
    pub scope_root: String,
    /// 传入候选总数
    pub items: u64,
    pub succeeded: u64,
    pub skipped: u64,
    pub failed: u64,
    /// 从原位置移除的字节数（回收站模式下需清空回收站才真正释放）
    pub bytes: u64,
    /// 失败原因摘要，例如 `拒绝访问 ×2`
    pub failure_summary: Vec<String>,
    /// 跳过原因摘要，例如 `文件被占用 ×3`
    pub skip_summary: Vec<String>,
}

impl AuditRecord {
    /// 根据一次清理报告生成审计记录（取当前时间）。
    pub fn from_report(scope_root: &Path, report: &DeleteReport) -> Self {
        Self::from_report_at(scope_root, report, now_unix_ms())
    }

    fn from_report_at(scope_root: &Path, report: &DeleteReport, time_unix_ms: u64) -> Self {
        let failure_summary = summarize(report.failed.iter().map(|f| f.message.as_str()));
        let skip_summary = summarize(report.skipped.iter().map(|s| s.reason.label()));

        Self {
            version: AUDIT_VERSION,
            time: format_utc(time_unix_ms),
            time_unix_ms,
            dry_run: report.dry_run,
            mode: report.mode.slug().to_string(),
            scope_root: scope_root.display().to_string(),
            items: report.targets,
            succeeded: report.succeeded,
            skipped: report.skipped.len() as u64,
            failed: report.failed.len() as u64,
            bytes: report.freed_bytes,
            failure_summary,
            skip_summary,
        }
    }

    /// 序列化为单行 JSON（不含换行符）。
    pub fn to_json(&self) -> String {
        json!({
            "version": self.version,
            "time": self.time,
            "time_unix_ms": self.time_unix_ms,
            "dry_run": self.dry_run,
            "mode": self.mode,
            "scope_root": self.scope_root,
            "items": self.items,
            "succeeded": self.succeeded,
            "skipped": self.skipped,
            "failed": self.failed,
            "bytes": self.bytes,
            "failure_summary": self.failure_summary,
            "skip_summary": self.skip_summary,
        })
        .to_string()
    }

    /// 从 JSONL 的一行解析。
    pub fn from_json_line(line: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_str(line).map_err(|e| format!("JSON 解析失败: {e}"))?;
        if !value.is_object() {
            return Err("审计记录必须是 JSON 对象".into());
        }
        let version = u64_field(&value, "version")? as u32;
        if version != AUDIT_VERSION {
            return Err(format!("不支持的审计记录版本: {version}"));
        }

        Ok(Self {
            version,
            time: str_field(&value, "time")?,
            time_unix_ms: u64_field(&value, "time_unix_ms")?,
            dry_run: bool_field(&value, "dry_run")?,
            mode: str_field(&value, "mode")?,
            scope_root: str_field(&value, "scope_root")?,
            items: u64_field(&value, "items")?,
            succeeded: u64_field(&value, "succeeded")?,
            skipped: u64_field(&value, "skipped")?,
            failed: u64_field(&value, "failed")?,
            bytes: u64_field(&value, "bytes")?,
            failure_summary: str_array_field(&value, "failure_summary")?,
            skip_summary: str_array_field(&value, "skip_summary")?,
        })
    }
}

/// 默认审计日志路径：`%LOCALAPPDATA%\FxxkDisk\audit.jsonl`。
pub fn default_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("FxxkDisk").join("audit.jsonl")
}

/// 追加一条审计记录并 fsync。
///
/// 目录不存在时自动创建；任何写入/同步错误都返回 `Err`，不静默吞掉。
pub fn append(path: &Path, record: &AuditRecord) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建审计日志目录失败 {}: {e}", parent.display()))?;
    }

    let mut line = record.to_json();
    line.push('\n');

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("打开审计日志失败 {}: {e}", path.display()))?;
    file.write_all(line.as_bytes())
        .map_err(|e| format!("写入审计日志失败: {e}"))?;
    file.sync_all()
        .map_err(|e| format!("同步审计日志失败: {e}"))?;
    Ok(())
}

/// 由清理报告生成记录、追加并 fsync。
pub fn append_cleanup(
    path: &Path,
    scope_root: &Path,
    report: &DeleteReport,
) -> Result<AuditRecord, String> {
    let record = AuditRecord::from_report(scope_root, report);
    append(path, &record)?;
    Ok(record)
}

/// 使用默认路径追加清理记录。
pub fn append_cleanup_default(
    scope_root: &Path,
    report: &DeleteReport,
) -> Result<AuditRecord, String> {
    append_cleanup(&default_path(), scope_root, report)
}

/// 读取全部审计记录（文件不存在返回空列表；坏行带行号报错）。
pub fn read_all(path: &Path) -> Result<Vec<AuditRecord>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("读取审计日志失败 {}: {e}", path.display())),
    };

    let mut records = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record = AuditRecord::from_json_line(line)
            .map_err(|e| format!("审计日志第 {} 行无效: {e}", idx + 1))?;
        records.push(record);
    }
    Ok(records)
}

/// 读取最近 `limit` 条记录，按**新→旧**返回（供审计页展示）。
pub fn read_recent(path: &Path, limit: usize) -> Result<Vec<AuditRecord>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let all = read_all(path)?;
    let skip = all.len().saturating_sub(limit);
    let mut tail: Vec<AuditRecord> = all.into_iter().skip(skip).collect();
    tail.reverse();
    Ok(tail)
}

// ---- 摘要 ----

fn summarize<'a>(items: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut counts: BTreeMap<&'a str, u64> = BTreeMap::new();
    for item in items {
        *counts.entry(item).or_insert(0) += 1;
    }

    let mut rows: Vec<(&str, u64)> = counts.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let total = rows.len();
    let mut out: Vec<String> = rows
        .iter()
        .take(MAX_SUMMARY_REASONS)
        .map(|(reason, count)| format!("{reason} ×{count}"))
        .collect();
    if total > MAX_SUMMARY_REASONS {
        let rest: u64 = rows[MAX_SUMMARY_REASONS..].iter().map(|(_, n)| *n).sum();
        out.push(format!("其余原因 ×{rest}"));
    }
    out
}

// ---- JSON 字段读取 ----

fn str_field(value: &Value, key: &str) -> Result<String, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("缺少字符串字段 {key}"))
}

fn u64_field(value: &Value, key: &str) -> Result<u64, String> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("缺少整数字段 {key}"))
}

fn bool_field(value: &Value, key: &str) -> Result<bool, String> {
    value
        .get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("缺少布尔字段 {key}"))
}

fn str_array_field(value: &Value, key: &str) -> Result<Vec<String>, String> {
    let arr = value
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("缺少数组字段 {key}"))?;
    arr.iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("字段 {key} 只能包含字符串"))
        })
        .collect()
}

// ---- 时间 ----

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Unix 毫秒 → UTC RFC3339（`YYYY-MM-DDTHH:MM:SSZ`）。
pub fn format_utc(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Howard Hinnant 的 civil_from_days 算法（公历）。
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { y + 1 } else { y }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::cleanup::{DeleteFailure, DeleteMode, DeleteReport, DeleteSkip, SkipReason};

    fn temp_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fxxk-audit-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("audit.jsonl")
    }

    fn sample(ms: u64, succeeded: u64) -> AuditRecord {
        let report = DeleteReport {
            dry_run: false,
            mode: DeleteMode::RecycleBin,
            targets: succeeded,
            succeeded,
            freed_bytes: succeeded * 10,
            ..Default::default()
        };
        AuditRecord::from_report_at(Path::new(r"C:\"), &report, ms)
    }

    #[test]
    fn timestamp_format_known_epochs() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_700_000_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn record_roundtrip_preserves_unicode_and_backslashes() {
        let rec = AuditRecord {
            version: AUDIT_VERSION,
            time: "2026-12-16T08:30:00Z".into(),
            time_unix_ms: 1_796_000_000_000,
            dry_run: false,
            mode: "recycle_bin".into(),
            scope_root: r"C:\".into(),
            items: 9,
            succeeded: 7,
            skipped: 1,
            failed: 1,
            bytes: 12_345,
            failure_summary: vec![r#"拒绝访问 D:\我的"文件" ×1"#.into()],
            skip_summary: vec!["文件被占用 ×1".into()],
        };
        let json = rec.to_json();
        let parsed = AuditRecord::from_json_line(&json).unwrap();
        assert_eq!(parsed, rec);
    }

    #[test]
    fn report_to_audit_counts_and_summaries() {
        let report = DeleteReport {
            dry_run: false,
            mode: DeleteMode::RecycleBin,
            volume_block: None,
            targets: 4,
            succeeded: 2,
            freed_bytes: 30,
            skipped: vec![
                DeleteSkip {
                    path: PathBuf::from(r"C:\a.tmp"),
                    reason: SkipReason::SharingViolation,
                    detail: "busy".into(),
                },
                DeleteSkip {
                    path: PathBuf::from(r"C:\b.tmp"),
                    reason: SkipReason::SharingViolation,
                    detail: "busy".into(),
                },
            ],
            failed: vec![DeleteFailure {
                path: PathBuf::from(r"C:\c.tmp"),
                message: "拒绝访问".into(),
            }],
        };

        let rec = AuditRecord::from_report_at(Path::new("C:/"), &report, 1_700_000_000_000);
        assert_eq!(rec.time, "2023-11-14T22:13:20Z");
        assert_eq!(rec.mode, "recycle_bin");
        assert_eq!(rec.items, 4);
        assert_eq!(rec.succeeded, 2);
        assert_eq!(rec.skipped, 2);
        assert_eq!(rec.failed, 1);
        assert_eq!(rec.bytes, 30);
        assert_eq!(rec.failure_summary, vec!["拒绝访问 ×1"]);
        assert_eq!(rec.skip_summary, vec!["文件被占用 ×2"]);
    }

    #[test]
    fn append_and_read_recent_work() {
        let p = temp_path("append");
        append(&p, &sample(1_000, 1)).unwrap();
        append(&p, &sample(2_000, 2)).unwrap();
        append(&p, &sample(3_000, 3)).unwrap();

        let all = read_all(&p).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(
            all.iter().map(|r| r.succeeded).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        let recent = read_recent(&p, 2).unwrap();
        assert_eq!(
            recent.iter().map(|r| r.succeeded).collect::<Vec<_>>(),
            vec![3, 2],
            "最近记录应按新→旧返回"
        );

        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.ends_with('\n'), "JSONL 每行都必须以换行结尾");
        assert_eq!(text.lines().count(), 3);
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn missing_file_returns_empty() {
        let p = temp_path("missing");
        let _ = std::fs::remove_file(&p);
        assert!(read_all(&p).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn corrupted_line_reports_line_number() {
        let p = temp_path("corrupt");
        std::fs::write(&p, "{}\nnot-json\n").unwrap();
        let err = read_all(&p).unwrap_err();
        assert!(err.contains("第 1 行"), "{err}");
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn default_path_ends_with_audit_jsonl() {
        let p = default_path();
        assert_eq!(p.file_name().and_then(|s| s.to_str()), Some("audit.jsonl"));
        assert!(p.to_string_lossy().contains("FxxkDisk"));
    }
}

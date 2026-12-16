//! 清理引擎验证工具（Phase 5）。
//!
//! 用**已落盘的紧凑索引**定位清理候选，做删除前二次校验；
//! 默认 dry-run（只校验不删除），`--execute` 才真正执行。
//! 执行时默认移入回收站；永久删除必须同时传入 `--permanent` 与确认短语。
//!
//! 用法：
//! ```text
//! clean_verify --path "C:/"                          # dry-run 列出候选并通过校验
//! clean_verify --path "C:/" --under "C:/Users/x/AppData/Local/Temp/fxxk-test" --execute
//! clean_verify --path "C:/" --large-bytes 1000000000 # 追加"大文件"规则
//! clean_verify --path "C:/" --execute --permanent --confirm-permanent "我确认永久删除"
//! ```

use std::path::PathBuf;

use fxxk_disk::core::cleanup::{
    self, CleanupRules, DeleteMode, DeleteReport, PERMANENT_CONFIRM_PHRASE,
    PermanentDeleteConfirmation, Selection,
};
use fxxk_disk::core::guard::PathGuard;
use fxxk_disk::core::store::{AppConfig, audit};

struct Config {
    path: PathBuf,
    execute: bool,
    mode: DeleteMode,
    audit_path: Option<PathBuf>,
    config_path: PathBuf,
    under: Option<PathBuf>,
    limit: Option<usize>,
    large_bytes: Option<u64>,
    list: usize,
}

fn parse() -> Result<Config, String> {
    let mut cfg = Config {
        path: PathBuf::from("C:/"),
        execute: false,
        mode: DeleteMode::RecycleBin,
        audit_path: None,
        config_path: AppConfig::default_path(),
        under: None,
        limit: None,
        large_bytes: None,
        list: 15,
    };
    let mut permanent = false;
    let mut confirm_permanent: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--path" => cfg.path = PathBuf::from(args.next().ok_or("--path 需要值")?),
            "--execute" => cfg.execute = true,
            "--permanent" => permanent = true,
            "--confirm-permanent" => {
                confirm_permanent = Some(args.next().ok_or("--confirm-permanent 需要确认短语")?);
            }
            "--audit" => cfg.audit_path = Some(PathBuf::from(args.next().ok_or("--audit 需要值")?)),
            "--config" => cfg.config_path = PathBuf::from(args.next().ok_or("--config 需要值")?),
            "--under" => cfg.under = Some(PathBuf::from(args.next().ok_or("--under 需要值")?)),
            "--limit" => {
                let v = args.next().ok_or("--limit 需要值")?;
                cfg.limit = Some(v.parse().map_err(|_| format!("无效 --limit: {v}"))?);
            }
            "--large-bytes" => {
                let v = args.next().ok_or("--large-bytes 需要值")?;
                cfg.large_bytes = Some(v.parse().map_err(|_| format!("无效 --large-bytes: {v}"))?);
            }
            "--list" => {
                let v = args.next().ok_or("--list 需要值")?;
                cfg.list = v.parse().map_err(|_| format!("无效 --list: {v}"))?;
            }
            "-h" | "--help" => {
                println!(
                    "用法: clean_verify [--path <卷根>] [--under <目录>] [--limit N] [--large-bytes N] [--execute] [--permanent --confirm-permanent <短语>] [--audit <jsonl>] [--config <json>]"
                );
                println!(
                    "  --execute 默认移入回收站；--permanent 需配合 --confirm-permanent \"{PERMANENT_CONFIRM_PHRASE}\""
                );
                println!(
                    "  --audit 指定审计日志路径（默认 {}）",
                    audit::default_path().display()
                );
                println!(
                    "  --config 指定配置文件以加载用户保护名单（默认 {}）",
                    AppConfig::default_path().display()
                );
                std::process::exit(0);
            }
            other => return Err(format!("未知参数: {other}")),
        }
    }

    if permanent {
        let phrase = confirm_permanent.as_deref().ok_or_else(|| {
            format!("--permanent 需要 --confirm-permanent \"{PERMANENT_CONFIRM_PHRASE}\"")
        })?;
        let token = PermanentDeleteConfirmation::from_phrase(phrase)?;
        cfg.mode = DeleteMode::permanent(token);
    } else if confirm_permanent.is_some() {
        return Err("--confirm-permanent 只能与 --permanent 一起使用".into());
    }

    Ok(cfg)
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

fn print_report(r: &DeleteReport, list: usize) {
    let title = if r.dry_run {
        format!("dry-run（未删除，仅校验；计划：{}）", r.mode.label())
    } else {
        r.mode.label().to_string()
    };
    println!("\n--- {title} ---");
    println!("  传入候选      {:>10}", r.targets);
    let done_label = if r.dry_run {
        "通过校验"
    } else {
        match r.mode {
            DeleteMode::RecycleBin => "已移入回收站",
            DeleteMode::Permanent(_) => "已永久删除",
        }
    };
    println!(
        "  {}  {:>10}  ({})",
        done_label,
        r.succeeded,
        human(r.freed_bytes)
    );
    println!("  跳过          {:>10}", r.skipped.len());
    println!("  失败          {:>10}", r.failed.len());

    // 跳过原因汇总
    let mut reasons: std::collections::BTreeMap<&'static str, u64> =
        std::collections::BTreeMap::new();
    for s in &r.skipped {
        *reasons.entry(s.reason.label()).or_insert(0) += 1;
    }
    for (k, v) in &reasons {
        println!("    - {k}: {v}");
    }
    for s in r.skipped.iter().take(list) {
        println!(
            "    [skip:{}] {}  ({})",
            s.reason.label(),
            s.path.display(),
            s.detail
        );
    }
    for f in r.failed.iter().take(list) {
        println!("    [fail] {}  ({})", f.path.display(), f.message);
    }
}

fn main() {
    let cfg = match parse() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("参数错误: {e}");
            std::process::exit(2);
        }
    };

    let protect = AppConfig::load_or_default(&cfg.config_path).protect_list();
    let rules = CleanupRules {
        large_file_min_bytes: cfg.large_bytes,
        ..Default::default()
    };

    let mut sel: Selection = match cleanup::cleanup_candidates(&cfg.path, &rules, &protect) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("加载索引 / 选择候选失败: {e}");
            std::process::exit(1);
        }
    };
    println!("卷根: {}", cfg.path.display());
    // F7：只读卷 / 网络盘 / 光驱等整体禁用清理，仅保留统计与浏览
    match fxxk_disk::platform::cleanup_block_for(&cfg.path) {
        Some(block) => println!("卷清理能力: 已禁用（{}）", block.message()),
        None => println!("卷清理能力: 允许清理"),
    }
    println!("配置文件: {}", cfg.config_path.display());
    println!(
        "保护名单: 系统 {} 项 + 用户 {} 项",
        protect.system_count(),
        protect.user_entries().len()
    );
    println!("删除方式: {}", cfg.mode.label());
    println!("缓存目录规则数: {}", rules.cache_dirs.len());
    println!(
        "索引定位候选: {} 个 / {}（保护名单跳过 {}，索引自身跳过 {}）",
        sel.candidates.len(),
        human(sel.total_bytes),
        sel.skipped_protected,
        sel.skipped_artifacts
    );

    // 可选：只看某个子树（用于安全测试，不动真实缓存）
    if let Some(under) = &cfg.under {
        let before = sel.candidates.len();
        sel.candidates
            .retain(|c| PathGuard::is_under(&c.path, under));
        println!(
            "--under {}: 保留 {} / {} 个候选",
            under.display(),
            sel.candidates.len(),
            before
        );
    }
    sel.sort_by_size();
    if let Some(limit) = cfg.limit {
        sel.candidates.truncate(limit);
    }

    if sel.candidates.is_empty() {
        println!("\n没有候选（索引可能需要先刷新：运行一次 scan_verify --clear-cache）。");
        return;
    }

    println!("\n候选预览（按体积降序，最多 {} 条）:", cfg.list);
    for c in sel.candidates.iter().take(cfg.list) {
        println!(
            "  {:>10}  [{}]  {}",
            human(c.size),
            c.category.label(),
            c.path.display()
        );
    }

    let report =
        cleanup::delete_candidates(&sel.candidates, &cfg.path, &protect, cfg.mode, !cfg.execute);
    print_report(&report, cfg.list);

    if !report.dry_run {
        let audit_path = cfg.audit_path.clone().unwrap_or_else(audit::default_path);
        match audit::append_cleanup(&audit_path, &cfg.path, &report) {
            Ok(record) => println!(
                "\n审计日志: {}（{}，{} 条，条目/成功/跳过/失败 = {}/{}/{}/{}）",
                audit_path.display(),
                record.time,
                record.items,
                record.items,
                record.succeeded,
                record.skipped,
                record.failed
            ),
            Err(e) => {
                eprintln!("\n[error] 审计日志写入失败: {e}");
                std::process::exit(1);
            }
        }
    }

    if !cfg.execute {
        println!(
            "\n（dry-run：未删除任何文件、不写审计日志；加 --execute 才执行，默认移入回收站；永久删除需 --permanent --confirm-permanent \"{PERMANENT_CONFIRM_PHRASE}\"）"
        );
    }
}

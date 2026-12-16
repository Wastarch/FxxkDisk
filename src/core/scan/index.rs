//! 紧凑索引与结果重建（Phase 3B）。
//!
//! 热启动：持久化**条目级紧凑索引**（每个存活文件名一条 32 字节记录 + 名字 arena），
//! 下次启动先读 USN journal 的变更，只对变更过的 record 重读单条 MFT 记录替换条目，
//! 再从索引重建 [`ScanOutcome`]。全量与增量共用 [`build_outcome`]，口径一致。
//!
//! # 文件格式（全部小端）
//!
//! ```text
//! header (48 字节):
//!   magic        [u8;4] = "FIDX"
//!   version      u32    = 2
//!   volume_serial u64
//!   journal_id   u64
//!   next_usn     i64    索引对应的 USN 游标（已应用到此位置）
//!   entry_count  u32
//!   arena_len    u32
//!   checksum     u64    FNV-1a(entries bytes || arena)
//! payload:
//!   entry_count × 32 字节:
//!     record u64 | parent u64 | size u64 | name_off u32 | name_len u16 | flags u8 | pad u8
//!   arena: UTF-8 名字字节
//! ```
//!
//! 校验：magic / version / 长度 / checksum 任一不符 ⇒ 视为失效，调用方回退全量 MFT。
//! 写入用「临时文件 + 原子 rename」。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::TopN;
use super::types::{EntryKind, ScanErrorKind, ScanIssue, ScanOutcome, ScanProgress};
use crate::core::analyze::TreeBuilder;

const MAGIC: [u8; 4] = *b"FIDX";
const VERSION: u32 = 3;
const HEADER_LEN: usize = 48;
const ENTRY_LEN: usize = 32;
/// 目录条目标志。
pub const FLAG_DIR: u8 = 0x01;
/// NTFS 根目录 record 号（`ntfs_ng::records::ROOT`）。
const ROOT_RECORD: u64 = 5;

/// 索引元数据，加载方据此判定是否仍可增量。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IndexMeta {
    pub volume_serial: u64,
    pub journal_id: u64,
    /// 索引已包含到的 USN 位置（下次从这里读取变更）。
    pub next_usn: i64,
    pub entry_count: u32,
    pub arena_len: u32,
}

/// 一条持久化条目（32 字节序列化布局）。
#[derive(Debug, Clone, Copy, Default)]
pub struct IdxEntry {
    pub record: u64,
    /// 父目录 record 号。
    pub parent: u64,
    pub size: u64,
    pub name_off: u32,
    pub name_len: u16,
    /// bit0: 目录。
    pub flags: u8,
}

/// 紧凑索引：条目数组 + 名字 arena。
#[derive(Debug, Default)]
pub struct CompactIndex {
    pub meta: IndexMeta,
    pub entries: Vec<IdxEntry>,
    pub arena: Vec<u8>,
}

/// 增量重放时新增/替换的条目（名字为独立 String）。
#[derive(Debug, Clone)]
pub struct NewEntry {
    pub record: u64,
    pub parent: u64,
    pub size: u64,
    pub name: String,
    pub is_dir: bool,
}

/// 索引文件路径。放系统临时目录，按卷序列号命名。
pub fn index_path(volume_serial: u64) -> PathBuf {
    std::env::temp_dir().join(format!("fxxk-index-{volume_serial:016x}.idx"))
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x100_0000_01b3;

/// FNV 风格更新；按 8 字节字处理，77MB 索引校验从逐字节的 ~百毫秒降下来。
fn fnv_update(mut h: u64, data: &[u8]) -> u64 {
    let (chunks, rest) = data.as_chunks::<8>();
    for c in chunks {
        h ^= u64::from_le_bytes(*c);
        h = h.wrapping_mul(FNV_PRIME);
    }
    for &b in rest {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// FNV-1a 64 位校验和。
fn checksum(data: &[u8]) -> u64 {
    fnv_update(FNV_OFFSET, data)
}

/// 快速整数/字节哈希（FxHash 风格）。索引重建路径有百万级 map 查找，
/// 默认 SipHash 在这里是纯开销。
#[derive(Default)]
struct FxHasher {
    hash: u64,
}
impl FxHasher {
    #[inline]
    fn add(&mut self, w: u64) {
        self.hash = (self.hash.rotate_left(5) ^ w).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}
impl std::hash::Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.add(u64::from(b));
        }
    }
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
    fn finish(&self) -> u64 {
        self.hash
    }
}
type FxMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<FxHasher>>;

fn arena_str(arena: &[u8], off: u32, len: u16) -> &str {
    let s = off as usize;
    let end = s.saturating_add(len as usize);
    arena
        .get(s..end)
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("")
}

impl CompactIndex {
    #[cfg(test)]
    pub fn new(meta: IndexMeta) -> Self {
        Self::with_capacity(meta, 0, 0)
    }

    /// 预分配容量：全量扫描从 `Usage` 构建索引时用，避免 arena 倍增时的峰值内存。
    pub fn with_capacity(meta: IndexMeta, entries_cap: usize, arena_cap: usize) -> Self {
        Self {
            meta,
            entries: Vec::with_capacity(entries_cap),
            arena: Vec::with_capacity(arena_cap),
        }
    }

    /// 追加一条条目（名字复制进 arena）。
    pub fn push(&mut self, record: u64, parent: u64, size: u64, name: &str, is_dir: bool) {
        let bytes = name.as_bytes();
        if bytes.len() > u16::MAX as usize {
            return;
        }
        let off = self.arena.len() as u32;
        self.arena.extend_from_slice(bytes);
        self.entries.push(IdxEntry {
            record,
            parent,
            size,
            name_off: off,
            name_len: bytes.len() as u16,
            flags: if is_dir { FLAG_DIR } else { 0 },
        });
        self.meta.entry_count = self.entries.len() as u32;
        self.meta.arena_len = self.arena.len() as u32;
    }

    /// 名字切片（借用 arena）。
    #[cfg(test)]
    pub fn name_of(&self, e: &IdxEntry) -> &str {
        arena_str(&self.arena, e.name_off, e.name_len)
    }

    /// 应用 USN 重放结果：
    /// 1. 丢弃 `changed` 中记录的旧条目（record 已被重读）；
    /// 2. 追加 `additions`（重读后的新条目，已删除的记录无 addition）；
    /// 3. 推进游标到 `new_next_usn`。
    pub fn apply_replay(
        &mut self,
        changed: &HashSet<u64>,
        additions: Vec<NewEntry>,
        new_next_usn: i64,
    ) {
        let mut kept: Vec<IdxEntry> = Vec::with_capacity(self.entries.len());
        for e in self.entries.drain(..) {
            if !changed.contains(&e.record) {
                kept.push(e);
            }
        }
        self.entries = kept;
        for a in additions {
            self.push(a.record, a.parent, a.size, &a.name, a.is_dir);
        }
        self.meta.next_usn = new_next_usn;
        self.refresh_meta();
        // arena 垃圾过多时压缩一次
        let live: usize = self.entries.iter().map(|e| usize::from(e.name_len)).sum();
        if self.arena.len() > live.saturating_mul(2).saturating_add(1 << 20) {
            self.compact_arena();
        }
    }

    /// 重新计算 meta 的计数/长度字段。
    fn refresh_meta(&mut self) {
        self.meta.entry_count = self.entries.len() as u32;
        self.meta.arena_len = self.arena.len() as u32;
    }

    /// 压缩 arena：重建一份只含存活名字的 arena。
    fn compact_arena(&mut self) {
        let mut new_arena = Vec::with_capacity(self.arena.len());
        for e in &mut self.entries {
            let start = e.name_off as usize;
            let end = start.saturating_add(e.name_len as usize);
            let name: Vec<u8> = self.arena.get(start..end).unwrap_or(&[]).to_vec();
            e.name_off = new_arena.len() as u32;
            e.name_len = name.len() as u16;
            new_arena.extend_from_slice(&name);
        }
        self.arena = new_arena;
        self.refresh_meta();
    }
}

// ---- 持久化 ----

/// 流式原子写入索引文件。
///
/// 不构造整份 payload 副本（1.5M 条 × 32B + arena 约 77MB），直接
/// `BufWriter` 落盘，边写边算校验和；写完 seek 回头补 header。
/// 临时文件 + rename 保证原子性。不做 fsync：缓存丢了只会触发一次全量，无正确性风险。
pub fn save(path: &Path, idx: &CompactIndex) -> Result<(), String> {
    use std::io::{BufWriter, Seek, SeekFrom};

    let tmp = path.with_extension("tmp");
    let file = fs::File::create(&tmp).map_err(|e| format!("创建索引临时文件失败: {e}"))?;
    let mut w = BufWriter::with_capacity(1 << 20, file);
    // 先占位 header，最后回填（此时已有校验和）
    w.write_all(&[0u8; HEADER_LEN])
        .map_err(|e| format!("写索引失败: {e}"))?;

    let mut h = FNV_OFFSET;
    let mut ebuf = [0u8; ENTRY_LEN];
    for e in &idx.entries {
        ebuf[0..8].copy_from_slice(&e.record.to_le_bytes());
        ebuf[8..16].copy_from_slice(&e.parent.to_le_bytes());
        ebuf[16..24].copy_from_slice(&e.size.to_le_bytes());
        ebuf[24..28].copy_from_slice(&e.name_off.to_le_bytes());
        ebuf[28..30].copy_from_slice(&e.name_len.to_le_bytes());
        ebuf[30] = e.flags;
        ebuf[31] = 0;
        h = fnv_update(h, &ebuf);
        w.write_all(&ebuf).map_err(|e| format!("写索引失败: {e}"))?;
    }
    h = fnv_update(h, idx.arena.as_slice());
    w.write_all(&idx.arena)
        .map_err(|e| format!("写索引失败: {e}"))?;
    w.flush().map_err(|e| format!("刷索引缓冲失败: {e}"))?;

    let mut header = [0u8; HEADER_LEN];
    header[0..4].copy_from_slice(&MAGIC);
    header[4..8].copy_from_slice(&VERSION.to_le_bytes());
    header[8..16].copy_from_slice(&idx.meta.volume_serial.to_le_bytes());
    header[16..24].copy_from_slice(&idx.meta.journal_id.to_le_bytes());
    header[24..32].copy_from_slice(&idx.meta.next_usn.to_le_bytes());
    header[32..36].copy_from_slice(&(idx.entries.len() as u32).to_le_bytes());
    header[36..40].copy_from_slice(&(idx.arena.len() as u32).to_le_bytes());
    header[40..48].copy_from_slice(&h.to_le_bytes());

    let mut file = w
        .into_inner()
        .map_err(|e| format!("取索引文件句柄失败: {}", e.error()))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("回填索引头失败: {e}"))?;
    file.write_all(&header)
        .map_err(|e| format!("写索引头失败: {e}"))?;
    file.flush().map_err(|e| format!("刷索引文件失败: {e}"))?;
    drop(file);

    if path.exists() {
        fs::remove_file(path).map_err(|e| format!("删除旧索引失败: {e}"))?;
    }
    fs::rename(&tmp, path).map_err(|e| format!("提交索引失败: {e}"))?;
    Ok(())
}

/// 读取索引头（只读 48 字节 + 文件长度校验），用于快速判定是否可增量。
pub fn load_meta(path: &Path) -> Result<IndexMeta, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("读索引失败: {e}"))?;
    let file_len = f
        .metadata()
        .map_err(|e| format!("读索引元数据失败: {e}"))?
        .len();
    if file_len < HEADER_LEN as u64 {
        return Err("索引头不完整".into());
    }
    let mut header = [0u8; HEADER_LEN];
    f.read_exact(&mut header)
        .map_err(|e| format!("读索引头失败: {e}"))?;
    if header[0..4] != MAGIC {
        return Err("索引 magic 不匹配".into());
    }
    if u32::from_le_bytes(header[4..8].try_into().unwrap()) != VERSION {
        return Err("索引版本不匹配".into());
    }
    let volume_serial = u64::from_le_bytes(header[8..16].try_into().unwrap());
    let journal_id = u64::from_le_bytes(header[16..24].try_into().unwrap());
    let next_usn = i64::from_le_bytes(header[24..32].try_into().unwrap());
    let entry_count = u32::from_le_bytes(header[32..36].try_into().unwrap());
    let arena_len = u32::from_le_bytes(header[36..40].try_into().unwrap());
    let expected =
        HEADER_LEN as u64 + u64::from(entry_count) * ENTRY_LEN as u64 + u64::from(arena_len);
    if file_len != expected {
        return Err("索引长度不符".into());
    }
    Ok(IndexMeta {
        volume_serial,
        journal_id,
        next_usn,
        entry_count,
        arena_len,
    })
}

/// 加载完整索引（含校验和验证）。
pub fn load(path: &Path) -> Result<CompactIndex, String> {
    let raw = fs::read(path).map_err(|e| format!("读索引失败: {e}"))?;
    if raw.len() < HEADER_LEN {
        return Err("索引头不完整".into());
    }
    if raw[0..4] != MAGIC {
        return Err("索引 magic 不匹配".into());
    }
    if u32::from_le_bytes(raw[4..8].try_into().unwrap()) != VERSION {
        return Err("索引版本不匹配".into());
    }
    let volume_serial = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    let journal_id = u64::from_le_bytes(raw[16..24].try_into().unwrap());
    let next_usn = i64::from_le_bytes(raw[24..32].try_into().unwrap());
    let entry_count = u32::from_le_bytes(raw[32..36].try_into().unwrap()) as usize;
    let arena_len = u32::from_le_bytes(raw[36..40].try_into().unwrap()) as usize;
    let sum = u64::from_le_bytes(raw[40..48].try_into().unwrap());
    let expected = HEADER_LEN
        .checked_add(entry_count.checked_mul(ENTRY_LEN).ok_or("索引长度溢出")?)
        .and_then(|v| v.checked_add(arena_len))
        .ok_or("索引长度溢出")?;
    if raw.len() != expected {
        return Err("索引长度不符".into());
    }
    let payload = &raw[HEADER_LEN..];
    if checksum(payload) != sum {
        return Err("索引校验和不符".into());
    }
    let entries_len = entry_count * ENTRY_LEN;
    let mut entries = Vec::with_capacity(entry_count);
    for i in 0..entry_count {
        let chunk = &payload[i * ENTRY_LEN..(i + 1) * ENTRY_LEN];
        entries.push(IdxEntry {
            record: u64::from_le_bytes(chunk[0..8].try_into().unwrap()),
            parent: u64::from_le_bytes(chunk[8..16].try_into().unwrap()),
            size: u64::from_le_bytes(chunk[16..24].try_into().unwrap()),
            name_off: u32::from_le_bytes(chunk[24..28].try_into().unwrap()),
            name_len: u16::from_le_bytes(chunk[28..30].try_into().unwrap()),
            flags: chunk[30],
        });
    }
    let arena = payload[entries_len..].to_vec();
    Ok(CompactIndex {
        meta: IndexMeta {
            volume_serial,
            journal_id,
            next_usn,
            entry_count: entry_count as u32,
            arena_len: arena_len as u32,
        },
        entries,
        arena,
    })
}

// ---- 从索引重建 ScanOutcome ----

struct DirSlot {
    parent: u64,
    name_off: u32,
    name_len: u16,
    direct_bytes: u64,
    direct_files: u64,
    total_bytes: u64,
    total_files: u64,
    /// 从索引条目解析出的目录名（用于 path/system 判定）。空表示根槽位。
    has_name: bool,
}

/// 由紧凑索引重建扫描结果。口径与全量 MFT 后端一致。
pub fn build_outcome(
    idx: &CompactIndex,
    cfg: &super::ScanConfig,
    problems: &[String],
) -> ScanOutcome {
    let root = cfg.roots[0]
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\");
    let arena = idx.arena.as_slice();
    let entries = idx.entries.as_slice();
    let trace = std::env::var_os("FXXKDISK_CACHE_TRACE").is_some();
    let mut t = Instant::now();

    // 槽位 0 恒为根目录（record 5），即使索引里没有它的条目。
    let mut dir_slots: Vec<DirSlot> = vec![DirSlot {
        parent: ROOT_RECORD,
        name_off: 0,
        name_len: 0,
        direct_bytes: 0,
        direct_files: 0,
        total_bytes: 0,
        total_files: 0,
        has_name: false,
    }];
    let mut dir_map: FxMap<u64, u32> = FxMap::default();
    dir_map.insert(ROOT_RECORD, 0);

    for e in entries {
        if e.flags & FLAG_DIR == 0 {
            continue;
        }
        if e.record != ROOT_RECORD && !dir_map.contains_key(&e.record) {
            let slot = dir_slots.len() as u32;
            dir_slots.push(DirSlot {
                parent: e.parent,
                name_off: e.name_off,
                name_len: e.name_len,
                direct_bytes: 0,
                direct_files: 0,
                total_bytes: 0,
                total_files: 0,
                has_name: true,
            });
            dir_map.insert(e.record, slot);
        }
    }

    let t_slots = t.elapsed();
    t = Instant::now();
    let mut files = 0u64;
    let mut dirs = 0u64;
    let mut bytes = 0u64;
    let mut orphan_bytes = 0u64;
    let mut orphan_files = 0u64;
    let mut by_ext: FxMap<String, (u64, u64)> = FxMap::default();
    let mut top_files = TopN::new(cfg.top_n, EntryKind::File);

    for e in entries {
        if e.flags & FLAG_DIR != 0 {
            dirs += 1;
            continue;
        }
        let name = arena_str(arena, e.name_off, e.name_len);
        // 系统/隐藏文件开关：与既有 MFT 后端同一启发式。
        if !cfg.include_system && is_hidden_name(name) {
            continue;
        }
        let size = e.size;
        files += 1;
        bytes += size;

        match dir_map.get(&e.parent) {
            Some(&slot) => {
                let d = &mut dir_slots[slot as usize];
                d.direct_bytes = d.direct_bytes.saturating_add(size);
                d.direct_files += 1;
            }
            None => {
                orphan_bytes = orphan_bytes.saturating_add(size);
                orphan_files += 1;
            }
        }

        if let Some(ext) = extension_of(name) {
            // 先按借用切片查，命中就零分配；只有新扩展名才分配一次
            let lower;
            let key: &str = if ext.bytes().any(|b| b.is_ascii_uppercase()) {
                lower = ext.to_ascii_lowercase();
                lower.as_str()
            } else {
                ext
            };
            if let Some(slot) = by_ext.get_mut(key) {
                slot.0 += 1;
                slot.1 = slot.1.saturating_add(size);
            } else {
                by_ext.insert(key.to_owned(), (1, size));
            }
        }

        // TopN 文件：只有可能进榜才拼路径
        // 堆未满时必须先收下（min_size 在未满时也会返回 Some(首元素)，
        // 只按 min_size 判断会把比首元素小的文件漏掉）。
        if top_files.len() < cfg.top_n || top_files.min_size().is_some_and(|m| size >= m) {
            let mut path = String::with_capacity(root.len() + name.len() + 64);
            match dir_map
                .get(&e.parent)
                .and_then(|&slot| build_dir_path(slot, &dir_slots, &dir_map, arena, &root))
            {
                Some(p) => path.push_str(&p),
                None => path.push_str(&root),
            }
            path.push('\\');
            path.push_str(name);
            top_files.push(PathBuf::from(path), size, 0);
        }
    }

    let t_files = t.elapsed();
    t = Instant::now();
    // 深度：0 根；>=0 可达；-1 不可达（等价于原 write_path 返空）
    let n = dir_slots.len();
    let mut depth: Vec<i32> = vec![-2; n];
    depth[0] = 0;
    for i in 1..n {
        if depth[i] != -2 {
            continue;
        }
        let mut path: Vec<u32> = Vec::new();
        let mut cur = i as u32;
        let base: i32 = loop {
            if depth[cur as usize] != -2 {
                break depth[cur as usize];
            }
            if path.contains(&cur) {
                break -1;
            }
            path.push(cur);
            let p = dir_slots[cur as usize].parent;
            match dir_map.get(&p) {
                Some(&ps) if ps != cur => cur = ps,
                _ => break -1,
            }
        };
        if base >= 0 {
            let mut d = base;
            for &s in path.iter().rev() {
                d += 1;
                depth[s as usize] = d;
            }
        } else {
            for &s in &path {
                depth[s as usize] = -1;
            }
        }
    }

    let t_depth = t.elapsed();
    t = Instant::now();
    // 目录累计体积：自底向上，子目录 total 加到父目录
    for s in &mut dir_slots {
        s.total_bytes = s.direct_bytes;
        s.total_files = s.direct_files;
    }
    let mut order: Vec<u32> = (1..n as u32).filter(|&s| depth[s as usize] >= 1).collect();
    order.sort_unstable_by_key(|&s| std::cmp::Reverse(depth[s as usize]));
    for s in order {
        let (tb, tf) = (
            dir_slots[s as usize].total_bytes,
            dir_slots[s as usize].total_files,
        );
        let p = dir_slots[s as usize].parent;
        if let Some(&ps) = dir_map.get(&p)
            && ps != s
        {
            let parent = &mut dir_slots[ps as usize];
            parent.total_bytes = parent.total_bytes.saturating_add(tb);
            parent.total_files = parent.total_files.saturating_add(tf);
        }
    }

    let t_sums = t.elapsed();
    t = Instant::now();
    // 目录树：用直属体积插入，深/超节点由 TreeBuilder 折算
    let mut tree_builder = TreeBuilder::new(cfg.roots.clone());
    let mut folded_bytes = 0u64;
    let mut folded_files = 0u64;
    for (i, slot) in dir_slots.iter().enumerate() {
        if slot.direct_bytes == 0 && slot.direct_files == 0 {
            continue;
        }
        if i == 0 || depth[i] < 0 {
            folded_bytes = folded_bytes.saturating_add(slot.direct_bytes);
            folded_files += slot.direct_files;
            continue;
        }
        // 沿父链收集组件（借用 arena 切片，不分配路径字符串）
        let mut parts: Vec<&str> = Vec::new();
        let mut cur = i as u32;
        let mut ok = true;
        while cur != 0 {
            let d = &dir_slots[cur as usize];
            if !d.has_name {
                ok = false;
                break;
            }
            let name = arena_str(arena, d.name_off, d.name_len);
            if name.is_empty() {
                ok = false;
                break;
            }
            parts.push(name);
            let p = d.parent;
            match dir_map.get(&p) {
                Some(&ps) if ps != cur => cur = ps,
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            folded_bytes = folded_bytes.saturating_add(slot.direct_bytes);
            folded_files += slot.direct_files;
            continue;
        }
        parts.reverse();
        let own_name = parts.last().copied().unwrap_or("");
        tree_builder.insert_relative(
            &parts,
            slot.direct_bytes,
            slot.direct_files,
            is_system_dir_name(own_name),
        );
    }
    folded_bytes = folded_bytes.saturating_add(orphan_bytes);
    folded_files += orphan_files;
    // 根路径用原始 cfg.roots[0]（带 RootDir 组件）插入，与 TreeBuilder 的 roots 匹配
    tree_builder.insert(&cfg.roots[0], folded_bytes, folded_files, false);
    let t_tree_insert = t.elapsed();
    t = Instant::now();
    let tree = tree_builder.finish();
    let t_tree_finish = t.elapsed();
    t = Instant::now();

    // TopN 目录：按累计体积排序，取前 top_n*4 再交给 TopN 堆
    let mut dir_order: Vec<u32> = (0..n as u32)
        .filter(|&s| dir_slots[s as usize].total_bytes > 0 || dir_slots[s as usize].total_files > 0)
        .collect();
    dir_order.sort_unstable_by(|&a, &b| {
        let (a, b) = (&dir_slots[a as usize], &dir_slots[b as usize]);
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| b.total_files.cmp(&a.total_files))
    });
    let mut top_dirs = TopN::new(cfg.top_n, EntryKind::Directory);
    for &s in dir_order.iter().take(cfg.top_n * 4) {
        let slot = &dir_slots[s as usize];
        let path =
            build_dir_path(s, &dir_slots, &dir_map, arena, &root).unwrap_or_else(|| root.clone());
        top_dirs.push(PathBuf::from(path), slot.total_bytes, slot.total_files);
    }

    let t_topdirs = t.elapsed();
    if trace {
        eprintln!(
            "[usn] build 明细: slots={:?} files={:?} depth={:?} sums={:?} tree_insert={:?} tree_finish={:?} topdirs={:?}",
            t_slots, t_files, t_depth, t_sums, t_tree_insert, t_tree_finish, t_topdirs
        );
    }

    let issues: Vec<ScanIssue> = problems
        .iter()
        .take(500)
        .map(|p| ScanIssue {
            path: PathBuf::new(),
            kind: ScanErrorKind::Other,
            message: p.clone(),
        })
        .collect();

    ScanOutcome {
        progress: ScanProgress {
            files,
            dirs,
            bytes,
            current: None,
            elapsed: Duration::ZERO,
            denied: 0,
            io_errors: problems.len() as u64,
        },
        top_files: top_files.into_sorted_vec(),
        top_dirs: top_dirs.into_sorted_vec(),
        by_extension: by_ext
            .into_iter()
            .map(|(ext, (cnt, size))| (ext, cnt, size))
            .collect(),
        issues,
        tree,
        cancelled: false,
        degraded: false,
    }
}

/// 由目录槽位拼完整显示路径（例如 `C:\Windows\System32`）。
/// 槽位 0 为根，返回 `root` 本身；链断/成环返回 None。
fn build_dir_path(
    slot: u32,
    slots: &[DirSlot],
    map: &FxMap<u64, u32>,
    arena: &[u8],
    root: &str,
) -> Option<String> {
    if slot == 0 {
        return Some(root.to_string());
    }
    let mut comps: Vec<&str> = Vec::new();
    let mut cur = slot;
    let mut guard = 0u32;
    while cur != 0 {
        guard += 1;
        if guard > 1024 {
            return None;
        }
        let d = &slots[cur as usize];
        if !d.has_name {
            return None;
        }
        let name = arena_str(arena, d.name_off, d.name_len);
        if name.is_empty() {
            return None;
        }
        comps.push(name);
        let p = d.parent;
        match map.get(&p) {
            Some(&ps) if ps != cur => cur = ps,
            _ => return None,
        }
    }
    comps.reverse();
    let mut s = String::with_capacity(root.len() + 16 + comps.len() * 16);
    s.push_str(root);
    for c in comps {
        s.push('\\');
        s.push_str(c);
    }
    Some(s)
}

fn extension_of(name: &str) -> Option<&str> {
    let (_, ext) = name.rsplit_once('.')?;
    if ext.is_empty() || ext.starts_with(' ') {
        return None;
    }
    Some(ext)
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.') || name.starts_with('$')
}

fn is_system_dir_name(name: &str) -> bool {
    name.starts_with('$') || name.eq_ignore_ascii_case("System Volume Information")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::scan::ScanConfig;
    use std::collections::HashSet;
    use std::fs;

    fn sample_index() -> CompactIndex {
        let mut idx = CompactIndex::new(IndexMeta {
            volume_serial: 0x1122_3344,
            journal_id: 0xdead_beef,
            next_usn: 12345,
            ..Default::default()
        });
        // 根下：pagefile.sys(1000) + Windows dir
        idx.push(100, 5, 1000, "pagefile.sys", false);
        idx.push(20, 5, 0, "Windows", true);
        idx.push(101, 20, 500, "notepad.exe", false);
        idx.push(21, 20, 0, "System32", true);
        idx.push(102, 21, 300, "drivers.sys", false);
        idx
    }

    fn cfg() -> ScanConfig {
        let mut c = ScanConfig::for_root("C:/");
        c.top_n = 10;
        c
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("fidx2-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.idx");
        let idx = sample_index();
        save(&path, &idx).unwrap();

        let m = load_meta(&path).unwrap();
        assert_eq!(m.volume_serial, 0x1122_3344);
        assert_eq!(m.journal_id, 0xdead_beef);
        assert_eq!(m.next_usn, 12345);
        assert_eq!(m.entry_count, 5);

        let back = load(&path).unwrap();
        assert_eq!(back.entries.len(), idx.entries.len());
        assert_eq!(back.arena, idx.arena);
        assert_eq!(back.meta, m);
        for (a, b) in back.entries.iter().zip(idx.entries.iter()) {
            assert_eq!(
                (a.record, a.parent, a.size, a.flags),
                (b.record, b.parent, b.size, b.flags)
            );
            assert_eq!(back.name_of(a), idx.name_of(b));
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn load_detects_corruption() {
        let dir = std::env::temp_dir().join(format!("fidx2-bad-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.idx");
        fs::write(&path, b"not a valid index at all").unwrap();
        assert!(load_meta(&path).is_err());
        assert!(load(&path).is_err());

        // 翻转 payload 一个字节应被校验和抓到
        let idx = sample_index();
        save(&path, &idx).unwrap();
        let mut raw = fs::read(&path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xFF;
        fs::write(&path, &raw).unwrap();
        assert!(load_meta(&path).is_ok(), "头仍有效但 load 会校验 payload");
        assert!(load(&path).is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn build_outcome_conserves_tree_and_totals() {
        let idx = sample_index();
        let o = build_outcome(&idx, &cfg(), &[]);
        assert_eq!(o.progress.files, 3);
        assert_eq!(o.progress.dirs, 2);
        assert_eq!(o.progress.bytes, 1000 + 500 + 300);
        assert_eq!(
            o.tree.total_bytes(),
            o.progress.bytes,
            "树根体积必须等于总字节（守恒）"
        );
        // by_ext：pagefile.sys + drivers.sys → sys(2,1300)；notepad.exe → exe(1,500)
        let mut exts = o.by_extension.clone();
        exts.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            exts,
            vec![("exe".to_string(), 1, 500), ("sys".to_string(), 2, 1300),]
        );
        // Top 文件路径应能解析到正确层级
        let paths: Vec<String> = o
            .top_files
            .iter()
            .map(|e| e.path.to_string_lossy().into_owned())
            .collect();
        assert!(paths.iter().any(|p| p == r"C:\pagefile.sys"), "{paths:?}");
        assert!(
            paths.iter().any(|p| p == r"C:\Windows\notepad.exe"),
            "{paths:?}"
        );
        assert!(
            paths
                .iter()
                .any(|p| p == r"C:\Windows\System32\drivers.sys"),
            "{paths:?}"
        );
        // Top 目录第一名应是根（总量最大）
        assert_eq!(o.top_dirs[0].path.to_string_lossy(), "C:");
        assert_eq!(o.top_dirs[0].size, o.progress.bytes);
    }

    #[test]
    fn replay_replaces_changed_records() {
        let mut idx = sample_index();
        // 删除 pagefile.sys(100)，修改 notepad.exe(101) 大小，新增 C:\Windows\new.txt(103)
        let changed: HashSet<u64> = [100u64, 101, 103].into_iter().collect();
        let additions = vec![
            NewEntry {
                record: 101,
                parent: 20,
                size: 777,
                name: "notepad.exe".into(),
                is_dir: false,
            },
            NewEntry {
                record: 103,
                parent: 20,
                size: 50,
                name: "new.txt".into(),
                is_dir: false,
            },
        ];
        idx.apply_replay(&changed, additions, 99999);
        assert_eq!(idx.meta.next_usn, 99999);
        let names: Vec<(u64, String)> = idx
            .entries
            .iter()
            .map(|e| (e.record, idx.name_of(e).to_string()))
            .collect();
        assert!(!names.iter().any(|(r, _)| *r == 100), "已删除记录应被移除");
        assert!(names.iter().any(|(r, n)| *r == 101 && n == "notepad.exe"));
        assert!(names.iter().any(|(r, n)| *r == 103 && n == "new.txt"));

        let o = build_outcome(&idx, &cfg(), &[]);
        assert_eq!(o.progress.files, 3); // 101,102,103
        assert_eq!(o.progress.bytes, 777 + 300 + 50);
        assert_eq!(o.tree.total_bytes(), o.progress.bytes);
    }

    #[test]
    fn hidden_filter_keeps_dirs_counted() {
        let mut idx = sample_index();
        idx.push(104, 5, 80, "$MFT", false);
        let mut c = cfg();
        c.include_system = false;
        let o = build_outcome(&idx, &c, &[]);
        assert_eq!(o.progress.files, 3, "隐藏文件不计数");
        assert_eq!(o.progress.dirs, 2, "目录照常计数");
        assert_eq!(o.tree.total_bytes(), o.progress.bytes);
    }

    #[test]
    fn empty_index_yields_empty_outcome() {
        let idx = CompactIndex::new(IndexMeta::default());
        let o = build_outcome(&idx, &cfg(), &[]);
        assert_eq!(o.progress.files, 0);
        assert_eq!(o.progress.bytes, 0);
        assert_eq!(o.tree.total_bytes(), 0);
        assert!(o.top_files.is_empty());
    }
}

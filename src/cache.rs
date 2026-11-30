//! 收件箱缓存清理。
//!
//! 收下来的文件必须留在本地，否则剪贴板里那串路径就是死链。但只增不减会把磁盘吃空，
//! 所以要有清理。这里有四条规则，任何一条破了，用户就会遇到「粘贴时提示文件不存在」：
//!
//! 1. **正在接收的目录不删**——sink 还开着，删了下次写就失败；
//! 2. **剪贴板当前引用的目录不删**——哪怕 TTL 早过了，用户下一秒可能就要粘贴；
//! 3. **TTL 从「最后一次被剪贴板引用」开始算**，不是从下载完成算；
//! 4. **清理有最小保留期**——刚传完就因容量上限被删，体验比不清理更糟。
//!
//! 时间戳落在每个条目下的 `.clipshare-used` 文件上（mtime），而不是放在内存里：
//! 进程重启后仍然知道「这份文件上次被用到是什么时候」。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 续期标记文件名。它是一个隐藏文件，大小可忽略，统计容量时跳过。
const MARKER: &str = ".clipshare-used";

#[derive(Clone, Debug)]
pub struct Policy {
    /// 多久没被剪贴板引用就删
    pub ttl: Duration,
    /// 收件箱总容量上限，超过按最久未用淘汰
    pub max_bytes: u64,
    /// 两次后台清理的间隔
    pub interval: Duration,
    /// 最小保留期：无论容量多紧张，这么新的条目都不动
    pub grace: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(24 * 3600),
            max_bytes: 2 * 1024 * 1024 * 1024,
            interval: Duration::from_secs(5 * 60),
            grace: Duration::from_secs(10 * 60),
        }
    }
}

impl Policy {
    /// 三个环境变量都能覆盖，主要是为了测试时不用等 24 小时。
    pub fn from_env() -> Self {
        let mut p = Self::default();
        if let Some(v) = env_num("CLIPSHARE_CACHE_TTL_HOURS") {
            p.ttl = Duration::from_secs((v * 3600.0) as u64);
        }
        if let Some(v) = env_num("CLIPSHARE_CACHE_MAX_MB") {
            p.max_bytes = (v * 1024.0 * 1024.0) as u64;
        }
        if let Some(v) = env_num("CLIPSHARE_GC_INTERVAL_SEC") {
            p.interval = Duration::from_secs(v as u64);
        }
        // 保留期不能超过 TTL，否则 TTL 形同虚设
        p.grace = p.grace.min(p.ttl);
        p
    }
}

fn env_num(key: &str) -> Option<f64> {
    std::env::var(key).ok().and_then(|s| s.trim().parse().ok())
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub entries: usize,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub before: Stats,
    pub after: Stats,
    pub removed: usize,
    pub freed: u64,
    /// 因为正被接收或被剪贴板引用而跳过的条目数
    pub frozen: usize,
    /// 本次是用户手动触发的（忽略 TTL）
    pub force: bool,
}

pub fn human(v: u64) -> String {
    if v >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", v as f64 / 1073741824.0)
    } else if v >= 1024 * 1024 {
        format!("{:.1} MB", v as f64 / 1048576.0)
    } else if v >= 1024 {
        format!("{:.0} KB", v as f64 / 1024.0)
    } else {
        format!("{v} B")
    }
}

struct Item {
    path: PathBuf,
    bytes: u64,
    last_use: SystemTime,
    frozen: bool,
}

/// 给一个条目续期。由引擎在「剪贴板仍引用着它」时调用，
/// 也由接收完成时调用一次作为基线。
pub fn touch(dir: &Path) {
    let marker = dir.join(MARKER);
    // 内容无所谓，要点是 mtime 变成现在
    if let Err(e) = fs::write(&marker, b"") {
        eprintln!("[缓存] 续期失败 {}: {e}", dir.display());
    }
}

/// 剪贴板里是否有路径落在这个目录里。
/// 两侧都做一次 canonicalize，否则 macOS 上 `/tmp` 与 `/private/tmp` 会误判成不同目录。
pub fn references(dir: &Path, clip_paths: &[String]) -> bool {
    if clip_paths.is_empty() {
        return false;
    }
    let dir_c = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    clip_paths.iter().any(|p| {
        let pb = PathBuf::from(p);
        let pb = fs::canonicalize(&pb).unwrap_or(pb);
        pb.starts_with(&dir_c)
    })
}

/// 扫一遍收件箱，返回当前占用（不删任何东西）。
pub fn stats(inbox: &Path) -> Stats {
    let mut s = Stats::default();
    let Ok(rd) = fs::read_dir(inbox) else {
        return s;
    };
    for e in rd.flatten() {
        let path = e.path();
        let Ok(md) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !md.is_dir() {
            continue;
        }
        s.entries += 1;
        s.bytes += dir_bytes(&path);
    }
    s
}

/// 执行一次清理。
///
/// - `protected`：还在接收的条目 id（sink 开着），永不删除
/// - `clip_paths`：当前剪贴板里的文件路径，指向哪个目录就不删哪个
/// - `force`：忽略 TTL（用户手点了「清理缓存」），但仍然遵守上面两条保护
/// - `dry_run`：只统计不删，用于命令行预览
pub fn sweep(
    inbox: &Path,
    policy: &Policy,
    protected: &HashSet<String>,
    clip_paths: &[String],
    force: bool,
    dry_run: bool,
) -> Report {
    let now = SystemTime::now();
    let mut report = Report {
        force,
        ..Default::default()
    };

    let mut items = scan(inbox, protected, clip_paths);
    report.before = Stats {
        entries: items.len(),
        bytes: items.iter().map(|i| i.bytes).sum(),
    };

    let mut kept_bytes: u64 = 0;
    let mut live: Vec<Item> = Vec::new();
    for it in items.drain(..) {
        let age = now.duration_since(it.last_use).unwrap_or_default();
        if it.frozen {
            report.frozen += 1;
            kept_bytes += it.bytes;
            live.push(it);
            continue;
        }
        if force || age >= policy.ttl {
            if dry_run {
                report.removed += 1;
                report.freed += it.bytes;
            } else if remove(&it.path) {
                report.removed += 1;
                report.freed += it.bytes;
            } else {
                // 删不掉（文件被占用等）就当作保留，别谎报成果
                kept_bytes += it.bytes;
                live.push(it);
            }
        } else {
            kept_bytes += it.bytes;
            live.push(it);
        }
    }

    // 容量兜底：超过上限就按最久未用淘汰，但不动保护中的、也不动刚进来的
    if kept_bytes > policy.max_bytes {
        live.sort_by_key(|i| i.last_use);
        let mut idx = 0;
        while kept_bytes > policy.max_bytes && idx < live.len() {
            let age = now.duration_since(live[idx].last_use).unwrap_or_default();
            if live[idx].frozen || age < policy.grace {
                idx += 1;
                continue;
            }
            let it = &live[idx];
            if dry_run {
                report.removed += 1;
                report.freed += it.bytes;
                kept_bytes -= it.bytes;
                live.remove(idx);
            } else if remove(&it.path) {
                report.removed += 1;
                report.freed += it.bytes;
                kept_bytes -= it.bytes;
                live.remove(idx);
            } else {
                idx += 1;
            }
        }
    }

    report.after = Stats {
        entries: live.len(),
        bytes: live.iter().map(|i| i.bytes).sum(),
    };
    report
}

fn scan(inbox: &Path, protected: &HashSet<String>, clip_paths: &[String]) -> Vec<Item> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(inbox) else {
        return out;
    };
    for e in rd.flatten() {
        let path = e.path();
        let Ok(md) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !md.is_dir() {
            // 收件箱里不该有散落的普通文件，但真出现了也不主动删
            continue;
        }
        let id = e.file_name().to_string_lossy().to_string();
        let frozen = protected.contains(&id) || references(&path, clip_paths);
        out.push(Item {
            bytes: dir_bytes(&path),
            last_use: last_use(&path),
            frozen,
            path,
        });
    }
    out
}

fn remove(dir: &Path) -> bool {
    match fs::remove_dir_all(dir) {
        Ok(_) => true,
        Err(e) => {
            eprintln!("[缓存] 删除失败 {}: {e}", dir.display());
            false
        }
    }
}

/// 目录里最后一次「有意义的活动」：续期标记的 mtime 优先，其次目录自身 mtime。
/// 目录 mtime 只在直接子项增删时变，所以接收中途中断的目录也能靠它兜底过期。
fn last_use(dir: &Path) -> SystemTime {
    // 有续期标记就以它为准：它记的正是「最后一次被剪贴板引用」的时刻。
    // 没有再退回目录 mtime——中断的传输没来得及写标记，只能靠它也过期。
    //
    // 这里刻意不用两者取最大：目录 mtime 会被「往里写文件」顶到当前时间，
    // 一旦取最大，用户早就没在用的东西会被判成刚用过，永远清不掉。
    if let Ok(t) = fs::metadata(dir.join(MARKER)).and_then(|m| m.modified()) {
        return t;
    }
    fs::metadata(dir)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            if e.file_name().to_string_lossy() == MARKER {
                continue;
            }
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else if md.is_file() {
                total += md.len();
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn mk(dir: &Path, files: &[(&str, usize)]) {
        fs::create_dir_all(dir).unwrap();
        for (name, size) in files {
            fs::write(dir.join(name), vec![0u8; *size]).unwrap();
        }
    }

    fn set_age(dir: &Path, d: Duration) {
        // 续期标记就是「上次使用时间」，把它拨到过去即可。
        // 注意别去动目录本身：Windows 上 File::open 打不开目录（要 backup semantics），
        // 而 std 没暴露这个标志，所以测试里也别依赖目录 mtime。
        let marker = dir.join(MARKER);
        fs::write(&marker, b"").unwrap();
        let t = SystemTime::now() - d;
        let f = fs::File::options().write(true).open(&marker).unwrap();
        f.set_modified(t).unwrap();
    }

    #[test]
    fn removes_expired_keeps_fresh() {
        let root = std::env::temp_dir().join(format!("cs-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let old = root.join("old");
        let new = root.join("new");
        mk(&old, &[("a.bin", 100)]);
        mk(&new, &[("b.bin", 100)]);
        set_age(&old, Duration::from_secs(48 * 3600));

        let policy = Policy {
            ttl: Duration::from_secs(24 * 3600),
            ..Default::default()
        };
        let r = sweep(&root, &policy, &HashSet::new(), &[], false, false);
        assert_eq!(r.removed, 1);
        assert_eq!(r.freed, 100);
        assert!(!old.exists());
        assert!(new.exists());
        assert_eq!(r.after.entries, 1);
        let _ = fs::remove_dir_all(&root);
    }

    /// 中断的传输没有续期标记，只能靠目录 mtime 兜底过期。
    /// 只在 unix 上测：Windows 改不了目录 mtime（要 backup semantics，std 没暴露）。
    #[cfg(unix)]
    #[test]
    fn no_marker_falls_back_to_dir_mtime() {
        let root = std::env::temp_dir().join(format!("cs-cache-nomark-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let half = root.join("half");
        mk(&half, &[("a.bin", 10)]);
        let t = SystemTime::now() - Duration::from_secs(48 * 3600);
        fs::File::open(&half).unwrap().set_modified(t).unwrap();

        let policy = Policy {
            ttl: Duration::from_secs(24 * 3600),
            ..Default::default()
        };
        let r = sweep(&root, &policy, &HashSet::new(), &[], false, false);
        assert_eq!(r.removed, 1, "没标记的旧目录应该按目录 mtime 过期");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn never_removes_referenced_or_active() {
        let root = std::env::temp_dir().join(format!("cs-cache-ref-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let a = root.join("a");
        let b = root.join("b");
        mk(&a, &[("a.bin", 10)]);
        mk(&b, &[("b.bin", 10)]);
        set_age(&a, Duration::from_secs(48 * 3600));
        set_age(&b, Duration::from_secs(48 * 3600));

        let policy = Policy {
            ttl: Duration::from_secs(24 * 3600),
            ..Default::default()
        };
        // a 在剪贴板里，b 还开着 sink
        let mut prot = HashSet::new();
        prot.insert("b".to_string());
        let clip = vec![a.join("a.bin").to_string_lossy().to_string()];
        let r = sweep(&root, &policy, &prot, &clip, false, false);
        assert_eq!(r.removed, 0);
        assert_eq!(r.frozen, 2);
        assert!(a.exists() && b.exists());

        // force 也不能越过保护
        let r = sweep(&root, &policy, &prot, &clip, true, false);
        assert_eq!(r.removed, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn force_ignores_ttl() {
        let root = std::env::temp_dir().join(format!("cs-cache-force-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let a = root.join("a");
        mk(&a, &[("a.bin", 42)]);
        let policy = Policy::default();
        let r = sweep(&root, &policy, &HashSet::new(), &[], true, false);
        assert_eq!(r.removed, 1);
        assert_eq!(r.freed, 42);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn size_cap_evicts_oldest() {
        let root = std::env::temp_dir().join(format!("cs-cache-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let a = root.join("a");
        let b = root.join("b");
        mk(&a, &[("a.bin", 1000)]);
        mk(&b, &[("b.bin", 1000)]);
        set_age(&a, Duration::from_secs(3600));
        set_age(&b, Duration::from_secs(60));

        let policy = Policy {
            ttl: Duration::from_secs(24 * 3600),
            max_bytes: 1200, // 装不下两个
            grace: Duration::from_secs(10),
            ..Default::default()
        };
        let r = sweep(&root, &policy, &HashSet::new(), &[], false, false);
        assert_eq!(r.removed, 1);
        assert!(!a.exists(), "应先淘汰最久未用的");
        assert!(b.exists());
        let _ = fs::remove_dir_all(&root);
    }
}

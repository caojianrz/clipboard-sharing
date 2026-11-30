use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use crate::proto::FileEntry;

/// 把用户复制的一组根路径展开成 (条目, 源绝对路径)。
/// 用 symlink_metadata 不跟随符号链接，避免复制出环。
pub fn collect_entries(roots: &[String]) -> Vec<(FileEntry, PathBuf)> {
    let mut out = Vec::new();
    for root in roots {
        let path = PathBuf::from(root);
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        walk(&path, PathBuf::from(name), &mut out);
    }
    out
}

fn walk(path: &Path, rel: PathBuf, out: &mut Vec<(FileEntry, PathBuf)>) {
    let Ok(md) = fs::symlink_metadata(path) else {
        return;
    };
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if md.is_dir() {
        out.push((
            FileEntry {
                rel: rel_str,
                size: 0,
                dir: true,
            },
            path.to_path_buf(),
        ));
        let mut children: Vec<_> = match fs::read_dir(path) {
            Ok(rd) => rd.filter_map(|e| e.ok()).collect(),
            Err(_) => return,
        };
        children.sort_by_key(|e| e.file_name());
        for child in children {
            walk(&child.path(), rel.join(child.file_name()), out);
        }
    } else {
        out.push((
            FileEntry {
                rel: rel_str,
                size: md.len(),
                dir: false,
            },
            path.to_path_buf(),
        ));
    }
}

/// 任何来自网络的相对路径都必须过这一关，防止 "../" 写到缓存目录外面。
fn safe_rel(rel: &str) -> Option<PathBuf> {
    if rel.is_empty() {
        return None;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => out.push(s),
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 接收端的落地目录。文件必须先成为本地真实文件，剪贴板才能指向它。
pub struct FileSink {
    pub dir: PathBuf,
    pub entries: Vec<FileEntry>,
    pub handles: HashMap<usize, File>,
    pub received: u64,
    pub total: u64,
    pub next_report: u64,
}

impl FileSink {
    pub fn new(dir: PathBuf, entries: Vec<FileEntry>, total: u64) -> Result<Self> {
        fs::create_dir_all(&dir)?;
        for e in &entries {
            let Some(rel) = safe_rel(&e.rel) else {
                return Err(anyhow!("非法路径: {}", e.rel));
            };
            let target = dir.join(rel);
            if e.dir {
                fs::create_dir_all(&target)?;
            } else if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
        }
        Ok(Self {
            dir,
            entries,
            handles: HashMap::new(),
            received: 0,
            total,
            next_report: 8 * 1024 * 1024,
        })
    }

    pub fn begin_file(&mut self, index: usize) -> Result<()> {
        let entry = self
            .entries
            .get(index)
            .ok_or_else(|| anyhow!("索引越界 {}", index))?;
        if entry.dir {
            return Ok(());
        }
        let rel = safe_rel(&entry.rel).ok_or_else(|| anyhow!("非法路径"))?;
        let f = File::create(self.dir.join(rel))?;
        self.handles.insert(index, f);
        Ok(())
    }

    pub fn write_chunk(&mut self, index: usize, bytes: &[u8]) -> Result<()> {
        let Some(f) = self.handles.get_mut(&index) else {
            return Ok(());
        };
        f.write_all(bytes)?;
        self.received += bytes.len() as u64;
        Ok(())
    }

    pub fn end_file(&mut self, index: usize) {
        if let Some(mut f) = self.handles.remove(&index) {
            let _ = f.flush();
        }
    }

    /// 顶层路径，用于最后写进剪贴板。粘进资源管理器时用户看到的应该是最外层那批。
    pub fn roots(&self) -> Vec<String> {
        let mut seen: Vec<String> = Vec::new();
        for e in &self.entries {
            if let Some(first) = e.rel.split('/').next() {
                if !first.is_empty() && !seen.iter().any(|s| s == first) {
                    seen.push(first.to_string());
                }
            }
        }
        seen.into_iter()
            .map(|r| self.dir.join(r).to_string_lossy().to_string())
            .collect()
    }
}

use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 剪贴板载荷。三个平台最终都要落到这些形态上。
#[derive(Clone, Debug)]
pub enum ClipContent {
    Text {
        text: String,
    },
    /// 统一用 PNG 传输：无损、三平台都能直接解码，避免 RGBA 原始数据膨胀。
    Image {
        png: Vec<u8>,
        width: u32,
        height: u32,
    },
    /// 本地绝对路径列表（目录展开后的叶子路径由 files 模块处理）
    Files {
        paths: Vec<String>,
    },
}

impl ClipContent {
    #[allow(dead_code)] // 托盘 UI 显示「文本/图片/文件」时会用到
    pub fn kind(&self) -> &'static str {
        match self {
            ClipContent::Text { .. } => "文本",
            ClipContent::Image { .. } => "图片",
            ClipContent::Files { .. } => "文件",
        }
    }
}

/// 内容指纹。用于去重和回环抑制——这是整个同步链路的地基。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

/// 文件内容指纹：按 rel 排序后拼接 "rel|size|dir"，保证 A 端发出和 B 端回读算出同一个值。
/// 这样 B 收到文件写进剪贴板后，自己监听到的变更能命中同一哈希，不会回传。
pub fn files_fingerprint(entries: &[(String, u64, bool)]) -> String {
    let mut sorted: Vec<&(String, u64, bool)> = entries.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut buf = String::new();
    for (rel, size, is_dir) in sorted {
        buf.push_str(rel);
        buf.push('|');
        buf.push_str(&size.to_string());
        buf.push('|');
        buf.push_str(if *is_dir { "d" } else { "f" });
        buf.push('\n');
    }
    sha256_hex(buf.as_bytes())
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 不引 uuid 依赖，用 时间戳 + pid + 自增 拼一个够用的唯一 id。
pub fn new_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{:x}-{}-{}", prefix, nanos, std::process::id(), n)
}

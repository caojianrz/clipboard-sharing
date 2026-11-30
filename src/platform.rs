use crate::clip::ClipContent;
use clipboard_rs::common::RustImage;
use clipboard_rs::{
    Clipboard, ClipboardContext, ClipboardHandler, ClipboardWatcher, ClipboardWatcherContext,
    RustImageData,
};
use std::sync::mpsc::Sender;
use std::thread;

use anyhow::{anyhow, Result};

/// 剪贴板事件回调。只投递「变了」这个信号，真正读内容在同步线程里做，
/// 避免在系统回调里做重活（macOS 上会卡住粘贴响应）。
pub struct Handler {
    pub tx: Sender<()>,
}

impl ClipboardHandler for Handler {
    fn on_clipboard_change(&mut self) {
        let _ = self.tx.send(());
    }
}

pub fn spawn_watcher(tx: Sender<()>) -> Result<()> {
    let mut watcher = ClipboardWatcherContext::new().map_err(|e| anyhow!("{:?}", e))?;
    watcher.add_handler(Handler { tx });
    thread::spawn(move || {
        // 阻塞调用，内部由各平台原生机制驱动
        watcher.start_watch();
    });
    Ok(())
}

pub fn new_ctx() -> Result<ClipboardContext> {
    ClipboardContext::new().map_err(|e| anyhow!("{:?}", e))
}

/// 读取顺序很重要：文件 > 图片 > 文本。
/// 文件优先，因为「用户复制了一个文件」的意图必须保留成文件语义，
/// 否则粘到资源管理器里会变成一串文字。
pub fn read_current(ctx: &ClipboardContext) -> Option<ClipContent> {
    if let Ok(paths) = ctx.get_files() {
        if !paths.is_empty() {
            return Some(ClipContent::Files {
                paths: paths.iter().map(|p| normalize_path(p)).collect(),
            });
        }
    }
    if let Ok(img) = ctx.get_image() {
        if let Ok(png) = img.to_png() {
            let (width, height) = img.get_size();
            return Some(ClipContent::Image {
                png: png.get_bytes().to_vec(),
                width,
                height,
            });
        }
    }
    if let Ok(text) = ctx.get_text() {
        if !text.is_empty() {
            return Some(ClipContent::Text { text });
        }
    }
    None
}

/// 只读文件列表，供缓存清理判断「剪贴板现在还引用着哪些路径」。
/// 不走 `read_current`，因为那里会顺带解码图片，代价太大。
pub fn read_files(ctx: &ClipboardContext) -> Vec<String> {
    ctx.get_files()
        .unwrap_or_default()
        .iter()
        .map(|p| normalize_path(p))
        .collect()
}

/// X11 的 `get_files()` 返回的是 URI 列表（`file:///tmp/a/b`），macOS 与 Windows 返回原生路径。
/// 不还原就会被当成字面路径去 `symlink_metadata`，永远失败——
/// 表现为 Linux 上「复制文件没反应」，而且缓存保护也认不出剪贴板正引用着哪个目录。
fn normalize_path(p: &str) -> String {
    let Some(rest) = p.strip_prefix("file://") else {
        return p.to_string();
    };
    let decoded = percent_decode(rest);
    // Windows 的 URI 形如 file:///C:/Users/...，还原后要去掉盘符前那个斜杠
    if cfg!(windows) && decoded.as_bytes().len() > 3 {
        let b = decoded.as_bytes();
        if b[0] == b'/' && b[2] == b':' {
            return decoded[1..].to_string();
        }
    }
    decoded
}

/// uri-list 里的空格、中文等是 %XX 编码的（RFC 8089），不还原就找不到文件
fn percent_decode(s: &str) -> String {
    let hex = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn write_content(ctx: &ClipboardContext, content: &ClipContent) -> Result<()> {
    match content {
        ClipContent::Text { text } => ctx.set_text(text.clone()).map_err(|e| anyhow!("{:?}", e)),
        ClipContent::Image { png, .. } => {
            let img = RustImageData::from_bytes(png).map_err(|e| anyhow!("{:?}", e))?;
            ctx.set_image(img).map_err(|e| anyhow!("{:?}", e))
        }
        ClipContent::Files { paths } => {
            ctx.set_files(paths.clone()).map_err(|e| anyhow!("{:?}", e))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_paths_pass_through() {
        // macOS / Windows 返回的就是路径，不能动
        assert_eq!(normalize_path("/tmp/a b/c.txt"), "/tmp/a b/c.txt");
        assert_eq!(normalize_path(r"C:\Users\me\a.txt"), r"C:\Users\me\a.txt");
    }

    #[test]
    fn x11_uris_are_stripped_and_decoded() {
        assert_eq!(normalize_path("file:///tmp/x/src"), "/tmp/x/src");
        // 空格与中文都是 %XX 编码的
        assert_eq!(normalize_path("file:///tmp/a%20b.txt"), "/tmp/a b.txt");
        assert_eq!(
            normalize_path("file:///tmp/%E4%B8%AD%E6%96%87.txt"),
            "/tmp/中文.txt"
        );
    }

    #[test]
    fn broken_escapes_are_left_alone() {
        // 不是合法转义就别乱动，宁可保留原样也不要丢字符
        assert_eq!(percent_decode("100%zz"), "100%zz");
        assert_eq!(percent_decode("50%"), "50%");
    }
}

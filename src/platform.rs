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
            return Some(ClipContent::Files { paths });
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
    ctx.get_files().unwrap_or_default()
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

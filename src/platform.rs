use crate::clip::ClipContent;
use clipboard_rs::common::RustImage;
use clipboard_rs::{
    Clipboard, ClipboardContext, ClipboardHandler, ClipboardWatcher, ClipboardWatcherContext,
    RustImageData,
};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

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

/// Linux/Wayland 兜底：从 SSH/tty 启动时进程环境里没有 `WAYLAND_DISPLAY`，
/// 但同一用户仍能访问本地合成器的 socket（`$XDG_RUNTIME_DIR/wayland-0`）。
/// clipboard-rs 只认这个环境变量、不认 socket 本身，不补上的话它会退回 X11，
/// 而 SSH 会话又没有 `DISPLAY`/`XAUTHORITY`，剪贴板就整个用不了。
///
/// 仅在 `DISPLAY` 和 `WAYLAND_DISPLAY` 都没有时才补，避免把真正的 X11 会话
/// 强行切到别的 Wayland 合成器上。
fn prepare_wayland_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        #[cfg(target_os = "linux")]
        {
            if std::env::var_os("WAYLAND_DISPLAY").is_some()
                || std::env::var_os("DISPLAY").is_some()
            {
                return;
            }
            let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else {
                return;
            };
            let dir = std::path::Path::new(&runtime);
            for name in ["wayland-0", "wayland-1", "wayland-2"] {
                if dir.join(name).exists() {
                    std::env::set_var("WAYLAND_DISPLAY", name);
                    return;
                }
            }
        }
    });
}

pub fn spawn_watcher(tx: Sender<()>) -> Result<()> {
    prepare_wayland_env();
    let mut watcher = ClipboardWatcherContext::new().map_err(|e| anyhow!("{:?}", e))?;
    watcher.add_handler(Handler { tx });
    thread::spawn(move || {
        // 阻塞调用，内部由各平台原生机制驱动
        watcher.start_watch();
    });
    Ok(())
}

pub fn new_ctx() -> Result<ClipboardContext> {
    prepare_wayland_env();
    ClipboardContext::new().map_err(|e| anyhow!("{:?}", e))
}

/// 读取顺序很重要：文件 > 图片 > 文本。
/// 文件优先，因为「用户复制了一个文件」的意图必须保留成文件语义，
/// 否则粘到资源管理器里会变成一串文字。
pub fn read_current(ctx: &ClipboardContext) -> Option<ClipContent> {
    if let Some(paths) = files_now(ctx) {
        return Some(ClipContent::Files { paths });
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
        // 复制文件时，剪贴板里通常同时有一份「路径列表」的纯文本兜底目标。
        // 如果读文件列表正好抢在对方写完之前（X11 要现问现答，macOS 要等 pasteboard 就绪），
        // 这里就会看到那串路径文本。此时绝不能当成文本发出去——对端收到的会是一行路径文字，
        // 而不是文件。宁可多等一会儿重试，也不降级。
        if looks_like_paths(&text) {
            for _ in 0..3 {
                thread::sleep(Duration::from_millis(80));
                if let Some(paths) = files_now(ctx) {
                    return Some(ClipContent::Files { paths });
                }
            }
            // 只有「这串路径在本机真的存在」才当成复制了文件。
            // 否则它就是一串普通文本——比如文档里抄下来的一条远端路径
            // （`/home/x/...`、别人的项目目录），拿去当文件发只会读到空清单、
            // 然后被静默跳过；同时 poll_text 也会因为同一判断而不敢当文本发，
            // 两处一起把这条复制彻底吃掉。
            if let Some(paths) = existing_paths(&text) {
                return Some(ClipContent::Files { paths });
            }
        }
        if !text.is_empty() {
            return Some(ClipContent::Text { text });
        }
    }
    None
}

fn files_now(ctx: &ClipboardContext) -> Option<Vec<String>> {
    match ctx.get_files() {
        Ok(paths) if !paths.is_empty() => Some(paths.iter().map(|p| normalize_path(p)).collect()),
        _ => None,
    }
}

/// 这段文本是不是「一批文件路径」。要求每一行都像路径，且不能是空串——
/// 普通文字（哪怕只有一行）不会满足，避免把正常文本误判成文件。
pub(crate) fn looks_like_paths(text: &str) -> bool {
    let mut any = false;
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        any = true;
        let b = line.as_bytes();
        let ok =
            line.starts_with("file://") || line.starts_with('/') || (b.len() > 2 && b[1] == b':'); // C:\... / C:/...
        if !ok {
            return false;
        }
    }
    any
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

/// 把文本按行解析成路径，**每一行都必须在本机存在**才返回。
/// 任何一行 stat 失败就整段放弃——只要有一行不是真文件，这段文字就不是文件清单。
///
/// 这里用 `symlink_metadata`，与 `files::collect_entries` 的门槛保持一致：
/// 符号链接本身存在即算数，不跟随、不展开，避免在断链上白等一次 IO。
fn existing_paths(text: &str) -> Option<Vec<String>> {
    let mut paths = Vec::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let p = normalize_path(line);
        if std::fs::symlink_metadata(&p).is_err() {
            return None;
        }
        paths.push(p);
    }
    if paths.is_empty() {
        None
    } else {
        Some(paths)
    }
}

/// 剪贴板里的这段文本是不是「一批真实存在的文件路径」。
/// `poll_text` 用它决定要不要跳过——形状像路径但站不住脚的，必须当文本发出去。
pub(crate) fn is_file_list(text: &str) -> bool {
    looks_like_paths(text) && existing_paths(text).is_some()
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
    fn path_lists_are_recognised() {
        // 复制文件时剪贴板里的兜底文本就是这些形状
        assert!(looks_like_paths("/tmp/a/b.txt"));
        assert!(looks_like_paths("file:///tmp/a%20b.txt"));
        assert!(looks_like_paths("/tmp/a\n/tmp/b\r\n# 注释行\n"));
        assert!(looks_like_paths("C:\\Users\\me\\a.txt"));
    }

    #[test]
    fn ordinary_text_is_not_mistaken_for_paths() {
        assert!(!looks_like_paths("把这段 SQL 里的 order_id 改成 uuid"));
        assert!(!looks_like_paths("/tmp/a\n这一行是说明文字"));
        assert!(!looks_like_paths(""));
        assert!(!looks_like_paths("\n\n"));
    }

    /// 这个 case 是线上真事：从文档里抄一条远端路径（`/home/...` 在本机不存在），
    /// 形状过关被判成文件，于是既不按文件发（清单为空被跳过），也不按文本发。
    #[test]
    fn path_looking_text_that_does_not_exist_stays_text() {
        let text = "/home/jackcao/.opencode/plan/platform-settings-mockup/platform.html";
        assert!(looks_like_paths(text), "形状确实是路径");
        assert!(!is_file_list(text), "但本机没有这个文件，不能当文件清单");
        assert_eq!(existing_paths(text), None);
    }

    #[test]
    fn existing_file_is_a_file_list() {
        let dir = std::env::temp_dir().join("clipshare-test-paths");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.txt");
        std::fs::write(&f, b"x").unwrap();
        let p = f.to_string_lossy().to_string();
        assert!(is_file_list(&p));
        // 一行真文件 + 一行假路径，整段都不能算清单
        assert!(!is_file_list(&format!("{p}\n/home/jackcao/nope.txt")));
        std::fs::remove_file(&f).ok();
    }

    #[test]
    fn broken_escapes_are_left_alone() {
        // 不是合法转义就别乱动，宁可保留原样也不要丢字符
        assert_eq!(percent_decode("100%zz"), "100%zz");
        assert_eq!(percent_decode("50%"), "50%");
    }
}

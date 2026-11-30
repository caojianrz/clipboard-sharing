//! 引擎与界面之间的唯一契约。
//!
//! 引擎只认这个 trait，不知道 Tauri 的存在；实现有两个：
//! - `app::TauriUi`：托盘 + 窗口，正常使用
//! - `CliUi`：终端打印，`--headless` 调试用（改协议时比开 GUI 快得多）

use serde::Serialize;
use std::io::{self, Write};
use std::sync::Arc;

use crate::engine::Prompter;

#[derive(Serialize, Clone)]
pub struct PeerInfo {
    pub id: String,
    pub name: String,
    /// 尾部 6 位，UI 里做指纹用（比对两台设备是不是同一台）
    pub short: String,
}

#[derive(Serialize, Clone)]
pub struct StateInfo {
    pub name: String,
    pub id: String,
    pub public: String,
    pub port: u16,
    pub discovery_port: u16,
    pub auto_accept_mb: u64,
    pub paused: bool,
    pub trusted: usize,
    pub home: String,
}

#[derive(Serialize, Clone)]
pub struct HistoryItem {
    pub id: String,
    /// text | image | files
    pub kind: String,
    /// in | out
    pub dir: String,
    pub title: String,
    pub meta: String,
    pub ts: u64,
}

#[derive(Serialize, Clone)]
pub struct EntryInfo {
    pub rel: String,
    pub size: u64,
    pub dir: bool,
}

#[derive(Serialize, Clone)]
pub struct OfferInfo {
    pub id: String,
    pub peer: String,
    pub peer_id: String,
    pub count: usize,
    pub total: u64,
    pub entries: Vec<EntryInfo>,
}

#[derive(Serialize, Clone)]
pub struct Progress {
    pub id: String,
    pub dir: String,
    pub done: u64,
    pub total: u64,
}

#[derive(Serialize, Clone)]
pub struct CacheInfo {
    pub entries: usize,
    pub bytes: u64,
    /// 本次清理删掉了几项、释放了多少字节（首次上报时都是 0）
    pub removed: usize,
    pub freed: u64,
}

pub trait Ui: Send + Sync + 'static {
    fn state(&self, s: StateInfo);
    fn peers(&self, list: Vec<PeerInfo>);
    fn history(&self, h: HistoryItem);
    fn offer(&self, o: OfferInfo);
    /// 关掉确认框（用户回答、对端拒绝、超时都会走到这里）
    fn offer_done(&self, id: &str);
    fn progress(&self, p: Progress);
    fn toast(&self, level: &str, text: &str);
    /// 阻塞直到用户确认，返回是否信任。由实现方负责超时（默认拒绝）。
    fn ask_pair(&self, name: &str, sas: &str) -> bool;
    fn paused(&self) -> bool;
    fn auto_accept(&self) -> u64;
    /// 收件箱占用与最近一次清理结果
    fn cache(&self, info: CacheInfo);
    /// 用户是否点了「清理缓存」。取走即清空，避免重复触发。
    fn take_clean_request(&self) -> bool;
}

/// 终端实现：行为与之前完全一致，方便在无 GUI 环境下回归测试协议。
pub struct CliUi {
    pub paused: bool,
    pub auto_accept: u64,
    pub prompter: Arc<Prompter>,
}

impl CliUi {
    pub fn new(auto_accept: u64, prompter: Arc<Prompter>) -> Self {
        Self {
            paused: false,
            auto_accept,
            prompter,
        }
    }
}

impl Ui for CliUi {
    fn state(&self, s: StateInfo) {
        println!("clipshare {} ({})", s.name, s.id);
        println!("  数据目录  {}", s.home);
        println!("  身份公钥  {}", s.public);
        println!("  TCP 端口  {} / 发现端口 {}", s.port, s.discovery_port);
        println!(
            "  自动接收  {:.0} MB 以下（已配对 {} 台）\n",
            s.auto_accept_mb as f64, s.trusted
        );
    }

    fn peers(&self, list: Vec<PeerInfo>) {
        println!("[设备] 当前在线 {} 台", list.len());
        for p in list {
            println!("       {} ({})", p.name, p.id);
        }
    }

    fn history(&self, h: HistoryItem) {
        let arrow = if h.dir == "out" { "→" } else { "←" };
        println!("[{arrow}] {}  {}", h.title, h.meta);
    }

    fn offer(&self, o: OfferInfo) {
        println!(
            "[接收] {} 想发送 {} 个文件 / {:.1} MB",
            o.peer,
            o.count,
            o.total as f64 / 1048576.0
        );
        println!("       传输完成前剪贴板不会变化，现在粘贴会粘出上一次的内容");
        for e in o.entries.iter().take(10) {
            println!("       {}{}", e.rel, if e.dir { "/" } else { "" });
        }
        print!("       接受请按 y 回车，否则回车取消: ");
        let _ = io::stdout().flush();
        let mut s = String::new();
        let _ = io::stdin().read_line(&mut s);
        let ok = matches!(s.trim(), "y" | "Y" | "yes");
        self.prompter.answer(&o.id, ok);
    }

    fn offer_done(&self, _id: &str) {}

    fn progress(&self, p: Progress) {
        let pct = if p.total > 0 {
            p.done as f64 * 100.0 / p.total as f64
        } else {
            0.0
        };
        print!(
            "\r[{}] {:.0}% ({:.1}/{:.1} MB)",
            if p.dir == "out" { "发送" } else { "接收" },
            pct,
            p.done as f64 / 1048576.0,
            p.total as f64 / 1048576.0
        );
        let _ = io::stdout().flush();
        if p.done >= p.total {
            println!();
        }
    }

    fn toast(&self, level: &str, text: &str) {
        println!("[{}] {}", level, text);
    }

    fn ask_pair(&self, name: &str, sas: &str) -> bool {
        println!();
        println!("[配对] 未配对设备「{}」请求连接", name);
        println!("       配对码  {}   ← 应与对方屏幕上显示的完全一致", sas);
        println!("       两端不一致说明有人中间劫持，请拒绝");
        print!("       允许连接？[y/N] ");
        let _ = io::stdout().flush();
        let mut s = String::new();
        let _ = io::stdin().read_line(&mut s);
        matches!(s.trim(), "y" | "Y" | "yes")
    }

    fn paused(&self) -> bool {
        self.paused
    }

    fn auto_accept(&self) -> u64 {
        self.auto_accept
    }

    fn cache(&self, info: CacheInfo) {
        println!(
            "[缓存] 收件箱 {} 项 / {}（已清理 {} 项，释放 {}）",
            info.entries,
            crate::cache::human(info.bytes),
            info.removed,
            crate::cache::human(info.freed)
        );
    }

    fn take_clean_request(&self) -> bool {
        false
    }
}

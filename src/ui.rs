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
    /// 配置的端口（面板上可改）。与实际不一致说明配置端口被占用了。
    pub default_port: u16,
    /// 本机监听地址，`ip:port`。让别人照着这个填。
    pub endpoint: String,
    pub auto_accept_mb: u64,
    /// 启动时是否自动重连已配对设备（面板上的开关，改它走 `set_auto_reconnect`）
    pub auto_reconnect: bool,
    /// 接收文件确认框的倒计时（秒），0 = 不自动拒收
    pub offer_timeout_secs: u64,
    pub paused: bool,
    pub trusted: usize,
    pub home: String,
}

/// 面板上对设备行发起的操作，交给引擎线程落地（它才持有 DeviceStore / TrustStore）。
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
#[derive(Clone, Debug)]
pub enum DeviceOp {
    Rename { id: String, alias: String },
    Delete { id: String },
}

/// 面板上的设备行：手动加过的地址 + 当前是否在线。
#[derive(Serialize, Clone)]
pub struct DeviceInfo {
    pub name: String,
    pub addr: String,
    pub id: String,
    pub online: bool,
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
    /// 确认框倒计时（秒），0 = 不自动拒收
    pub timeout_secs: u64,
}

#[derive(Serialize, Clone)]
pub struct Progress {
    pub id: String,
    pub dir: String,
    pub done: u64,
    pub total: u64,
}

/// 发送方已发出、还在等对端确认的文件清单。
/// 界面上要能看见它、并且能取消——否则用户只能干等 3 分钟。
#[derive(Serialize, Clone)]
pub struct Outgoing {
    pub id: String,
    pub count: usize,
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
    /// 给某条已有的同步记录补一句结果（「已被新的复制替换」「对方拒绝」…）。
    /// 记录是追加式的，事后才有结论，所以单独给一个通道。
    fn history_note(&self, id: &str, note: &str);
    fn offer(&self, o: OfferInfo);
    /// 关掉确认框（用户回答、对端撤回、超时都会走到这里）。`id` 必须匹配，别误伤别的弹窗。
    fn offer_done(&self, id: &str);
    /// 发送方：清单已发出，等对端确认
    fn offer_sent(&self, o: Outgoing);
    /// 发送方：这次等待结束（对方接收/拒绝、被新的复制替换、用户取消、超时）
    fn offer_settled(&self, id: &str);
    /// 用户在面板上点了「取消发送」。取走即清空。
    fn take_cancel_requests(&self) -> Vec<String>;
    fn progress(&self, p: Progress);
    fn toast(&self, level: &str, text: &str);
    /// 主动连入时用：让对方读出「被连的那台机器」屏幕上显示的配对码并输入。
    /// 输入正确即视为校验通过，阻塞到用户回答或超时（超时按拒绝处理）。
    fn ask_pair_code(&self, name: &str, addr: &str, sas: &str) -> bool;
    /// 被连入时用：把配对码显示给用户，由用户决定允许或拒绝。
    fn confirm_pair(&self, name: &str, addr: &str, sas: &str) -> bool;
    /// 面板上的设备列表（手动添加过的地址 + 在线状态）
    fn devices(&self, list: Vec<DeviceInfo>);
    /// 用户在面板里点了「连接」。取走即清空，引擎下一轮 tick 发起连接。
    fn take_connect_requests(&self) -> Vec<String>;
    /// 用户在面板上点了「断开」。取走即清空，引擎下一轮 tick 关掉那条连接。
    fn take_disconnect_requests(&self) -> Vec<String>;
    /// 用户在面板上改名 / 删除设备。取走即清空，引擎下一轮 tick 应用。
    fn take_device_ops(&self) -> Vec<DeviceOp>;
    /// 接收文件确认框的倒计时（秒），0 = 不自动拒收。
    fn offer_timeout_secs(&self) -> u64;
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
    pub offer_timeout: u64,
    pub prompter: Arc<Prompter>,
}

impl CliUi {
    pub fn new(auto_accept: u64, offer_timeout: u64, prompter: Arc<Prompter>) -> Self {
        Self {
            paused: false,
            auto_accept,
            offer_timeout,
            prompter,
        }
    }
}

impl Ui for CliUi {
    fn state(&self, s: StateInfo) {
        println!("clipshare {} ({})", s.name, s.id);
        println!("  数据目录  {}", s.home);
        println!("  身份公钥  {}", s.public);
        println!("  本机地址  {}   ← 让对方填这个", s.endpoint);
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

    fn history_note(&self, _id: &str, note: &str) {
        println!("      ↳ {note}");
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

    fn offer_sent(&self, o: Outgoing) {
        println!(
            "[等待] 已发出 {} 个文件的清单（{}），等对方确认",
            o.count,
            crate::cache::human(o.total)
        );
    }

    fn offer_settled(&self, _id: &str) {}

    fn take_cancel_requests(&self) -> Vec<String> {
        Vec::new()
    }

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

    fn devices(&self, list: Vec<DeviceInfo>) {
        if list.is_empty() {
            return;
        }
        println!("[设备] 已添加 {} 台", list.len());
        for d in list {
            println!(
                "       {} {} ({})",
                d.name,
                d.addr,
                if d.online { "在线" } else { "未连接" }
            );
        }
    }

    fn take_connect_requests(&self) -> Vec<String> {
        // 终端模式没有面板可点，连接靠 CLIPSHARE_PEERS 或重启时带地址
        Vec::new()
    }

    fn take_disconnect_requests(&self) -> Vec<String> {
        // 终端模式用 Ctrl-C 退出，没有「断开某台」这个动作
        Vec::new()
    }

    fn take_device_ops(&self) -> Vec<DeviceOp> {
        Vec::new()
    }

    fn offer_timeout_secs(&self) -> u64 {
        self.offer_timeout
    }

    /// 主动拨号的一方：必须输入对端屏幕上显示的码。三次机会，空行即放弃。
    fn ask_pair_code(&self, name: &str, addr: &str, sas: &str) -> bool {
        println!();
        println!("[配对] 正在连接「{}」({})", name, addr);
        println!("       它应该显示了一个 6 位配对码，请照抄输入");
        for attempt in 1..=3 {
            print!(
                "       配对码{}: ",
                if attempt > 1 {
                    "（不一致，再试）"
                } else {
                    ""
                }
            );
            let _ = io::stdout().flush();
            let mut s = String::new();
            if io::stdin().read_line(&mut s).unwrap_or(0) == 0 {
                return false;
            }
            let input = s.trim();
            if input.is_empty() {
                return false;
            }
            if input == sas {
                return true;
            }
        }
        println!("       连续三次不一致，放弃");
        false
    }

    /// 被连入的一方：把码打出来，让用户决定。
    fn confirm_pair(&self, name: &str, addr: &str, sas: &str) -> bool {
        println!();
        println!("[配对] 「{}」({}) 请求连接", name, addr);
        println!("       配对码  {}   ← 请让发起方输入这 6 位数字", sas);
        println!("       不是你主动发起的连接，就拒绝");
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

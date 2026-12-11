//! 同步引擎：剪贴板监听、回环抑制、文件三段式握手、进度上报。
//!
//! 这一层完全不认识 Tauri，只通过 `Ui` trait 往外发事件。这样可以：
//! - 同一个引擎既能跑 GUI，也能跑 `--headless` 调试；
//! - 引擎仍然只是一个 `for ev in rx` 的单线程状态机，不会因为 UI 线程卡住而丢事件。

use crate::cache;
use crate::clip::ClipContent;
use crate::files;
use crate::net::{self, Peer, Peers};
use crate::proto::{FileEntry, Msg};
use crate::ui::{
    CacheInfo, DeviceInfo, DeviceOp, EntryInfo, HistoryItem, OfferInfo, Progress, StateInfo, Ui,
};

use anyhow::Result;
use clipboard_rs::{Clipboard, ClipboardContext};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub enum Event {
    ClipboardChanged,
    /// 正在向某个地址发起连接（面板上给个「连接中」）
    Connecting(String),
    /// 连不上：地址错、端口没开、握手失败、配对被拒。
    /// `quiet` 表示这是启动时的自动重连——对方没开机是常态，不该弹红色错误。
    ConnectFailed {
        addr: String,
        why: String,
        quiet: bool,
    },
    PeerUp(String, String),
    PeerDown(String),
    PeerMsg(Arc<Peer>, Msg),
    Blob(Arc<Peer>, Vec<u8>),
    CacheSwept(cache::Report),
}

#[derive(Clone)]
pub struct Config {
    pub home: PathBuf,
    pub name: String,
    pub device_id: String,
    /// 配置的监听端口（面板上可改）。对方只填 IP 时也按它算，所以要固定。
    ///
    /// 真被别的程序占用时本机可能临时退到随机端口，实际端口另算——
    /// 见 `NetCtx.port` / `StateInfo.port`。
    pub port: u16,
    /// 启动时主动连接的地址（脚本 / 联调用；界面上是用户自己点）
    pub peers: Vec<String>,
    /// 启动时自动重连已配对过的设备（面板上的开关，存在 settings.json 里）
    pub auto_reconnect: bool,
    /// 接收文件确认框倒计时（秒），0 = 不自动拒收
    pub offer_timeout_secs: u64,
    pub auto_accept: u64,
    pub auto_pair: bool,
    /// 只接收不发送：用于共享展示机，也用于双实例联调时定住传输方向
    pub no_send: bool,
}

/// 数据目录：`CLIPSHARE_HOME` 优先，否则 `~/.clipshare`。
///
/// Windows 上通常没有 `HOME`（Git Bash 里才有），只有 `USERPROFILE`。早先只读 `HOME`、
/// 失败就退回 `"."`，后果是双击启动时数据落在 exe 旁边：换个工作目录启动就成了新设备，
/// 配对关系、设备列表、设置全部重来。这里两个都试，实在没有才退回当前目录。
fn data_dir() -> PathBuf {
    if let Ok(p) = std::env::var("CLIPSHARE_HOME") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let base = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(base).join(".clipshare")
}

impl Config {
    pub fn from_env() -> Self {
        let home = data_dir();
        fs::create_dir_all(&home).ok();
        let device_id = load_or_create_id(&home);
        let name = std::env::var("CLIPSHARE_NAME")
            .unwrap_or_else(|_| format!("device-{}", &device_id[..device_id.len().min(8)]));
        // 端口：环境变量 > 面板上的设置 > 默认 48621。Settings::load 自己会看 CLIPSHARE_PORT，
        // 这里统一走它，避免两处各解析一遍。
        let settings = crate::settings::Settings::load(&home);
        let port = settings.port_or_default();
        let peers = std::env::var("CLIPSHARE_PEERS")
            .map(|s| {
                s.split(',')
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let auto_mb: u64 = std::env::var("CLIPSHARE_AUTO_ACCEPT_MB")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(20);
        let auto_pair = std::env::var("CLIPSHARE_AUTO_PAIR")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let no_send = std::env::var("CLIPSHARE_NO_SEND")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        // 面板上的开关存在 settings.json；环境变量能覆盖，方便脚本里开
        let auto_reconnect = settings.auto_reconnect;
        let offer_timeout_secs = settings.offer_timeout_secs;
        Self {
            home,
            name,
            device_id,
            port,
            peers,
            auto_reconnect,
            offer_timeout_secs,
            auto_accept: auto_mb * 1024 * 1024,
            auto_pair,
            no_send,
        }
    }
}

/// 设备 id 要跨重启稳定，否则每次启动在对端看来都是新设备。
fn load_or_create_id(home: &PathBuf) -> String {
    let p = home.join("device_id");
    if let Ok(s) = fs::read_to_string(&p) {
        let t = s.trim().to_string();
        if !t.is_empty() {
            return t;
        }
    }
    let id = crate::clip::new_id("dev");
    let _ = fs::write(&p, &id);
    id
}

/// 用户对「要不要收这批文件」的回答。
///
/// 四种结果必须分开：超时、被发起方撤回都不能冒充「用户点了拒绝」，
/// 否则界面上会冒出用户根本没做过的操作。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Answer {
    Accept,
    Reject,
    /// 一直没人处理（收件方的计时器到了）
    Timeout,
    /// 发起方撤回了这条提议
    Cancelled,
}

/// 需要用户回答的提问（文件接收、设备配对）都登记在这里。
/// 登记必须发生在弹框之前，否则用户点得快，答案会先于登记到达而丢失。
#[derive(Default)]
pub struct Prompter {
    map: Mutex<HashMap<String, mpsc::Sender<Answer>>>,
}

impl Prompter {
    pub fn register(&self, key: &str) -> mpsc::Receiver<Answer> {
        let (tx, rx) = mpsc::channel();
        self.map.lock().unwrap().insert(key.to_string(), tx);
        rx
    }

    /// 配对码之类只关心「是/否」的提问。返回 false 表示这个 key 已经超时或不存在。
    pub fn answer(&self, key: &str, ok: bool) -> bool {
        let v = if ok { Answer::Accept } else { Answer::Reject };
        self.answer_with(key, v)
    }

    /// 返回 false 表示这个 key 已经回答过（或已超时），调用方据此避免重复动作。
    pub fn answer_with(&self, key: &str, v: Answer) -> bool {
        let tx = self.map.lock().unwrap().remove(key);
        match tx {
            Some(tx) => tx.send(v).is_ok(),
            None => false,
        }
    }

    pub fn forget(&self, key: &str) {
        self.map.lock().unwrap().remove(key);
    }
}

#[derive(Clone)]
enum BlobCtx {
    Image { len: usize },
    Chunk { offer: String, index: usize },
}

/// 图片超过 Noise 单帧上限，必须多帧拼回来，所以要有收集中间态。
struct ImageBuf {
    hash: String,
    width: u32,
    height: u32,
    data: Vec<u8>,
}

/// 已发出、还没等到确认的文件清单。
/// 带时间戳是因为对端可能一直不回答、也可能悄悄掉线，
/// 没有期限的话这条记录会永远挂在内存里。
struct Outbox {
    entries: Vec<(FileEntry, PathBuf)>,
    at: Instant,
}

/// 收端拼装超大清单的中间态：FileOfferHead 之后按序攒 FileOfferPart，
/// 攒够 count 条才交给 on_offer 走正常的弹框流程。按对端分 key，
/// 两个设备同时发大清单互不干扰。
struct OfferAssemble {
    id: String,
    total: u64,
    count: usize,
    entries: Vec<FileEntry>,
}

struct State {
    cfg: Config,
    /// 剪贴板上下文。Wayland/X11 初始化失败时为 None：网络与文件接收仍要能跑，
    /// 不能因为剪贴板不可用就把整个事件循环拖死（那样连接也会被连带掐断）。
    ctx: Option<ClipboardContext>,
    peers: Arc<Peers>,
    /// 用户手动添加过的设备地址（列表展示用；信任关系在 TrustStore 里）
    devices: Arc<Mutex<crate::devices::DeviceStore>>,
    /// 删除设备时要按公钥撤销信任
    trust: Arc<Mutex<crate::crypto::TrustStore>>,
    inbox_root: PathBuf,
    last_hash: Option<String>,
    pending_blob: HashMap<String, BlobCtx>,
    image_buf: HashMap<String, ImageBuf>,
    sinks: HashMap<String, files::FileSink>,
    /// offer id → 对端设备 id。对端断开时要据此把没传完的 sink 放掉
    sink_peer: HashMap<String, String>,
    /// 收件方：已经弹框、还在等用户处理的提议，值是自动拒收的截止时刻。
    offer_at: HashMap<String, Instant>,
    /// 发送方：已发出清单、等对端确认
    outbox: HashMap<String, Outbox>,
    /// 收端：正在拼装的分片清单（对端 id → 状态）
    offer_parts: HashMap<String, OfferAssemble>,
    /// 后台自动重连：每台设备上次尝试的时间（按地址节流，避免狂拨）
    auto_attempted: HashMap<String, Instant>,
    /// 掉线设备的快速重连队列：地址 → 到期时刻（掉线后 3 秒拨）
    reconnect_soon: HashMap<String, Instant>,
    /// 用户手动断开的设备（按设备 id）：不许自动重连打扰，直到重连成功
    no_auto_reconnect: HashSet<String>,
    /// 上一次周期巡检重连的时间
    last_reconnect_sweep: Instant,
    attempted: HashMap<String, Instant>,
    ui: Arc<dyn Ui>,
    prompter: Arc<Prompter>,
    paused: bool,
    /// 最后一次放进剪贴板、且剪贴板可能还引用着的收件条目
    active_clip: Option<String>,
    cache: cache::Policy,
    last_sweep: Instant,
    sweeping: bool,
    /// 上一次兜底轮询剪贴板文本的时间
    last_poll: Instant,
}

/// 排查「剪贴板变了却没同步」时打开：`CLIPSHARE_DEBUG=1`。
/// 默认关，因为正常运行时每个事件都打一行会很吵。
fn debug() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("CLIPSHARE_DEBUG").is_some())
}

fn human_size(v: u64) -> String {
    if v >= 1048576 {
        format!("{:.1} MB", v as f64 / 1048576.0)
    } else if v >= 1024 {
        format!("{:.0} KB", v as f64 / 1024.0)
    } else {
        format!("{v} B")
    }
}

impl State {
    fn is_echo(&self, hash: &str) -> bool {
        self.last_hash.as_deref() == Some(hash)
    }

    /// 启动时把当前剪贴板记为「已知状态」，避免一开就同步一遍旧内容。
    fn prime(&mut self) {
        if let Some(ctx) = self.ctx.as_ref() {
            if let Some(content) = crate::platform::read_current(ctx) {
                self.last_hash = Some(fingerprint(&content));
            }
        }
    }

    /// 把内容写进本机剪贴板；剪贴板不可用时返回错误，由调用方决定提示。
    fn write_clipboard(&self, content: &ClipContent) -> Result<()> {
        match self.ctx.as_ref() {
            Some(ctx) => crate::platform::write_content(ctx, content),
            None => Err(anyhow::anyhow!("剪贴板不可用")),
        }
    }

    fn broadcast(&self, msg: &Msg) {
        for p in self.peers.all() {
            if p.send(msg).is_err() {
                self.peers.remove(&p.id);
            }
        }
    }

    /// 单帧 JSON 的安全预算。Noise 上限 65535-16-1，留一半余量，
    /// 一是给 JSON 转义留空间，二是防止以后有人改结构时踩线。
    const OFFER_BATCH_BUDGET: usize = 30_000;

    /// 发出文件清单。清单小时一帧 `FileOffer`；大目录（几百上千个条目）会把
    /// JSON 撑过 Noise 单帧上限，`Channel::with` 写失败时会 shutdown 连接——
    /// 对端表现为「已断开，没有发出去」。所以超预算时分片成 Head + Part。
    fn broadcast_offer(&self, id: &str, total: u64, entries: Vec<FileEntry>) {
        // 每条按 rel 字节数 ×3 估（含 JSON 转义最坏情形），宁小勿大
        let width = |e: &FileEntry| e.rel.as_bytes().len() * 3 + 64;
        let est: usize = entries.iter().map(|e| width(e)).sum::<usize>() + 128;
        if est <= Self::OFFER_BATCH_BUDGET {
            self.broadcast(&Msg::FileOffer {
                id: id.to_string(),
                total,
                entries,
            });
            return;
        }
        println!(
            "[发出] 清单过大（约 {} 条），分片发送",
            entries.len()
        );
        let count = entries.len();
        self.broadcast(&Msg::FileOfferHead {
            id: id.to_string(),
            total,
            count,
        });
        let mut batch: Vec<FileEntry> = Vec::new();
        let mut size = 256 + id.len();
        for e in entries {
            let w = width(&e);
            if !batch.is_empty() && size + w > Self::OFFER_BATCH_BUDGET {
                self.broadcast(&Msg::FileOfferPart {
                    id: id.to_string(),
                    entries: std::mem::take(&mut batch),
                });
                size = 256 + id.len();
            }
            size += w;
            batch.push(e);
        }
        if !batch.is_empty() {
            self.broadcast(&Msg::FileOfferPart {
                id: id.to_string(),
                entries: batch,
            });
        }
    }

    fn device_addr(&self, id: &str) -> Option<String> {
        let store = self.devices.lock().unwrap();
        store
            .devices
            .iter()
            .find(|d| d.id == id)
            .map(|d| d.addr.clone())
    }

    /// 后台自动重连。两道轮：
    /// 1. 掉线快速重连——已知地址的设备掉线 3 秒后补拨；
    /// 2. 周期巡检——每 10 秒把「已配对、信任、当前不在线」的设备补拨一轮，
    ///    覆盖掉线没被事件通知到、以及对方后开机的情况。
    ///
    /// 只拨信任库里的地址；失败安静处理（对方关机是常态，不弹红字）。
    /// 用户手动断开的设备被 `no_auto_reconnect` 压住，重连成功（PeerUp）后解除。
    fn reconnect_tick(&mut self, net_ctx: &net::NetCtx) {
        if !self.cfg.auto_reconnect {
            return;
        }
        let now = Instant::now();

        let due: Vec<String> = self
            .reconnect_soon
            .iter()
            .filter(|(_, t)| **t <= now)
            .map(|(a, _)| a.clone())
            .collect();
        for addr in due {
            self.reconnect_soon.remove(&addr);
            self.auto_dial(&addr, net_ctx);
        }

        if now.duration_since(self.last_reconnect_sweep) < Duration::from_secs(10) {
            return;
        }
        self.last_reconnect_sweep = now;
        let online: HashSet<String> = self.peers.all().iter().map(|p| p.id.clone()).collect();
        let targets: Vec<String> = {
            let store = self.devices.lock().unwrap();
            let trust = self.trust.lock().unwrap();
            store
                .devices
                .iter()
                .filter(|d| !d.addr.is_empty() && !d.public.is_empty() && trust.is_trusted(&d.public))
                .filter(|d| !online.contains(&d.id) && !self.no_auto_reconnect.contains(&d.id))
                .map(|d| d.addr.clone())
                .collect()
        };
        for addr in targets {
            self.auto_dial(&addr, net_ctx);
        }
    }

    /// 同一地址 30 秒最多拨一次。拨号本身有 4 秒超时，对方真离线时
    /// 每次巡检也就白等一次 TCP connect，不会堆积。
    fn auto_dial(&mut self, addr: &str, net_ctx: &net::NetCtx) {
        let now = Instant::now();
        if let Some(t) = self.auto_attempted.get(addr) {
            if now.duration_since(*t) < Duration::from_secs(30) {
                return;
            }
        }
        self.auto_attempted.insert(addr.to_string(), now);
        println!("[连接] 自动重连 {addr}");
        net::dial_quiet(addr, net_ctx.clone());
    }

    fn push_peers(&self) {
        let list = self
            .peers
            .all()
            .iter()
            .map(|p| crate::ui::PeerInfo {
                id: p.id.clone(),
                name: p.name.clone(),
                short: p
                    .id
                    .chars()
                    .rev()
                    .take(6)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect(),
            })
            .collect();
        self.ui.peers(list);
    }

    /// 面板上的设备列表：手动加过的地址 ∪ 当前在线但没记录过的对端。
    ///
    /// 地址只是「上次连通用过的」，不是自动发现的——没有任何东西会往这里
    /// 偷偷塞一个你没连过的设备。
    fn push_devices(&self) {
        let online: Vec<(String, String)> = self
            .peers
            .all()
            .iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect();

        let mut list: Vec<DeviceInfo> = Vec::new();
        {
            let store = self.devices.lock().unwrap();
            for d in &store.devices {
                let is_online = !d.id.is_empty() && online.iter().any(|(id, _)| *id == d.id);
                list.push(DeviceInfo {
                    name: d.display_name().to_string(),
                    addr: d.addr.clone(),
                    id: d.id.clone(),
                    online: is_online,
                });
            }
        }

        // 对方主动连进来、而本地还没记过地址的设备，也要出现在列表里，
        // 否则会「明明连着却看不到是哪台」。
        for (id, name) in online {
            if !list.iter().any(|d| d.id == id) {
                list.push(DeviceInfo {
                    name,
                    addr: String::new(),
                    id,
                    online: true,
                });
            }
        }
        self.ui.devices(list);
    }

    fn apply_device_op(&mut self, op: DeviceOp) {
        match op {
            DeviceOp::Rename { id, alias } => self.rename_device(&id, &alias),
            DeviceOp::Delete { id } => self.delete_device(&id),
        }
    }

    /// 给设备设本地别名。在线但还没落盘的设备先按 id 建一条再设。
    fn rename_device(&mut self, id: &str, alias: &str) {
        // 先取对端自报名字，避免持 devices 锁时再去锁 peers
        let peer_name = self
            .peers
            .all()
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.clone());
        {
            let mut d = self.devices.lock().unwrap();
            if !d.set_alias(id, alias) {
                if let Some(name) = peer_name {
                    d.upsert("", &name, id, "");
                    d.set_alias(id, alias);
                }
            }
            d.save(&self.cfg.home);
        }
        self.push_devices();
    }

    /// 删除设备：移除记录 + 撤销信任 + 断开在线连接。
    /// 不撤销信任的话，对方再次连入会被 `remember()` 原样加回来，删了等于没删。
    fn delete_device(&mut self, id: &str) {
        let removed = {
            let mut d = self.devices.lock().unwrap();
            let r = d.remove(id);
            d.save(&self.cfg.home);
            r
        };
        // 删除的设备不要再出现在重连相关的名单里（地址要在移除记录前取）
        self.no_auto_reconnect.remove(id);
        if let Some(dev) = &removed {
            self.reconnect_soon.remove(&dev.addr);
        }
        if let Some(dev) = &removed {
            if !dev.public.is_empty() {
                let mut t = self.trust.lock().unwrap();
                if t.remove(&dev.public) {
                    t.save(&self.cfg.home);
                }
            }
        }

        let live: Vec<Arc<Peer>> = self
            .peers
            .all()
            .into_iter()
            .filter(|p| p.id == id)
            .collect();
        let was_online = !live.is_empty();
        for p in live {
            p.channel.close();
            self.peers.remove(&p.id);
        }
        if was_online {
            self.drop_peer_state(id);
        }

        self.push_devices();
        self.push_peers();
        let name = removed
            .as_ref()
            .map(|d| d.display_name().to_string())
            .unwrap_or_else(|| "设备".to_string());
        self.ui.toast(
            "info",
            &format!(
                "已删除「{}」{}",
                name,
                if was_online { "并断开连接" } else { "" }
            ),
        );
    }

    /// 剪贴板变更事件可能比内容就绪更早到：很多应用会先 clear 再写入，
    /// 正好卡在这中间读就会拿到空。短重试几次，避免丢事件。
    fn read_with_retry(&self) -> Option<ClipContent> {
        let ctx = self.ctx.as_ref()?;
        for i in 0..4 {
            if let Some(c) = crate::platform::read_current(ctx) {
                return Some(c);
            }
            if i < 3 {
                thread::sleep(Duration::from_millis(60));
            }
        }
        None
    }

    /// 剪贴板变了，就顺手维护收件箱的计时：
    /// 还引用着我们收下来的文件 → 续期；换成别的内容 → 停表，从这一刻开始算 TTL。
    ///
    /// 这一步必须在「要不要同步」之前做。暂停同步、只收不发的时候剪贴板照样在变，
    /// 漏记的后果是：用户正引用着的文件被当成过期删掉，一粘贴就是「文件不存在」。
    fn track_cache(&mut self, content: &ClipContent) {
        let Some(id) = self.active_clip.clone() else {
            return;
        };
        let dir = self.inbox_root.join(&id);
        match content {
            ClipContent::Files { paths } if cache::references(&dir, paths) => cache::touch(&dir),
            _ => self.active_clip = None,
        }
    }

    /// 对端断开时收了一半的目录不会再增长。把 sink 放掉，让它退化成普通条目按 TTL 过期，
    /// 否则它永远属于「正在接收」，缓存清理不敢碰，磁盘和内存一起泄漏。
    fn drop_peer_state(&mut self, peer_id: &str) {
        let dead: Vec<String> = self
            .sink_peer
            .iter()
            .filter(|(_, p)| p.as_str() == peer_id)
            .map(|(id, _)| id.clone())
            .collect();
        let n = dead.len();
        for id in dead {
            self.sink_peer.remove(&id);
            self.sinks.remove(&id);
            self.offer_at.remove(&id);
            // 唤醒还在等用户确认的线程，但按「撤回」处理：对端都没了，
            // 既不该回 FileReject，也不该弹「已拒绝」——用户什么都没点。
            self.prompter.answer_with(&id, Answer::Cancelled);
            self.ui.offer_done(&id);
        }
        // 没拼完的清单分片一并放掉，否则对端重连后新清单会被旧的半截污染
        self.offer_parts.remove(peer_id);
        if n > 0 {
            println!(
                "[接收] 对端断开，丢弃 {} 个未完成的接收（半截目录交给缓存清理按 TTL 收走）",
                n
            );
        }
    }

    fn on_clipboard_changed(&mut self) {
        let Some(content) = self.read_with_retry() else {
            if debug() {
                println!("[事件] 剪贴板变了，但读不出内容（可能正被清空）");
            }
            return;
        };
        if debug() {
            println!("[事件] 剪贴板变了 → {}", content.kind());
        }
        self.track_cache(&content);

        if self.paused || self.cfg.no_send {
            return;
        }
        match content {
            ClipContent::Text { text } => self.send_text(text),
            ClipContent::Image { png, width, height } => {
                let hash = crate::clip::sha256_hex(&png);
                if self.is_echo(&hash) {
                    return;
                }
                let len = png.len();
                self.last_hash = Some(hash.clone());
                println!("[发出] 图片 {}x{} {} KB", width, height, len / 1024);
                self.ui.history(HistoryItem {
                    id: crate::clip::new_id("h"),
                    kind: "image".into(),
                    dir: "out".into(),
                    title: format!("图片 {width}×{height}"),
                    meta: human_size(len as u64),
                    ts: now_ms(),
                });
                let head = Msg::ImageHead {
                    id: crate::clip::new_id("img"),
                    hash,
                    width,
                    height,
                    len: len as u32,
                };
                for p in self.peers.all() {
                    let (h, data) = (head.clone(), png.clone());
                    let r = p.with(|w| {
                        w.json(&h)?;
                        // 图片可能几十 MB，必须切片，否则超过 Noise 单消息上限
                        for chunk in data.chunks(crate::proto::CHUNK_SIZE) {
                            w.blob(chunk)?;
                        }
                        Ok(())
                    });
                    if r.is_err() {
                        self.peers.remove(&p.id);
                    }
                }
            }
            ClipContent::Files { paths } => {
                let entries = files::collect_entries(&paths);
                if entries.is_empty() {
                    // 复制了文件却什么都没发生，用户最可能的疑问就是「为什么没同步」，
                    // 这里必须留一条线索，否则现场只有静默。
                    println!("[跳过] 剪贴板里的文件读不出来：{}", paths.join(", "));
                    return;
                }
                let triples: Vec<(String, u64, bool)> = entries
                    .iter()
                    .map(|(e, _)| (e.rel.clone(), e.size, e.dir))
                    .collect();
                let hash = crate::clip::files_fingerprint(&triples);
                if self.is_echo(&hash) {
                    return;
                }
                self.last_hash = Some(hash);

                // 上一次还没被确认的清单先撤回：剪贴板已经换成这批文件了，
                // 对方这时候再点「接收」拿到的是一份过期内容。
                self.cancel_pending("又复制了新的文件", "已被新的复制替换");

                let total: u64 = entries.iter().map(|(e, _)| e.size).sum();
                let count = entries.iter().filter(|(e, _)| !e.dir).count();
                let id = crate::clip::new_id("files");
                let online = !self.peers.all().is_empty();
                println!(
                    "[发出] 文件清单 {} 个文件 / {:.1} MB，{}",
                    count,
                    total as f64 / 1048576.0,
                    if online {
                        "等待对端确认（不预取）"
                    } else {
                        "当前没有已连接的设备，只记本地记录"
                    }
                );
                self.ui.history(HistoryItem {
                    // 用清单 id 当记录 id：后面「被替换 / 被拒绝 / 超时」还要回来改这条
                    id: id.clone(),
                    kind: "files".into(),
                    dir: "out".into(),
                    title: format!("{} 个文件", count),
                    meta: format!(
                        "{}，{}",
                        human_size(total),
                        if online {
                            "已发送清单"
                        } else {
                            "没有已连接的设备"
                        }
                    ),
                    ts: now_ms(),
                });
                if !online {
                    // 没有对端时不要把清单挂在 outbox 里：没人会来确认，只会一直占着
                    self.ui
                        .toast("warn", "没有已连接的设备，这批文件没有发出去");
                    return;
                }

                self.outbox.insert(
                    id.clone(),
                    Outbox {
                        entries: entries
                            .iter()
                            .map(|(e, p)| (e.clone(), p.clone()))
                            .collect(),
                        at: Instant::now(),
                    },
                );
                self.ui.offer_sent(crate::ui::Outgoing {
                    id: id.clone(),
                    count,
                    total,
                });
                self.broadcast_offer(&id, total, entries.into_iter().map(|(e, _)| e).collect());
            }
        }
    }

    /// 发送一段文本。`is_echo` 保证同内容只发一次——系统回调与兜底轮询会看到同一个值两次。
    fn send_text(&mut self, text: String) {
        let hash = crate::clip::sha256_hex(text.as_bytes());
        if self.is_echo(&hash) {
            return;
        }
        let bytes = text.len();
        self.last_hash = Some(hash.clone());
        println!("[发出] 文本 {} 字节", bytes);
        self.ui.history(HistoryItem {
            id: crate::clip::new_id("h"),
            kind: "text".into(),
            dir: "out".into(),
            title: preview(&text),
            meta: format!("{} 字符", text.chars().count()),
            ts: now_ms(),
        });
        self.broadcast(&Msg::Text {
            id: crate::clip::new_id("clip"),
            hash,
            text,
        });
    }

    /// 剪贴板监听会漏事件（macOS 上实测：文件变更收到了，紧接着的文本变更却没有回调）。
    /// 每 2 秒补一次「只读文本」的轮询兜底：文本读取很便宜，不碰图片就没有解码开销。
    /// 路径串只在「剪贴板同时还有文件形态」时跳过——那是复制文件时附带的路径文本，
    /// 交给文件那条链处理；只有纯文本时，路径就该当文本发（用户要同步的是文字）。
    fn poll_text(&mut self) {
        if self.paused || self.cfg.no_send {
            return;
        }
        if let Some(ctx) = self.ctx.as_ref() {
            if let Ok(text) = ctx.get_text() {
                if !text.is_empty()
                    && !(crate::platform::looks_like_paths(&text)
                        && crate::platform::files_now(ctx).is_some())
                {
                    self.send_text(text);
                }
            }
        }
    }

    fn on_msg(&mut self, peer: &Arc<Peer>, msg: Msg) {
        match msg {
            Msg::Hello { .. } => {}

            Msg::Text { hash, text, .. } => {
                if self.is_echo(&hash) {
                    return;
                }
                self.last_hash = Some(hash);
                match self.write_clipboard(&ClipContent::Text { text: text.clone() }) {
                    Ok(_) => println!("[收到] 来自 {} 的文本，已放入剪贴板", peer.name),
                    Err(e) => eprintln!("[收到] 写剪贴板失败: {e}"),
                }
                self.ui.history(HistoryItem {
                    id: crate::clip::new_id("h"),
                    kind: "text".into(),
                    dir: "in".into(),
                    title: preview(&text),
                    meta: format!("{} · {} 字符", peer.name, text.chars().count()),
                    ts: now_ms(),
                });
            }

            Msg::ImageHead {
                hash,
                width,
                height,
                len,
                ..
            } => {
                self.pending_blob
                    .insert(peer.id.clone(), BlobCtx::Image { len: len as usize });
                self.image_buf.insert(
                    peer.id.clone(),
                    ImageBuf {
                        hash,
                        width,
                        height,
                        data: Vec::with_capacity(len as usize),
                    },
                );
            }

            Msg::FileOffer { id, total, entries } => {
                self.on_offer(peer, id, entries, total);
            }

            Msg::FileOfferHead { id, total, count } => {
                // 新的大清单分片开始：替换这个对端之前没拼完的半截。
                // count 是对端声称的条目总数，设个上限防恶意值把内存吃爆。
                if count > 1_000_000 {
                    eprintln!("[接收] 清单条目数异常（{}），忽略", count);
                    return;
                }
                self.offer_parts.insert(
                    peer.id.clone(),
                    OfferAssemble {
                        id,
                        total,
                        count,
                        entries: Vec::new(),
                    },
                );
            }

            Msg::FileOfferPart { id, entries } => {
                let done = match self.offer_parts.get_mut(&peer.id) {
                    Some(a) if a.id == id => {
                        a.entries.extend(entries);
                        a.entries.len() >= a.count
                    }
                    _ => {
                        // 没有对应的头、或 id 对不上：协议乱序，丢掉这批
                        eprintln!("[接收] 清单分片没有对应的头，丢弃");
                        false
                    }
                };
                if done {
                    if let Some(a) = self.offer_parts.remove(&peer.id) {
                        self.on_offer(peer, a.id, a.entries, a.total);
                    }
                }
            }

            Msg::FileAccept { id } => {
                self.on_accept(peer, id);
            }

            Msg::FileReject { id } => {
                if self.outbox.remove(&id).is_some() {
                    println!("[发送] {} 拒绝了文件传输", peer.name);
                    self.ui
                        .toast("warn", &format!("{} 拒绝了文件传输", peer.name));
                    self.ui.offer_settled(&id);
                    self.ui.history_note(&id, "对方拒绝");
                }
            }

            Msg::FileCancel { id } => self.on_cancel(&id),
            Msg::FileBegin { id, index, .. } => {
                if let Some(sink) = self.sinks.get_mut(&id) {
                    if let Err(e) = sink.begin_file(index) {
                        eprintln!("[接收] 创建文件失败: {e}");
                    }
                }
                self.pending_blob
                    .insert(peer.id.clone(), BlobCtx::Chunk { offer: id, index });
            }

            Msg::FileEnd { id, index } => {
                if let Some(sink) = self.sinks.get_mut(&id) {
                    sink.end_file(index);
                }
                self.pending_blob.remove(&peer.id);
            }

            Msg::FileDone { id } => {
                self.on_done(&id);
            }
        }
    }

    fn on_blob(&mut self, peer: &Arc<Peer>, bytes: Vec<u8>) {
        let Some(ctx) = self.pending_blob.get(&peer.id).cloned() else {
            return;
        };
        match ctx {
            BlobCtx::Image { len } => {
                let complete = {
                    let Some(buf) = self.image_buf.get_mut(&peer.id) else {
                        return;
                    };
                    buf.data.extend_from_slice(&bytes);
                    buf.data.len() >= len
                };
                if !complete {
                    return;
                }
                self.pending_blob.remove(&peer.id);
                let Some(buf) = self.image_buf.remove(&peer.id) else {
                    return;
                };
                let content = ClipContent::Image {
                    png: buf.data,
                    width: buf.width,
                    height: buf.height,
                };
                self.last_hash = Some(buf.hash.clone());
                match self.write_clipboard(&content) {
                    Ok(_) => println!(
                        "[收到] 来自 {} 的图片 {}x{}，已放入剪贴板",
                        peer.name, buf.width, buf.height
                    ),
                    Err(e) => eprintln!("[收到] 写剪贴板失败: {e}"),
                }
                self.ui.history(HistoryItem {
                    id: crate::clip::new_id("h"),
                    kind: "image".into(),
                    dir: "in".into(),
                    title: format!("图片 {}×{}", buf.width, buf.height),
                    meta: format!("{} · 已放入剪贴板", peer.name),
                    ts: now_ms(),
                });
            }
            BlobCtx::Chunk { offer, index } => {
                if let Some(sink) = self.sinks.get_mut(&offer) {
                    if let Err(e) = sink.write_chunk(index, &bytes) {
                        eprintln!("[接收] 写入失败: {e}");
                    }
                    if sink.received >= sink.next_report {
                        sink.next_report += 4 * 1024 * 1024;
                        self.ui.progress(Progress {
                            id: offer.clone(),
                            dir: "in".into(),
                            done: sink.received,
                            total: sink.total,
                        });
                    }
                }
            }
        }
    }

    fn on_offer(&mut self, peer: &Arc<Peer>, id: String, entries: Vec<FileEntry>, total: u64) {
        if self.sinks.contains_key(&id) {
            return;
        }
        let dir = self.inbox_root.join(&id);
        let sink = match files::FileSink::new(dir, entries.clone(), total) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[接收] 拒绝，路径非法: {e}");
                let _ = peer.send(&Msg::FileReject { id });
                return;
            }
        };
        let count = entries.iter().filter(|e| !e.dir).count();
        self.sinks.insert(id.clone(), sink);
        self.sink_peer.insert(id.clone(), peer.id.clone());

        let auto = self.ui.auto_accept();
        if total <= auto {
            println!(
                "[接收] {} 发来 {} 个文件 / {:.1} MB，小于阈值自动接收",
                peer.name,
                count,
                total as f64 / 1048576.0
            );
            self.ui.toast(
                "info",
                &format!(
                    "正在接收 {} 的 {} 个文件（{}）",
                    peer.name,
                    count,
                    human_size(total)
                ),
            );
            let _ = peer.send(&Msg::FileAccept { id: id.clone() });
            self.ui.progress(Progress {
                id,
                dir: "in".into(),
                done: 0,
                total,
            });
            return;
        }

        // 大文件：弹原生确认框，用户点了才回 FileAccept。
        // 录屏/远程协助时最容易踩的坑，所以提示语里必须点名「现在粘贴会是旧内容」。
        let rx = self.prompter.register(&id);
        let timeout = self.ui.offer_timeout_secs();
        if timeout > 0 {
            self.offer_at
                .insert(id.clone(), Instant::now() + Duration::from_secs(timeout));
        }
        self.ui.offer(OfferInfo {
            id: id.clone(),
            peer: peer.name.clone(),
            peer_id: peer.id.clone(),
            count,
            total,
            entries: entries
                .iter()
                .take(60)
                .map(|e| EntryInfo {
                    rel: e.rel.clone(),
                    size: e.size,
                    dir: e.dir,
                })
                .collect(),
            timeout_secs: timeout,
        });

        let p = peer.clone();
        let ui = self.ui.clone();
        let pr = self.prompter.clone();
        let id2 = id.clone();
        let peer_name = peer.name.clone();
        thread::spawn(move || {
            // 0 = 不自动拒收：一直等到用户处理，或对端撤回/掉线时被唤醒。
            // 否则多给 10 秒宽限：主循环的 expire_offers 会先按 deadline 唤醒；
            // 这里的超时只是兜底。
            let verdict = if timeout == 0 {
                rx.recv().unwrap_or(Answer::Cancelled)
            } else {
                rx.recv_timeout(Duration::from_secs(timeout + 10))
                    .unwrap_or(Answer::Timeout)
            };
            pr.forget(&id2);
            ui.offer_done(&id2);
            match verdict {
                Answer::Accept => {
                    ui.progress(Progress {
                        id: id2.clone(),
                        dir: "in".into(),
                        done: 0,
                        total,
                    });
                    let _ = p.send(&Msg::FileAccept { id: id2 });
                }
                Answer::Reject => {
                    ui.toast("warn", &format!("已拒绝 {} 的文件传输", peer_name));
                    let _ = p.send(&Msg::FileReject { id: id2 });
                }
                Answer::Timeout => {
                    ui.toast(
                        "warn",
                        &format!("{} 发来的文件 {} 秒没处理，已自动拒收", peer_name, timeout),
                    );
                    let _ = p.send(&Msg::FileReject { id: id2 });
                }
                // 对方已经撤回了，这里不能再回 FileReject——那会让发起方以为用户点了拒绝
                Answer::Cancelled => {}
            }
        });
    }

    /// 收到 FileCancel 要按自己的角色分别处理：
    /// - 发送方：对端放弃/超时了，这条清单不会再有人确认，收掉等待中的记录
    /// - 接收方：对端撤回了提议，关掉对应确认框并清掉半截目录
    fn on_cancel(&mut self, id: &str) {
        if self.outbox.remove(id).is_some() {
            self.ui.offer_settled(id);
            self.ui.history_note(id, "对方没有接收");
            self.ui.toast("warn", "对方没有处理这批文件，没有发出去");
            println!("[发送] 对端放弃了这条文件清单（超时或已撤回）");
        }
        // 已经回答过（开始传了）就不再理会：那次传输还是有效的
        if !self.prompter.answer_with(id, Answer::Cancelled) {
            return;
        }
        self.offer_at.remove(id);
        if self.sinks.remove(id).is_some() {
            self.sink_peer.remove(id);
            let dir = self.inbox_root.join(id);
            let _ = fs::remove_dir_all(&dir);
        }
        self.ui.offer_done(id);
        println!("[接收] 对方撤回了这次传输（后来又复制了别的内容），已清理未完成的目录");
    }

    /// 发送方：把还没被确认的清单全部撤回。
    /// 剪贴板的语义是「最后复制的那份有效」，旧清单挂着只会让人点开一个过期确认框。
    fn cancel_pending(&mut self, why: &str, note: &str) {
        if self.outbox.is_empty() {
            return;
        }
        let stale: Vec<String> = self.outbox.drain().map(|(id, _)| id).collect();
        for id in &stale {
            self.broadcast(&Msg::FileCancel { id: id.clone() });
            self.ui.offer_settled(id);
            self.ui.history_note(id, note);
        }
        println!(
            "[发送] {} 条还没确认的文件清单已撤回（{}）",
            stale.len(),
            why
        );
    }

    /// 发送方：等太久或对端已经全掉线，清单不可能再被确认了。
    fn expire_outbox(&mut self) {
        let dead: Vec<String> = self
            .outbox
            .iter()
            .filter(|(_, ob)| ob.at.elapsed() >= Duration::from_secs(180))
            .map(|(id, _)| id.clone())
            .collect();
        let n = dead.len();
        for id in dead {
            self.outbox.remove(&id);
            self.ui.offer_settled(&id);
            self.ui.history_note(&id, "对方 3 分钟没有确认");
        }
        if n > 0 {
            println!("[发送] {} 条文件清单 3 分钟没等到确认，已放弃", n);
            self.ui
                .toast("warn", "对方 3 分钟没有确认，这批文件没有发出去");
        }
        if self.outbox.is_empty() {
            return;
        }
        if self.peers.all().is_empty() {
            self.cancel_pending("对端已断开", "已断开，没有发出去");
        }
    }

    /// 收件方：确认框开太久没人理，按设定倒计时自动拒收。
    fn expire_offers(&mut self) {
        let now = Instant::now();
        let dead: Vec<String> = self
            .offer_at
            .iter()
            .filter(|(_, deadline)| now >= **deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for id in dead {
            self.offer_at.remove(&id);
            if !self.prompter.answer_with(&id, Answer::Timeout) {
                continue;
            }
            if self.sinks.remove(&id).is_some() {
                self.sink_peer.remove(&id);
                let dir = self.inbox_root.join(&id);
                let _ = fs::remove_dir_all(&dir);
            }
            self.ui.offer_done(&id);
            println!("[接收] 提议超时未处理，已自动拒收并清理");
        }
    }

    fn on_accept(&mut self, peer: &Arc<Peer>, id: String) {
        let Some(ob) = self.outbox.remove(&id) else {
            // 我们已经把这条撤回了（对方点「接收」时刚好赶上新的复制）。
            // 得告诉它一声，否则它会守着半截目录等一份永远不来的数据。
            println!("[发送] 收到一个已经被撤回的确认，回送给对端清理");
            let _ = peer.send(&Msg::FileCancel { id });
            return;
        };
        self.ui.offer_settled(&id);
        let entries = ob.entries;
        let total: u64 = entries.iter().map(|(e, _)| e.size).sum();
        println!(
            "[发送] {} 已确认，开始传输 {} 个条目",
            peer.name,
            entries.len()
        );
        let p = peer.clone();
        let id2 = id.clone();
        let ui = self.ui.clone();
        let peer_name = peer.name.clone();
        thread::spawn(move || {
            let mut sent: u64 = 0;
            let mut last_report = 0u64;
            let r = p.with(|fr| {
                for (i, (e, abs)) in entries.iter().enumerate() {
                    fr.json(&Msg::FileBegin {
                        id: id2.clone(),
                        index: i,
                        rel: e.rel.clone(),
                        size: e.size,
                    })?;
                    if !e.dir {
                        let mut f = fs::File::open(abs)?;
                        let mut buf = vec![0u8; crate::proto::CHUNK_SIZE];
                        loop {
                            let n = f.read(&mut buf)?;
                            if n == 0 {
                                break;
                            }
                            fr.blob(&buf[..n])?;
                            sent += n as u64;
                            if sent - last_report >= 4 * 1024 * 1024 {
                                last_report = sent;
                                ui.progress(Progress {
                                    id: id2.clone(),
                                    dir: "out".into(),
                                    done: sent,
                                    total,
                                });
                            }
                        }
                    }
                    fr.json(&Msg::FileEnd {
                        id: id2.clone(),
                        index: i,
                    })?;
                }
                fr.json(&Msg::FileDone { id: id2.clone() })
            });
            match r {
                Ok(_) => {
                    ui.progress(Progress {
                        id: id2.clone(),
                        dir: "out".into(),
                        done: total,
                        total,
                    });
                    ui.toast("ok", &format!("已发送给 {}", peer_name));
                    println!("[发送] 传输完成");
                }
                Err(e) => {
                    ui.toast("err", &format!("发送中断：{e}"));
                    eprintln!("[发送] 传输中断: {e}");
                }
            }
        });
    }

    fn on_done(&mut self, id: &str) {
        let Some(sink) = self.sinks.remove(id) else {
            return;
        };
        self.sink_peer.remove(id);
        let roots = sink.roots();
        let triples: Vec<(String, u64, bool)> = sink
            .entries
            .iter()
            .map(|e| (e.rel.clone(), e.size, e.dir))
            .collect();
        let hash = crate::clip::files_fingerprint(&triples);
        let n = roots.len();
        let count = sink.entries.iter().filter(|e| !e.dir).count();
        let total = sink.total;
        match self.write_clipboard(&ClipContent::Files { paths: roots }) {
            Ok(_) => {
                // 先记哈希再交给主循环，自己写进去的这次变更会被识别为回显
                self.last_hash = Some(hash);
                // 这份目录现在被剪贴板引用着，清理器不能碰；Timer 也从这一刻起算
                self.active_clip = Some(id.to_string());
                cache::touch(&self.inbox_root.join(id));
                println!(
                    "\n[接收] 完成，{} 个顶层文件已复制到剪贴板，现在可以任意位置粘贴",
                    n
                );
            }
            Err(e) => eprintln!("[接收] 写入剪贴板失败: {e}"),
        }
        self.ui.progress(Progress {
            id: id.to_string(),
            dir: "in".into(),
            done: total,
            total,
        });
        self.ui.history(HistoryItem {
            id: crate::clip::new_id("h"),
            kind: "files".into(),
            dir: "in".into(),
            title: format!("{count} 个文件"),
            meta: format!("{} · 已放入剪贴板", human_size(total)),
            ts: now_ms(),
        });
        self.ui
            .toast("ok", &format!("{} 个文件已复制到剪贴板，可直接粘贴", count));
    }
}

fn preview(text: &str) -> String {
    let one_line: String = text
        .trim()
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .take(90)
        .collect();
    let trimmed = one_line.trim();
    if trimmed.is_empty() {
        "(空白文本)".to_string()
    } else if text.chars().count() > 90 {
        format!("{trimmed}…")
    } else {
        trimmed.to_string()
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn fingerprint(content: &ClipContent) -> String {
    match content {
        ClipContent::Text { text } => crate::clip::sha256_hex(text.as_bytes()),
        ClipContent::Image { png, .. } => crate::clip::sha256_hex(png),
        ClipContent::Files { paths } => {
            let entries = files::collect_entries(paths);
            let triples: Vec<(String, u64, bool)> = entries
                .iter()
                .map(|(e, _)| (e.rel.clone(), e.size, e.dir))
                .collect();
            crate::clip::files_fingerprint(&triples)
        }
    }
}

/// 绑定监听端口，占用时先等一会儿再试。
///
/// 「刚退出又立刻双击启动」是最常见的占用来源：上一个进程还在收尾，端口没放开。
/// 这里等 2 秒左右（8 次 × 250ms）基本都能等到，比直接甩个随机端口好。
fn bind_listener(port: u16) -> std::io::Result<TcpListener> {
    let mut last = None;
    for _ in 0..8 {
        match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => return Ok(l),
            Err(e) => {
                last = Some(e);
                thread::sleep(Duration::from_millis(250));
            }
        }
    }
    Err(last.expect("循环至少跑一次"))
}

/// 启动引擎：网络监听、发现、剪贴板监听、主循环。
/// 只有这里需要 `&mut`，之后全在独立线程里跑，GUI 主线程不受影响。
pub fn start(cfg: Config, ui: Arc<dyn Ui>, prompter: Arc<Prompter>) -> Result<()> {
    let inbox_root = cfg.home.join("inbox");
    fs::create_dir_all(&inbox_root)?;

    let peers = Peers::new();
    let (tx, rx) = mpsc::channel::<Event>();
    // 引擎线程自己发事件（清理结果）用
    let state_tx = tx.clone();

    let identity = Arc::new(crate::crypto::Identity::load_or_create(&cfg.home)?);
    let trust = Arc::new(Mutex::new(crate::crypto::TrustStore::load(&cfg.home)));
    let devices = Arc::new(Mutex::new(crate::devices::DeviceStore::load(&cfg.home)));
    let public = crate::crypto::hex_encode(&identity.public);
    let trusted = trust.lock().unwrap().peers.len();

    // 固定端口：对方只填 IP 时要用它补全。被占用时先重试几秒——最常见的情况
    // 是「刚退出又双击启动」，上一个进程还没把端口放开；真占了就退回随机端口，
    // 并在面板上把实际端口和该改哪儿都写清楚。
    let listener = match bind_listener(cfg.port) {
        Ok(l) => l,
        Err(e) => {
            let fallback = TcpListener::bind("0.0.0.0:0")?;
            let actual = fallback.local_addr()?.port();
            ui.toast(
                "warn",
                &format!(
                    "端口 {} 被占用（{e}），暂时用 {actual}；到「监听端口」里换一个再重启",
                    cfg.port
                ),
            );
            fallback
        }
    };
    let tcp_port = listener.local_addr()?.port();

    let net_ctx = net::NetCtx {
        identity,
        trust: trust.clone(),
        devices: devices.clone(),
        ui: ui.clone(),
        home: cfg.home.clone(),
        my_id: cfg.device_id.clone(),
        my_name: cfg.name.clone(),
        auto_pair: cfg.auto_pair,
        port: tcp_port,
        default_port: cfg.port,
        peers: peers.clone(),
        tx: tx.clone(),
        quiet: false,
    };

    ui.state(StateInfo {
        name: cfg.name.clone(),
        id: cfg.device_id.clone(),
        public,
        port: tcp_port,
        default_port: cfg.port,
        endpoint: net::local_endpoint(tcp_port),
        auto_accept_mb: ui.auto_accept() / 1048576,
        auto_reconnect: cfg.auto_reconnect,
        offer_timeout_secs: ui.offer_timeout_secs(),
        paused: ui.paused(),
        trusted,
        home: cfg.home.display().to_string(),
    });

    net::accept_loop(listener, net_ctx.clone())?;
    // 没有局域网自动发现：只在显式给了地址时才拨号（脚本、联调），
    // 正常使用是用户在面板里点「连接」。
    for spec in &cfg.peers {
        net::dial(spec, net_ctx.clone());
    }

    // 启动时自动重连（默认关）。
    //
    // 只拨「上次连过、公钥还在信任库里」的地址：没有配对过就什么都不会发生，
    // 所以这条路不会让陌生设备在用户不知情时连进来。失败按安静模式处理——
    // 对方没开机是常态，启动就甩一排红色错误只会让人以为软件坏了。
    if cfg.auto_reconnect {
        let targets: Vec<String> = {
            let store = devices.lock().unwrap();
            let trust = trust.lock().unwrap();
            store.reconnect_targets(|public| trust.is_trusted(public))
        };
        let targets: Vec<String> = targets
            .into_iter()
            .filter(|addr| !cfg.peers.iter().any(|p| p == addr))
            .collect();
        if !targets.is_empty() {
            println!(
                "[连接] 自动重连 {} 台已配对设备：{}",
                targets.len(),
                targets.join(", ")
            );
            ui.toast("info", &format!("正在重连 {} 台已配对设备", targets.len()));
        }
        for addr in targets {
            net::dial_quiet(&addr, net_ctx.clone());
        }
    }

    // 先建剪贴板上下文。Wayland/X11 拿不到时降级为「无剪贴板」，但网络、
    // 文件接收、界面都要继续工作——绝不能让剪贴板问题把整个引擎线程带走。
    let ctx = match crate::platform::new_ctx() {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("[剪贴板] 初始化失败，进入无剪贴板模式：{e}");
            ui.toast("err", &format!("剪贴板不可用，暂时无法同步：{e}"));
            None
        }
    };

    let (clip_tx, clip_rx) = mpsc::channel::<()>();
    // 没有剪贴板上下文时不要起监听器：clipboard-rs 的 X11 watcher 会在没有
    // DISPLAY 的后台线程里 panic。ctx 为 None 时 clip_tx 随之丢弃，bridge 立刻结束。
    if ctx.is_some() {
        if let Err(e) = crate::platform::spawn_watcher(clip_tx) {
            eprintln!("[剪贴板] 监听启动失败，降级为轮询：{e}");
            ui.toast("err", &format!("剪贴板监听不可用：{e}"));
        }
    }
    let bridge = tx.clone();
    thread::spawn(move || {
        for _ in clip_rx {
            if bridge.send(Event::ClipboardChanged).is_err() {
                break;
            }
        }
    });

    thread::spawn(move || {
        let mut state = State {
            cfg,
            ctx,
            peers,
            devices,
            trust,
            inbox_root,
            last_hash: None,
            pending_blob: HashMap::new(),
            image_buf: HashMap::new(),
            sinks: HashMap::new(),
            sink_peer: HashMap::new(),
            offer_at: HashMap::new(),
            outbox: HashMap::new(),
            offer_parts: HashMap::new(),
            auto_attempted: HashMap::new(),
            reconnect_soon: HashMap::new(),
            no_auto_reconnect: HashSet::new(),
            last_reconnect_sweep: Instant::now(),
            attempted: HashMap::new(),
            ui: ui.clone(),
            prompter,
            paused: false,
            active_clip: None,
            cache: cache::Policy::from_env(),
            last_sweep: Instant::now(),
            sweeping: false,
            last_poll: Instant::now(),
        };
        state.prime();
        // 面板一打开就能看到上次加过的设备，不用等连上谁
        state.push_devices();
        // 先把上次运行留下的占用报上去，面板一打开就有数字
        let st = cache::stats(&state.inbox_root);
        state.ui.cache(CacheInfo {
            entries: st.entries,
            bytes: st.bytes,
            removed: 0,
            freed: 0,
        });
        println!("就绪，复制任意文本/图片/文件试试\n");

        // 用 recv_timeout 而不是 for..in，才能在暂停恢复时补一次 prime
        loop {
            match rx.recv_timeout(Duration::from_millis(400)) {
                Ok(ev) => match ev {
                    Event::ClipboardChanged => state.on_clipboard_changed(),

                    Event::Connecting(addr) => {
                        println!("[连接] 正在连接 {}", addr);
                        state.ui.toast("info", &format!("正在连接 {addr}…"));
                    }

                    Event::ConnectFailed { addr, why, quiet } => {
                        println!("[连接] {} 失败：{}", addr, why);
                        // 自动重连失败只写日志：对方关机、还没连上网都很常见
                        if !quiet {
                            state.ui.toast("err", &format!("连不上 {addr}：{why}"));
                        }
                    }

                    Event::PeerUp(id, name) => {
                        println!("[连接] {} ({})", name, id);
                        // 重连成功：解除手动断开的抑制，清掉未到期的补拨排队
                        state.no_auto_reconnect.remove(&id);
                        if let Some(addr) = state.device_addr(&id) {
                            state.reconnect_soon.remove(&addr);
                        }
                        state.ui.toast("info", &format!("已连接 {}", name));
                        state.push_peers();
                        state.push_devices();
                    }

                    Event::PeerDown(id) => {
                        println!("[断开] {}", id);
                        state.drop_peer_state(&id);
                        state.expire_outbox();
                        // 信任过的设备掉线：3 秒后自动补拨。用户手动断开的
                        // 已经在 no_auto_reconnect 里，不会进这个队列。
                        if !state.no_auto_reconnect.contains(&id) {
                            if let Some(addr) = state.device_addr(&id) {
                                if !addr.is_empty() {
                                    state.reconnect_soon
                                        .insert(addr, Instant::now() + Duration::from_secs(3));
                                }
                            }
                        }
                        state.push_peers();
                        state.push_devices();
                    }

                    Event::PeerMsg(peer, msg) => state.on_msg(&peer, msg),

                    Event::Blob(peer, bytes) => state.on_blob(&peer, bytes),

                    Event::CacheSwept(r) => {
                        state.sweeping = false;
                        if r.removed > 0 {
                            println!(
                                "[缓存] 清理 {} 项，释放 {}（剩余 {} 项 / {}）",
                                r.removed,
                                cache::human(r.freed),
                                r.after.entries,
                                cache::human(r.after.bytes)
                            );
                        }
                        // 手动清理一定给反馈；自动清理只在大额释放时提示，
                        // 否则每 5 分钟弹一条通知会烦死人
                        if r.force {
                            let msg = if r.removed == 0 {
                                "没有可清理的缓存".to_string()
                            } else {
                                format!("已清理 {} 项，释放 {}", r.removed, cache::human(r.freed))
                            };
                            state.ui.toast("ok", &msg);
                        } else if r.freed >= 50 * 1024 * 1024 {
                            state.ui.toast(
                                "info",
                                &format!(
                                    "已清理缓存 {} 项，释放 {}",
                                    r.removed,
                                    cache::human(r.freed)
                                ),
                            );
                        }
                        state.ui.cache(CacheInfo {
                            entries: r.after.entries,
                            bytes: r.after.bytes,
                            removed: r.removed,
                            freed: r.freed,
                        });
                    }
                },
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // 后台自动重连巡检：掉线补拨 + 周期巡检已配对设备
                    state.reconnect_tick(&net_ctx);

                    // 用户在面板里点了「连接」：统一在这里发起，同一地址 5 秒内只拨一次，
                    // 免得连点弹出好几个配对框。
                    for spec in state.ui.take_connect_requests() {
                        let now = Instant::now();
                        if let Some(t) = state.attempted.get(&spec) {
                            if now.duration_since(*t) < Duration::from_secs(5) {
                                continue;
                            }
                        }
                        state.attempted.insert(spec.clone(), now);
                        net::dial(&spec, net_ctx.clone());
                    }

                    // 面板上点了「断开」：shutdown 那条 TCP。会话线程的 recv 立刻
                    // 返回错误 → 自己从 peers 摘掉并发 PeerDown，界面随之变回「未连接」。
                    // 这里不直接 remove，否则那一步会和 PeerDown 里的清理撞在一起。
                    for id in state.ui.take_disconnect_requests() {
                        // 手动断开不许自动重连打扰：登记进抑制名单，
                        // 直到这条连接重新建立（PeerUp）才解除。
                        state.no_auto_reconnect.insert(id.clone());
                        let hit = state
                            .peers
                            .all()
                            .into_iter()
                            .find(|p| p.id == id);
                        match hit {
                            Some(p) => {
                                p.channel.close();
                                println!("[断开] 用户主动断开了 {}", p.name);
                                state.ui.toast("info", &format!("已断开 {}", p.name));
                            }
                            None => println!("[断开] {} 不在线，忽略", id),
                        }
                    }

                    // 面板上点了「取消发送」：撤回清单，对方那边的确认框会跟着关掉
                    for id in state.ui.take_cancel_requests() {
                        if state.outbox.remove(&id).is_some() {
                            state.broadcast(&Msg::FileCancel { id: id.clone() });
                            state.ui.offer_settled(&id);
                            state.ui.history_note(&id, "已取消发送");
                            state.ui.toast("info", "已取消发送");
                            println!("[发送] 用户取消了这条文件清单");
                        }
                    }
                    // 面板上对设备改名 / 删除
                    for op in state.ui.take_device_ops() {
                        state.apply_device_op(op);
                    }

                    state.expire_outbox();
                    state.expire_offers();

                    let p = state.ui.paused();
                    if state.paused && !p {
                        // 恢复同步时把当前剪贴板当作基线，否则会立刻把暂停期间的旧内容推出去
                        state.paused = false;
                        state.prime();
                        state.ui.toast("info", "已恢复同步");
                    } else if !state.paused && p {
                        state.paused = true;
                        state.ui.toast("warn", "已暂停同步");
                    }

                    // 监听漏事件的兜底：只在没收到回调时才有意义，所以按 2 秒节流
                    let now = Instant::now();
                    if now.duration_since(state.last_poll) >= Duration::from_secs(2) {
                        state.last_poll = now;
                        state.poll_text();
                    }

                    // 清理放到独立线程：扫几万个文件也不该让主循环卡住。
                    // 保护信息在这一刻取快照，正在收的 sink 和剪贴板当前引用都不会被删。
                    let force = state.ui.take_clean_request();
                    if !state.sweeping
                        && (force || state.last_sweep.elapsed() >= state.cache.interval)
                    {
                        state.last_sweep = Instant::now();
                        state.sweeping = true;
                        let inbox = state.inbox_root.clone();
                        let policy = state.cache.clone();
                        let protected: HashSet<String> = state.sinks.keys().cloned().collect();
                        let clip_paths = state
                            .ctx
                            .as_ref()
                            .map(|c| crate::platform::read_files(c))
                            .unwrap_or_default();
                        let tx2 = state_tx.clone();
                        thread::spawn(move || {
                            let r = cache::sweep(
                                &inbox,
                                &policy,
                                &protected,
                                &clip_paths,
                                force,
                                false,
                            );
                            let _ = tx2.send(Event::CacheSwept(r));
                        });
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    Ok(())
}

/// 让 `--headless` 之类的调用方保持进程存活。
pub fn block_forever() {
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompter_keeps_cancel_distinct_from_reject() {
        let p = Prompter::default();
        let rx = p.register("files-1");
        assert!(p.answer_with("files-1", Answer::Cancelled));
        assert_eq!(rx.recv().unwrap(), Answer::Cancelled);
        // 同一个 key 只能回答一次，否则「撤回」和用户随后的点击会打架
        assert!(!p.answer_with("files-1", Answer::Accept));
    }

    #[test]
    fn prompter_bool_answer_maps_to_accept_or_reject() {
        let p = Prompter::default();
        let rx = p.register("pair-1");
        assert!(p.answer("pair-1", true));
        assert_eq!(rx.recv().unwrap(), Answer::Accept);
    }

    #[test]
    fn prompter_forget_drops_waiter() {
        let p = Prompter::default();
        let _rx = p.register("files-2");
        p.forget("files-2");
        assert!(!p.answer_with("files-2", Answer::Timeout));
    }
}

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
    CacheInfo, DeviceInfo, EntryInfo, HistoryItem, OfferInfo, Progress, StateInfo, Ui,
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
    /// 监听端口。对方只填 IP 时用它去连，所以必须固定。
    pub port: u16,
    /// 启动时主动连接的地址（脚本 / 联调用；界面上是用户自己点）
    pub peers: Vec<String>,
    /// 启动时自动重连已配对过的设备（面板上的开关，存在 settings.json 里）
    pub auto_reconnect: bool,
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
        let port = std::env::var("CLIPSHARE_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(48621);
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
        let auto_reconnect = crate::settings::Settings::load(&home).auto_reconnect;
        Self {
            home,
            name,
            device_id,
            port,
            peers,
            auto_reconnect,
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

/// 需要用户回答的提问（文件接收、设备配对）都登记在这里。
/// 登记必须发生在弹框之前，否则用户点得快，答案会先于登记到达而丢失。
#[derive(Default)]
pub struct Prompter {
    map: Mutex<HashMap<String, mpsc::Sender<bool>>>,
}

impl Prompter {
    pub fn register(&self, key: &str) -> mpsc::Receiver<bool> {
        let (tx, rx) = mpsc::channel();
        self.map.lock().unwrap().insert(key.to_string(), tx);
        rx
    }

    /// 返回 false 表示这个 key 已经超时或不存在（避免重复回答）。
    pub fn answer(&self, key: &str, ok: bool) -> bool {
        let tx = self.map.lock().unwrap().remove(key);
        match tx {
            Some(tx) => tx.send(ok).is_ok(),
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

struct State {
    cfg: Config,
    ctx: ClipboardContext,
    peers: Arc<Peers>,
    /// 用户手动添加过的设备地址（列表展示用；信任关系在 TrustStore 里）
    devices: Arc<Mutex<crate::devices::DeviceStore>>,
    inbox_root: PathBuf,
    last_hash: Option<String>,
    pending_blob: HashMap<String, BlobCtx>,
    image_buf: HashMap<String, ImageBuf>,
    sinks: HashMap<String, files::FileSink>,
    /// offer id → 对端设备 id。对端断开时要据此把没传完的 sink 放掉
    sink_peer: HashMap<String, String>,
    outbox: HashMap<String, Vec<(FileEntry, PathBuf)>>,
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
        if let Some(content) = crate::platform::read_current(&self.ctx) {
            self.last_hash = Some(fingerprint(&content));
        }
    }

    fn broadcast(&self, msg: &Msg) {
        for p in self.peers.all() {
            if p.send(msg).is_err() {
                self.peers.remove(&p.id);
            }
        }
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
                    name: d.name.clone(),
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

    /// 剪贴板变更事件可能比内容就绪更早到：很多应用会先 clear 再写入，
    /// 正好卡在这中间读就会拿到空。短重试几次，避免丢事件。
    fn read_with_retry(&self) -> Option<ClipContent> {
        for i in 0..4 {
            if let Some(c) = crate::platform::read_current(&self.ctx) {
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
            // 唤醒还在等用户确认的线程，它会自己回 FileReject
            self.prompter.answer(&id, false);
            self.ui.offer_done(&id);
        }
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

                let total: u64 = entries.iter().map(|(e, _)| e.size).sum();
                let count = entries.iter().filter(|(e, _)| !e.dir).count();
                let id = crate::clip::new_id("files");
                println!(
                    "[发出] 文件清单 {} 个文件 / {:.1} MB，等待对端确认（不预取）",
                    count,
                    total as f64 / 1048576.0
                );
                self.ui.history(HistoryItem {
                    id: crate::clip::new_id("h"),
                    kind: "files".into(),
                    dir: "out".into(),
                    title: format!("{} 个文件", count),
                    meta: format!("{}，已发送清单", human_size(total)),
                    ts: now_ms(),
                });

                self.outbox.insert(
                    id.clone(),
                    entries
                        .iter()
                        .map(|(e, p)| (e.clone(), p.clone()))
                        .collect(),
                );
                self.broadcast(&Msg::FileOffer {
                    id,
                    total,
                    entries: entries.into_iter().map(|(e, _)| e).collect(),
                });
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
    /// 路径串跳过——那是复制文件时剪贴板里的兜底形态，交给文件那条链处理。
    fn poll_text(&mut self) {
        if self.paused || self.cfg.no_send {
            return;
        }
        if let Ok(text) = self.ctx.get_text() {
            if !text.is_empty() && !crate::platform::looks_like_paths(&text) {
                self.send_text(text);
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
                match crate::platform::write_content(
                    &self.ctx,
                    &ClipContent::Text { text: text.clone() },
                ) {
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

            Msg::FileAccept { id } => {
                self.on_accept(peer, id);
            }

            Msg::FileReject { id } => {
                if self.outbox.remove(&id).is_some() {
                    println!("[发送] {} 拒绝了文件传输", peer.name);
                    self.ui
                        .toast("warn", &format!("{} 拒绝了文件传输", peer.name));
                    self.ui.offer_done(&id);
                }
            }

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
                match crate::platform::write_content(&self.ctx, &content) {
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
        });

        let p = peer.clone();
        let ui = self.ui.clone();
        let pr = self.prompter.clone();
        let id2 = id.clone();
        let peer_name = peer.name.clone();
        thread::spawn(move || {
            let ok = rx.recv_timeout(Duration::from_secs(180)).unwrap_or(false);
            pr.forget(&id2);
            ui.offer_done(&id2);
            let msg = if ok {
                ui.progress(Progress {
                    id: id2.clone(),
                    dir: "in".into(),
                    done: 0,
                    total,
                });
                Msg::FileAccept { id: id2.clone() }
            } else {
                ui.toast("warn", &format!("已拒绝 {} 的文件传输", peer_name));
                Msg::FileReject { id: id2.clone() }
            };
            let _ = p.send(&msg);
        });
    }

    fn on_accept(&mut self, peer: &Arc<Peer>, id: String) {
        let Some(entries) = self.outbox.remove(&id) else {
            return;
        };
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
        match crate::platform::write_content(&self.ctx, &ClipContent::Files { paths: roots }) {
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

    // 固定端口：对方只填 IP 时要用它补全。被占用（比如上一次没退干净）时
    // 退回随机端口——此时只有「别人填 ip:port」能连进来，界面上会把实际端口显示出来。
    let listener = match TcpListener::bind(("0.0.0.0", cfg.port)) {
        Ok(l) => l,
        Err(e) => {
            ui.toast(
                "warn",
                &format!(
                    "端口 {} 用不了（{e}），改用随机端口，需要对方填 地址:端口",
                    cfg.port
                ),
            );
            TcpListener::bind("0.0.0.0:0")?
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
        peers: peers.clone(),
        tx: tx.clone(),
    };

    ui.state(StateInfo {
        name: cfg.name.clone(),
        id: cfg.device_id.clone(),
        public,
        port: tcp_port,
        endpoint: net::local_endpoint(tcp_port),
        auto_accept_mb: ui.auto_accept() / 1048576,
        auto_reconnect: cfg.auto_reconnect,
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

    let (clip_tx, clip_rx) = mpsc::channel::<()>();
    crate::platform::spawn_watcher(clip_tx)?;
    let bridge = tx.clone();
    thread::spawn(move || {
        for _ in clip_rx {
            if bridge.send(Event::ClipboardChanged).is_err() {
                break;
            }
        }
    });

    thread::spawn(move || {
        let ctx = match crate::platform::new_ctx() {
            Ok(c) => c,
            Err(e) => {
                ui.toast("err", &format!("剪贴板不可用：{e}"));
                return;
            }
        };
        let mut state = State {
            cfg,
            ctx,
            peers,
            devices,
            inbox_root,
            last_hash: None,
            pending_blob: HashMap::new(),
            image_buf: HashMap::new(),
            sinks: HashMap::new(),
            sink_peer: HashMap::new(),
            outbox: HashMap::new(),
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
                        state.ui.toast("info", &format!("已连接 {}", name));
                        state.push_peers();
                        state.push_devices();
                    }

                    Event::PeerDown(id) => {
                        println!("[断开] {}", id);
                        state.drop_peer_state(&id);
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
                        let clip_paths = crate::platform::read_files(&state.ctx);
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

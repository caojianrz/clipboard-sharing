use crate::channel::{Channel, Writer};
use crate::crypto::{self, Identity, TrustStore};
use crate::devices::DeviceStore;
use crate::engine::Event;
use crate::proto::{Msg, KIND_JSON};
use crate::ui::Ui;

use anyhow::{anyhow, bail, Result};
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub struct Peer {
    pub id: String,
    pub name: String,
    pub channel: Arc<Channel>,
}

impl Peer {
    pub fn send(&self, msg: &Msg) -> io::Result<()> {
        self.channel.send(msg)
    }

    pub fn with<F>(&self, f: F) -> io::Result<()>
    where
        F: FnOnce(&mut Writer<'_>) -> io::Result<()>,
    {
        self.channel.with(f)
    }
}

pub struct Peers {
    list: Mutex<Vec<Arc<Peer>>>,
}

impl Peers {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            list: Mutex::new(Vec::new()),
        })
    }

    /// 返回 false 表示同一设备已有连接（双方同时拨号会产生两条，只留第一条）。
    pub fn add(&self, p: Arc<Peer>) -> bool {
        let mut list = self.list.lock().unwrap();
        if list.iter().any(|x| x.id == p.id) {
            return false;
        }
        list.push(p);
        true
    }

    pub fn remove(&self, id: &str) {
        self.list.lock().unwrap().retain(|p| p.id != id);
    }

    pub fn all(&self) -> Vec<Arc<Peer>> {
        self.list.lock().unwrap().clone()
    }
}

#[derive(Clone)]
pub struct NetCtx {
    pub identity: Arc<Identity>,
    pub trust: Arc<Mutex<TrustStore>>,
    pub devices: Arc<Mutex<DeviceStore>>,
    pub ui: Arc<dyn Ui>,
    pub home: PathBuf,
    pub my_id: String,
    pub my_name: String,
    pub auto_pair: bool,
    /// 监听端口。用户只填 IP 时用它补全；对方改过端口就得写 host:port。
    pub port: u16,
    pub peers: Arc<Peers>,
    pub tx: Sender<Event>,
}

/// 本机在局域网里的地址，用来提示用户「让对方填这个」。
///
/// 用 UDP `connect` 让内核挑出口网卡：不会真的发包，断网时也能拿到地址。
/// 拿不到就退回回环地址——只在本机双实例联调时有用。
pub fn local_endpoint(port: u16) -> String {
    let ip = UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("192.0.2.1:9")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string());
    format!("{ip}:{port}")
}

/// `host`、`host:port`、`1.2.3.4:6000` 都能吃。没写端口就用本机监听端口。
///
/// 故意不支持 IPv6 的 `[::1]:port` 写法：局域网剪贴板场景几乎用不到，
/// 而按冒号切分对 IPv6 有歧义，宁可明确拒绝也不要猜错。
pub fn parse_endpoint(spec: &str, default_port: u16) -> Result<SocketAddr> {
    let spec = spec.trim();
    if spec.is_empty() {
        bail!("地址不能为空");
    }
    if spec.contains('[') {
        bail!("暂不支持 IPv6 字面量，请填 IPv4 或主机名");
    }
    let (host, port) = match spec.rsplit_once(':') {
        Some((h, p))
            if !h.contains(':') && !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) =>
        {
            (h, p.parse::<u16>()?)
        }
        _ => (spec, default_port),
    };
    if host.is_empty() {
        bail!("地址不能为空");
    }
    (host, port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| anyhow!("解析不到地址：{host}"))
}

fn remember(ctx: &NetCtx, addr: &str, name: &str, id: &str, public: &str) {
    let mut d = ctx.devices.lock().unwrap();
    d.upsert(addr, name, id, public);
    d.save(&ctx.home);
}

/// 决定这次连接放不放行。
///
/// - 公钥已在信任库里：直接放行，不再打扰用户（重连不该每次都弹框）
/// - 新设备：
///   - 主动拨号的一方 **输入** 对端屏幕上显示的 6 位配对码
///   - 被连入的一方 **显示** 配对码，由用户点允许
///
/// 配对码由 Noise 握手哈希导出，中间人存在时两端算出的码必然不同，
/// 所以「读到的是对端屏幕上的码」这件事本身就是对中间人的检测。
fn verify(
    ctx: &NetCtx,
    public: &[u8],
    name: &str,
    id: &str,
    sas: &str,
    addr: &str,
    initiator: bool,
) -> bool {
    let hex = crypto::hex_encode(public);

    if ctx.trust.lock().unwrap().is_trusted(&hex) {
        remember(ctx, addr, name, id, &hex);
        return true;
    }

    if ctx.auto_pair {
        {
            let mut t = ctx.trust.lock().unwrap();
            t.insert(&hex, name, sas);
            t.save(&ctx.home);
        }
        remember(ctx, addr, name, id, &hex);
        println!("[配对] 自动接受（开发模式） 配对码 {}", sas);
        ctx.ui
            .toast("warn", &format!("已自动信任「{}」（开发模式）", name));
        return true;
    }

    let ok = if initiator {
        ctx.ui.ask_pair_code(name, addr, sas)
    } else {
        ctx.ui.confirm_pair(name, addr, sas)
    };

    if !ok {
        println!("[配对] 已拒绝「{}」({})", name, addr);
        ctx.ui.toast("warn", &format!("已拒绝「{}」的连接", name));
        return false;
    }

    {
        let mut t = ctx.trust.lock().unwrap();
        t.insert(&hex, name, sas);
        t.save(&ctx.home);
    }
    remember(ctx, addr, name, id, &hex);
    println!("[配对] 已信任「{}」 配对码 {}", name, sas);
    ctx.ui.toast("ok", &format!("已信任「{}」", name));
    true
}

fn start_session(stream: TcpStream, ctx: NetCtx, initiator: bool) {
    let remote = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "?".to_string());

    let (channel, remote_public, sas) = match Channel::establish(stream, &ctx.identity, initiator) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[安全] 与 {} 握手失败: {e}", remote);
            let _ = ctx.tx.send(Event::ConnectFailed {
                addr: remote,
                why: format!("握手失败：{e}"),
                quiet: false,
            });
            return;
        }
    };
    let channel = Arc::new(channel);

    let hello = Msg::Hello {
        device_id: ctx.my_id.clone(),
        device_name: ctx.my_name.clone(),
    };
    if channel.send(&hello).is_err() {
        return;
    }

    // 先拿对端身份（名称要显示在配对提示里），再做信任判断
    let (peer_id, peer_name) = loop {
        match channel.recv() {
            Ok((KIND_JSON, body)) => match serde_json::from_slice::<Msg>(&body) {
                Ok(Msg::Hello {
                    device_id,
                    device_name,
                }) => break (device_id, device_name),
                _ => continue,
            },
            Ok(_) => continue,
            Err(_) => return,
        }
    };

    if !verify(
        &ctx,
        &remote_public,
        &peer_name,
        &peer_id,
        &sas,
        &remote,
        initiator,
    ) {
        channel.close();
        return;
    }

    let peer = Arc::new(Peer {
        id: peer_id.clone(),
        name: peer_name.clone(),
        channel: channel.clone(),
    });
    if !ctx.peers.add(peer.clone()) {
        channel.close();
        return;
    }
    let _ = ctx
        .tx
        .send(Event::PeerUp(peer.id.clone(), peer.name.clone()));

    let peers = ctx.peers.clone();
    let tx = ctx.tx.clone();
    let id = peer.id.clone();
    thread::spawn(move || {
        loop {
            match channel.recv() {
                Ok((KIND_JSON, body)) => match serde_json::from_slice::<Msg>(&body) {
                    Ok(msg) => {
                        if tx.send(Event::PeerMsg(peer.clone(), msg)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok((_, body)) => {
                    if tx.send(Event::Blob(peer.clone(), body)).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        peers.remove(&id);
        let _ = tx.send(Event::PeerDown(id));
    });
}

/// 主动连接。地址可以是 `192.168.1.7`、`nas.local`、`192.168.1.7:48621`。
///
/// 解析与建连都在独立线程里做：DNS 卡住、对端不在线都不能冻住界面。
pub fn dial(spec: &str, ctx: NetCtx) {
    dial_inner(spec, ctx, false)
}

/// 启动时自动重连专用：失败不弹错误。
///
/// 对方只是没开机、还没连上 Wi-Fi，这是常态，不是故障；启动时甩一串红色 toast
/// 只会让人以为软件坏了。真正的失败原因照样写日志，排查时翻得到。
pub fn dial_quiet(spec: &str, ctx: NetCtx) {
    dial_inner(spec, ctx, true)
}

fn dial_inner(spec: &str, ctx: NetCtx, quiet: bool) {
    let spec = spec.trim().to_string();
    thread::spawn(move || {
        let addr = match parse_endpoint(&spec, ctx.port) {
            Ok(a) => a,
            Err(e) => {
                let _ = ctx.tx.send(Event::ConnectFailed {
                    addr: spec,
                    why: e.to_string(),
                    quiet,
                });
                return;
            }
        };
        if !quiet {
            let _ = ctx.tx.send(Event::Connecting(addr.to_string()));
        }
        match TcpStream::connect_timeout(&addr, Duration::from_secs(4)) {
            Ok(stream) => start_session(stream, ctx, true),
            Err(e) => {
                let reason = match e.kind() {
                    io::ErrorKind::TimedOut => "对方没有响应，检查地址和端口".to_string(),
                    io::ErrorKind::ConnectionRefused => {
                        "对方没在监听这个端口（是不是没打开 ClipShare？）".to_string()
                    }
                    _ => e.to_string(),
                };
                let _ = ctx.tx.send(Event::ConnectFailed {
                    addr: addr.to_string(),
                    why: reason,
                    quiet,
                });
            }
        }
    });
}

pub fn accept_loop(listener: TcpListener, ctx: NetCtx) -> Result<()> {
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let ctx2 = ctx.clone();
            thread::spawn(move || start_session(stream, ctx2, false));
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_host_uses_default_port() {
        let a = parse_endpoint("127.0.0.1", 48621).unwrap();
        assert_eq!(a.port(), 48621);
    }

    #[test]
    fn explicit_port_wins() {
        let a = parse_endpoint("192.168.1.7:6000", 48621).unwrap();
        assert_eq!(a.port(), 6000);
        assert_eq!(a.ip().to_string(), "192.168.1.7");
    }

    #[test]
    fn rejects_ipv6_and_empty() {
        assert!(parse_endpoint("[::1]:48621", 48621).is_err());
        assert!(parse_endpoint("   ", 48621).is_err());
    }
}

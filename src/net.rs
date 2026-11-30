use crate::channel::{Channel, Writer};
use crate::crypto::{self, Identity, TrustStore};
use crate::engine::Event;
use crate::proto::{Msg, KIND_JSON};
use crate::ui::Ui;

use anyhow::{anyhow, Result};
use std::io;
use std::net::{SocketAddr, TcpStream, UdpSocket};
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

    /// 返回 false 表示同一设备已有连接（双向同时连会产生两条，只留第一条）。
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
    pub ui: Arc<dyn Ui>,
    pub home: PathBuf,
    pub my_id: String,
    pub my_name: String,
    pub auto_pair: bool,
    pub peers: Arc<Peers>,
    pub tx: Sender<Event>,
}

#[derive(Clone)]
pub struct Discovered {
    pub device_id: String,
    pub name: String,
    pub addr: SocketAddr,
}

pub fn bind_discovery(port: u16) -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(unix)]
    sock.set_reuse_port(true)?;
    sock.set_broadcast(true)?;
    sock.bind(&SocketAddr::from(([0, 0, 0, 0], port)).into())?;
    Ok(sock.into())
}

fn sanitize(s: &str) -> String {
    s.replace('|', "-")
}

pub fn spawn_discovery(port: u16, tcp_port: u16, ctx: NetCtx) -> Result<()> {
    let sock = bind_discovery(port)?;
    let recv = sock.try_clone()?;
    let my_id = ctx.my_id.clone();

    let announce = format!(
        "CLIPSHARE1|{}|{}|{}",
        ctx.my_id,
        sanitize(&ctx.my_name),
        tcp_port
    );
    thread::spawn(move || loop {
        for target in [
            SocketAddr::from(([255, 255, 255, 255], port)),
            SocketAddr::from(([127, 0, 0, 1], port)),
        ] {
            let _ = sock.send_to(announce.as_bytes(), target);
        }
        thread::sleep(Duration::from_secs(2));
    });

    let tx = ctx.tx.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 512];
        loop {
            let Ok((n, src)) = recv.recv_from(&mut buf) else {
                continue;
            };
            let Ok(text) = std::str::from_utf8(&buf[..n]) else {
                continue;
            };
            let parts: Vec<&str> = text.trim().split('|').collect();
            if parts.len() != 4 || parts[0] != "CLIPSHARE1" {
                continue;
            }
            if parts[1] == my_id {
                continue;
            }
            let Ok(tcp) = parts[3].parse::<u16>() else {
                continue;
            };
            let _ = tx.send(Event::Discovered(Discovered {
                device_id: parts[1].to_string(),
                name: parts[2].to_string(),
                addr: SocketAddr::new(src.ip(), tcp),
            }));
        }
    });

    Ok(())
}

/// 未配对设备一律拦在门外，这样局域网里任何人都没法往你屏幕上弹文件确认框。
/// 配对码由双方握手哈希导出，中间人存在时两端算出的码必然不同。
fn check_trust(ctx: &NetCtx, public: &[u8], name: &str, sas: &str) -> bool {
    let hex = crypto::hex_encode(public);
    {
        let t = ctx.trust.lock().unwrap();
        if t.is_trusted(&hex) {
            return true;
        }
    }

    if ctx.auto_pair {
        let mut t = ctx.trust.lock().unwrap();
        t.insert(&hex, name, sas);
        t.save(&ctx.home);
        println!("[配对] 自动接受（开发模式） 配对码 {}", sas);
        ctx.ui
            .toast("warn", &format!("已自动信任「{}」（开发模式）", name));
        return true;
    }

    // 交界面去弹框。这里是阻塞的：拿不到答案就不放行，默认超时拒绝。
    if ctx.ui.ask_pair(name, sas) {
        let mut t = ctx.trust.lock().unwrap();
        t.insert(&hex, name, sas);
        t.save(&ctx.home);
        println!("[配对] 已信任「{}」", name);
        ctx.ui.toast("ok", &format!("已信任「{}」", name));
        true
    } else {
        println!("[配对] 已拒绝「{}」", name);
        ctx.ui.toast("warn", &format!("已拒绝「{}」的连接", name));
        false
    }
}

fn start_session(stream: TcpStream, ctx: NetCtx, initiator: bool) {
    let (channel, remote_public, sas) = match Channel::establish(stream, &ctx.identity, initiator) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[安全] 握手失败: {e}");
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

    if !check_trust(&ctx, &remote_public, &peer_name, &sas) {
        return;
    }

    let peer = Arc::new(Peer {
        id: peer_id.clone(),
        name: peer_name.clone(),
        channel: channel.clone(),
    });
    if !ctx.peers.add(peer.clone()) {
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

pub fn connect(addr: SocketAddr, ctx: NetCtx) {
    thread::spawn(
        move || match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
            Ok(stream) => start_session(stream, ctx, true),
            Err(e) => eprintln!("[连接] {} 失败: {e}", addr),
        },
    );
}

pub fn accept_loop(listener: std::net::TcpListener, ctx: NetCtx) -> Result<()> {
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let ctx2 = ctx.clone();
            thread::spawn(move || start_session(stream, ctx2, false));
        }
    });
    Ok(())
}

pub fn parse_peer(spec: &str) -> Result<SocketAddr> {
    use std::net::ToSocketAddrs;
    let mut it = spec.to_socket_addrs()?;
    it.next().ok_or_else(|| anyhow!("无法解析地址: {}", spec))
}

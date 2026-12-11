use crate::channel::{Channel, Writer};
use crate::crypto::{self, Identity, TrustStore};
use crate::devices::DeviceStore;
use crate::engine::Event;
use crate::proto::{Msg, KIND_JSON};
use crate::ui::Ui;

use anyhow::{anyhow, bail, Result};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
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
    /// 实际监听端口。握手里报给对端，也让界面显示「让对方填这个」。
    pub port: u16,
    /// 配置的端口（面板上那个）。用户只填 IP 时用它补全——注意不能用 `port`：
    /// 配置端口被占用时 `port` 会变成随机端口，拿它补全只会连到一片没人听的地方。
    pub default_port: u16,
    pub peers: Arc<Peers>,
    pub tx: Sender<Event>,
    /// 这次拨号是否为「后台自动重连」。握手的失败事件也按它决定要不要弹 toast——
    /// 自动重连失败是常态（对方关机/离网），弹红字只会刷屏。
    pub quiet: bool,
}

/// 本机在局域网里的地址，用来提示用户「让对方填这个」。
///
/// 不能只靠「UDP connect 外网地址让内核挑出口网卡」：Clash/mihomo 这类代理的
/// TUN 网卡会用 198.18.0.0/15（RFC 2544 基准网段）做 fake-ip，把所有外网流量
/// 抓走，于是内核返回的是那个虚拟网卡的地址，局域网里的对方根本连不到。
/// 所以改为：优先取主路由表默认路由所在网卡，再退回枚举+打分。
pub fn local_endpoint(port: u16) -> String {
    let ip = pick_lan_ipv4()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    format!("{ip}:{port}")
}

/// 从本机网卡里挑一个对局域网最可能有意义的 IPv4。
fn pick_lan_ipv4() -> Option<Ipv4Addr> {
    let ifaces = default_net::get_interfaces();

    // 1. 主路由表里默认路由所在网卡的地址 —— 最贴合「对方从局域网能连到」。
    //    default_net 在开了 Clash 策略路由的机器上会把它认成 TUN，不能直接用。
    if let Some(name) = default_route_iface() {
        if let Some(ip) = ifaces
            .iter()
            .find(|i| i.name == name)
            .and_then(|i| i.ipv4.iter().map(|n| n.addr).find(|&ip| is_usable_ipv4(ip)))
        {
            return Some(ip);
        }
    }

    // 2. 拿不到默认路由就按启发式打分兜底（Windows / 无 /proc 时走这里）。
    let mut candidates = Vec::new();
    for iface in &ifaces {
        for net in &iface.ipv4 {
            candidates.push((net.addr, iface.gateway.is_some(), iface.is_tun()));
        }
    }
    pick_ipv4(candidates)
}

/// 主路由表默认路由所在网卡的名字。
#[cfg(target_os = "linux")]
fn default_route_iface() -> Option<String> {
    // /proc/net/route 只反映 main 表，不会被 Clash 的 policy table 干扰。
    let text = std::fs::read_to_string("/proc/net/route").ok()?;
    parse_default_route_iface(&text)
}

/// 解析 /proc/net/route 文本，返回 metric 最小的默认路由网卡。
#[cfg(target_os = "linux")]
fn parse_default_route_iface(text: &str) -> Option<String> {
    // 列：Iface Destination Gateway Flags RefCnt Use Metric ...
    let mut best: Option<(u32, String)> = None;
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 7 {
            continue;
        }
        let flags = u32::from_str_radix(cols[3], 16).unwrap_or(0);
        // Destination 全 0 = 默认路由；Flags 的 0x1 是 RTF_UP。
        if cols[1] != "00000000" || flags & 0x1 == 0 {
            continue;
        }
        let metric = cols[6].parse::<u32>().unwrap_or(u32::MAX);
        if best.as_ref().map_or(true, |(m, _)| metric < *m) {
            best = Some((metric, cols[0].to_string()));
        }
    }
    best.map(|(_, name)| name)
}

#[cfg(not(target_os = "linux"))]
fn default_route_iface() -> Option<String> {
    default_net::get_default_interface().ok().map(|i| i.name)
}

/// 198.18.0.0/15：RFC 2544 保留的基准测试网段，Clash/mihomo 的 fake-ip 默认落在这。
fn is_fake_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 198 && (o[1] == 18 || o[1] == 19)
}

/// 能让局域网里的对方真正连到的地址：排除回环、链路本地、组播、广播和 fake-ip。
fn is_usable_ipv4(ip: Ipv4Addr) -> bool {
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_link_local()
        || is_fake_ipv4(ip))
}

/// 候选地址打分：有网关 > 非 TUN > 私网地址 > 常见局域网段。
fn score_ipv4(ip: Ipv4Addr, has_gateway: bool, is_tun: bool) -> i32 {
    let mut score = 0;
    if has_gateway {
        score += 100;
    }
    if !is_tun {
        score += 10;
    }
    if ip.is_private() {
        score += 5;
    }
    // 真实局域网里 192.168/16 最常见；10/8 多见于公司网/OVS；172.16/12 常被 docker 占用。
    let o = ip.octets();
    if o[0] == 192 && o[1] == 168 {
        score += 3;
    } else if o[0] == 10 {
        score += 2;
    } else if o[0] == 172 && (16..=31).contains(&o[1]) {
        score += 1;
    }
    score
}

/// 在候选里挑分最高的一个；同分保留先出现的（网卡枚举顺序）。
fn pick_ipv4<I>(candidates: I) -> Option<Ipv4Addr>
where
    I: IntoIterator<Item = (Ipv4Addr, bool, bool)>,
{
    let mut best: Option<(i32, Ipv4Addr)> = None;
    for (ip, has_gateway, is_tun) in candidates {
        if !is_usable_ipv4(ip) {
            continue;
        }
        let score = score_ipv4(ip, has_gateway, is_tun);
        if best.map_or(true, |(best_score, _)| score > best_score) {
            best = Some((score, ip));
        }
    }
    best.map(|(_, ip)| ip)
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
    record_addr: &str,
    initiator: bool,
) -> bool {
    let hex = crypto::hex_encode(public);

    if ctx.trust.lock().unwrap().is_trusted(&hex) {
        remember(ctx, record_addr, name, id, &hex);
        return true;
    }

    if ctx.auto_pair {
        {
            let mut t = ctx.trust.lock().unwrap();
            t.insert(&hex, name, sas);
            t.save(&ctx.home);
        }
        remember(ctx, record_addr, name, id, &hex);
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
    remember(ctx, record_addr, name, id, &hex);
    println!("[配对] 已信任「{}」 配对码 {}", name, sas);
    ctx.ui.toast("ok", &format!("已信任「{}」", name));
    true
}

/// 这次连接该记下什么地址，好让「连接」按钮下次还能拨通。
///
/// - 拨号的一侧：留着自己拨的那个串（可能是 `nas.local:59280`，比 IP 耐 DHCP 变更）。
///   但如果对端 Hello 里报的监听端口和拨的不一样，以对端报的为准——那才是它真正
///   在听的口，记错了下次必然 ConnectionRefused。
/// - 被拨的一侧：只有对方的来源 IP + Hello 里的端口。**绝不能**用 `peer_addr()`
///   自己的源端口，那个端口连接一关就没了。
/// - 对端是老版本、不带端口（`peer_port == 0`）：退回空串，别记一条注定连不上的地址。
fn dialable_addr(
    dialed: Option<SocketAddr>,
    remote: &str,
    peer_ip: Option<IpAddr>,
    peer_port: u16,
) -> String {
    match dialed {
        Some(d) => {
            if peer_port == 0 || peer_port == d.port() {
                remote.to_string()
            } else {
                format!("{}:{}", d.ip(), peer_port)
            }
        }
        None => match (peer_ip, peer_port) {
            (Some(ip), port) if port > 0 => format!("{ip}:{port}"),
            _ => String::new(),
        },
    }
}

fn start_session(stream: TcpStream, ctx: NetCtx, initiator: bool, dialed: Option<SocketAddr>) {
    let peer_sock = stream.peer_addr().ok();
    let remote = peer_sock
        .map(|a| a.to_string())
        .unwrap_or_else(|| "?".to_string());

    let (channel, remote_public, sas) = match Channel::establish(stream, &ctx.identity, initiator) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[安全] 与 {} 握手失败: {e}", remote);
            let _ = ctx.tx.send(Event::ConnectFailed {
                addr: remote,
                why: format!("握手失败：{e}"),
                quiet: ctx.quiet,
            });
            return;
        }
    };
    let channel = Arc::new(channel);

    let hello = Msg::Hello {
        device_id: ctx.my_id.clone(),
        device_name: ctx.my_name.clone(),
        port: ctx.port,
    };
    if channel.send(&hello).is_err() {
        return;
    }

    // 先拿对端身份（名称要显示在配对提示里），再做信任判断
    let (peer_id, peer_name, peer_port) = loop {
        match channel.recv() {
            Ok((KIND_JSON, body)) => match serde_json::from_slice::<Msg>(&body) {
                Ok(Msg::Hello {
                    device_id,
                    device_name,
                    port,
                }) => break (device_id, device_name, port),
                _ => continue,
            },
            Ok(_) => continue,
            Err(_) => return,
        }
    };

    // 记下来的地址要「下次还拨得回来」。拨入的一方原本拿不到对方的监听端口
    // （peer_addr() 只有临时源端口），于是只能记空——结果就是只能由拨号的一方
    // 再发起，反过来点「连接」必然 ConnectionRefused。现在端口随 Hello 过来，
    // 两边都能记成可拨的 地址:端口。
    let record_addr = dialable_addr(dialed, &remote, peer_sock.map(|a| a.ip()), peer_port);

    // 配对确认框里显示「对方是谁」。被拨入时 `remote` 带的是对方的临时源端口，
    // 摆出来会让人以为那是能填的端口，所以只显示 IP。
    let shown_addr = match (dialed, peer_sock) {
        (None, Some(a)) => a.ip().to_string(),
        _ => remote.clone(),
    };

    if !verify(
        &ctx,
        &remote_public,
        &peer_name,
        &peer_id,
        &sas,
        &shown_addr,
        &record_addr,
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

/// 启动时自动重连 / 掉线后台重连专用：失败不弹错误。
///
/// 对方只是没开机、还没连上 Wi-Fi，这是常态，不是故障；启动时甩一串红色 toast
/// 只会让人以为软件坏了。真正的失败原因照样写日志，排查时翻得到。
pub fn dial_quiet(spec: &str, ctx: NetCtx) {
    dial_inner(spec, ctx, true)
}

fn dial_inner(spec: &str, ctx: NetCtx, quiet: bool) {
    let mut ctx = ctx;
    ctx.quiet = quiet;
    let spec = spec.trim().to_string();
    thread::spawn(move || {
        let addr = match parse_endpoint(&spec, ctx.default_port) {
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
            Ok(stream) => start_session(stream, ctx, true, Some(addr)),
            Err(e) => {
                let reason = match e.kind() {
                    io::ErrorKind::TimedOut => "对方没有响应，检查地址和端口".to_string(),
                    io::ErrorKind::ConnectionRefused => format!(
                        "对方没在监听 {} 端口（对方面板上「本机地址」显示的端口若不同，就填 IP:端口；也可能是对方没开 ClipShare）",
                        addr.port()
                    ),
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
            thread::spawn(move || start_session(stream, ctx2, false, None));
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

    #[test]
    fn fake_ip_range_is_excluded() {
        assert!(is_fake_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(is_fake_ipv4(Ipv4Addr::new(198, 19, 3, 4)));
        assert!(!is_fake_ipv4(Ipv4Addr::new(192, 168, 1, 2)));
        assert!(!is_fake_ipv4(Ipv4Addr::new(198, 20, 0, 1)));
    }

    #[test]
    fn unusable_addresses_are_filtered() {
        assert!(!is_usable_ipv4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!is_usable_ipv4(Ipv4Addr::new(169, 254, 1, 1)));
        assert!(!is_usable_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(!is_usable_ipv4(Ipv4Addr::UNSPECIFIED));
        assert!(is_usable_ipv4(Ipv4Addr::new(192, 168, 123, 215)));
        assert!(is_usable_ipv4(Ipv4Addr::new(10, 25, 65, 11)));
    }

    // 被拨入的一方靠 Hello 里的端口把地址补全，否则「只能单向连」。
    #[test]
    fn inbound_peer_gets_dialable_address() {
        let ip = Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 7)));
        assert_eq!(
            dialable_addr(None, "192.168.1.7:53912", ip, 48621),
            "192.168.1.7:48621"
        );
        // 老版本不带端口：宁可留空，也不要记一条连不上的地址
        assert_eq!(dialable_addr(None, "192.168.1.7:53912", ip, 0), "");
    }

    #[test]
    fn dialer_keeps_hostname_unless_port_differs() {
        let d: SocketAddr = "10.0.0.5:48621".parse().unwrap();
        // 对端报的就是我们拨的端口 —— 留着主机名，比 IP 耐 DHCP 变更
        assert_eq!(
            dialable_addr(Some(d), "nas.local:48621", None, 48621),
            "nas.local:48621"
        );
        // 对端说自己其实在 59280 —— 以它为准
        assert_eq!(
            dialable_addr(Some(d), "nas.local:48621", None, 59280),
            "10.0.0.5:59280"
        );
        // 老版本对端：按拨的记
        assert_eq!(
            dialable_addr(Some(d), "nas.local:48621", None, 0),
            "nas.local:48621"
        );
    }

    // 复现本机现场：Clash TUN(198.18)、tailscale、docker、br-int、br-ext。
    // 拿不到默认路由时按网段打分兜底，也不能被 TUN 的 fake-ip 骗走。
    #[test]
    fn pick_skips_fake_ip_and_prefers_lan_subnet() {
        let candidates = [
            (Ipv4Addr::new(198, 18, 0, 1), false, true), // Meta TUN fake-ip
            (Ipv4Addr::new(100, 94, 233, 37), false, true), // tailscale(CGNAT)
            (Ipv4Addr::new(172, 17, 0, 1), false, false), // docker0
            (Ipv4Addr::new(10, 25, 65, 11), false, false), // br-int
            (Ipv4Addr::new(192, 168, 123, 215), true, false), // br-ext
        ];
        assert_eq!(
            pick_ipv4(candidates),
            Some(Ipv4Addr::new(192, 168, 123, 215))
        );
    }

    #[test]
    fn pick_returns_none_without_usable() {
        let candidates = [(Ipv4Addr::new(198, 18, 0, 1), false, true)];
        assert_eq!(pick_ipv4(candidates), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_main_table_default_route() {
        let text = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
br-ext\t00000000\t017BA8C0\t0003\t0\t0\t20426\t00000000\t0\t0\t0
br-int\t0000000A\t0141190A\t0003\t0\t0\t100\t000000FF\t0\t0\t0
br-ext\t007BA8C0\t00000000\t0001\t0\t0\t426\t00FFFFFF\t0\t0\t0";
        // 只有 Destination 全 0 且 RTF_UP 的才是默认路由；br-int 那条目的地址非 0。
        assert_eq!(parse_default_route_iface(text).as_deref(), Some("br-ext"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn picks_lowest_metric_default_route() {
        let text = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
wlan0\t00000000\t0102A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0";
        assert_eq!(parse_default_route_iface(text).as_deref(), Some("eth0"));
    }
}

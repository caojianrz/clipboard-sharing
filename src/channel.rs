use crate::crypto::{self, Identity};
use crate::proto::{Msg, KIND_BLOB, KIND_JSON};

use anyhow::{anyhow, Result};
use snow::TransportState;
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Mutex;

/// Noise 单条消息上限 65535 字节（含 16 字节认证标签），分片大小必须小于它。
pub const MAX_NOISE_MSG: usize = 65535;

fn write_raw(s: &mut TcpStream, b: &[u8]) -> io::Result<()> {
    let mut head = [0u8; 4];
    head.copy_from_slice(&(b.len() as u32).to_be_bytes());
    s.write_all(&head)?;
    s.write_all(b)?;
    s.flush()
}

fn read_raw<R: Read>(r: &mut R) -> io::Result<Vec<u8>> {
    let mut head = [0u8; 4];
    r.read_exact(&mut head)?;
    let n = u32::from_be_bytes(head) as usize;
    if n == 0 || n > MAX_NOISE_MSG {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "帧长度非法"));
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body)?;
    Ok(body)
}

/// 一个已加密的双向通道。读方向和写方向各持一份 fd，共享同一个 Noise 传输态。
pub struct Channel {
    tx: Mutex<TcpStream>,
    rx: Mutex<BufReader<TcpStream>>,
    transport: Mutex<TransportState>,
}

pub struct Writer<'a> {
    stream: &'a mut TcpStream,
    transport: &'a mut TransportState,
}

impl Writer<'_> {
    fn frame(&mut self, kind: u8, payload: &[u8]) -> io::Result<()> {
        let plain_len = payload.len() + 1;
        if plain_len + 16 > MAX_NOISE_MSG {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "单帧过大"));
        }
        let mut plain = Vec::with_capacity(plain_len);
        plain.push(kind);
        plain.extend_from_slice(payload);

        let mut cipher = vec![0u8; plain_len + 16];
        let n = self
            .transport
            .write_message(&plain, &mut cipher)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
        write_raw(self.stream, &cipher[..n])
    }

    pub fn json(&mut self, msg: &Msg) -> io::Result<()> {
        let body =
            serde_json::to_vec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.frame(KIND_JSON, &body)
    }

    pub fn blob(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.frame(KIND_BLOB, bytes)
    }
}

impl Channel {
    /// XX 握手：三次往返，双方都拿到对方静态公钥，之后所有帧走 ChaCha20-Poly1305。
    pub fn establish(
        stream: TcpStream,
        identity: &Identity,
        initiator: bool,
    ) -> Result<(Self, Vec<u8>, String)> {
        stream.set_nodelay(true)?;
        let mut wstream = stream.try_clone()?;
        let mut rstream = BufReader::new(stream.try_clone()?);

        let builder = || snow::Builder::new(crypto::params()).local_private_key(&identity.private);
        let mut hs = if initiator {
            builder().build_initiator()?
        } else {
            builder().build_responder()?
        };

        let mut scratch = vec![0u8; MAX_NOISE_MSG];
        let mut out = vec![0u8; MAX_NOISE_MSG];

        if initiator {
            let n = hs.write_message(&[], &mut out)?;
            write_raw(&mut wstream, &out[..n])?;

            let m = read_raw(&mut rstream)?;
            hs.read_message(&m, &mut scratch)?;

            let n = hs.write_message(&[], &mut out)?;
            write_raw(&mut wstream, &out[..n])?;
        } else {
            let m = read_raw(&mut rstream)?;
            hs.read_message(&m, &mut scratch)?;

            let n = hs.write_message(&[], &mut out)?;
            write_raw(&mut wstream, &out[..n])?;

            let m = read_raw(&mut rstream)?;
            hs.read_message(&m, &mut scratch)?;
        }

        let remote_static = hs
            .get_remote_static()
            .ok_or_else(|| anyhow!("对端没有提供身份公钥"))?
            .to_vec();

        let sas = crypto::sas_from(hs.get_handshake_hash());

        let transport = hs.into_transport_mode()?;

        Ok((
            Self {
                tx: Mutex::new(wstream),
                rx: Mutex::new(rstream),
                transport: Mutex::new(transport),
            },
            remote_static,
            sas,
        ))
    }

    /// 一次拿两把锁连续写多帧（图片头 + 数据、文件全流程），
    /// 保证 AEAD 序号和 TCP 字节序都不会被别的线程插队打乱。
    pub fn with<F>(&self, f: F) -> io::Result<()>
    where
        F: FnOnce(&mut Writer<'_>) -> io::Result<()>,
    {
        let mut transport = self.transport.lock().unwrap();
        let mut stream = self.tx.lock().unwrap();
        let mut w = Writer {
            stream: &mut stream,
            transport: &mut transport,
        };
        let r = f(&mut w);
        if r.is_err() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        r
    }

    pub fn send(&self, msg: &Msg) -> io::Result<()> {
        self.with(|w| w.json(msg))
    }

    /// 主动断开。配对被拒时用：不关掉的话对端会一直等到 TCP 超时，
    /// 界面上就是「卡在连接中」很久。
    pub fn close(&self) {
        if let Ok(s) = self.tx.lock() {
            let _ = s.shutdown(Shutdown::Both);
        }
        if let Ok(r) = self.rx.lock() {
            let _ = r.get_ref().shutdown(Shutdown::Both);
        }
    }

    pub fn recv(&self) -> io::Result<(u8, Vec<u8>)> {
        let mut rx = self.rx.lock().unwrap();
        let cipher = read_raw(&mut *rx)?;

        let mut transport = self.transport.lock().unwrap();
        let mut plain = vec![0u8; MAX_NOISE_MSG];
        let n = transport
            .read_message(&cipher, &mut plain)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        plain.truncate(n);
        if plain.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "空明文帧"));
        }
        let kind = plain[0];
        Ok((kind, plain[1..].to_vec()))
    }
}

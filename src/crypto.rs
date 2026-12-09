use anyhow::{anyhow, Result};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

pub fn params() -> snow::params::NoiseParams {
    // XX：双方互相验证静态公钥，且每次会话用临时密钥，具备前向保密
    "Noise_XX_25519_ChaChaPoly_BLAKE2s"
        .parse()
        .expect("内置握手参数应当合法")
}

pub struct Identity {
    pub private: [u8; 32],
    pub public: [u8; 32],
}

impl Identity {
    /// 设备长期身份。首次运行生成，之后固定，用于对端做公钥绑定。
    pub fn load_or_create(home: &Path) -> Result<Self> {
        let path = home.join("identity.key");
        let private = match fs::read_to_string(&path) {
            Ok(s) => {
                let bytes = hex_decode(s.trim()).ok_or_else(|| anyhow!("identity.key 内容损坏"))?;
                if bytes.len() != 32 {
                    return Err(anyhow!("identity.key 长度不对"));
                }
                let mut k = [0u8; 32];
                k.copy_from_slice(&bytes);
                k
            }
            Err(_) => {
                let mut k = [0u8; 32];
                OsRng.fill_bytes(&mut k);
                fs::write(&path, hex_encode(&k))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
                }
                k
            }
        };
        let secret = x25519_dalek::StaticSecret::from(private);
        let public = x25519_dalek::PublicKey::from(&secret).to_bytes();
        Ok(Self { private, public })
    }
}

/// 首 4 字节取模得到 6 位配对码，两端算出来必然相同。
/// 攻击者若在中间，两端看到的码会不一样，用户一眼能发现。
pub fn sas_from(handshake_hash: &[u8]) -> String {
    let n = u32::from_be_bytes([
        handshake_hash[0],
        handshake_hash[1],
        handshake_hash[2],
        handshake_hash[3],
    ]) as u64
        % 1_000_000;
    format!("{:06}", n)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Trusted {
    pub name: String,
    pub sas: String,
    pub first_seen: u64,
}

#[derive(Default, Serialize, Deserialize)]
pub struct TrustStore {
    pub peers: HashMap<String, Trusted>,
}

impl TrustStore {
    pub fn load(home: &Path) -> Self {
        let path = home.join("trusted.json");
        fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, home: &Path) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = fs::write(home.join("trusted.json"), s);
        }
    }

    /// 已配对：公钥在库里。这是防止局域网内任意设备弹窗的唯一依据，不能用设备名判断。
    pub fn is_trusted(&self, public_hex: &str) -> bool {
        self.peers.contains_key(public_hex)
    }

    /// 撤销信任（删除设备时用）。返回是否原本存在。
    pub fn remove(&mut self, public_hex: &str) -> bool {
        self.peers.remove(public_hex).is_some()
    }

    pub fn insert(&mut self, public_hex: &str, name: &str, sas: &str) {
        self.peers.insert(
            public_hex.to_string(),
            Trusted {
                name: name.to_string(),
                sas: sas.to_string(),
                first_seen: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
            },
        );
    }
}

pub fn hex_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{:02x}", x));
    }
    s
}

pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
        i += 2;
    }
    Some(out)
}

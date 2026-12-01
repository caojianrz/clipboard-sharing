//! 用户手动加过的设备。
//!
//! 连接方式从「局域网自动发现」改成「自己填地址」之后，地址就得有人记着：
//! 每次用都要重新敲一遍 192.168.x.x 是不现实的。这里只存地址和显示名，
//! **信任关系不在这里**——那是 `crypto::TrustStore` 按公钥绑定的，删掉这份记录
//! 不会让陌生设备混进来。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Clone, Serialize, Deserialize)]
pub struct Device {
    /// 上次连通用过的地址，`ip:port`
    pub addr: String,
    pub name: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub last_connected: u64,
}

#[derive(Default, Serialize, Deserialize)]
pub struct DeviceStore {
    #[serde(default)]
    pub devices: Vec<Device>,
}

impl DeviceStore {
    pub fn load(home: &Path) -> Self {
        fs::read_to_string(home.join("devices.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, home: &Path) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = fs::write(home.join("devices.json"), s);
        }
    }

    /// 同一台设备换了地址（DHCP 重新分配）时按 id 覆盖，避免列表里堆一串死地址。
    pub fn upsert(&mut self, addr: &str, name: &str, id: &str) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(d) = self
            .devices
            .iter_mut()
            .find(|d| (!id.is_empty() && d.id == id) || d.addr == addr)
        {
            d.addr = addr.to_string();
            d.name = name.to_string();
            if !id.is_empty() {
                d.id = id.to_string();
            }
            d.last_connected = now;
            return;
        }
        self.devices.push(Device {
            addr: addr.to_string(),
            name: name.to_string(),
            id: id.to_string(),
            last_connected: now,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_by_id_replaces_old_address() {
        let mut s = DeviceStore::default();
        s.upsert("192.168.1.5:48621", "台式机", "dev-a");
        s.upsert("192.168.1.9:48621", "台式机", "dev-a");
        assert_eq!(s.devices.len(), 1);
        assert_eq!(s.devices[0].addr, "192.168.1.9:48621");
    }

    #[test]
    fn upsert_without_id_matches_by_address() {
        let mut s = DeviceStore::default();
        s.upsert("10.0.0.2:48621", "笔记本", "");
        s.upsert("10.0.0.2:48621", "笔记本（改名）", "");
        assert_eq!(s.devices.len(), 1);
        assert_eq!(s.devices[0].name, "笔记本（改名）");
    }
}

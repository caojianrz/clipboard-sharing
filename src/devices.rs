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
    /// 用户起的本地别名。对方自报的 `name` 每次连接都会被 Hello 覆盖，
    /// 所以别名必须单独存，不能写进 `name`。
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub last_connected: u64,
    /// 对端静态公钥（hex）。启动时自动重连要靠它确认「这台还在信任库里」——
    /// 光有地址不够：信任被撤销之后，地址不该再有任何自动行为。
    #[serde(default)]
    pub public: String,
}

impl Device {
    /// 面板上显示的名字：本地别名优先，否则用对方自报的名字。
    pub fn display_name(&self) -> &str {
        match self.alias.as_deref() {
            Some(a) if !a.is_empty() => a,
            _ => &self.name,
        }
    }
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
    pub fn upsert(&mut self, addr: &str, name: &str, id: &str, public: &str) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(d) = self
            .devices
            .iter_mut()
            .find(|d| (!id.is_empty() && d.id == id) || (!addr.is_empty() && d.addr == addr))
        {
            // 对方拨入时拿不到它的监听地址，传进来的是空串：保留已知地址，
            // 别用临时端口把它覆盖成一条注定连不上的记录。
            if !addr.is_empty() {
                d.addr = addr.to_string();
            }
            d.name = name.to_string();
            if !id.is_empty() {
                d.id = id.to_string();
            }
            if !public.is_empty() {
                d.public = public.to_string();
            }
            d.last_connected = now;
            return;
        }
        self.devices.push(Device {
            addr: addr.to_string(),
            name: name.to_string(),
            alias: None,
            id: id.to_string(),
            last_connected: now,
            public: public.to_string(),
        });
    }

    /// 设置本地别名；传空串表示清除。找不到该 id 返回 false。
    pub fn set_alias(&mut self, id: &str, alias: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let Some(d) = self.devices.iter_mut().find(|d| d.id == id) else {
            return false;
        };
        let trimmed = alias.trim();
        d.alias = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
        true
    }

    /// 按设备 id 移除，返回被删掉的记录（删除时要用它的 public 去撤销信任）。
    pub fn remove(&mut self, id: &str) -> Option<Device> {
        if id.is_empty() {
            return None;
        }
        let pos = self.devices.iter().position(|d| d.id == id)?;
        Some(self.devices.remove(pos))
    }

    /// 启动时自动重连的候选：地址、公钥都在，且公钥仍在信任库里。
    ///
    /// 只信任不猜：`trust` 由调用方传进来（`crypto::TrustStore`），这里不做任何
    /// 「连过就当朋友」的推断。
    pub fn reconnect_targets(&self, trusted: impl Fn(&str) -> bool) -> Vec<String> {
        self.devices
            .iter()
            .filter(|d| !d.addr.is_empty() && !d.public.is_empty() && trusted(&d.public))
            .map(|d| d.addr.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_by_id_replaces_old_address() {
        let mut s = DeviceStore::default();
        s.upsert("192.168.1.5:48621", "台式机", "dev-a", "aa");
        s.upsert("192.168.1.9:48621", "台式机", "dev-a", "aa");
        assert_eq!(s.devices.len(), 1);
        assert_eq!(s.devices[0].addr, "192.168.1.9:48621");
    }

    #[test]
    fn upsert_without_id_matches_by_address() {
        let mut s = DeviceStore::default();
        s.upsert("10.0.0.2:48621", "笔记本", "", "bb");
        s.upsert("10.0.0.2:48621", "笔记本（改名）", "", "bb");
        assert_eq!(s.devices.len(), 1);
        assert_eq!(s.devices[0].name, "笔记本（改名）");
    }

    #[test]
    fn reconnect_only_hits_trusted_devices_with_public_key() {
        let mut s = DeviceStore::default();
        s.upsert("10.0.0.2:48621", "已配对", "dev-a", "aa");
        s.upsert("10.0.0.3:48621", "地址有了但公钥没记", "dev-b", "");
        s.upsert("10.0.0.4:48621", "已撤销信任", "dev-c", "cc");
        let targets = s.reconnect_targets(|p| p == "aa");
        assert_eq!(targets, vec!["10.0.0.2:48621".to_string()]);
    }

    #[test]
    fn empty_addr_does_not_clobber_known_address() {
        // 对方拨入时用的是临时源端口，传空串：已知地址不能被覆盖
        let mut s = DeviceStore::default();
        s.upsert("10.0.0.2:48621", "笔记本", "dev-a", "aa");
        s.upsert("", "笔记本", "dev-a", "aa");
        assert_eq!(s.devices[0].addr, "10.0.0.2:48621");
        assert_eq!(s.reconnect_targets(|p| p == "aa").len(), 1);
    }

    #[test]
    fn empty_addr_new_device_is_not_a_reconnect_target() {
        let mut s = DeviceStore::default();
        s.upsert("", "拨入设备", "dev-x", "xx");
        assert_eq!(s.devices.len(), 1);
        assert_eq!(s.devices[0].addr, "");
        assert!(s.reconnect_targets(|p| p == "xx").is_empty());
    }

    #[test]
    fn alias_overrides_name_and_survives_upsert() {
        let mut s = DeviceStore::default();
        s.upsert("10.0.0.2:48621", "device-1234", "dev-a", "aa");
        assert!(s.set_alias("dev-a", "  客厅台式机  "));
        assert_eq!(s.devices[0].display_name(), "客厅台式机");
        // 对方重新 Hello 会更新 name，但不能把别名冲掉
        s.upsert("10.0.0.2:48621", "device-1234", "dev-a", "aa");
        assert_eq!(s.devices[0].display_name(), "客厅台式机");
        // 空别名 = 恢复对方原名
        assert!(s.set_alias("dev-a", "   "));
        assert_eq!(s.devices[0].display_name(), "device-1234");
        assert!(!s.set_alias("nope", "x"));
    }

    #[test]
    fn remove_by_id_returns_device() {
        let mut s = DeviceStore::default();
        s.upsert("10.0.0.2:48621", "a", "dev-a", "aa");
        s.upsert("10.0.0.3:48621", "b", "dev-b", "bb");
        let got = s.remove("dev-a").expect("应删到");
        assert_eq!(got.public, "aa");
        assert_eq!(s.devices.len(), 1);
        assert_eq!(s.devices[0].id, "dev-b");
        assert!(s.remove("dev-a").is_none());
    }
}

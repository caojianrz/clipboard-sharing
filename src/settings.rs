//! 面板上那几个开关里，需要跨重启记住的。
//!
//! 和 `devices.json` / `trusted.json` 分开存：那两份是「和谁连过、信任谁」，
//! 删掉等于重新配对；这份只放偏好，删了最多回到默认值，不会破坏任何信任关系。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

/// 默认监听端口。对方只填 IP 时也按这个端口算，所以两端默认值必须一致。
pub const DEFAULT_PORT: u16 = 48621;

/// 1024 以下要 root/管理员权限，让用户填进去只会得到一个「bind 失败」的困惑。
pub const MIN_PORT: u16 = 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    /// 启动时自动重连已配对过的设备。
    ///
    /// 默认关：连接必须由用户发起是这套设计的前提（不扫描局域网、不偷偷连），
    /// 自动重连只对「已经手工配对过、公钥在信任库里」的那几台生效，且要用户自己打开。
    #[serde(default)]
    pub auto_reconnect: bool,
    /// 接收文件确认框的倒计时（秒）。到点未处理自动拒收；0 表示不自动。
    #[serde(default = "default_offer_timeout")]
    pub offer_timeout_secs: u64,
    /// 监听端口，同时也是「只填 IP 时」用的那个端口。
    ///
    /// 固定下来是为了让两台机器都省事：默认 48621，被别的程序占了就在面板上改，
    /// 改完两端填同一个值即可，不用每次连都写 `IP:端口`。
    #[serde(default = "default_port")]
    pub port: u16,
}

fn default_offer_timeout() -> u64 {
    180
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto_reconnect: false,
            offer_timeout_secs: default_offer_timeout(),
            port: DEFAULT_PORT,
        }
    }
}

impl Settings {
    pub fn load(home: &Path) -> Self {
        let mut s = Self::load_file(home);
        // 脚本和联调不必手写 JSON：环境变量优先级最高（和 CLIPSHARE_AUTO_PAIR 一致）
        if let Ok(v) = std::env::var("CLIPSHARE_AUTO_RECONNECT") {
            s.auto_reconnect = v == "1" || v.eq_ignore_ascii_case("true");
        }
        if let Ok(v) = std::env::var("CLIPSHARE_PORT") {
            if let Ok(p) = v.parse::<u16>() {
                s.port = p;
            }
        }
        s
    }

    /// 端口配置得离谱（0、80 这种）时退回默认值，别让一次手滑把程序卡在 bind 失败上。
    pub fn port_or_default(&self) -> u16 {
        if self.port >= MIN_PORT {
            self.port
        } else {
            DEFAULT_PORT
        }
    }

    /// 只读盘，不看环境变量。测试用它，免得被外面导出的变量搅乱。
    pub fn load_file(home: &Path) -> Self {
        fs::read_to_string(home.join("settings.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    /// 只有带界面的构建会改开关；纯引擎构建里这是死代码，别让它刷警告。
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn save(&self, home: &Path) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = fs::write(home.join("settings.json"), s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_falls_back_to_off() {
        let dir = std::env::temp_dir().join(format!("clipshare-set-{}", crate::clip::new_id("t")));
        fs::create_dir_all(&dir).unwrap();
        // 没有 settings.json：默认关，不能因为「读不到配置」就自作主张连出去
        assert!(!Settings::load_file(&dir).auto_reconnect);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn round_trip() {
        let dir = std::env::temp_dir().join(format!("clipshare-set-{}", crate::clip::new_id("t")));
        fs::create_dir_all(&dir).unwrap();
        let s = Settings {
            auto_reconnect: true,
            offer_timeout_secs: 45,
            port: 59280,
        };
        s.save(&dir);
        let back = Settings::load_file(&dir);
        assert!(back.auto_reconnect);
        assert_eq!(back.offer_timeout_secs, 45);
        assert_eq!(back.port_or_default(), 59280);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_port_falls_back_to_default() {
        // 老版本的 settings.json 里没有 port 字段
        let s: Settings = serde_json::from_str(r#"{"auto_reconnect":true}"#).unwrap();
        assert_eq!(s.port_or_default(), DEFAULT_PORT);
        // 手滑写成 0 或特权端口：按默认值走，不 bind 一个注定失败的端口
        let s: Settings = serde_json::from_str(r#"{"port":0}"#).unwrap();
        assert_eq!(s.port_or_default(), DEFAULT_PORT);
        let s: Settings = serde_json::from_str(r#"{"port":80}"#).unwrap();
        assert_eq!(s.port_or_default(), DEFAULT_PORT);
        let s: Settings = serde_json::from_str(r#"{"port":59280}"#).unwrap();
        assert_eq!(s.port_or_default(), 59280);
    }

    #[test]
    fn missing_timeout_falls_back_to_180() {
        let s: Settings = serde_json::from_str(r#"{"auto_reconnect":true}"#).unwrap();
        assert_eq!(s.offer_timeout_secs, 180);
    }
}

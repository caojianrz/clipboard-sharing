# clipboard-sharing

局域网内两台机器共享剪贴板：文本、图片、文件，端到端加密，不经过任何服务器。

[![ci](https://github.com/caojianrz/clipboard-sharing/actions/workflows/ci.yml/badge.svg)](https://github.com/caojianrz/clipboard-sharing/actions/workflows/ci.yml)

## 做什么

在 Mac 上复制一段文字，Windows 那边直接粘贴；把一堆文件夹拖进剪贴板，另一台机器收到后
就是一个可以直接粘贴的目录。全程走局域网点对点连接，没有中转服务器，也不依赖任何云账号。

- **三类内容**：文本、图片（统一 PNG）、文件与目录（保留目录结构，空目录也会还原）
- **端到端加密**：Noise XX 握手，按静态公钥建立信任，首次连接用 6 位配对码人工核对
- **不预取**：文件先发清单，对端确认后才传内容，避免把大文件推给不想收的人
- **收件箱缓存清理**：TTL 从「最后一次被剪贴板引用」起算，正在接收和被引用的条目永不删除
- **托盘常驻**：菜单栏/系统托盘切换暂停、自动接收，面板里能看到历史和实时进度

## 平台状态

| 平台 | 引擎与同步 | 托盘界面 | 备注 |
|---|---|---|---|
| macOS | ✅ CI + 实机 | ✅ | 开发主平台 |
| Windows | ✅ CI | ✅ 编译通过 | 真机清单见 `docs/platform-check.md` |
| Linux | ✅ CI（Xvfb） | ✅ 编译通过 | Wayland 下剪贴板只对 XWayland 应用可见 |

CI 在三个平台各起一收一发两个真进程，跑完整的发现 → 配对 → 文本 → 3 MB 文件 sha256 → 缓存流程。

## 编译

```bash
# 只要引擎（不含托盘，不需要 webkit/GTK，Linux 上省事）
cargo build --no-default-features

# 完整托盘版本
cargo build --release

# macOS：再打成可双击的 .app
bash tools/bundle_macos.sh     # 产物 target/release/ClipShare.app
```

**`cargo build --release` 不会生成 macOS 应用**，只有一个裸的可执行文件
`target/release/clipshare`。双击它等于让终端去跑一段程序：没有 Dock 图标、没有
Bundle ID、窗口也抢不到前台，看起来就是「点了没反应」。要双击启动就用
`tools/bundle_macos.sh` 组装 `.app`（或者用 `cargo tauri build`，两者产物等价）。

Linux 需要 `libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev`。

## 用法

直接运行即可，进程常驻托盘。启动时会把面板亮出来，关掉面板只是收进托盘；
点 Dock 图标、菜单栏图标或托盘菜单「打开面板」都能叫回来。首次连接会弹出 6 位配对码，
两端数字一致才允许信任。

```bash
clipshare                  # 托盘界面
clipshare --headless       # 纯终端模式，调试协议用
clipshare --set-text "hi"  # 把文本放进剪贴板（模拟复制）
clipshare --set-files ./a  # 把文件放进剪贴板
clipshare --dump           # 打印剪贴板真实格式
clipshare --gc --dry       # 只看缓存会清掉什么
```

常用环境变量：

| 变量 | 作用 |
|---|---|
| `CLIPSHARE_HOME` | 数据目录，默认 `~/.clipshare` |
| `CLIPSHARE_NAME` | 设备显示名 |
| `CLIPSHARE_PEERS` | 手动指定对端，如 `192.168.1.7:48621` |
| `CLIPSHARE_AUTO_ACCEPT_MB` | 小于该值自动接收，默认 20 |
| `CLIPSHARE_CACHE_TTL_HOURS` | 收件箱保留小时数，默认 24 |
| `CLIPSHARE_HIDE_ON_START=1` | 启动只驻留托盘、不弹面板（开机自启用） |
| `CLIPSHARE_DEBUG=1` | 打印每次剪贴板事件，排查「复制了没反应」 |

完整列表见 `clipshare --help`。

## 自测

```bash
cargo test --no-default-features   # 10 个单元测试
bash tools/smoke.sh                # 同机双实例冒烟（macOS / Linux，Linux 无桌面用 xvfb-run）
powershell -File tools\smoke.ps1   # Windows
```

## 结构

```
src/engine.rs     同步状态机：剪贴板监听、回环抑制、文件三段式握手、进度
src/net.rs        TCP 连接、UDP 发现、Noise 加密层
src/files.rs      目录展开、路径净化、落盘
src/cache.rs      收件箱清理策略（四条「不删」规则）
src/platform.rs   剪贴板读写，三平台差异都在这里
src/ui.rs         引擎与界面之间唯一的契约
src/app.rs        Tauri 托盘与窗口（gui 特性）
```

引擎不认识 Tauri，只通过 `Ui` trait 往外发事件，所以同一套逻辑既能跑托盘界面，也能跑 `--headless`。

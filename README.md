# clipboard-sharing

局域网内两台机器共享剪贴板：文本、图片、文件，端到端加密，不经过任何服务器。

[![ci](https://github.com/caojianrz/clipboard-sharing/actions/workflows/ci.yml/badge.svg)](https://github.com/caojianrz/clipboard-sharing/actions/workflows/ci.yml)

## 做什么

在 Mac 上复制一段文字，Windows 那边直接粘贴；把一堆文件夹拖进剪贴板，另一台机器收到后
就是一个可以直接粘贴的目录。全程走局域网点对点连接，没有中转服务器，也不依赖任何云账号。

- **手动连接**：填对方的 IP 或主机名才连，不做局域网扫描，也不会自动连上陌生设备
- **配对码校验**：首次连接时被连方显示 6 位码，发起方必须输入同一个码才放行
- **可选自动重连**：面板上打开「启动时自动重连」后，下次启动自动连回已配对的设备（默认关）
- **三类内容**：文本、图片（统一 PNG）、文件与目录（保留目录结构，空目录也会还原）
- **端到端加密**：Noise XX 握手，按静态公钥建立信任，首次连接用 6 位配对码人工核对
- **不预取**：文件先发清单，对端确认后才传内容，避免把大文件推给不想收的人
- **新的复制会顶掉旧的清单**：上一批还在等对方确认时又复制了别的内容，旧清单自动撤回，
  对方那个确认框会跟着关掉——避免点了「接收」却拿到一份已经过期的文件
- **收件箱缓存清理**：TTL 从「最后一次被剪贴板引用」起算，正在接收和被引用的条目永不删除
- **托盘常驻**：菜单栏/系统托盘切换暂停、自动接收，面板里能看到历史和实时进度

## 平台状态

| 平台 | 引擎与同步 | 托盘界面 | 备注 |
|---|---|---|---|
| macOS | ✅ CI + 实机 | ✅ | 开发主平台 |
| Windows | ✅ CI | ✅ 编译通过 | 真机清单见 `docs/platform-check.md` |
| Linux | ✅ CI（Xvfb） | ✅ 编译通过 | Wayland 下剪贴板只对 XWayland 应用可见 |

CI 在三个平台各起一收一发两个真进程，跑完整的「填地址连接 → 配对码校验 → 文本 → 3 MB 文件 sha256 → 缓存」流程。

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
点 Dock 图标、菜单栏图标或托盘菜单「打开面板」都能叫回来。

**连接方式**：两台机器都开着 ClipShare，在其中一台的「设备」卡片里填对方的 `IP`
（或主机名，端口不同就写 `IP:端口`），点「连接」。

- 首次连接：被连的那台会弹出 6 位配对码，把它念给发起方，由发起方在弹窗里输入
- 配对成功后公钥进信任库，之后重连不再询问，地址也会留在设备列表里，一点即连
- 面板底部会显示本机地址（`192.168.1.7:48621`），让对方照着填
- **连过一次之后两端都能主动连**：握手时会互报自己的监听端口，被连的那台也会把
  对方记成可拨的 `IP:端口`。所以哪一端先发起都无所谓，不是「谁先连谁就一直当主」
- **在线设备行有「断开」按钮**：点它就是关掉这条连接（TCP shutdown），换个 Wi-Fi 或
  想手动断一会儿都用它；断开后那台留在列表里，点「连接」随时回来

> 端口只填 IP 时按「监听端口」那个设置算（默认 48621）。想换端口就在面板里改，
> 两端填同一个值即可，之后照样只填 IP。改完要重启才生效——面板上有「重启生效」按钮。
> 配置的端口被别的程序占了，程序会先等两秒（刚退出又启动的情况），仍然占着就临时退到
> 随机端口，并在「本机地址」下面用橙字说明实际端口，这时对方得填 `IP:端口`。

**文件确认**：大文件（默认超过 20 MB）先在对方弹出清单，点了「接收」才开始传。

这个确认框是**独立的系统窗口**，不用打开主面板：置顶、不进任务栏，收件方点完就关。
窗口高度跟着清单条数走（一个文件就是小对话框，多了列表自己滚），
`Enter` 收、`Esc` 拒、直接关窗口也算拒收（不然等待线程要挂到超时，发起方一直干等）。

发送这一侧会显示一条「等待对方确认」，点「取消」可以主动撤回。规则是**后到的替换先到的**：

- 清单还没被确认时又复制了别的文件/文字/图片 → 旧清单自动撤回，对方弹窗关闭
- 对方 3 分钟没处理 → 双方各自放弃，界面提示「没有确认」，不会伪装成「拒绝」
- 同步记录里会补一句结果（`已被新的复制替换` / `对方拒绝` / `对方 3 分钟没有确认`）

**要不要每次启动都自己连回去**：「设备」卡片最下面有「启动时自动重连」开关，默认关。
打开后下次启动会自动拨给**已配对过**（公钥在信任库里）的那几台，不用再点「连接」；
连不上只写日志、不弹提示——对端没开机是常态。开关状态存在 `~/.clipshare/settings.json`，
只影响下一次启动；当前这轮要不要连，仍然由你决定。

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
| `CLIPSHARE_HOME` | 数据目录，默认 `~/.clipshare`（Windows 为 `%USERPROFILE%\.clipshare`） |
| `CLIPSHARE_NAME` | 设备显示名 |
| `CLIPSHARE_PORT` | 覆盖「监听端口」设置（默认 48621，两边都要一致；对方只填 IP 时也用它） |
| `CLIPSHARE_PEERS` | 启动时就主动连接，逗号分隔，如 `192.168.1.7`（脚本用） |
| `CLIPSHARE_AUTO_RECONNECT` | `1`/`0` 覆盖「启动时自动重连」开关，不写就别设 |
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
src/net.rs        TCP 监听/拨号、地址解析、配对放行、Noise 加密层
src/files.rs      目录展开、路径净化、落盘
src/cache.rs      收件箱清理策略（四条「不删」规则）
src/platform.rs   剪贴板读写，三平台差异都在这里
src/ui.rs         引擎与界面之间唯一的契约
src/app.rs        Tauri 托盘与窗口（gui 特性）
```

引擎不认识 Tauri，只通过 `Ui` trait 往外发事件，所以同一套逻辑既能跑托盘界面，也能跑 `--headless`。

## 图标

图标不是代码画的，而是从一张母版图裁切生成：

```bash
python3 tools/gen_icons.py     # 重新生成 png / icns / ico 和两张托盘图
```

母版在 `icons/source/app-icon.png`（1254²，RGB，无 alpha）。它主体顶到了画布 94%，
而 macOS 官方网格是 1024 画布 + 824 主体，所以脚本把主体裁出来重排到 80.5%
（和 Finder、备忘录实测一致），同时把白底换成透明、补一层淡投影。

托盘图分两份，不能合并：

| 文件 | 谁用 | 为什么 |
|---|---|---|
| `icons/tray.png` | macOS | 纯黑 + alpha 的模板图，系统按菜单栏深浅色自动反色 |
| `icons/tray-color.png` | Windows / Linux | 自带蓝底的小牌子。Linux 没有 template 反色，黑色剪影画在 Ubuntu 默认的深色顶栏上等于隐形 |
